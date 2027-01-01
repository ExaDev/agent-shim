//! Proactive pre-exhaustion compaction decision, slot locking, and headless SDK compaction.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_claude_print::{
    AbortHandle, AbortSignal, COMPACT_LAUNCH_FLAGS, CompactionResult, compact_session,
};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, IdentityLockHandle, acquire_identity_lock,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_core::usage::pick::{PlanWindowName, utilisation_per_billed_token};
use agent_shim_core::usage::store::{read_usage_log, read_usage_snapshot};
use agent_shim_core::usage::windows::{UsageRecord, UsageSnapshot, effective_window};
use agent_shim_core::usage::{ANTHROPIC_PROVIDER, FIVE_HOUR_WINDOW_MS};

use crate::launcher::claude::{WithIdentityClaudeParams, with_identity_claude};

use super::COMPACT_TIMEOUT_MS;
use super::registry::{
    FarmConfigFsAdapter, SessionState, SupervisedSession, TurnMark, live_supervised,
    read_session_state, state_dir_of, supervise_dir_of, write_session_state,
};

const PERCENT: f64 = 100.0;

/// Twice the longest a compaction may run, covering stopping the child and launch preparation
/// (`COMPACT_SLOT_STALE_MS`).
pub const COMPACT_SLOT_STALE_MS: f64 = (COMPACT_TIMEOUT_MS * 2) as f64;

/// A supervised session running on the identity with what its hooks last recorded (`CompactionCandidate`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionCandidate {
    pub session_id: String,
    pub state: Option<SessionState>,
}

/// Reads a member's recent usage records, or says why they cannot be read.
pub type RecentRecordsFn<'a> = dyn Fn() -> Result<Vec<UsageRecord>, String> + 'a;

/// Inputs evaluated by [`decide_compaction`] (`CompactionInput`).
pub struct CompactionInput<'a> {
    pub at_utilisation: Option<f64>,
    pub snapshot: Option<&'a UsageSnapshot>,
    pub records: &'a RecentRecordsFn<'a>,
    pub sessions: &'a [CompactionCandidate],
    pub session_id: &'a str,
    pub now_ms: f64,
}

/// Result of [`decide_compaction`] (`CompactionDecision`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionDecision {
    No {
        reason: String,
    },
    Compact {
        context_tokens: u64,
        reason: String,
        conversation_id: Option<String>,
    },
}

fn as_percent(fraction: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let pct = (fraction * PERCENT).round() as i64;
    format!("{pct}%")
}

fn compactable_tokens(state: Option<&SessionState>) -> Option<u64> {
    let st = state?;
    (st.mark == TurnMark::Idle
        && !st.unavailable
        && !st.compacted
        && st.context_tokens.is_some_and(|t| t > 0))
    .then_some(st.context_tokens)
    .flatten()
}

struct PresentWindow {
    name: PlanWindowName,
    label: &'static str,
    utilization: Option<f64>,
}

fn present_windows(snapshot: Option<&UsageSnapshot>, now_ms: f64) -> Vec<PresentWindow> {
    let Some(unified) = snapshot
        .and_then(|s| s.providers.get(ANTHROPIC_PROVIDER))
        .and_then(|p| p.rate_limit.as_ref())
        .and_then(|r| r.unified.as_ref())
    else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    if let Some(ref w) = unified.five_hour {
        windows.push(PresentWindow {
            name: PlanWindowName::FiveHour,
            label: "5h",
            utilization: effective_window(w, now_ms).utilization,
        });
    }
    if let Some(ref w) = unified.seven_day {
        windows.push(PresentWindow {
            name: PlanWindowName::SevenDay,
            label: "7d",
            utilization: effective_window(w, now_ms).utilization,
        });
    }
    windows
}

