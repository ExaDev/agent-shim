//! Core supervision async event loop and JSONL lifecycle diagnostics.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_shim_claude_print::{AbortHandle, AbortSignal, CompactionResult};
use agent_shim_core::config_store::ConfigStoreError;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::claude_session::{ClaudeConversation, SupervisedLaunch};
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::launcher_core::flags::{HoldOutcome, LAUNCH_CANCELLED_EXIT};
use agent_shim_core::path_join::join_path;
use serde_json::json;

use crate::launcher::claude::LaunchPlan;
use crate::launcher::{LaunchError, LogPort};

use super::compaction::{CompactRequest, CompactionController, CompactionDecision, SlotLockGuard};
use super::mover::{IdentityMoveRequest, MoveOutcome, MoveRequest};
use super::ports::{
    ChildSignal, SignalPort, SpawnResult, SupervisedSpawnPort, TimerPort, spawn_exit_code,
};
use super::registry::SupervisedSession;

/// Grace period after `SIGTERM` before escalating to `SIGKILL` (`5_000 ms`, `STOP_GRACE_MS`).
pub const STOP_GRACE_MS: u64 = 5_000;

/// Departure reason recorded in [`LifecycleEvent::Departure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepartureReason {
    Quota,
    Model,
}

impl DepartureReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quota => "quota",
            Self::Model => "model",
        }
    }
}

/// Phase recorded in [`LifecycleEvent::Compaction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionPhase {
    Live,
    AfterMove,
}

impl CompactionPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::AfterMove => "after_move",
        }
    }
}

/// Outcome recorded in [`LifecycleEvent::Compaction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionOutcome {
    Compacted,
    Unchanged,
    Failed,
    Interrupted,
    NotAttempted,
}

impl CompactionOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compacted => "compacted",
            Self::Unchanged => "unchanged",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::NotAttempted => "not_attempted",
        }
    }

    #[must_use]
    pub const fn from_result(res: &CompactionResult) -> Self {
        match res {
            CompactionResult::Compacted { .. } => Self::Compacted,
            CompactionResult::Unchanged { .. } => Self::Unchanged,
        }
    }
}

/// Non-content supervisor lifecycle metadata events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleEvent {
    ChildStarted {
        child_pid: Option<u32>,
    },
    Departure {
        reason: DepartureReason,
    },
    ChildSignal {
        child_pid: Option<u32>,
        signal: String,
    },
    ChildExited {
        child_pid: Option<u32>,
        status: Option<i32>,
        signal: Option<String>,
        spawn_failed: bool,
    },
    Compaction {
        phase: CompactionPhase,
        outcome: CompactionOutcome,
    },
}

