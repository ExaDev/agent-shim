//! OS ports for pool supervision: inheritable child spawning, POSIX signal handling, cancellable timers, directory watchers, session file/transcript watchers, terminal reset, and batch PID liveness.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::spawn_fault;
use agent_shim_host::{DEFAULT_POLL_INTERVAL, DirectoryWatcher};

use crate::launcher::LogPort;
use crate::launcher::real_ports::{RealFarmFs, mark_launched_child};

use super::hook_guard::is_session_state_file;
use super::registry::{read_session_state, session_state_path, state_dir_of};

/// Boxed `Send` future helper used across supervise port traits.
pub type SuperviseFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Process signals handled or sent by the supervisor (`NodeJS.Signals` subset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildSignal {
    SigInt,
    SigTerm,
    SigHup,
    SigKill,
}

impl ChildSignal {
    /// Canonical POSIX signal name recorded in lifecycle logs (`"SIGINT"`, `"SIGTERM"`, etc.).
    #[must_use]
    pub const fn as_name(self) -> &'static str {
        match self {
            Self::SigInt => "SIGINT",
            Self::SigTerm => "SIGTERM",
            Self::SigHup => "SIGHUP",
            Self::SigKill => "SIGKILL",
        }
    }

    /// Standard POSIX numeric signal identifier.
    #[must_use]
    pub const fn number(self) -> i32 {
        match self {
            Self::SigHup => 1,
            Self::SigInt => 2,
            Self::SigKill => 9,
            Self::SigTerm => 15,
        }
    }

    #[cfg(unix)]
    const fn to_os_signal(self) -> agent_shim_os::process::OsSignal {
        match self {
            Self::SigInt => agent_shim_os::process::OsSignal::Int,
            Self::SigTerm => agent_shim_os::process::OsSignal::Term,
            Self::SigHup => agent_shim_os::process::OsSignal::Hup,
            Self::SigKill => agent_shim_os::process::OsSignal::Kill,
        }
    }

    #[cfg(unix)]
    fn from_raw(sig: i32) -> Option<Self> {
        match sig {
            1 => Some(Self::SigHup),
            2 => Some(Self::SigInt),
            9 => Some(Self::SigKill),
            15 => Some(Self::SigTerm),
            _ => None,
        }
    }
}

/// Exit status of a supervised child (`SpawnResult`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnResult {
    pub status: Option<i32>,
    pub signal: Option<ChildSignal>,
    /// Numeric signal when terminated by an unenumerated signal (`128 + raw_signal`).
    pub raw_signal: Option<i32>,
    pub error: Option<String>,
}

/// Converts a [`SpawnResult`] to a POSIX shell exit code (`childExitCode`).
#[must_use]
pub fn spawn_exit_code(res: &SpawnResult) -> i32 {
    if let Some(code) = res.status {
        return code;
    }
    if let Some(sig) = res.signal {
        return 128 + sig.number();
    }
    if let Some(raw) = res.raw_signal {
        return 128 + raw;
    }
    1
}

/// Live handle to a spawned child process capable of signaling and awaiting exit.
pub struct SpawnedChildHandle {
    pub pid: Option<u32>,
    pub exit: SuperviseFuture<'static, SpawnResult>,
    signal_fn: Arc<dyn Fn(ChildSignal) + Send + Sync>,
}

impl SpawnedChildHandle {
    /// Constructs a handle from explicit primitives (useful for fake test ports).
    #[must_use]
    pub fn new(
        pid: Option<u32>,
        exit: SuperviseFuture<'static, SpawnResult>,
        signal_fn: Arc<dyn Fn(ChildSignal) + Send + Sync>,
    ) -> Self {
        Self {
            pid,
            exit,
            signal_fn,
        }
    }

    /// Sends `sig` to the running child process (best effort).
    pub fn send_signal(&self, sig: ChildSignal) {
        (self.signal_fn)(sig);
    }

    /// Returns a cloneable `Send + Sync` callback forwarding signals to this child.
    #[must_use]
    pub fn signal_sender(&self) -> Arc<dyn Fn(ChildSignal) + Send + Sync> {
        Arc::clone(&self.signal_fn)
    }
}

