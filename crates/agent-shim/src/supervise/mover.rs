//! Quota-exhaustion detection and locked pool/account session movers.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::config_store::ConfigStoreError;
use agent_shim_core::identity_records::{identity_id_in, identity_name_in, read_identity_records};
use agent_shim_core::iso_time::{iso_of, parse_iso_ms};
use agent_shim_core::launcher_core::claude_session::project_dir_name_of;
use agent_shim_core::launcher_core::farm::{FarmFs, FarmNodeKind};
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, acquire_identity_lock,
};
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pool_pick::{PoolDefinition, record_sticky_pick};
use agent_shim_core::usage::rate_limit::LimitKind;
use agent_shim_core::usage::store::{UsageSnapshotError, read_usage_log, read_usage_snapshot};
use agent_shim_door::keepers::refusal_reason;

use crate::launcher::LogPort;
use crate::launcher::pool::{PoolLaunchResolution, ResolvePoolParams};

use super::registry::{
    FarmConfigFsAdapter, FarmRecordsPort, SupervisedSession, committed_context_tokens,
    live_supervised, register_supervised, supervise_dir_of,
};

/// A session's own Anthropic request refused for want of quota (`QuotaHit`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaHit {
    pub reason: String,
    pub reset_at: Option<String>,
}

/// Returns whether `session_id` has met a quota-exhausted refusal on `identity` since `since_ms`.
///
/// # Errors
///
/// Propagates [`UsageSnapshotError`] when the identity's snapshot file exists but is unreadable.
pub fn quota_hit_of(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    identity: &str,
    session_id: &str,
    since_ms: f64,
    now_ms: f64,
) -> Result<Option<QuotaHit>, UsageSnapshotError> {
    let adapter = FarmConfigFsAdapter(fs);
    let snapshot = read_usage_snapshot(&adapter, Path::new(&paths.usage_snapshots_dir), identity)?;
    let Some(reason) = refusal_reason(identity, snapshot.as_ref(), now_ms) else {
        return Ok(None);
    };
    let read = read_usage_log(&adapter, Path::new(&paths.usage_log_dir), Some(since_ms));
    for record in read.records.into_iter().rev() {
        if record.session_id.as_deref() == Some(session_id)
            && record.identity.as_deref() == Some(identity)
            && record.route == ANTHROPIC_PROVIDER
            && let Some(ref limit) = record.limit
            && limit.kind == LimitKind::QuotaExhausted
        {
            return Ok(Some(QuotaHit {
                reason,
                reset_at: limit.reset_at.clone(),
            }));
        }
    }
    Ok(None)
}

/// Request from a supervised session to move off an exhausted identity (`MoveRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveRequest {
    pub session_id: String,
    pub conversation_id: Option<String>,
    pub from: String,
    pub context_tokens: Option<u64>,
}

/// Request from a supervised session to move onto a specific identity id for an `acct:` model
/// (`IdentityMoveRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityMoveRequest {
    pub session_id: String,
    pub conversation_id: Option<String>,
    pub from: String,
    pub to: String,
    pub context_tokens: Option<u64>,
}

/// Outcome of a quota or model move (`MoveOutcome`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveOutcome {
    Move { to: String, explanation: String },
    Stay { reason: String },
}