fn is_valid_signal_name(sig: &str) -> bool {
    sig.starts_with("SIG")
        && sig.len() > 3
        && sig[3..]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Parameters for [`create_lifecycle_recorder`].
pub struct LifecycleRecorderParams {
    pub fs: Arc<dyn FarmFs + Send + Sync>,
    pub logs_dir: String,
    pub file_id: String,
    pub session_id: String,
    pub supervisor_pid: u32,
    pub supervisor_version: String,
    pub entrypoint_sha256_at_start: Option<String>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub log: Arc<dyn LogPort>,
}

/// Appends validated lifecycle JSONL events to `logs/supervisor/<fileId>.jsonl`
/// (`createLifecycleRecorder`).
#[must_use]
pub fn create_lifecycle_recorder(
    params: LifecycleRecorderParams,
) -> Arc<dyn Fn(LifecycleEvent) + Send + Sync> {
    let directory = join_path(&params.logs_dir, "supervisor");
    let file = join_path(&directory, &format!("{}.jsonl", params.file_id));
    let warned = AtomicBool::new(false);

    Arc::new(move |event: LifecycleEvent| {
        let warn_once = || {
            if !warned.swap(true, Ordering::AcqRel) {
                params
                    .log
                    .warn("agent-shim: could not record supervisor lifecycle diagnostics");
            }
        };

        let at = iso_of((params.now_ms)()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
        let mut obj = serde_json::Map::new();
        obj.insert("schemaVersion".to_owned(), json!(1));
        obj.insert("at".to_owned(), json!(at));
        obj.insert("sessionId".to_owned(), json!(params.session_id));
        obj.insert("supervisorPid".to_owned(), json!(params.supervisor_pid));
        obj.insert(
            "supervisorVersion".to_owned(),
            json!(params.supervisor_version),
        );
        obj.insert(
            "entrypointSha256AtStart".to_owned(),
            match params.entrypoint_sha256_at_start {
                Some(ref h) => json!(h),
                None => serde_json::Value::Null,
            },
        );

        match event {
            LifecycleEvent::ChildStarted { child_pid } => {
                if child_pid == Some(0) {
                    warn_once();
                    return;
                }
                obj.insert("kind".to_owned(), json!("child_started"));
                obj.insert("childPid".to_owned(), json!(child_pid));
            }
            LifecycleEvent::Departure { reason } => {
                obj.insert("kind".to_owned(), json!("departure"));
                obj.insert("reason".to_owned(), json!(reason.as_str()));
            }
            LifecycleEvent::ChildSignal { child_pid, signal } => {
                if child_pid == Some(0) || !is_valid_signal_name(&signal) {
                    warn_once();
                    return;
                }
                obj.insert("kind".to_owned(), json!("child_signal"));
                obj.insert("childPid".to_owned(), json!(child_pid));
                obj.insert("signal".to_owned(), json!(signal));
            }
            LifecycleEvent::ChildExited {
                child_pid,
                status,
                signal,
                spawn_failed,
            } => {
                if child_pid == Some(0)
                    || signal.as_deref().is_some_and(|s| !is_valid_signal_name(s))
                {
                    warn_once();
                    return;
                }
                obj.insert("kind".to_owned(), json!("child_exited"));
                obj.insert("childPid".to_owned(), json!(child_pid));
                obj.insert("status".to_owned(), json!(status));
                obj.insert("signal".to_owned(), json!(signal));
                obj.insert("spawnFailed".to_owned(), json!(spawn_failed));
            }
            LifecycleEvent::Compaction { phase, outcome } => {
                obj.insert("kind".to_owned(), json!("compaction"));
                obj.insert("phase".to_owned(), json!(phase.as_str()));
                obj.insert("outcome".to_owned(), json!(outcome.as_str()));
            }
        }

        let line = format!("{}\n", serde_json::Value::Object(obj));
        let written = params
            .fs
            .mkdir_private(&directory)
            .and_then(|()| params.fs.append_file_private(&file, &line));
        if written.is_err() {
            warn_once();
        }
    })
}

/// Callback issuing a live in-process compaction for a conversation id.
pub type LiveCompactFn = Arc<
    dyn Fn(
            String,
            AbortSignal,
        ) -> Pin<Box<dyn Future<Output = Result<CompactionResult, String>> + Send>>
        + Send
        + Sync,
>;

/// Callback preparing a `LaunchPlan` for a supervised launch/relaunch.
pub type PreparePlanFn =
    Arc<dyn Fn(&SupervisedLaunch) -> Result<LaunchPlan, LaunchError> + Send + Sync>;

/// Callback registering a change watch for an identity, returning an unsubscribe closure.
pub type WatchChangesFn =
    Arc<dyn Fn(&str, Arc<dyn Fn() + Send + Sync>) -> Box<dyn FnOnce() + Send> + Send + Sync>;

/// Callback checking whether `identity`/`session_id` has met a quota refusal since `since_ms`.
pub type QuotaHitFn =
    Arc<dyn Fn(&str, &str, f64) -> Result<Option<super::mover::QuotaHit>, String> + Send + Sync>;

/// Asynchronous callback deciding the destination identity for a quota move.
pub type DecideMoveFn = Arc<
    dyn Fn(MoveRequest) -> Pin<Box<dyn Future<Output = Result<MoveOutcome, String>> + Send>>
        + Send
        + Sync,
>;

/// Callback claiming any pending model-move request for `session_id`.
pub type ClaimModelMoveFn =
    Arc<dyn Fn(&str) -> Result<Option<ClaimedModelMove>, String> + Send + Sync>;

/// Callback deciding an account move for an `acct:` model request.
pub type DecideRemodelFn =
    Arc<dyn Fn(&IdentityMoveRequest) -> Result<MoveOutcome, String> + Send + Sync>;

/// Callback subscribing to `model-moves` directory changes.
pub type WatchModelMovesFn =
    Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) -> Box<dyn FnOnce() + Send> + Send + Sync>;

/// Callback looking up conversation context size or id by session id.
pub type ContextTokensFn = Arc<dyn Fn(&str) -> Result<Option<u64>, String> + Send + Sync>;

/// The name an identity id has now, none when nothing is stored under it, or why that cannot be read.
pub type NameOfFn = Arc<dyn Fn(&str) -> Result<Option<String>, ConfigStoreError> + Send + Sync>;
/// Callback registering the session a supervisor has taken on, or why it could not.
pub type RegisterFn = Arc<dyn Fn(&SupervisedSession) -> Result<(), String> + Send + Sync>;
/// Callback resolving a string property for a session id, or why it cannot be read.
pub type IdStringFn = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;

/// Optional live in-process compaction hooks supplied into [`SupervisorCompaction`].
pub struct LiveCompactionPort {
    pub ready: Arc<dyn Fn() -> bool + Send + Sync>,
    pub compact: LiveCompactFn,
}

/// Compaction dependencies wired into [`SupervisorDeps`] (`CompactionDeps`).
pub struct SupervisorCompaction {
    pub controller: Arc<dyn CompactionController>,
    pub live: Option<LiveCompactionPort>,
}

/// Pending `model-moves` payload claimed by the supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimedModelMove {
    pub to: String,
    pub model: String,
}

