//! Production OS/network ports, global config `update.mode` patching, `--restart-door`
//! orchestration, and `agent-shim update` command runner matching `src/update/commands.ts`.

use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::{patch_global_config, read_global_config};
use agent_shim_door::ensure::RestartFrontDoorResult;
use agent_shim_door::real_port::{
    default_spawn_supervisor, own_executable, real_is_process_running, real_restart_front_door,
};
use agent_shim_door::replacement::RequestedReplacementReason;
use agent_shim_host::is_time_zone;
use agent_shim_net::http_client::{
    DEFAULT_MAX_DOWNLOAD_BYTES, DEFAULT_UPDATE_HTTP_TIMEOUT, fetch_bytes_following_redirects,
    fetch_effective_url,
};
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Value, json};

use crate::launcher::real_ports::{RealConfigFs, next_token, now_epoch_ms};

use super::launch_hook::{LaunchUpdateFuture, UpdateLaunchPort, UpdateMode};
use super::self_update::{
    SelfUpdateOptions, UpdateAction, UpdateError, UpdateFsPort, UpdateFuture, UpdateHttpPort,
    UpdatePorts, UpdateReport, run_self_update,
};

/// Production HTTP port delegating to `agent-shim-net` redirect-following public HTTPS client.
#[derive(Clone, Debug)]
pub struct RealUpdateHttpPort {
    pub user_agent: String,
}

impl RealUpdateHttpPort {
    #[must_use]
    pub fn new(version: &str) -> Self {
        Self {
            user_agent: format!("agent-shim/{version}"),
        }
    }
}