fn trigger_reason(input: &CompactionInput<'_>) -> Result<Option<String>, String> {
    let windows = present_windows(input.snapshot, input.now_ms);
    if let Some(at_util) = input.at_utilisation {
        for window in &windows {
            if let Some(u) = window.utilization
                && u * PERCENT >= at_util
            {
                return Ok(Some(format!(
                    "the {} window is at {}, past {at_util}%",
                    window.label,
                    as_percent(u)
                )));
            }
        }
        return Ok(None);
    }

    let mut tightest: Option<(PlanWindowName, &'static str, f64)> = None;
    for w in &windows {
        if let Some(u) = w.utilization {
            let remaining = (1.0 - u).max(0.0);
            if tightest.is_none_or(|(_, _, prev)| remaining < prev) {
                tightest = Some((w.name, w.label, remaining));
            }
        }
    }
    let Some((tight_name, tight_label, remaining)) = tightest else {
        return Ok(None);
    };
    let records = (input.records)()?;
    let Some(per_token) = utilisation_per_billed_token(&records, tight_name) else {
        return Ok(None);
    };
    #[allow(clippy::cast_precision_loss)]
    let total_context: f64 = input
        .sessions
        .iter()
        .map(|s| {
            s.state
                .as_ref()
                .and_then(|st| st.context_tokens)
                .unwrap_or(0) as f64
        })
        .sum();
    let cost = total_context * per_token;
    Ok((remaining < cost).then(|| {
        format!(
            "the {tight_label} window has {} left, and compacting every session on this member would use about {}",
            as_percent(remaining),
            as_percent(cost)
        )
    }))
}

/// Decides whether `input.session_id` should compact proactively (`decideCompaction`).
///
/// # Errors
///
/// Returns why `input.records` could not be read, which is asked for only when the decision turns on them.
pub fn decide_compaction(input: &CompactionInput<'_>) -> Result<CompactionDecision, String> {
    let own = input
        .sessions
        .iter()
        .find(|s| s.session_id == input.session_id);
    let Some(tokens) = compactable_tokens(own.and_then(|s| s.state.as_ref())) else {
        return Ok(CompactionDecision::No {
            reason: "the session is mid-turn, has no context recorded yet, or was already compacted on this member".to_owned(),
        });
    };

    let larger = input.sessions.iter().any(|other| {
        if other.session_id == input.session_id {
            return false;
        }
        compactable_tokens(other.state.as_ref()).is_some_and(|other_tokens| {
            other_tokens > tokens
                || (other_tokens == tokens && other.session_id.as_str() < input.session_id)
        })
    });
    if larger {
        return Ok(CompactionDecision::No {
            reason: "a larger session on this member compacts first".to_owned(),
        });
    }

    Ok(match trigger_reason(input)? {
        None => CompactionDecision::No {
            reason: "the member's quota has not reached the trigger".to_owned(),
        },
        Some(reason) => CompactionDecision::Compact {
            context_tokens: tokens,
            reason,
            conversation_id: own.and_then(|s| s.state.as_ref()?.conversation_id.clone()),
        },
    })
}

/// Conversation and identity passed to a post-move or standalone compaction call (`CompactRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactRequest {
    pub identity: String,
    pub session_id: String,
    pub cwd: String,
}