/// Everything the supervision loop touches outside itself (`SupervisorDeps`).
pub struct SupervisorDeps {
    pub pool: String,
    pub cwd: String,
    pub lifecycle: Option<Arc<dyn Fn(LifecycleEvent) + Send + Sync>>,
    pub pid: u32,
    pub prepare: PreparePlanFn,
    pub spawn: Arc<dyn SupervisedSpawnPort>,
    pub signals: Arc<dyn SignalPort>,
    pub timer: Arc<dyn TimerPort>,
    pub watch_changes: WatchChangesFn,
    pub quota_hit: QuotaHitFn,
    pub decide_move: DecideMoveFn,
    pub claim_model_move: ClaimModelMoveFn,
    pub decide_remodel: DecideRemodelFn,
    pub watch_model_moves: Option<WatchModelMovesFn>,
    pub context_tokens: ContextTokensFn,
    pub current_conversation_id: IdStringFn,
    pub compaction: Option<SupervisorCompaction>,
    pub register: RegisterFn,
    pub unregister: Arc<dyn Fn(&str) + Send + Sync>,
    pub reset_terminal: Arc<dyn Fn() + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub log: Arc<dyn LogPort>,
    pub name_of: NameOfFn,
}

/// Error raised when a supervised identity directory is removed before relaunch (`SupervisedIdentityGoneError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisedIdentityGoneError {
    pub id: String,
    pub message: String,
}

impl SupervisedIdentityGoneError {
    #[must_use]
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            message: format!(
                "the identity stored under identities/{id} no longer exists, so the session cannot be relaunched on it"
            ),
        }
    }
}

impl fmt::Display for SupervisedIdentityGoneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SupervisedIdentityGoneError {}

fn member_name(deps: &SupervisorDeps, id: &str) -> Result<String, LaunchError> {
    (deps.name_of)(id)
        .map_err(|fault| LaunchError::refused(fault.to_string()))?
        .ok_or_else(|| LaunchError::refused(SupervisedIdentityGoneError::new(id).message))
}

fn label_of(deps: &SupervisorDeps, id: &str) -> String {
    (deps.name_of)(id)
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_owned())
}

#[derive(Clone, Debug)]
enum Departure {
    Move {
        to: String,
        explanation: String,
        conversation_id: String,
    },
    Remodel {
        to: String,
        model: String,
        conversation_id: String,
    },
}

#[derive(Clone, Debug)]
enum RunOutcome {
    Exited(SpawnResult),
    Departed(Departure),
}

async fn stop_child(
    deps: &SupervisorDeps,
    child_pid: Option<u32>,
    send_signal: &Arc<dyn Fn(ChildSignal) + Send + Sync>,
    exit_fut: &mut std::pin::Pin<Box<dyn Future<Output = SpawnResult> + Send>>,
) -> SpawnResult {
    if let Some(ref lc) = deps.lifecycle {
        lc(LifecycleEvent::ChildSignal {
            child_pid,
            signal: ChildSignal::SigTerm.as_name().to_owned(),
        });
    }
    send_signal(ChildSignal::SigTerm);
    let mut grace = deps.timer.after(STOP_GRACE_MS);
    tokio::select! {
        res = &mut *exit_fut => {
            grace.cancel();
            res
        }
        () = &mut grace.elapsed => {
            drop(grace);
            if let Some(ref lc) = deps.lifecycle {
                lc(LifecycleEvent::ChildSignal {
                    child_pid,
                    signal: ChildSignal::SigKill.as_name().to_owned(),
                });
            }
            send_signal(ChildSignal::SigKill);
            let res = exit_fut.await;
            (deps.reset_terminal)();
            res
        }
    }
}

struct ChildCleanupGuard {
    live_abort: AbortHandle,
    live_task: Option<tokio::task::JoinHandle<()>>,
    stop_watches: Vec<Box<dyn FnOnce() + Send>>,
    stop_signals: Vec<Box<dyn FnOnce() + Send>>,
}