/// Port spawning an interactive child inheriting stdio (`SupervisedSpawnPort`).
pub trait SupervisedSpawnPort: Send + Sync {
    fn spawn(
        &self,
        bin: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> SpawnedChildHandle;
}

/// Production [`SupervisedSpawnPort`] spawning via `tokio::process::Command` (`realSupervisedSpawnPort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSupervisedSpawnPort;

impl SupervisedSpawnPort for RealSupervisedSpawnPort {
    fn spawn(
        &self,
        bin: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> SpawnedChildHandle {
        let marked = mark_launched_child(env, std::process::id());
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(args)
            .env_clear()
            .envs(&marked)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        match cmd.spawn() {
            Err(err) => {
                let message = spawn_fault::failure("spawn", bin, &err);
                SpawnedChildHandle {
                    pid: None,
                    exit: Box::pin(async move {
                        SpawnResult {
                            status: None,
                            signal: None,
                            raw_signal: None,
                            error: Some(message),
                        }
                    }),
                    signal_fn: Arc::new(|_| {}),
                }
            }
            Ok(mut child) => {
                let pid = child.id();
                let exited = Arc::new(AtomicBool::new(false));
                let exited_sig = Arc::clone(&exited);
                let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();
                let kill_tx = Mutex::new(Some(kill_tx));

                let signal_fn: Arc<dyn Fn(ChildSignal) + Send + Sync> = Arc::new(move |sig| {
                    if exited_sig.load(Ordering::Acquire) {
                        return;
                    }
                    #[cfg(unix)]
                    if let Some(p) = pid {
                        let _ = agent_shim_os::process::send_signal(p, sig.to_os_signal());
                        return;
                    }
                    #[cfg(not(unix))]
                    let _ = sig;
                    if let Ok(mut g) = kill_tx.lock()
                        && let Some(tx) = g.take()
                    {
                        let _ = tx.send(());
                    }
                });

                let exit = Box::pin(async move {
                    let wait_res = tokio::select! {
                        res = child.wait() => res,
                        _ = &mut kill_rx => {
                            let _ = child.start_kill();
                            child.wait().await
                        }
                    };
                    exited.store(true, Ordering::Release);
                    match wait_res {
                        Err(err) => SpawnResult {
                            status: None,
                            signal: None,
                            raw_signal: None,
                            error: Some(err.to_string()),
                        },
                        Ok(status) => {
                            #[cfg(unix)]
                            let (raw_signal, signal) = {
                                use std::os::unix::process::ExitStatusExt;
                                let raw = status.signal();
                                (raw, raw.and_then(ChildSignal::from_raw))
                            };
                            #[cfg(not(unix))]
                            let (raw_signal, signal) = (None, None);
                            SpawnResult {
                                status: status.code(),
                                signal,
                                raw_signal,
                                error: None,
                            }
                        }
                    }
                });

                SpawnedChildHandle {
                    pid,
                    exit,
                    signal_fn,
                }
            }
        }
    }
}

/// Process signal subscription port (`SignalPort`).
pub trait SignalPort: Send + Sync {
    /// Installs a signal listener invoking `handler` whenever `sig` arrives until the returned
    /// unsubscribe callback runs or is dropped.
    fn on(
        &self,
        sig: ChildSignal,
        handler: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send>;
}

/// Production [`SignalPort`] backed by Tokio Unix signals (`realSignalPort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSignalPort;

impl SignalPort for RealSignalPort {
    fn on(
        &self,
        sig: ChildSignal,
        handler: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let kind = match sig {
                ChildSignal::SigInt => SignalKind::interrupt(),
                ChildSignal::SigTerm => SignalKind::terminate(),
                ChildSignal::SigHup => SignalKind::hangup(),
                ChildSignal::SigKill => SignalKind::terminate(),
            };
            let Ok(mut stream) = signal(kind) else {
                return Box::new(|| {});
            };
            let handle = tokio::spawn(async move {
                while stream.recv().await.is_some() {
                    handler();
                }
            });
            Box::new(move || {
                handle.abort();
            })
        }
        #[cfg(not(unix))]
        {
            if sig == ChildSignal::SigInt {
                let handle = tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        handler();
                    }
                });
                return Box::new(move || {
                    handle.abort();
                });
            }
            Box::new(|| {})
        }
    }
}

/// Handle to a scheduled grace timer (`TimerPort::after`).
pub struct TimerHandle {
    pub elapsed: SuperviseFuture<'static, ()>,
    cancel_fn: Option<Box<dyn FnOnce() + Send>>,
}

impl TimerHandle {
    /// Constructs a [`TimerHandle`] from explicit future + cancel callback.
    #[must_use]
    pub fn new(elapsed: SuperviseFuture<'static, ()>, cancel_fn: Box<dyn FnOnce() + Send>) -> Self {
        Self {
            elapsed,
            cancel_fn: Some(cancel_fn),
        }
    }