/// Asynchronous compactor closure.
pub type CompactorFn = Arc<
    dyn Fn(
            CompactRequest,
            AbortSignal,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CompactionResult, String>> + Send>,
        > + Send
        + Sync,
>;

/// Boxed slot handle returned by [`CompactionDepsImpl::acquire`].
pub struct SlotLockGuard {
    fs: Arc<dyn FarmFs + Send + Sync>,
    handle: Option<IdentityLockHandle>,
}

impl SlotLockGuard {
    /// Releases the held identity compaction lock idempotently.
    pub fn release(&mut self) {
        if let Some(h) = self.handle.take() {
            // A slot left behind names this launcher, whose going frees it, and goes stale before that.
            let _ = h.release(&*self.fs);
        }
    }
}

impl Drop for SlotLockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Callback proving that a session's transcript Stop hooks completed cleanly.
pub type HooksFinishedFn =
    Arc<dyn Fn(&SupervisedSession, &SessionState) -> Result<bool, SystemFault> + Send + Sync>;

/// External dependencies supplied to [`create_compaction_deps`] (`CompactionWiring`).
pub struct CompactionWiring {
    pub paths: LayoutPaths,
    pub fs: Arc<dyn FarmFs + Send + Sync>,
    pub pool: String,
    pub compact_at_utilisation: Option<f64>,
    pub pid: u32,
    pub token_fn: Arc<dyn Fn() -> String + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub sleep_u64: Arc<dyn Fn(u64) + Send + Sync>,
    pub hooks_finished: HooksFinishedFn,
    pub compact: CompactorFn,
}

/// Abstract compaction controller passed into [`crate::supervise::supervisor::SupervisorDeps`].
pub trait CompactionController: Send + Sync {
    fn should_compact(
        &self,
        identity: &str,
        session_id: &str,
    ) -> Result<CompactionDecision, String>;
    fn acquire(&self, identity: &str) -> Result<Option<SlotLockGuard>, String>;
    fn compact(
        &self,
        request: CompactRequest,
        abort: AbortSignal,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CompactionResult, String>> + Send>>;
    fn mark_compacted(
        &self,
        session_id: &str,
        compacted: bool,
        conversation_id: Option<&str>,
    ) -> Result<bool, String>;
}

/// Shared pool compaction controller backed by disk locks and snapshot/usage stores (`createCompactionDeps`).
pub struct RegistryCompactionDeps {
    wiring: CompactionWiring,
}

/// Constructs [`RegistryCompactionDeps`] from `wiring` (`createCompactionDeps`).
#[must_use]
pub fn create_compaction_deps(wiring: CompactionWiring) -> RegistryCompactionDeps {
    RegistryCompactionDeps { wiring }
}

impl CompactionController for RegistryCompactionDeps {
    fn should_compact(
        &self,
        identity: &str,
        session_id: &str,
    ) -> Result<CompactionDecision, String> {
        let now_ms = (self.wiring.now_ms)();
        let is_running = &*self.wiring.is_running;
        let registry: Vec<SupervisedSession> = live_supervised(
            &*self.wiring.fs,
            &self.wiring.paths,
            &self.wiring.pool,
            is_running,
        )
        .map_err(|fault| fault.to_string())?
        .into_iter()
        .filter(|s| s.identity == identity)
        .collect();
        let sessions: Vec<CompactionCandidate> = registry
            .iter()
            .map(|s| {
                let state = read_session_state(
                    &*self.wiring.fs,
                    &self.wiring.paths,
                    &self.wiring.pool,
                    &s.session_id,
                )?;
                Ok(CompactionCandidate {
                    session_id: s.session_id.clone(),
                    state,
                })
            })
            .collect::<Result<_, SystemFault>>()
            .map_err(|fault| fault.to_string())?;

        let adapter = FarmConfigFsAdapter(&*self.wiring.fs);
        let snapshot = read_usage_snapshot(
            &adapter,
            Path::new(&self.wiring.paths.usage_snapshots_dir),
            identity,
        )
        .map_err(|e| e.to_string())?;
        #[allow(clippy::cast_precision_loss)]
        let since_ms = now_ms - (FIVE_HOUR_WINDOW_MS as f64);
        let log_dir = &self.wiring.paths.usage_log_dir;
        let records_fn = || {
            Ok(read_usage_log(&adapter, Path::new(log_dir), Some(since_ms))
                .map_err(|error| error.to_string())?
                .records
                .into_iter()
                .filter(|r| r.identity.as_deref() == Some(identity))
                .collect::<Vec<_>>())
        };

        let decision = decide_compaction(&CompactionInput {
            at_utilisation: self.wiring.compact_at_utilisation,
            snapshot: snapshot.as_ref(),
            records: &records_fn,
            sessions: &sessions,
            session_id,
            now_ms,
        })?;
        let CompactionDecision::Compact { .. } = decision else {
            return Ok(decision);
        };
        let own = registry.iter().find(|s| s.session_id == session_id);
        let state = sessions
            .iter()
            .find(|s| s.session_id == session_id)
            .and_then(|s| s.state.as_ref());
        match (own, state) {
            (Some(s), Some(st))
                if (self.wiring.hooks_finished)(s, st).map_err(|fault| fault.to_string())? =>
            {
                Ok(decision)
            }
            _ => Ok(CompactionDecision::No {
                reason: "the turn's Stop hooks have not finished successfully".to_owned(),
            }),
        }
    }

    fn acquire(&self, identity: &str) -> Result<Option<SlotLockGuard>, String> {
        let dir = supervise_dir_of(&self.wiring.paths, &self.wiring.pool);
        let lock_id = format!("compact-{identity}");
        let token = (self.wiring.token_fn)();
        match acquire_identity_lock(&AcquireIdentityLockParams {
            identity: &lock_id,
            dir: &dir,
            fs: &*self.wiring.fs,
            now_ms: &*self.wiring.now_ms,
            pid: self.wiring.pid,
            token: &token,
            is_running: &*self.wiring.is_running,
            sleep: &*self.wiring.sleep_u64,
            stale_after_ms: Some(COMPACT_SLOT_STALE_MS),
            retry_delay_ms: None,
            max_attempts: Some(1),
        }) {
            Ok(handle) => Ok(Some(SlotLockGuard {
                fs: Arc::clone(&self.wiring.fs),
                handle: Some(handle),
            })),
            Err(IdentityLockError::Busy { .. }) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn compact(
        &self,
        request: CompactRequest,
        abort: AbortSignal,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CompactionResult, String>> + Send>>
    {
        (self.wiring.compact)(request, abort)
    }

    fn mark_compacted(
        &self,
        session_id: &str,
        compacted: bool,
        conversation_id: Option<&str>,
    ) -> Result<bool, String> {
        let dir = state_dir_of(&self.wiring.paths, &self.wiring.pool);
        self.wiring
            .fs
            .mkdir_private(&dir)
            .map_err(|fault| fault.to_string())?;
        let lock_id = format!("mark-{session_id}");
        let token = (self.wiring.token_fn)();
        let lock = acquire_identity_lock(&AcquireIdentityLockParams {
            identity: &lock_id,
            dir: &dir,
            fs: &*self.wiring.fs,
            now_ms: &*self.wiring.now_ms,
            pid: self.wiring.pid,
            token: &token,
            is_running: &*self.wiring.is_running,
            sleep: &*self.wiring.sleep_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        })
        .map_err(|error| error.to_string())?;

        let result = (|| -> Result<bool, SystemFault> {
            let previous = read_session_state(
                &*self.wiring.fs,
                &self.wiring.paths,
                &self.wiring.pool,
                session_id,
            )?;
            if let Some(conv) = conversation_id {
                let prev_conv = previous
                    .as_ref()
                    .and_then(|s| s.conversation_id.as_deref())
                    .unwrap_or(session_id);
                if previous.as_ref().is_some_and(|s| s.unavailable) || prev_conv != conv {
                    return Ok(false);
                }
            }
            let next = SessionState {
                mark: previous.as_ref().map_or(TurnMark::Idle, |s| s.mark),
                conversation_id: previous.as_ref().and_then(|s| s.conversation_id.clone()),
                transcript_path: previous.as_ref().and_then(|s| s.transcript_path.clone()),
                prompt_id: previous.as_ref().and_then(|s| s.prompt_id.clone()),
                unavailable: previous.as_ref().is_some_and(|s| s.unavailable),
                context_tokens: previous.as_ref().and_then(|s| s.context_tokens),
                compacted,
                at: iso_of((self.wiring.now_ms)())
                    .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
            };
            write_session_state(
                &*self.wiring.fs,
                &self.wiring.paths,
                &self.wiring.pool,
                session_id,
                &next,
            )?;
            Ok(true)
        })();

        lock.release(&*self.wiring.fs)
            .map_err(|error| error.to_string())?;
        result.map_err(|fault| fault.to_string())
    }
}

/// Constructs the production headless SDK compactor.
#[must_use]
pub fn create_real_compactor(
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    home: String,
) -> CompactorFn {
    Arc::new(
        move |request: CompactRequest, mut external_abort: AbortSignal| {
            let paths = paths.clone();
            let env = env.clone();
            let home = home.clone();
            Box::pin(async move {
                let flags: Vec<String> = COMPACT_LAUNCH_FLAGS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect();
                let timeout = Duration::from_millis(COMPACT_TIMEOUT_MS);
                let params = WithIdentityClaudeParams {
                    paths: &paths,
                    cwd: &request.cwd,
                    env: &env,
                    home: &home,
                    timeout,
                };
                with_identity_claude(&params, &request.identity, &flags, move |run| async move {
                    let (merged_handle, merged_signal) = AbortHandle::new();
                    let ext_handle = merged_handle.clone();
                    let mut inner_abort = run.abort;
                    let fwd = tokio::spawn(async move {
                        tokio::select! {
                            () = external_abort.cancelled() => ext_handle.abort(),
                            () = inner_abort.cancelled() => ext_handle.abort(),
                        }
                    });
                    let res =
                        compact_session(&run.launch, &request.session_id, timeout, merged_signal)
                            .await
                            .map_err(|e| e.to_string());
                    fwd.abort();
                    res
                })
                .await
            })
        },
    )
}