impl ChildCleanupGuard {
    async fn finish(mut self) {
        self.live_abort.abort();
        for stop in self.stop_watches.drain(..) {
            stop();
        }
        for stop in self.stop_signals.drain(..) {
            stop();
        }
        if let Some(task) = self.live_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ChildCleanupGuard {
    fn drop(&mut self) {
        self.live_abort.abort();
        for stop in self.stop_watches.drain(..) {
            stop();
        }
        for stop in self.stop_signals.drain(..) {
            stop();
        }
        if let Some(task) = self.live_task.take() {
            task.abort();
        }
    }
}

async fn run_child(
    deps: &SupervisorDeps,
    plan: &LaunchPlan,
    identity: &str,
    mut compacted_conversation: Option<String>,
    on_compacted: &mut dyn FnMut(String),
) -> RunOutcome {
    let started_ms = (deps.now_ms)();
    let child = deps.spawn.spawn(&plan.bin, &plan.args, &plan.env);
    plan.mark_child_started();
    let child_pid = child.pid;
    let send_signal = child.signal_sender();
    if let Some(ref lc) = deps.lifecycle {
        lc(LifecycleEvent::ChildStarted { child_pid });
    }

    let lc_exit = deps.lifecycle.clone();
    let raw_exit = child.exit;
    let mut observed_exit: std::pin::Pin<Box<dyn Future<Output = SpawnResult> + Send>> =
        Box::pin(async move {
            let result = raw_exit.await;
            if let Some(ref lc) = lc_exit {
                lc(LifecycleEvent::ChildExited {
                    child_pid,
                    status: result.status,
                    signal: result.signal.map(|s| s.as_name().to_owned()),
                    spawn_failed: result.error.is_some(),
                });
            }
            result
        });

    let terminating = Arc::new(AtomicBool::new(false));
    let mut stop_signals = Vec::new();
    for sig in [ChildSignal::SigHup, ChildSignal::SigTerm] {
        let term = Arc::clone(&terminating);
        let lc = deps.lifecycle.clone();
        let sig_fn = Arc::clone(&send_signal);
        let stop = deps.signals.on(
            sig,
            Arc::new(move || {
                term.store(true, Ordering::Release);
                if let Some(ref logger) = lc {
                    logger(LifecycleEvent::ChildSignal {
                        child_pid,
                        signal: sig.as_name().to_owned(),
                    });
                }
                sig_fn(sig);
            }),
        );
        stop_signals.push(stop);
    }
    stop_signals.push(deps.signals.on(ChildSignal::SigInt, Arc::new(|| {})));

    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (live_abort_handle, live_abort_signal) = AbortHandle::new();

    let watch_cb: Arc<dyn Fn() + Send + Sync> = {
        let tx = wake_tx.clone();
        Arc::new(move || {
            let _ = tx.send(());
        })
    };
    let mut stop_watches = Vec::new();
    stop_watches.push((deps.watch_changes)(identity, Arc::clone(&watch_cb)));
    if let Some(ref watch_moves) = deps.watch_model_moves {
        stop_watches.push(watch_moves(Arc::clone(&watch_cb)));
    }

    let mut cleanup = ChildCleanupGuard {
        live_abort: live_abort_handle.clone(),
        live_task: None,
        stop_watches,
        stop_signals,
    };

    let (compacted_tx, mut compacted_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let compacting = Arc::new(AtomicBool::new(false));
    let missed_wake_while_compacting = Arc::new(AtomicBool::new(false));
    let mut wakes: u64 = 0;
    let mut attempted_wake: Option<u64> = None;
    let mut declined = false;
    let mut last_warning = String::new();
    let mut warn_once = |msg: String, log: &dyn LogPort| {
        if msg != last_warning {
            last_warning.clone_from(&msg);
            log.warn(&msg);
        }
    };

    let departure: Departure = loop {
        while let Ok(conv) = compacted_rx.try_recv() {
            compacted_conversation = Some(conv.clone());
            on_compacted(conv);
        }

        tokio::select! {
            res = &mut observed_exit => {
                while let Ok(conv) = compacted_rx.try_recv() {
                    on_compacted(conv);
                }
                cleanup.finish().await;
                return RunOutcome::Exited(res);
            }
            Some(conv) = compacted_rx.recv() => {
                compacted_conversation = Some(conv.clone());
                on_compacted(conv);
            }
            msg = wake_rx.recv() => {
                if msg.is_none() {
                    continue;
                }
                wakes += 1;
                while wake_rx.try_recv().is_ok() {
                    wakes += 1;
                }

                // Single-flight check loop re-running if new wakes arrived during an awaited check.
                let mut check_error: Option<String> = None;
                let mut decided_dep: Option<Departure> = None;
                loop {
                    let handled = wakes;
                    while let Ok(conv) = compacted_rx.try_recv() {
                        compacted_conversation = Some(conv.clone());
                        on_compacted(conv);
                    }
                    if compacting.load(Ordering::Acquire) {
                        missed_wake_while_compacting.store(true, Ordering::Release);
                        break;
                    }

                    // 1. Model move (door asked for another account)
                    let current_conv = match (deps.current_conversation_id)(&plan.session_id) {
                        Ok(found) => found,
                        Err(err) => {
                            check_error = Some(err);
                            break;
                        }
                    };
                    let claimed = match current_conv {
                        Some(ref conv) => (deps.claim_model_move)(&plan.session_id)
                            .map(|claimed| claimed.map(|request| (conv, request))),
                        None => Ok(None),
                    };
                    let claimed = match claimed {
                        Ok(found) => found,
                        Err(err) => {
                            check_error = Some(err);
                            break;
                        }
                    };
                    if let Some((conv, move_req)) = claimed {
                        let outcome = (deps.context_tokens)(conv).and_then(|context_tokens| {
                            (deps.decide_remodel)(&IdentityMoveRequest {
                                session_id: plan.session_id.clone(),
                                conversation_id: (conv != &plan.session_id).then(|| conv.clone()),
                                from: identity.to_owned(),
                                to: move_req.to.clone(),
                                context_tokens,
                            })
                        });
                        let outcome = match outcome {
                            Ok(found) => found,
                            Err(err) => {
                                check_error = Some(err);
                                break;
                            }
                        };
                        match outcome {
                            MoveOutcome::Move { to, .. } => {
                                if let Some(ref lc) = deps.lifecycle {
                                    lc(LifecycleEvent::Departure {
                                        reason: DepartureReason::Model,
                                    });
                                }
                                decided_dep = Some(Departure::Remodel {
                                    to,
                                    model: move_req.model,
                                    conversation_id: conv.clone(),
                                });
                                break;
                            }
                            MoveOutcome::Stay { reason } => {
                                deps.log.warn(&format!(
                                    "agent-shim: session {} picked a model under {}, but stays on {}: {reason}",
                                    plan.session_id,
                                    label_of(deps, &move_req.to),
                                    label_of(deps, identity),
                                ));
                            }
                        }
                        if handled == wakes {
                            break;
                        }
                        continue;
                    }

                    // 2. Quota hit refusal check
                    let hit = match (deps.quota_hit)(identity, &plan.session_id, started_ms) {
                        Ok(h) => h,
                        Err(err) => {
                            check_error = Some(err);
                            break;
                        }
                    };
                    if let Some(hit) = hit {
                        if !declined {
                            let Some(ref conv) = current_conv else {
                                warn_once(
                                    format!(
                                        "agent-shim: cannot move session {}: its current conversation is unknown",
                                        plan.session_id
                                    ),
                                    &*deps.log,
                                );
                                if handled == wakes {
                                    break;
                                }
                                continue;
                            };
                            let context_tokens = match (deps.context_tokens)(conv) {
                                Ok(found) => found,
                                Err(err) => {
                                    check_error = Some(err);
                                    break;
                                }
                            };
                            let mut move_fut = (deps.decide_move)(MoveRequest {
                                session_id: plan.session_id.clone(),
                                conversation_id: (conv != &plan.session_id).then(|| conv.clone()),
                                from: identity.to_owned(),
                                context_tokens,
                            });
                            let move_res = loop {
                                tokio::select! {
                                    res = &mut observed_exit => {
                                        while let Ok(c) = compacted_rx.try_recv() {
                                            on_compacted(c);
                                        }
                                        cleanup.finish().await;
                                        return RunOutcome::Exited(res);
                                    }
                                    msg = wake_rx.recv() => {
                                        if msg.is_some() {
                                            wakes += 1;
                                        }
                                    }
                                    outcome = &mut move_fut => break outcome,
                                }
                            };
                            let move_res = match move_res {
                                Ok(found) => found,
                                Err(err) => {
                                    check_error = Some(err);
                                    break;
                                }
                            };
                            match move_res {
                                MoveOutcome::Move { to, explanation } => {
                                    if let Some(ref lc) = deps.lifecycle {
                                        lc(LifecycleEvent::Departure {
                                            reason: DepartureReason::Quota,
                                        });
                                    }
                                    decided_dep = Some(Departure::Move {
                                        to,
                                        explanation,
                                        conversation_id: conv.clone(),
                                    });
                                    break;
                                }
                                MoveOutcome::Stay { reason } => {
                                    declined = true;
                                    let until = hit.reset_at.as_deref().map_or_else(
                                        String::new,
                                        |r| format!(" until {r}"),
                                    );
                                    deps.log.warn(&format!(
                                        "agent-shim: {} is out of quota{until}, and this session stays on it: {reason}",
                                        label_of(deps, identity),
                                    ));
                                }
                            }
                        }
                        if handled == wakes {
                            break;
                        }
                        continue;
                    }

                    declined = false;

                    // 3. Proactive in-process compaction check
                    if let Some(ref comp) = deps.compaction
                        && let Some(ref live) = comp.live
                        && !compacting.load(Ordering::Acquire)
                        && attempted_wake != Some(wakes)
                    {
                        let decision = match comp.controller.should_compact(identity, &plan.session_id) {
                            Ok(d) => d,
                            Err(err) => {
                                check_error = Some(err);
                                break;
                            }
                        };
                        if let CompactionDecision::Compact {
                            reason,
                            conversation_id,
                            ..
                        } = decision
                        {
                            let target_conv =
                                conversation_id.unwrap_or_else(|| plan.session_id.clone());
                            if compacted_conversation.as_deref() != Some(target_conv.as_str()) {
                                if !(live.ready)() {
                                    warn_once(
                                        format!(
                                            "agent-shim: cannot compact session {}: the in-process plugin is not ready",
                                            plan.session_id
                                        ),
                                        &*deps.log,
                                    );
                                } else {
                                    let maybe_slot = match comp.controller.acquire(identity) {
                                        Ok(s) => s,
                                        Err(err) => {
                                            check_error = Some(err);
                                            break;
                                        }
                                    };
                                    if let Some(slot) = maybe_slot {
                                        compacting.store(true, Ordering::Release);
                                        missed_wake_while_compacting.store(false, Ordering::Release);
                                        attempted_wake = Some(wakes);
                                        deps.log.info(&format!(
                                            "agent-shim: {reason}; compacting session {} in process",
                                            plan.session_id
                                        ));
                                        let task_fut = (live.compact)(
                                            target_conv.clone(),
                                            live_abort_signal.clone(),
                                        );
                                        let ctrl = Arc::clone(&comp.controller);
                                        let lc = deps.lifecycle.clone();
                                        let log = Arc::clone(&deps.log);
                                        let sid = plan.session_id.clone();
                                        let id_label = label_of(deps, identity);
                                        let abort_sig = live_abort_signal.clone();
                                        let compacting_flag = Arc::clone(&compacting);
                                        let missed_wake = Arc::clone(&missed_wake_while_compacting);
                                        let c_tx = compacted_tx.clone();
                                        let w_tx = wake_tx.clone();
                                        let guard_slot: SlotLockGuard = slot;

                                        let handle = tokio::spawn(async move {
                                            let _slot_guard = guard_slot;
                                            let failed = |err: &str| {
                                                let aborted = abort_sig.is_aborted();
                                                if let Some(ref l) = lc {
                                                    l(LifecycleEvent::Compaction {
                                                        phase: CompactionPhase::Live,
                                                        outcome: if aborted {
                                                            CompactionOutcome::Interrupted
                                                        } else {
                                                            CompactionOutcome::Failed
                                                        },
                                                    });
                                                }
                                                if !aborted {
                                                    log.warn(&format!(
                                                        "agent-shim: could not compact session {sid}: {err}"
                                                    ));
                                                }
                                            };
                                            match task_fut.await {
                                                Ok(result) => {
                                                    if let Some(ref l) = lc {
                                                        l(LifecycleEvent::Compaction {
                                                            phase: CompactionPhase::Live,
                                                            outcome: CompactionOutcome::from_result(&result),
                                                        });
                                                    }
                                                    match result {
                                                        CompactionResult::Compacted { .. } => {
                                                            match ctrl.mark_compacted(&sid, true, Some(&target_conv)) {
                                                                Ok(marked) => {
                                                                    if marked {
                                                                        let _ = c_tx.send(target_conv);
                                                                    }
                                                                    log.info(&format!(
                                                                        "agent-shim: compacted session {sid} on {id_label}"
                                                                    ));
                                                                }
                                                                Err(err) => failed(&err),
                                                            }
                                                        }
                                                        CompactionResult::Unchanged { reason } => {
                                                            log.info(&format!(
                                                                "agent-shim: session {sid} was left as it was: {reason}"
                                                            ));
                                                        }
                                                    }
                                                }
                                                Err(err) => failed(&err),
                                            }
                                            compacting_flag.store(false, Ordering::Release);
                                            if !abort_sig.is_aborted()
                                                && missed_wake.swap(false, Ordering::AcqRel)
                                            {
                                                let _ = w_tx.send(());
                                            }
                                        });
                                        cleanup.live_task = Some(handle);
                                    }
                                }
                            }
                        }
                    }

                    if handled == wakes {
                        break;
                    }
                }

                if let Some(err) = check_error {
                    warn_once(
                        format!(
                            "agent-shim: could not check whether {} is out of quota: {err}",
                            label_of(deps, identity)
                        ),
                        &*deps.log,
                    );
                }
                if let Some(dep) = decided_dep {
                    break dep;
                }
            }
        }
    };

    // Stop watches before stopping the child, matching TS try/finally ordering.
    for stop in cleanup.stop_watches.drain(..) {
        stop();
    }

    let first = departure;
    let info_line = match &first {
        Departure::Move {
            to, explanation, ..
        } => format!(
            "agent-shim: {} is out of quota; resuming session {} under {} ({explanation})",
            label_of(deps, identity),
            plan.session_id,
            label_of(deps, to)
        ),
        Departure::Remodel { to, model, .. } => format!(
            "agent-shim: resuming session {} under {} with {model}, which only runs there",
            plan.session_id,
            label_of(deps, to)
        ),
    };
    deps.log.info(&info_line);

    let result = stop_child(deps, child_pid, &send_signal, &mut observed_exit).await;
    while let Ok(conv) = compacted_rx.try_recv() {
        on_compacted(conv);
    }
    cleanup.finish().await;
    if terminating.load(Ordering::Acquire) {
        RunOutcome::Exited(result)
    } else {
        RunOutcome::Departed(first)
    }
}

struct PostCompactOutcome {
    signal: Option<ChildSignal>,
    completed: bool,
}

async fn compact_session_after_move(
    deps: &SupervisorDeps,
    comp: &SupervisorCompaction,
    slot: SlotLockGuard,
    identity: &str,
    session_id: &str,
    conversation_id: &str,
) -> Result<PostCompactOutcome, LaunchError> {
    let _slot_guard = slot;
    let name = member_name(deps, identity)?;
    let (abort_handle, abort_signal) = AbortHandle::new();
    let interrupted = Arc::new(std::sync::Mutex::new(None::<ChildSignal>));
    let mut stop_signals = Vec::new();
    for sig in [
        ChildSignal::SigInt,
        ChildSignal::SigHup,
        ChildSignal::SigTerm,
    ] {
        let ah = abort_handle.clone();
        let flag = Arc::clone(&interrupted);
        stop_signals.push(deps.signals.on(
            sig,
            Arc::new(move || {
                if let Ok(mut g) = flag.lock() {
                    *g = Some(sig);
                }
                ah.abort();
            }),
        ));
    }

    let comp_res = comp
        .controller
        .compact(
            CompactRequest {
                identity: name,
                session_id: conversation_id.to_owned(),
                cwd: deps.cwd.clone(),
            },
            abort_signal,
        )
        .await;

    for stop in stop_signals {
        stop();
    }

    let signal_hit = interrupted.lock().ok().and_then(|g| *g);
    let completed = match comp_res {
        Ok(result) => {
            if let Some(ref lc) = deps.lifecycle {
                lc(LifecycleEvent::Compaction {
                    phase: CompactionPhase::AfterMove,
                    outcome: CompactionOutcome::from_result(&result),
                });
            }
            match result {
                CompactionResult::Unchanged { reason } => {
                    deps.log.info(&format!(
                        "agent-shim: session {session_id} was left as it was: {reason}"
                    ));
                }
                CompactionResult::Compacted {
                    before_tokens,
                    after_tokens,
                } => {
                    let sizes = match (before_tokens, after_tokens) {
                        (None, _) => String::new(),
                        (Some(b), None) => format!(", {b} tokens"),
                        (Some(b), Some(a)) => format!(", {b} tokens down to {a}"),
                    };
                    deps.log.info(&format!(
                        "agent-shim: compacted session {session_id} on {}{sizes}",
                        label_of(deps, identity)
                    ));
                }
            }
            true
        }
        Err(err) => {
            let outcome = if signal_hit.is_some() {
                CompactionOutcome::Interrupted
            } else {
                CompactionOutcome::Failed
            };
            if let Some(ref lc) = deps.lifecycle {
                lc(LifecycleEvent::Compaction {
                    phase: CompactionPhase::AfterMove,
                    outcome,
                });
            }
            if signal_hit.is_none() {
                deps.log.warn(&format!(
                    "agent-shim: could not compact session {session_id} on {}, which resumes as it was: {err}",
                    label_of(deps, identity)
                ));
            }
            false
        }
    };

    if completed {
        comp.controller
            .mark_compacted(session_id, true, None)
            .map_err(LaunchError::Io)?;
    }
    Ok(PostCompactOutcome {
        signal: signal_hit,
        completed,
    })
}

struct UnregisterGuard {
    session_id: String,
    unregister: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Drop for UnregisterGuard {
    fn drop(&mut self) {
        (self.unregister)(&self.session_id);
    }
}

struct PlanReleaseGuard(Option<LaunchPlan>);

impl PlanReleaseGuard {
    fn take_and_release(mut self) {
        if let Some(plan) = self.0.take() {
            plan.release();
        }
    }
}

impl Drop for PlanReleaseGuard {
    fn drop(&mut self) {
        if let Some(plan) = self.0.take() {
            plan.release();
        }
    }
}

/// Runs a supervised pool launch through quota moves, model moves, live/post-move compaction, and terminal cleanup.
///
/// # Errors
///
/// Returns [`LaunchError`] if plan preparation, spawning, identity resolution, or slot
/// acquisition fails.
pub async fn supervise(deps: &SupervisorDeps, first: SupervisedLaunch) -> Result<i32, LaunchError> {
    let _unregister_guard = UnregisterGuard {
        session_id: first.session_id.clone(),
        unregister: Arc::clone(&deps.unregister),
    };

    let base_session_id = first.session_id.clone();
    let base_settings = first.settings.clone();
    let base_settings_file = first.settings_file.clone();
    let mut launch = first;
    let mut compacted_here: Option<String> = None;

    for moved in std::iter::once(false).chain(std::iter::repeat(true)) {
        let mut plan = (deps.prepare)(&launch)?;
        let Some(identity) = plan.decision.identity_id.clone() else {
            plan.release();
            return Err(LaunchError::refused(
                "a supervised launch resolved no identity id to supervise",
            ));
        };

        if !moved {
            let (held_plan, outcome) = plan.hold();
            plan = held_plan;
            if outcome == HoldOutcome::Cancelled {
                plan.release();
                return Ok(LAUNCH_CANCELLED_EXIT);
            }
            let since =
                iso_of((deps.now_ms)()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
            (deps.register)(&SupervisedSession {
                pid: deps.pid,
                session_id: plan.session_id.clone(),
                pool: deps.pool.clone(),
                identity: identity.clone(),
                cwd: deps.cwd.clone(),
                since,
                carried_tokens: None,
            })
            .map_err(LaunchError::Io)?;
        }

        let plan_session_id = plan.session_id.clone();
        let outcome = {
            let plan_guard = PlanReleaseGuard(Some(plan));
            let plan_ref = plan_guard.0.as_ref().expect("present");
            let res = run_child(
                deps,
                plan_ref,
                &identity,
                compacted_here.clone(),
                &mut |conv| {
                    compacted_here = Some(conv);
                },
            )
            .await;
            plan_guard.take_and_release();
            res
        };

        let dep = match outcome {
            RunOutcome::Exited(res) => {
                if let Some(err) = res.error {
                    return Err(LaunchError::Io(err));
                }
                return Ok(spawn_exit_code(&res));
            }
            RunOutcome::Departed(dep) => dep,
        };

        let (to, conv_id, model) = match dep {
            Departure::Move {
                to,
                conversation_id,
                ..
            } => (to, conversation_id, None),
            Departure::Remodel {
                to,
                model,
                conversation_id,
            } => (to, conversation_id, Some(model)),
        };

        launch = SupervisedLaunch {
            session_id: base_session_id.clone(),
            conversation_id: (conv_id != plan_session_id).then(|| conv_id.clone()),
            conversation: Some(ClaudeConversation::Resume),
            member: Some(member_name(deps, &to)?),
            from: Some(label_of(deps, &identity)),
            model,
            settings: base_settings.clone(),
            settings_file: base_settings_file.clone(),
        };

        let compacted_on_old = compacted_here.as_deref() == Some(conv_id.as_str());
        compacted_here = None;

        if let Some(ref comp) = deps.compaction {
            comp.controller
                .mark_compacted(&plan_session_id, false, None)
                .map_err(LaunchError::Io)?;
            let slot = if compacted_on_old {
                None
            } else {
                comp.controller.acquire(&to).map_err(LaunchError::Io)?
            };
            if let Some(slot) = slot {
                let res =
                    compact_session_after_move(deps, comp, slot, &to, &plan_session_id, &conv_id)
                        .await?;
                if res.completed {
                    compacted_here = Some(conv_id);
                }
                if let Some(sig) = res.signal {
                    return Ok(128 + sig.number());
                }
            } else if let Some(ref lc) = deps.lifecycle {
                lc(LifecycleEvent::Compaction {
                    phase: CompactionPhase::AfterMove,
                    outcome: CompactionOutcome::NotAttempted,
                });
            }
        } else if let Some(ref lc) = deps.lifecycle {
            lc(LifecycleEvent::Compaction {
                phase: CompactionPhase::AfterMove,
                outcome: CompactionOutcome::NotAttempted,
            });
        }
    }
    unreachable!("infinite supervise loop returns explicitly")
}
