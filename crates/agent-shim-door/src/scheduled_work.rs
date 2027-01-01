//! What the door's window and job keepers read and run. Each opening and each job runs in a child process of this executable: its launch is routed through the door, which cannot answer a probe made by the task it is waiting for.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::conditions::parse_duration;
use agent_shim_core::stores::identities::{identity_id_of, list_identities};
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, PoolGraphError, RankPoolGraphInput, rank_pool_graph,
};
use agent_shim_core::usage::store::read_usage_snapshot;
use agent_shim_core::usage::windows::UsageSnapshot;
use agent_shim_host::{is_time_zone, machine_time_zone};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::keepers::{
    AnchoredIdentity, JobKeeperPorts, JobTargetDef, KeeperLogFn, NowMsFn, WindowKeeperPorts,
    load_named_jobs, parse_anchor_val,
};
use crate::provider_route::DoorConfigFs;
use crate::real_port::detached_child_env;
use crate::state::DoorFs;

/// The longest one opening may take: the start of the command and one turn of the model.
const WINDOW_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long past its own limit a child may take to end by itself before it is killed.
const CHILD_GRACE: Duration = Duration::from_secs(30);
/// How much of the end of a child's standard error says why it failed.
const STDERR_TAIL_BYTES: usize = 2_000;

/// What the keepers act on: the configuration and usage under `paths`, and `program`, this executable, for the children.
#[derive(Clone)]
pub struct ScheduledWork {
    pub fs: Arc<dyn DoorFs>,
    pub paths: LayoutPaths,
    pub program: PathBuf,
    pub now_ms: NowMsFn,
    pub log: KeeperLogFn,
}

impl std::fmt::Debug for ScheduledWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScheduledWork")
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

impl ScheduledWork {
    /// The window keeper's ports: every identity with anchors, opened by `__open-window`.
    #[must_use]
    pub fn window_keeper(&self) -> WindowKeeperPorts {
        let (fs, paths) = (Arc::clone(&self.fs), self.paths.clone());
        let work = self.clone();
        let snapshots = self.clone();
        WindowKeeperPorts {
            fs: Arc::clone(&self.fs),
            stamps_file: PathBuf::from(&self.paths.usage_anchors_file),
            now_ms: Arc::clone(&self.now_ms),
            time_zone: local_time_zone(),
            anchored: Arc::new(move || anchored_identities(&DoorConfigFs(Arc::clone(&fs)), &paths)),
            snapshot: Arc::new(move |id| snapshots.snapshot(id)),
            open: Arc::new(move |identity| {
                let work = work.clone();
                Box::pin(async move {
                    work.run_child(&["__open-window", &identity], WINDOW_OPEN_TIMEOUT)
                        .await
                })
            }),
            log: Arc::clone(&self.log),
        }
    }

    /// The job keeper's ports: every configured job, run by `__run-job`.
    #[must_use]
    pub fn job_keeper(&self) -> JobKeeperPorts {
        let jobs = self.clone();
        let targets = self.clone();
        let snapshots = self.clone();
        let work = self.clone();
        JobKeeperPorts {
            fs: Arc::clone(&self.fs),
            stamps_file: PathBuf::from(&self.paths.usage_jobs_file),
            now_ms: Arc::clone(&self.now_ms),
            time_zone: local_time_zone(),
            jobs: Arc::new(move || {
                load_named_jobs(Arc::clone(&jobs.fs), &jobs.paths).map_err(|e| e.to_string())
            }),
            resolve_identity: Arc::new(move |target| {
                let fs = DoorConfigFs(Arc::clone(&targets.fs));
                resolve_job_identity(&fs, &targets.paths, target, (targets.now_ms)())
            }),
            snapshot: Arc::new(move |name| {
                let fs = DoorConfigFs(Arc::clone(&snapshots.fs));
                let id = identity_id_of(&fs, &snapshots.paths, name).map_err(|e| e.to_string())?;
                id.map_or(Ok(None), |id| snapshots.snapshot(&id))
            }),
            run: Arc::new(move |name, identity, job| {
                let work = work.clone();
                Box::pin(async move {
                    let limit =
                        Duration::try_from_secs_f64(parse_duration(&job.timeout)? / 1_000.0)
                            .map_err(|e| e.to_string())?;
                    work.run_child(&["__run-job", &name, &identity], limit)
                        .await
                })
            }),
            running: Arc::new(Mutex::default()),
            log: Arc::clone(&self.log),
        }
    }