impl UpdateHttpPort for RealUpdateHttpPort {
    fn effective_url<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<String, String>> {
        let ua = self.user_agent.clone();
        let target = url.to_owned();
        Box::pin(async move {
            fetch_effective_url(&target, &ua, DEFAULT_UPDATE_HTTP_TIMEOUT)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn download<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<Vec<u8>, String>> {
        let ua = self.user_agent.clone();
        let target = url.to_owned();
        Box::pin(async move {
            let (_final_url, bytes) = fetch_bytes_following_redirects(
                &target,
                &ua,
                DEFAULT_UPDATE_HTTP_TIMEOUT,
                DEFAULT_MAX_DOWNLOAD_BYTES,
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(bytes)
        })
    }
}

/// Production filesystem port implementing `UpdateFsPort` directly over `std::fs` and `agent-shim-os`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealUpdateFsPort;

impl UpdateFsPort for RealUpdateFsPort {
    fn realpath(&self, target: &str) -> Result<String, String> {
        std::fs::canonicalize(target)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())
    }

    fn read_file_utf8(&self, file_path: &str) -> Result<Option<String>, String> {
        match std::fs::read_to_string(file_path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn read_file_bytes(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
        match std::fs::read(file_path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn read_file_head(&self, file_path: &str, length: usize) -> Result<Option<String>, String> {
        let mut file = match std::fs::File::open(file_path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };
        let mut buf = vec![0u8; length];
        let mut total = 0;
        while total < length {
            match file.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        // Match Node `buffer.toString("latin1", 0, read)`: map each raw byte directly to U+00xx.
        Ok(Some(buf[..total].iter().map(|&b| char::from(b)).collect()))
    }

    fn write_file_utf8(&self, file_path: &str, contents: &str) -> Result<(), String> {
        std::fs::write(file_path, contents).map_err(|e| e.to_string())
    }

    fn write_file_bytes(&self, file_path: &str, contents: &[u8]) -> Result<(), String> {
        std::fs::write(file_path, contents).map_err(|e| e.to_string())
    }

    fn write_file_exclusive(&self, file_path: &str, contents: &str) -> Result<bool, String> {
        if let Some(parent) = Path::new(file_path).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file_path)
        {
            Ok(mut file) => {
                file.write_all(contents.as_bytes())
                    .map_err(|e| e.to_string())?;
                Ok(true)
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    fn unlink(&self, file_path: &str) -> Result<(), String> {
        match std::fs::remove_file(file_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        std::fs::rename(from, to).map_err(|e| e.to_string())
    }

    fn chmod(&self, file_path: &str, mode: u32) -> Result<(), String> {
        #[cfg(unix)]
        {
            agent_shim_os::fs::chmod_mode(Path::new(file_path), mode).map_err(|e| e.to_string())
        }
        #[cfg(not(unix))]
        {
            let _ = (file_path, mode);
            Ok(())
        }
    }

    fn mkdtemp(&self) -> Result<String, String> {
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let candidate = base.join(format!(
                "agent-shim-update-{}-{}",
                std::process::id(),
                &random_uuid_v4()[..8]
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate.to_string_lossy().into_owned()),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.to_string()),
            }
        }
        Err("could not allocate temporary update directory".to_owned())
    }

    fn rm_recursive(&self, target_path: &str) -> Result<(), String> {
        match std::fs::remove_dir_all(target_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }
}

fn spawn_detached_self_with_env(paths: &LayoutPaths, args: &[&str]) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("could not resolve own executable: {e}"))?;
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| k != OsStr::new("AGENT_SHIM_HOME"))
        .collect();
    env.push((
        OsString::from("AGENT_SHIM_HOME"),
        OsString::from(&paths.root),
    ));
    let arg_os: Vec<&OsStr> = args.iter().map(OsStr::new).collect();

    #[cfg(unix)]
    agent_shim_os::process::spawn_detached(agent_shim_os::process::SpawnDetachedSpec {
        program: exe.as_os_str(),
        args: &arg_os,
        cwd: None,
        env_clear: true,
        envs: &env,
        stdin: Stdio::null(),
        stdout: Stdio::null(),
        stderr: Stdio::null(),
    })
    .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    {
        let borrowed: Vec<(&OsStr, &OsStr)> = env
            .iter()
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
            .collect();
        agent_shim_win::process::spawn_detached(agent_shim_win::process::SpawnDetachedSpec {
            program: exe.as_os_str(),
            args: &arg_os,
            cwd: None,
            env_clear: true,
            envs: &borrowed,
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        })
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

struct RealLaunchUpdatePort {
    paths: LayoutPaths,
    http: RealUpdateHttpPort,
}

impl UpdateLaunchPort for RealLaunchUpdatePort {
    fn effective_url<'a>(&'a self, url: &'a str) -> LaunchUpdateFuture<'a> {
        self.http.effective_url(url)
    }

    fn read_stamp(&self, file_path: &str) -> Result<Option<String>, String> {
        RealUpdateFsPort.read_file_utf8(file_path)
    }

    fn write_stamp(&self, file_path: &str, contents: &str) -> Result<(), String> {
        let p = Path::new(file_path);
        let fs = RealConfigFs;
        if let Some(parent) = p.parent() {
            fs.create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Write raw string atomically matching TS `writeTextAtomic`.
        write_text_atomic_raw(&fs, p, contents)
    }

    fn now_ms(&self) -> f64 {
        now_epoch_ms()
    }

    fn spawn_detached(&self, args: &[&str]) {
        let _ = spawn_detached_self_with_env(&self.paths, args);
    }

    fn write_err(&self, line: &str) {
        eprintln!("{line}");
    }
}

fn write_text_atomic_raw(fs: &dyn ConfigFs, path: &Path, text: &str) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs.create_dir_all(parent).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stamp".to_owned());
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        next_token()
    ));
    fs.write_utf8(&tmp, text).map_err(|e| e.to_string())?;
    if let Err(err) = fs.rename(&tmp, path) {
        let _ = fs.remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

/// Builds the production [`UpdateLaunchPort`] for background launch update checks
/// (`realLaunchUpdatePort`).
#[must_use]
pub fn real_launch_update_port(
    paths: LayoutPaths,
    current_version: String,
) -> Arc<dyn UpdateLaunchPort> {
    Arc::new(RealLaunchUpdatePort {
        paths,
        http: RealUpdateHttpPort::new(&current_version),
    })
}

/// Builds [`SelfUpdateOptions`] from the current running executable and host platform.
#[must_use]
pub fn default_self_update_options(
    paths: &LayoutPaths,
    current_version: &str,
    check_only: bool,
) -> SelfUpdateOptions {
    let executable_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "agent-shim".to_owned());
    SelfUpdateOptions {
        current_version: current_version.to_owned(),
        platform: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        executable_path,
        lock_path: Path::new(&paths.root)
            .join("update.lock")
            .to_string_lossy()
            .into_owned(),
        check_only,
        pid: std::process::id(),
    }
}

/// Formats one-line human output for [`UpdateReport`] (`formatUpdateReport`).
#[must_use]
pub fn format_update_report(report: &UpdateReport) -> String {
    match report.action {
        UpdateAction::Current => format!("already at the latest release ({})", report.latest),
        UpdateAction::Available => format!(
            "update available: {} -> {} (run `agent-shim update` to install it)",
            report.current, report.latest
        ),
        UpdateAction::Updated => {
            format!(
                "updated agent-shim: {} -> {}",
                report.current, report.latest
            )
        }
    }
}

/// Checks whether a newer release is available without modifying binaries (`checkForUpdate`).
///
/// # Errors
///
/// Propagates [`UpdateError`] on channel refusal or network failure.
pub async fn check_for_update(
    paths: &LayoutPaths,
    current_version: &str,
) -> Result<UpdateReport, UpdateError> {
    let http = RealUpdateHttpPort::new(current_version);
    let fs = RealUpdateFsPort;
    let ports = UpdatePorts {
        http: &http,
        fs: &fs,
        is_process_alive: &real_is_process_running,
    };
    let opts = default_self_update_options(paths, current_version, true);
    run_self_update(&ports, &opts).await
}

/// Updates `update.mode` inside global `config.json` while preserving sibling `update` and
/// top-level fields (`setUpdateMode`).
///
/// # Errors
///
/// Returns an error string if reading or validating/patching global config fails.
pub fn set_update_mode(paths: &LayoutPaths, mode: UpdateMode) -> Result<(), String> {
    let fs = RealConfigFs;
    let existing = read_global_config(&fs, paths, &is_time_zone).map_err(|e| e.to_string())?;
    let mut update_obj = existing
        .as_ref()
        .and_then(|o| o.value.get("update"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    update_obj.insert("mode".to_owned(), Value::String(mode.as_str().to_owned()));
    let next_update = Value::Object(update_obj);
    let token = next_token();
    let pid = std::process::id();

    patch_global_config(
        &fs,
        paths,
        &[("update", Some(&next_update))],
        &is_time_zone,
        pid,
        &token,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// CLI options accepted by `agent-shim update`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateCommandOptions {
    pub check: bool,
    pub restart_door: bool,
    pub mode: Option<UpdateMode>,
    pub json: bool,
}

fn door_restart_json(res: RestartFrontDoorResult) -> Value {
    match res {
        RestartFrontDoorResult::NotRunning => json!({ "action": "not-running" }),
        RestartFrontDoorResult::Restarted { previous_pid, pid } => json!({
            "action": "restarted",
            "previousPid": previous_pid,
            "pid": pid,
        }),
    }
}

/// Optional front-door restart callback used by [`run_update_command`] (primarily for tests).
pub type RestartDoorFn<'a> = &'a dyn Fn(&LayoutPaths) -> Result<RestartFrontDoorResult, String>;

/// Executes `agent-shim update` cleanly against injected `ports` and `restart_door_fn`, returning
/// stdout text matching TypeScript human and `--json` formats.
///
/// # Errors
///
/// Returns [`UpdateError`] on channel refusal, lock contention, download/checksum failure, config
/// error, or front-door restart failure.
pub async fn run_update_command(
    paths: &LayoutPaths,
    options: UpdateCommandOptions,
    self_opts: &SelfUpdateOptions,
    ports: &UpdatePorts<'_>,
    restart_door_fn: Option<RestartDoorFn<'_>>,
) -> Result<String, UpdateError> {
    if let Some(mode) = options.mode {
        set_update_mode(paths, mode).map_err(UpdateError::Io)?;
        if options.json {
            let payload = json!({
                "action": "updated",
                "kind": "update",
                "name": "mode",
                "value": { "mode": mode.as_str() },
            });
            return Ok(agent_shim_core::config_store::json_pretty(&payload));
        }
        return Ok(format!("update mode set to {}", mode.as_str()));
    }

    let report = run_self_update(ports, self_opts).await?;
    let door_restart = if options.restart_door && report.action == UpdateAction::Updated {
        let res = match restart_door_fn {
            Some(f) => f(paths).map_err(UpdateError::Io)?,
            None => real_restart_front_door(
                paths,
                default_spawn_supervisor(),
                RequestedReplacementReason::UpdateRestart,
            )
            .map_err(|e| UpdateError::Io(e.to_string()))?,
        };
        Some(res)
    } else {
        None
    };

    if options.json {
        let mut out = report.to_json();
        if let Some(dr) = door_restart
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("frontdoor".to_owned(), door_restart_json(dr));
        }
        return Ok(agent_shim_core::config_store::json_pretty(&out));
    }

    let mut lines = vec![format_update_report(&report)];
    if let Some(RestartFrontDoorResult::Restarted { previous_pid, pid }) = door_restart {
        lines.push(format!("front door restarted: pid {previous_pid} -> {pid}"));
    }
    Ok(lines.join("\n"))
}

/// Runs `agent-shim update` using production OS/HTTP/front-door ports.
///
/// # Errors
///
/// Propagates [`UpdateError`] on failure.
pub async fn run_real_update_command(
    paths: &LayoutPaths,
    current_version: &str,
    options: UpdateCommandOptions,
) -> Result<String, UpdateError> {
    let http = RealUpdateHttpPort::new(current_version);
    let fs = RealUpdateFsPort;
    let ports = UpdatePorts {
        http: &http,
        fs: &fs,
        is_process_alive: &real_is_process_running,
    };
    let self_opts = default_self_update_options(paths, current_version, options.check);
    // Captured before the install renames a new binary over this one, for the door restart that follows it.
    own_executable().map_err(UpdateError::Io)?;
    run_update_command(paths, options, &self_opts, &ports, None).await
}
