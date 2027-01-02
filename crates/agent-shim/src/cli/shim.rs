//! CLI handlers for `agent-shim shim <enable|disable>`.

use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use agent_shim_core::claude_shim::{
    ClaudeShimError, EnableShimAction, PathShadowStatus, ShimFs, ShimLinkError, ShimMethod,
    claude_target_filename, disable_claude_shim, enable_claude_shim, find_path_shadow,
};
use agent_shim_core::config_store::ConfigFs as _;

use crate::launcher::real_ports::{
    RealConfigFs, find_executable_in_dir, now_epoch_ms, search_path,
};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::CliContext;

/// Production filesystem adapter for [`ShimFs`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RealShimFs;

#[cfg(unix)]
const EXDEV_RAW: i32 = 18;

/// Windows' `ERROR_SHARING_VIOLATION`: another process holds the file open without letting it be deleted, as a program still exiting or an antivirus scan does to an executable for a moment after it ran.
#[cfg(windows)]
const SHARING_VIOLATION_RAW: i32 = 32;

/// How often a removal refused by a sharing violation is tried, with [`SHARING_PAUSE`] between tries, before the violation is reported.
#[cfg(windows)]
const SHARING_ATTEMPTS: u32 = 100;

#[cfg(windows)]
const SHARING_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// Runs `remove`, trying again for a bounded time while Windows refuses it with a sharing violation. Moving the file aside instead would not help: a rename needs the same delete access the violation denies.
fn remove_when_free(remove: impl Fn() -> io::Result<()>) -> io::Result<()> {
    #[cfg(windows)]
    for _ in 1..SHARING_ATTEMPTS {
        match remove() {
            Err(err) if err.raw_os_error() == Some(SHARING_VIOLATION_RAW) => {
                std::thread::sleep(SHARING_PAUSE);
            }
            outcome => return outcome,
        }
    }
    remove()
}