/// Pool member selector signature matching `resolve_pool_launch`.
pub type PickMemberFn = Arc<
    dyn Fn(&ResolvePoolParams<'_>) -> Result<PoolLaunchResolution, crate::launcher::LaunchError>
        + Send
        + Sync,
>;

/// Dependencies injected into [`create_mover`] and [`create_identity_mover`] (`MoverDeps`).
pub struct MoverDeps {
    pub paths: LayoutPaths,
    pub config_fs: Arc<dyn agent_shim_core::config_store::ConfigFs + Send + Sync>,
    pub farm_fs: Arc<dyn FarmFs + Send + Sync>,
    pub pool: String,
    pub pools: BTreeMap<String, PoolDefinition>,
    pub cwd: String,
    pub pid: u32,
    pub token_fn: Arc<dyn Fn() -> String + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub sleep_u64: Arc<dyn Fn(u64) + Send + Sync>,
    pub sleep_f64: Arc<dyn Fn(f64) + Send + Sync>,
    pub pick_member: PickMemberFn,
    pub log: Arc<dyn LogPort>,
}

/// Move handler function type for quota moves.
pub type MoverFn = Box<dyn Fn(&MoveRequest) -> MoveOutcome + Send + Sync>;

/// Move handler function type for model/identity moves.
pub type IdentityMoverFn = Box<dyn Fn(&IdentityMoveRequest) -> MoveOutcome + Send + Sync>;

/// Constructs the pool quota-move coordinator guarded by `supervise/<pool>/.move.lock` (`createMover`).
pub fn create_mover(deps: Arc<MoverDeps>) -> MoverFn {
    Box::new(move |request: &MoveRequest| {
        let dir = supervise_dir_of(&deps.paths, &deps.pool);
        let token = (deps.token_fn)();
        let lock = match acquire_identity_lock(&AcquireIdentityLockParams {
            identity: "move",
            dir: &dir,
            fs: &*deps.farm_fs,
            now_ms: &*deps.now_ms,
            pid: deps.pid,
            token: &token,
            is_running: &*deps.is_running,
            sleep: &*deps.sleep_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        }) {
            Ok(l) => l,
            Err(IdentityLockError::Busy { message, .. }) => {
                return MoveOutcome::Stay { reason: message };
            }
            Err(err) => {
                return MoveOutcome::Stay {
                    reason: err.to_string(),
                };
            }
        };

        let outcome = (|| -> MoveOutcome {
            let others: Vec<SupervisedSession> =
                live_supervised(&*deps.farm_fs, &deps.paths, &deps.pool, &*deps.is_running)
                    .into_iter()
                    .filter(|s| s.session_id != request.session_id)
                    .collect();

            let min_since = others
                .iter()
                .filter(|s| s.carried_tokens.is_some())
                .filter_map(|s| parse_iso_ms(&s.since))
                .reduce(f64::min);

            let usage = match min_since {
                None => Vec::new(),
                Some(cutoff) => {
                    let adapter = FarmConfigFsAdapter(&*deps.farm_fs);
                    read_usage_log(&adapter, Path::new(&deps.paths.usage_log_dir), Some(cutoff))
                        .records
                }
            };

            let records = match read_identity_records(
                &FarmRecordsPort(&*deps.farm_fs),
                &deps.paths.identities_dir,
            ) {
                Ok(records) => records,
                Err(fault) => {
                    return MoveOutcome::Stay {
                        reason: ConfigStoreError::from(fault).to_string(),
                    };
                }
            };
            let mut committed_by_name = BTreeMap::new();
            for (id, tokens) in committed_context_tokens(&others, &usage) {
                if let Some(name) = identity_name_in(&records, &id) {
                    committed_by_name.insert(name, tokens);
                }
            }

            let target_conv = request
                .conversation_id
                .as_deref()
                .unwrap_or(&request.session_id);
            let passthrough = ["--resume".to_owned(), target_conv.to_owned()];
            #[allow(clippy::cast_precision_loss)]
            let resume_context_tokens = request.context_tokens.map(|t| t as f64);

            let resolution = match (deps.pick_member)(&ResolvePoolParams {
                pool_name: &deps.pool,
                selected_via: "the supervising launcher",
                pools: &deps.pools,
                paths: &deps.paths,
                fs: &*deps.config_fs,
                cwd: &deps.cwd,
                now_ms: &*deps.now_ms,
                sleep_ms: &*deps.sleep_f64,
                passthrough: &passthrough,
                resume_context_tokens,
                committed_context_tokens: (!committed_by_name.is_empty())
                    .then_some(&committed_by_name),
                provider_of: None,
                wait: false,
                record_pick: false,
                log: &*deps.log,
            }) {
                Ok(res) => res,
                Err(err) => {
                    return MoveOutcome::Stay {
                        reason: err.to_string(),
                    };
                }
            };

            let picked_id = identity_id_in(&records, &resolution.identity)
                .ok()
                .flatten();
            if picked_id.as_deref() == Some(request.from.as_str()) {
                return MoveOutcome::Stay {
                    reason: format!("no other member of pool \"{}\" can take it", deps.pool),
                };
            }

            let Some(ref pid_str) = picked_id else {
                return MoveOutcome::Stay {
                    reason: format!(
                        "{} does not share this conversation's history, so it could not resume it",
                        resolution.identity
                    ),
                };
            };
            let projects_dir =
                join_path(&join_path(&deps.paths.identities_dir, pid_str), "projects");
            let transcript = join_path(
                &join_path(&projects_dir, &project_dir_name_of(&deps.cwd)),
                &format!("{target_conv}.jsonl"),
            );
            if !matches!(
                deps.farm_fs.lstat(&transcript),
                Some(st) if st.kind == FarmNodeKind::File
            ) {
                return MoveOutcome::Stay {
                    reason: format!(
                        "{} does not share this conversation's history, so it could not resume it",
                        resolution.identity
                    ),
                };
            }

            let now_ms = (deps.now_ms)();
            let adapter = FarmConfigFsAdapter(&*deps.farm_fs);
            let _ = record_sticky_pick(
                &adapter,
                Path::new(&deps.paths.usage_picks_file),
                &deps.cwd,
                &resolution.identity,
                now_ms,
            );
            let since = iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
            register_supervised(
                &*deps.farm_fs,
                &deps.paths,
                &SupervisedSession {
                    pid: deps.pid,
                    session_id: request.session_id.clone(),
                    pool: deps.pool.clone(),
                    identity: pid_str.clone(),
                    cwd: deps.cwd.clone(),
                    since,
                    carried_tokens: request.context_tokens,
                },
            );
            MoveOutcome::Move {
                to: pid_str.clone(),
                explanation: resolution.explanation,
            }
        })();

        lock.release(&*deps.farm_fs);
        outcome
    })
}

/// Constructs the direct `acct:` identity mover guarded by `supervise/<pool>/.move.lock`
/// (`createIdentityMover`).
pub fn create_identity_mover(deps: Arc<MoverDeps>) -> IdentityMoverFn {
    Box::new(move |request: &IdentityMoveRequest| {
        let dir = supervise_dir_of(&deps.paths, &deps.pool);
        let token = (deps.token_fn)();
        let lock = match acquire_identity_lock(&AcquireIdentityLockParams {
            identity: "move",
            dir: &dir,
            fs: &*deps.farm_fs,
            now_ms: &*deps.now_ms,
            pid: deps.pid,
            token: &token,
            is_running: &*deps.is_running,
            sleep: &*deps.sleep_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        }) {
            Ok(l) => l,
            Err(IdentityLockError::Busy { message, .. }) => {
                return MoveOutcome::Stay { reason: message };
            }
            Err(err) => {
                return MoveOutcome::Stay {
                    reason: err.to_string(),
                };
            }
        };

        let outcome = (|| -> MoveOutcome {
            let records = match read_identity_records(
                &FarmRecordsPort(&*deps.farm_fs),
                &deps.paths.identities_dir,
            ) {
                Ok(records) => records,
                Err(fault) => {
                    return MoveOutcome::Stay {
                        reason: ConfigStoreError::from(fault).to_string(),
                    };
                }
            };
            let to_record = records.iter().find(|r| r.id == request.to);
            let Some(to_record) = to_record else {
                return MoveOutcome::Stay {
                    reason: format!("no identity is stored under identities/{}", request.to),
                };
            };
            let to_name = to_record
                .name
                .clone()
                .unwrap_or_else(|| to_record.id.clone());
            if request.to == request.from {
                return MoveOutcome::Stay {
                    reason: "the model already runs under this session's identity".to_owned(),
                };
            }

            let target_conv = request
                .conversation_id
                .as_deref()
                .unwrap_or(&request.session_id);
            let projects_dir = join_path(
                &join_path(&deps.paths.identities_dir, &request.to),
                "projects",
            );
            let transcript = join_path(
                &join_path(&projects_dir, &project_dir_name_of(&deps.cwd)),
                &format!("{target_conv}.jsonl"),
            );
            if !matches!(
                deps.farm_fs.lstat(&transcript),
                Some(st) if st.kind == FarmNodeKind::File
            ) {
                return MoveOutcome::Stay {
                    reason: format!(
                        "{to_name} does not share this conversation's history, so it could not resume it"
                    ),
                };
            }

            let now_ms = (deps.now_ms)();
            let since = iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
            register_supervised(
                &*deps.farm_fs,
                &deps.paths,
                &SupervisedSession {
                    pid: deps.pid,
                    session_id: request.session_id.clone(),
                    pool: deps.pool.clone(),
                    identity: request.to.clone(),
                    cwd: deps.cwd.clone(),
                    since,
                    carried_tokens: request.context_tokens,
                },
            );
            MoveOutcome::Move {
                to: request.to.clone(),
                explanation: format!("the picked model runs under {to_name}"),
            }
        })();

        lock.release(&*deps.farm_fs);
        outcome
    })
}