    fn snapshot(&self, id: &str) -> Result<Option<UsageSnapshot>, String> {
        let fs = DoorConfigFs(Arc::clone(&self.fs));
        read_usage_snapshot(&fs, Path::new(&self.paths.usage_snapshots_dir), id)
            .map_err(|e| e.to_string())
    }

    /// Runs this executable with `args` over the same state root. The child holds itself to `limit`, and is killed when it has not ended a while after.
    async fn run_child(&self, args: &[&str], limit: Duration) -> Result<(), String> {
        let mut child = tokio::process::Command::new(&self.program)
            .args(args)
            .env_clear()
            .envs(detached_child_env(&self.paths))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let said = child.stderr.take();
        let ended = async {
            let mut tail = VecDeque::new();
            if let Some(mut said) = said {
                let mut part = [0_u8; 1_024];
                while let Ok(read @ 1..) = said.read(&mut part).await {
                    tail.extend(&part[..read]);
                    tail.drain(..tail.len().saturating_sub(STDERR_TAIL_BYTES));
                }
            }
            let status = child.wait().await.map_err(|e| e.to_string())?;
            if status.success() {
                return Ok(());
            }
            let tail = String::from_utf8_lossy(tail.make_contiguous())
                .trim()
                .to_owned();
            Err(if tail.is_empty() {
                format!("the child ended with {status}")
            } else {
                tail
            })
        };
        let finished = tokio::time::timeout(limit + CHILD_GRACE, ended).await;
        if let Ok(finished) = finished {
            return finished;
        }
        child.kill().await.map_err(|e| e.to_string())?;
        Err(format!(
            "the child was still running {}s after its limit and was killed",
            CHILD_GRACE.as_secs()
        ))
    }
}

/// The zone anchors are read in: the machine's own, or UTC where it has no name, as `Intl` answers.
fn local_time_zone() -> String {
    machine_time_zone().unwrap_or_else(|| "UTC".to_owned())
}

fn anchored_identities(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<AnchoredIdentity>, String> {
    let listed = list_identities(fs, paths, &is_time_zone).map_err(|e| e.to_string())?;
    Ok(listed
        .into_iter()
        .filter_map(|entry| {
            let identity = entry.identity?;
            let anchors = identity.get("anchors").and_then(Value::as_array)?;
            Some(AnchoredIdentity {
                id: entry.id,
                identity: entry.name,
                anchors: anchors.iter().filter_map(parse_anchor_val).collect(),
            })
        })
        .collect())
}

/// The identity a job runs as: its own, or the one its pool's ranking picks. `None` when no member can be picked.
///
/// # Errors
///
/// Says which pool is not defined or names itself, or which file could not be read.
pub fn resolve_job_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    target: &JobTargetDef,
    now_ms: f64,
) -> Result<Option<String>, String> {
    let pool_name = match target {
        JobTargetDef::Identity(name) => return Ok(Some(name.clone())),
        JobTargetDef::Pool(name) => name,
    };
    let pools = read_pools(fs, paths, &is_time_zone)
        .map_err(|e| e.to_string())?
        .iter()
        .filter_map(|(name, pool)| Some((name.clone(), PoolDefinition::from_json(pool)?)))
        .collect();
    let id_of = |member: &str| identity_id_of(fs, paths, member).ok().flatten();
    let graph = rank_pool_graph(&RankPoolGraphInput {
        fs,
        paths,
        pools: &pools,
        pool_name,
        now_ms,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: None,
    })
    .map_err(|error| match error {
        PoolGraphError::UndefinedPool { message, .. }
        | PoolGraphError::Cycle { message, .. }
        | PoolGraphError::Io(message) => message,
    })?;
    Ok(graph.ranking.pick.map(|pick| pick.identity))
}