impl ShimFs for RealShimFs {
    fn lstat_exists(&self, path: &Path) -> Result<bool, String> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    fn lstat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        #[cfg(unix)]
        {
            Some((meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            agent_shim_win_file_id(path)
        }
    }

    fn stat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            Some((meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            agent_shim_win_file_id(path)
        }
    }

    fn realpath(&self, path: &Path) -> Result<PathBuf, String> {
        agent_shim_host::real_path(path).map_err(|err| err.to_string())
    }

    fn read_prefix_bytes(&self, path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::IsADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        };
        let mut buf = Vec::new();
        let mut limited = file.take(max_bytes as u64);
        match limited.read_to_end(&mut buf) {
            Ok(_) => Ok(Some(buf)),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::IsADirectory
                ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn write_file_atomic(&self, path: &Path, contents: &str) -> Result<(), String> {
        RealConfigFs
            .write_utf8(path, contents)
            .map_err(|err| err.to_string())
    }

    fn mkdir_p(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<(), ShimLinkError> {
        match std::fs::hard_link(src, dst) {
            Ok(()) => Ok(()),
            Err(err) if is_cross_device(&err) => Err(ShimLinkError::CrossDevice),
            Err(err) => Err(ShimLinkError::Other(err.to_string())),
        }
    }

    fn copy_file(&self, src: &Path, dst: &Path) -> Result<(), String> {
        std::fs::copy(src, dst)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn set_executable(&self, path: &Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            let mut perms = std::fs::metadata(path)
                .map_err(|err| err.to_string())?
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).map_err(|err| err.to_string())?;
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
        Ok(())
    }

    fn remove_entry(&self, path: &Path) -> Result<(), String> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.to_string()),
        };
        let res = if meta.is_dir() && !meta.file_type().is_symlink() {
            std::fs::remove_dir_all(path)
        } else {
            remove_when_free(|| std::fs::remove_file(path))
        };
        match res {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }
}

fn is_cross_device(err: &io::Error) -> bool {
    #[cfg(unix)]
    if err.raw_os_error() == Some(EXDEV_RAW) {
        return true;
    }
    err.kind() == io::ErrorKind::CrossesDevices
}

#[cfg(windows)]
fn agent_shim_win_file_id(path: &Path) -> Option<(u64, u64)> {
    agent_shim_win::fs::file_identity(path)
        .ok()
        .map(|id| (u64::from(id.volume_serial), id.file_index))
}

#[cfg(not(any(unix, windows)))]
fn agent_shim_win_file_id(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// External dependencies of `agent-shim shim <enable|disable>`, injectable for tests.
pub struct ShimCommandPorts<'a> {
    pub fs: &'a dyn ShimFs,
    pub is_windows: bool,
    pub own_executable_path: String,
    pub content_source_path: String,
    pub env: BTreeMap<String, String>,
    pub find_executable_in_dir: &'a dyn Fn(&Path, &str) -> Option<PathBuf>,
    pub now_ms: f64,
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn resolve_against_cwd(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        clean_lexical(p)
    } else {
        clean_lexical(&cwd.join(p))
    }
}

/// Resolves the PATH-visible executable location.
#[must_use]
pub fn resolve_own_executable_path(
    argv0: Option<&str>,
    exec_path: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    find_exec: &dyn Fn(&Path, &str) -> Option<PathBuf>,
) -> String {
    let path_dirs = search_path(env);

    let exec_str = exec_path.to_string_lossy().into_owned();
    if let Some(raw) = argv0
        && !raw.contains('/')
        && !raw.contains('\\')
    {
        for dir in &path_dirs {
            if let Some(found) = find_exec(dir, raw) {
                return found.to_string_lossy().into_owned();
            }
        }
        return exec_str;
    }

    let candidate = match argv0 {
        Some(raw) => resolve_against_cwd(cwd, raw),
        None => exec_path.to_path_buf(),
    };
    let candidate_dir = candidate.parent().unwrap_or_else(|| Path::new(""));
    let on_path = path_dirs
        .iter()
        .any(|dir| resolve_against_cwd(cwd, &dir.to_string_lossy()) == candidate_dir);
    if on_path {
        return candidate.to_string_lossy().into_owned();
    }

    if let Some(name) = candidate.file_name().and_then(|s| s.to_str()) {
        for dir in &path_dirs {
            if let Some(found) = find_exec(dir, name) {
                return found.to_string_lossy().into_owned();
            }
        }
    }

    candidate.to_string_lossy().into_owned()
}

fn map_shim_err(err: ClaudeShimError) -> CliError {
    CliError::Failure(err.to_string())
}

/// Executes `agent-shim shim <enable|disable>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, unsupported shim source, foreign file collision,
/// or filesystem errors.
pub fn handle_shim(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let real_fs = RealShimFs;
    let env = ctx.env.clone();
    let argv0 = std::env::args_os()
        .next()
        .map(|s| s.to_string_lossy().into_owned());
    let exec_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-shim"));
    let content_source_path = exec_path.to_string_lossy().into_owned();
    let find_exec = |dir: &Path, name: &str| find_executable_in_dir(dir, name, &env);
    let own_executable_path =
        resolve_own_executable_path(argv0.as_deref(), &exec_path, &ctx.cwd, &env, &find_exec);

    let ports = ShimCommandPorts {
        fs: &real_fs,
        is_windows: cfg!(windows),
        own_executable_path,
        content_source_path,
        env: env.clone(),
        find_executable_in_dir: &find_exec,
        now_ms: now_epoch_ms(),
    };
    handle_shim_with_ports(parsed, ctx, &ports)
}

/// Executes `agent-shim shim <enable|disable>` using injected [`ShimCommandPorts`].
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, unsupported shim source, foreign file collision,
/// or filesystem errors.
pub fn handle_shim_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &ShimCommandPorts<'_>,
) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    let resolved_dir = parsed.str_opt("dir").map(|d| {
        resolve_against_cwd(&ctx.cwd, d)
            .to_string_lossy()
            .into_owned()
    });
    let dir = resolved_dir.as_deref();
    let force = parsed.flag("force");
    let shim_file = Path::new(&ctx.paths.claude_shim_file);
    let fallback_filename = claude_target_filename(&ports.own_executable_path, ports.is_windows);

    match verb {
        "enable" => {
            let res = enable_claude_shim(
                ports.fs,
                shim_file,
                &ports.own_executable_path,
                &ports.content_source_path,
                ports.is_windows,
                dir,
                force,
                ports.now_ms,
            )
            .map_err(map_shim_err)?;

            let verb_text = match res.action {
                EnableShimAction::Enabled => "Installed",
                EnableShimAction::Reenabled => "Reinstalled",
            };
            let method_text = match res.method {
                ShimMethod::Hardlink => "hardlink",
                ShimMethod::Copy => "copy",
            };
            ctx.io.out_line(&format!(
                "{verb_text} `claude` at {} ({method_text}).",
                res.target_path.display()
            ));

            let target_dir = res.target_path.parent().unwrap_or_else(|| Path::new(""));
            let target_filename = res
                .target_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&fallback_filename);
            let path_dirs = search_path(&ports.env);
            let status = find_path_shadow(
                &path_dirs,
                target_dir,
                target_filename,
                ports.find_executable_in_dir,
            );
            match status {
                PathShadowStatus::Ok => {}
                PathShadowStatus::NotOnPath => {
                    ctx.io.err_line(&format!(
                        "warning: {} is not on PATH — add it, or use `agent-shim run` instead.",
                        target_dir.display()
                    ));
                }
                PathShadowStatus::Shadowed { by } => {
                    ctx.io.err_line(&format!(
                        "warning: 'claude' on PATH currently resolves to {by}, not {}. Put {} ahead of it on PATH.",
                        res.target_path.display(),
                        target_dir.display()
                    ));
                }
            }
            Ok(())
        }
        "disable" => {
            let res = disable_claude_shim(
                ports.fs,
                shim_file,
                &ports.own_executable_path,
                &ports.content_source_path,
                ports.is_windows,
                dir,
                force,
            )
            .map_err(map_shim_err)?;

            match res.action {
                agent_shim_core::claude_shim::DisableShimAction::Disabled => {
                    ctx.io.out_line(&format!(
                        "Removed `claude` at {}.",
                        res.target_path.display()
                    ));
                }
                agent_shim_core::claude_shim::DisableShimAction::NotEnabled => {
                    ctx.io.out_line(&format!(
                        "No `claude` command enabled at {}; nothing to do.",
                        res.target_path.display()
                    ));
                }
            }
            Ok(())
        }
        _ => Err(CliError::Usage(format!(
            "Unknown shim subcommand \"{verb}\"."
        ))),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::PathBuf;
    use std::time::Duration;

    use agent_shim_core::claude_shim::ShimFs as _;

    use super::RealShimFs;

    /// A file held open by a handle that lets nobody else read, write or delete it.
    fn held(name: &str) -> (PathBuf, File) {
        let path =
            std::env::temp_dir().join(format!("agent-shim-{name}-{}.exe", std::process::id()));
        std::fs::write(&path, b"shim").expect("write the file");
        let holder = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .expect("hold the file open");
        (path, holder)
    }

    #[test]
    fn shim_removal_waits_for_a_holder_to_let_go() {
        let (path, holder) = held("shim-removal-brief");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(holder);
        });
        RealShimFs.remove_entry(&path).expect("remove the file");
        release.join().expect("the holder's thread");
        assert!(!path.exists());
    }

    #[test]
    fn shim_removal_gives_up_on_a_holder_that_stays() {
        let (path, holder) = held("shim-removal-held");
        let refused = RealShimFs
            .remove_entry(&path)
            .expect_err("the file is held");
        assert!(refused.contains("os error 32"), "{refused}");
        drop(holder);
        std::fs::remove_file(&path).expect("clean up");
    }
}