    /// Cancels the pending timer without waking `elapsed`.
    pub fn cancel(mut self) {
        if let Some(cancel) = self.cancel_fn.take() {
            cancel();
        }
    }
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel_fn.take() {
            cancel();
        }
    }
}

/// Cancellable delay port (`TimerPort`).
pub trait TimerPort: Send + Sync {
    fn after(&self, ms: u64) -> TimerHandle;
}

/// Production [`TimerPort`] backed by `tokio::time::sleep` (`realTimerPort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealTimerPort;

impl TimerPort for RealTimerPort {
    fn after(&self, ms: u64) -> TimerHandle {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = tx.send(());
        });
        let elapsed = Box::pin(async move {
            let _ = rx.await;
        });
        TimerHandle::new(
            elapsed,
            Box::new(move || {
                handle.abort();
            }),
        )
    }
}

/// Filename filter predicate passed to directory watchers.
pub type FilenameFilter = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Factory starting directory watchers (`realWatchDirectory` / `realWatchExistingDirectory`).
pub trait DirectoryWatchPort: Send + Sync {
    /// Watches `dir`, creating it with `0o700` permissions if missing.
    fn watch_directory(
        &self,
        dir: &str,
        accepts: FilenameFilter,
        what: &str,
        log: &dyn LogPort,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send>;

    /// Watches an existing `dir` without creating it or mutating permissions.
    ///
    /// # Errors
    ///
    /// Returns an error string when `dir` does not exist or is not a directory.
    fn watch_existing_directory(
        &self,
        dir: &str,
        accepts: FilenameFilter,
        what: &str,
        log: &dyn LogPort,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn FnOnce() + Send>, String>;
}

/// Production [`DirectoryWatchPort`] backed by [`agent_shim_host::DirectoryWatcher`]
/// (`realWatchDirectory`, `realWatchExistingDirectory`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealDirectoryWatchPort;

impl DirectoryWatchPort for RealDirectoryWatchPort {
    fn watch_directory(
        &self,
        dir: &str,
        accepts: FilenameFilter,
        _what: &str,
        _log: &dyn LogPort,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        // A directory that cannot be made is not there to list, which the watcher polls for.
        let _ = RealFarmFs::new().mkdir_private(dir);
        let mut watcher = DirectoryWatcher::watch_directory(
            PathBuf::from(dir),
            DEFAULT_POLL_INTERVAL,
            move |name| accepts(name),
            move || on_change(),
        );
        Box::new(move || watcher.stop())
    }

    fn watch_existing_directory(
        &self,
        dir: &str,
        accepts: FilenameFilter,
        what: &str,
        _log: &dyn LogPort,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn FnOnce() + Send>, String> {
        let mut watcher = DirectoryWatcher::watch_existing_directory(
            PathBuf::from(dir),
            DEFAULT_POLL_INTERVAL,
            move |name| accepts(name),
            move || on_change(),
        )
        .map_err(|err| {
            format!(
                "agent-shim: the watch on {what} stopped ({err}); this session will not be moved or compacted when it changes"
            )
        })?;
        Ok(Box::new(move || watcher.stop()))
    }
}

/// Inputs for [`watch_session_files`].
pub struct WatchSessionFilesParams {
    pub paths: LayoutPaths,
    pub pool: String,
    pub session_id: String,
    pub watch_transcript: bool,
    pub fs: Arc<dyn FarmFs + Send + Sync>,
    pub log: Arc<dyn LogPort>,
    pub watch: Arc<dyn DirectoryWatchPort>,
}

struct TranscriptWatchState {
    watched_dir: Option<String>,
    transcript_name: Arc<Mutex<Option<String>>>,
    stop_transcripts: Option<Box<dyn FnOnce() + Send>>,
    last_warning: String,
}

/// Watches the session's state/hook files AND dynamically follows its `transcriptPath` directory across `/clear`.
pub fn watch_session_files(
    params: WatchSessionFilesParams,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> Box<dyn FnOnce() + Send> {
    let state_file = Path::new(&session_state_path(
        &params.paths,
        &params.pool,
        &params.session_id,
    ))
    .file_name()
    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());

    let state = Arc::new(Mutex::new(TranscriptWatchState {
        watched_dir: None,
        transcript_name: Arc::new(Mutex::new(None)),
        stop_transcripts: None,
        last_warning: String::new(),
    }));

    let follow_transcript = {
        let paths = params.paths.clone();
        let pool = params.pool.clone();
        let session_id = params.session_id.clone();
        let watch_transcript = params.watch_transcript;
        let fs = Arc::clone(&params.fs);
        let log = Arc::clone(&params.log);
        let watch = Arc::clone(&params.watch);
        let state = Arc::clone(&state);
        let on_change = Arc::clone(&on_change);

        Arc::new(move || {
            let warn_once = |last: &mut String, fault: &str| {
                let warning =
                    format!("agent-shim: could not watch the session transcript: {fault}");
                if warning != *last {
                    last.clone_from(&warning);
                    log.warn(&warning);
                }
            };
            // A failure of the moment leaves what is watched as it is; the state's next change reads it again.
            let transcript = match read_session_state(&*fs, &paths, &pool, &session_id) {
                Ok(found) => found.and_then(|s| s.transcript_path),
                Err(fault) => {
                    if let Ok(mut guard) = state.lock() {
                        warn_once(&mut guard.last_warning, &fault.message);
                    }
                    return;
                }
            };
            let directory = transcript
                .as_deref()
                .and_then(|t| Path::new(t).parent())
                .map(|p| p.to_string_lossy().into_owned());
            let new_name = transcript
                .as_deref()
                .and_then(|t| Path::new(t).file_name())
                .map(|n| n.to_string_lossy().into_owned());

            let Ok(mut guard) = state.lock() else {
                return;
            };
            if let Ok(mut name_guard) = guard.transcript_name.lock() {
                *name_guard = new_name;
            }
            if !watch_transcript || directory == guard.watched_dir {
                return;
            }
            if let Some(stop) = guard.stop_transcripts.take() {
                stop();
            }
            guard.watched_dir = None;

            let Some(ref dir) = directory else {
                return;
            };
            let there = fs.lstat(dir).unwrap_or_else(|fault| {
                warn_once(&mut guard.last_warning, &fault.message);
                None
            });
            if there.is_some() {
                let name_ref = Arc::clone(&guard.transcript_name);
                let filter: FilenameFilter = Box::new(move |filename: &str| {
                    name_ref
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .is_some_and(|target| target == filename)
                });
                match watch.watch_existing_directory(
                    dir,
                    filter,
                    "the session transcript",
                    &*log,
                    Arc::clone(&on_change),
                ) {
                    Ok(stop) => {
                        guard.stop_transcripts = Some(stop);
                        guard.watched_dir = Some(dir.clone());
                        guard.last_warning.clear();
                    }
                    Err(err) => {
                        warn_once(&mut guard.last_warning, &err);
                    }
                }
            }
        })
    };

    let state_dir = state_dir_of(&params.paths, &params.pool);
    let session_id_for_filter = params.session_id;
    let state_filter: FilenameFilter = Box::new(move |filename| {
        is_session_state_file(&session_id_for_filter, &state_file, filename)
    });
    let follow_for_cb = Arc::clone(&follow_transcript);
    let on_state_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        follow_for_cb();
        on_change();
    });
    let stop_state = params.watch.watch_directory(
        &state_dir,
        state_filter,
        "the session's state",
        &*params.log,
        on_state_change,
    );
    follow_transcript();

    Box::new(move || {
        stop_state();
        if let Ok(mut guard) = state.lock()
            && let Some(stop) = guard.stop_transcripts.take()
        {
            stop();
        }
    })
}

/// Resets terminal modes and line settings after a forced `SIGKILL`, guarded on stdout being a TTY.
pub fn reset_terminal() {
    #[cfg(unix)]
    {
        if !agent_shim_os::tty::isatty_stdout() {
            return;
        }
        agent_shim_os::tty::reset_terminal();
    }
}

/// Zombie-aware single-PID liveness check (`realIsProcessRunning`).
#[must_use]
pub fn real_is_pid_running(pid: u32) -> bool {
    agent_shim_door::real_port::real_is_process_running(pid)
}

/// Batch zombie-aware PID liveness returning the set of live PIDs (`realRunningAmong`).
#[must_use]
pub fn real_running_among_set(pids: &[u32]) -> HashSet<u32> {
    #[cfg(unix)]
    {
        agent_shim_os::process::running_among(pids)
            .into_iter()
            .collect()
    }
    #[cfg(not(unix))]
    {
        pids.iter()
            .copied()
            .filter(|&pid| real_is_pid_running(pid))
            .collect()
    }
}
