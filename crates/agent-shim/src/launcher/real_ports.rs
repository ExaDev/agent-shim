//! Real OS, disk, process, credential, hold, lock, executable discovery, and reachability ports
//! matching `src/realPorts.ts`, `src/identityNamesLock.ts`, `src/launcher/launchLoop.ts`,
//! `src/launcher/spawn.ts`, `src/providerReachability.ts`, and `src/usage/signIn.ts`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_shim_core::check_report::{
    AMBIENT_CREDENTIAL_VARS, CommandRunPort as CoreCommandRunPort,
    CommandRunResult as CoreCommandRunResult, SignInAnswer, SignInFacts, could_not_connect_message,
    credentials_file_path, decide_sign_in, keychain_has_item, provider_connect_timeout_ms,
};
use agent_shim_core::claude_shim::{ShimFs, ShimLinkError, is_own_binary};
use agent_shim_core::config_store::{ConfigFs, FsEntryKind};
use agent_shim_core::credentials::cache::{
    CachedCredential, CredentialCacheEnv, CredentialCachePort, CredentialCacheStore,
    FileCredentialCache, entry_for_owner, stored_entry,
};
use agent_shim_core::credentials::{
    CredentialCommandOptions, CredentialCommandResult, CredentialPort, SecretFileRead,
};
use agent_shim_core::launcher_core::farm::{FarmFs, FarmNodeKind, FarmStat};
use agent_shim_core::launcher_core::flags::{HoldKey, HoldPort};
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, IdentityLockHandle, acquire_identity_lock,
};
use agent_shim_core::path_join::{join_path, resolve_absolute};
use agent_shim_core::path_norm::expand_tilde;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::spawn_fault;
use agent_shim_core::version_discovery::{
    DiscoveredClaudeBinary, VersionDiscoveryError, VersionsDirEntry, discover_claude_binary,
};
use agent_shim_door::real_port::{real_is_process_alive, real_is_process_running, run_async_sync};
use agent_shim_host::{dial_target_of, ignores_case, same_directory};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::probe::{AddressProbeTarget, ListenerVerdict, probe_addresses_accept};
use serde_json::Value;

use super::LaunchError;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

#[cfg(unix)]
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const EXECUTABLE_FILE_MODE: u32 = 0o755;
const EXECUTE_BITS_MASK: u32 = 0o111;
#[cfg(unix)]
const MODE_PERM_MASK: u32 = 0o7777;
const CTRL_C_BYTE: u8 = 0x03;

/// Longest `claude auth status` invocation (`src/usage/signIn.ts`).
pub const AUTH_STATUS_TIMEOUT_MS: u64 = 10_000;

/// Environment variable stamped into launched children to catch recursive shim loops.
pub const AGENT_SHIM_LAUNCHER_PID: &str = "AGENT_SHIM_LAUNCHER_PID";

/// Windows default executable extensions mirroring `src/realPorts.ts`.
const WINDOWS_DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC;.PS1";

/// Identity-names lock filename under `paths.root` (`identity-names` + `.lock`).
const IDENTITY_NAMES_LOCK_NAME: &str = "identity-names";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_seq() -> u64 {
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Generates a unique per-process token string for lockfiles, launch records, and atomic temps.
#[must_use]
pub fn next_token() -> String {
    format!("{}-{}", std::process::id(), next_seq())
}

#[must_use]
pub fn now_epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor())
}

#[must_use]
pub fn now_epoch_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn sleep_sync(ms: f64) {
    if !ms.is_finite() || ms <= 0.0 {
        return;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let millis = ms.ceil().min(u64::MAX as f64) as u64;
    std::thread::sleep(Duration::from_millis(millis));
}

pub fn sleep_sync_u64(ms: u64) {
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

#[must_use]
pub fn resolve_home_dir(env: &BTreeMap<String, String>) -> String {
    #[cfg(unix)]
    if let Some(h) = env.get("HOME").filter(|s| !s.is_empty()) {
        return h.clone();
    }
    #[cfg(windows)]
    if let Some(h) = env.get("USERPROFILE").filter(|s| !s.is_empty()) {
        return h.clone();
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_owned())
}

#[must_use]
pub fn real_env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn ensure_private_dir_real(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        agent_shim_os::fs::ensure_private_dir(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn flush_dir_best_effort(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let opened = std::fs::File::open(dir)?;
        match opened.sync_all() {
            Ok(()) => Ok(()),
            Err(err) => {
                // FUSE and some virtual mounts report EINVAL / ENOTSUP / EOPNOTSUPP on directory fsync.
                let raw = err.raw_os_error();
                if matches!(raw, Some(x) if x == libc_einval() || x == libc_enotsup() || x == libc_eopnotsupp())
                    || matches!(
                        err.kind(),
                        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                    )
                {
                    Ok(())
                } else {
                    Err(err)
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(unix)]
const fn libc_einval() -> i32 {
    22
}

#[cfg(unix)]
const fn libc_enotsup() -> i32 {
    if cfg!(target_os = "macos") { 45 } else { 95 }
}

#[cfg(unix)]
const fn libc_eopnotsupp() -> i32 {
    if cfg!(target_os = "macos") { 102 } else { 95 }
}

fn atomic_write_private_real(path: &Path, text: &str, durable: bool) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir_real(parent)?;
    }
    write_private_beside(path, text, durable)
}

/// Writes an owner-only file through a temporary sibling, in a directory that is already there.
fn write_private_beside(path: &Path, text: &str, durable: bool) -> io::Result<()> {
    let name = path
        .file_name()
        .map_or_else(|| "tmp".to_owned(), |n| n.to_string_lossy().into_owned());
    let temp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), next_seq()));

    let write_res = (|| -> io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(OWNER_ONLY_FILE_MODE);
        }
        let mut file = opts.open(&temp)?;
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        {
            agent_shim_os::fs::chmod_0600(&temp)?;
        }
        if durable {
            file.sync_all()?;
        }
        drop(file);
        std::fs::rename(&temp, path)?;
        if durable && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            flush_dir_best_effort(parent)?;
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_res
}

fn append_private_real(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir_real(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(OWNER_ONLY_FILE_MODE);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        if let Ok(meta) = file.metadata()
            && (meta.mode() & 0o777) != OWNER_ONLY_FILE_MODE
        {
            agent_shim_os::fs::chmod_0600(path)?;
        }
    }
    file.write_all(text.as_bytes())
}

fn write_exclusive_real(path: &Path, text: &str) -> io::Result<bool> {
    // The default mode, as the TypeScript creates these lock and marker files.
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    match opts.open(path) {
        Ok(mut file) => {
            file.write_all(text.as_bytes())?;
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err),
    }
}

fn system_time_ms(ts: io::Result<SystemTime>) -> f64 {
    ts.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

fn create_symlink_real(target: &str, link_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path)
    }
    #[cfg(windows)]
    {
        let resolved_target = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else if let Some(parent) = link_path.parent() {
            parent.join(target)
        } else {
            PathBuf::from(target)
        };
        if std::fs::metadata(&resolved_target).is_ok_and(|m| m.is_dir()) {
            std::os::windows::fs::symlink_dir(target, link_path)
        } else {
            std::os::windows::fs::symlink_file(target, link_path)
        }
    }
}

fn copy_recursive_real(from: &Path, to: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(from)?;
        let target_str = target.to_string_lossy();
        let _ = std::fs::remove_file(to);
        return create_symlink_real(&target_str, to);
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let child_from = entry.path();
            let child_to = to.join(entry.file_name());
            copy_recursive_real(&child_from, &child_to)?;
        }
        return Ok(());
    }
    if let Some(parent) = to.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to)?;
    Ok(())
}

fn remove_recursive_real(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(meta) => {
            if meta.file_type().is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RealConfigFs (ConfigFs implementation over std::fs + agent_shim_os / host)
// ---------------------------------------------------------------------------

/// Production [`ConfigFs`] backed by real `std::fs`, POSIX permissions, and host symlink checks.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealConfigFs;

impl ConfigFs for RealConfigFs {
    fn absolute(&self, path: &str) -> String {
        agent_shim_host::absolute(path)
    }

    fn read_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn write_utf8(&self, path: &Path, text: &str) -> io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        remove_recursive_real(path)
    }

    fn list_dir(&self, path: &Path) -> io::Result<Option<Vec<String>>> {
        match std::fs::read_dir(path) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries {
                    let entry = entry?;
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
                Ok(Some(names))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn lstat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    Ok(Some(FsEntryKind::Symlink))
                } else if ft.is_dir() {
                    Ok(Some(FsEntryKind::Dir))
                } else {
                    Ok(Some(FsEntryKind::File))
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn stat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        match std::fs::metadata(path) {
            Ok(meta) => {
                if meta.is_dir() {
                    Ok(Some(FsEntryKind::Dir))
                } else {
                    Ok(Some(FsEntryKind::File))
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn write_private(&self, path: &Path, text: &str, durable: bool) -> io::Result<()> {
        atomic_write_private_real(path, text, durable)
    }

    fn write_file_private(&self, path: &Path, text: &str, durable: bool) -> io::Result<()> {
        write_private_beside(path, text, durable)
    }

    fn write_exclusive(&self, path: &Path, text: &str) -> io::Result<bool> {
        write_exclusive_real(path, text)
    }

    fn create_dir_private(&self, path: &Path) -> io::Result<()> {
        ensure_private_dir_real(path)
    }

    fn can_enter(&self, path: &Path) -> Result<(), String> {
        match std::fs::read_dir(path) {
            Ok(_) => Ok(()),
            Err(err) => Err(self.fault_code(&err).unwrap_or_else(|| err.to_string())),
        }
    }

    fn can_write_dir(&self, path: &Path) -> io::Result<()> {
        let meta = std::fs::metadata(path)?;
        if meta.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("directory {} is read-only", path.display()),
            ));
        }
        let probe = path.join(format!(
            ".agent-shim-wprobe.{}.{}",
            std::process::id(),
            next_seq()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let file = opts.open(&probe)?;
        drop(file);
        let _ = std::fs::remove_file(&probe);
        Ok(())
    }

    fn same_directory(&self, a: &Path, b: &Path) -> bool {
        same_directory(&a.to_string_lossy(), &b.to_string_lossy()).unwrap_or(false)
    }

    fn ignores_case(&self, dir: &Path) -> bool {
        ignores_case(&dir.to_string_lossy()).unwrap_or(false)
    }

    fn file_revision(&self, path: &Path) -> io::Result<Option<String>> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        #[cfg(unix)]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            Ok(Some(format!(
                "{}:{}:{}:{mtime_ns}:{}",
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.ctime_nsec()
            )))
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            Ok(Some(format!("{}:{mtime_ns}", meta.len())))
        }
    }

    fn realpath(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        match std::fs::canonicalize(path) {
            Ok(p) => Ok(Some(p)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn append_private(&self, path: &Path, text: &str) -> io::Result<()> {
        append_private_real(path, text)
    }
}

// ---------------------------------------------------------------------------
// RealFarmFs (FarmFs implementation over real disk matching src/realPorts.ts)
// ---------------------------------------------------------------------------

/// Production [`FarmFs`] performing atomic swaps, symlink farm manipulation, and private writes.
#[derive(Clone, Debug, Default)]
pub struct RealFarmFs {
    last_error: Arc<Mutex<Option<String>>>,
}

impl RealFarmFs {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn record_error(&self, context: &str, err: &io::Error) {
        if let Ok(mut guard) = self.last_error.lock()
            && guard.is_none()
        {
            *guard = Some(format!("{context}: {err}"));
        }
    }

    /// Takes and clears any asynchronous/void-method OS error captured during farm manipulation.
    pub fn take_last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }
}

impl FarmFs for RealFarmFs {
    fn lstat(&self, path: &str) -> Option<FarmStat> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            FarmNodeKind::Symlink
        } else if ft.is_dir() {
            FarmNodeKind::Dir
        } else {
            FarmNodeKind::File
        };
        #[allow(clippy::cast_precision_loss)]
        let size_bytes = meta.len() as f64;
        Some(FarmStat {
            kind,
            mtime_ms: system_time_ms(meta.modified()),
            size_bytes,
        })
    }

    fn resolves(&self, path: &str) -> bool {
        std::fs::metadata(path).is_ok()
    }

    fn readdir(&self, path: &str) -> Vec<String> {
        match std::fs::read_dir(path) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }

    fn mkdirp(&self, path: &str) {
        if let Err(err) = std::fs::create_dir_all(path) {
            self.record_error(&format!("mkdirp({path})"), &err);
        }
    }

    fn symlink(&self, target: &str, link_path: &str) {
        if let Err(err) = create_symlink_real(target, Path::new(link_path)) {
            self.record_error(&format!("symlink({target} -> {link_path})"), &err);
        }
    }

    fn rename(&self, from: &str, to: &str) {
        if let Err(err) = std::fs::rename(from, to) {
            self.record_error(&format!("rename({from} -> {to})"), &err);
        }
    }

    fn remove_recursive(&self, path: &str) {
        if let Err(err) = remove_recursive_real(Path::new(path)) {
            self.record_error(&format!("remove_recursive({path})"), &err);
        }
    }

    fn copy_recursive(&self, from: &str, to: &str) {
        if let Err(err) = copy_recursive_real(Path::new(from), Path::new(to)) {
            self.record_error(&format!("copy_recursive({from} -> {to})"), &err);
        }
    }

    fn read_file_utf8(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn write_file_utf8(&self, path: &str, contents: &str) {
        let p = Path::new(path);
        if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty())
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            self.record_error(&format!("mkdirp({})", parent.display()), &err);
            return;
        }
        if let Err(err) = std::fs::write(p, contents) {
            self.record_error(&format!("write_file_utf8({path})"), &err);
        }
    }

    fn mkdir_private(&self, path: &str) {
        if let Err(err) = ensure_private_dir_real(Path::new(path)) {
            self.record_error(&format!("mkdir_private({path})"), &err);
        }
    }

    fn write_file_private(&self, path: &str, contents: &str, durable: bool) {
        if let Err(err) = atomic_write_private_real(Path::new(path), contents, durable) {
            self.record_error(&format!("write_file_private({path})"), &err);
        }
    }

    fn append_file_private(&self, path: &str, contents: &str) {
        if let Err(err) = append_private_real(Path::new(path), contents) {
            self.record_error(&format!("append_file_private({path})"), &err);
        }
    }

    fn write_file_exclusive(&self, path: &str, contents: &str) -> bool {
        match write_exclusive_real(Path::new(path), contents) {
            Ok(created) => created,
            Err(err) => {
                self.record_error(&format!("write_file_exclusive({path})"), &err);
                false
            }
        }
    }

    fn hash_file(&self, path: &str) -> Option<String> {
        std::fs::read(path).ok().map(|bytes| hex(&sha256(&bytes)))
    }
}

// ---------------------------------------------------------------------------
// RealRunPort, Git helpers & stored sign-in probes
// ---------------------------------------------------------------------------

/// Options for executing a synchronous helper command without a shell.
#[derive(Clone, Debug, Default)]
pub struct CommandRunOptions {
    pub env: Option<BTreeMap<String, String>>,
    pub timeout_ms: Option<u64>,
    pub cwd: Option<String>,
    pub interactive: bool,
}

/// Extended subprocess result capturing timeout and spawn error text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRunResultEx {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

/// Synchronous subprocess runner (direct exec without a shell).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealRunPort;

impl RealRunPort {
    /// Runs `program` with `args` and explicit timeout/env/cwd/interactive stdio options.
    #[must_use]
    pub fn run_with_options(
        &self,
        program: &str,
        args: &[&str],
        options: &CommandRunOptions,
    ) -> CommandRunResultEx {
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(ref cwd) = options.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(ref env_map) = options.env {
            cmd.env_clear();
            for (k, v) in env_map {
                cmd.env(k, v);
            }
        }
        if options.interactive {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
        } else {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let message = spawn_fault::failure("spawnSync", program, &err);
                return CommandRunResultEx {
                    status: None,
                    stdout: String::new(),
                    stderr: message.clone(),
                    timed_out: false,
                    error: Some(message),
                };
            }
        };

        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = out_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = err_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let timeout = options.timeout_ms.map(Duration::from_millis);
        let started = Instant::now();
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.code(),
                Ok(None) if timeout.is_some_and(|limit| started.elapsed() >= limit) => {
                    timed_out = true;
                    // Asked to end as Node asks it; where there is no signal to send, it is killed.
                    #[cfg(unix)]
                    let _ = agent_shim_os::process::terminate_pid(child.id());
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break None,
            }
        };

        // Past the deadline nothing said is read, and the readers are left to themselves: something the command started may hold a pipe open long after it.
        let (stdout, stderr) = if timed_out {
            (String::new(), String::new())
        } else {
            let stdout = out_handle.join().unwrap_or_default();
            let stderr = if options.interactive {
                String::new()
            } else {
                err_handle.join().unwrap_or_default()
            };
            (stdout, stderr)
        };

        CommandRunResultEx {
            status,
            stdout,
            stderr,
            timed_out,
            error: None,
        }
    }
}

impl CoreCommandRunPort for RealRunPort {
    fn run(&self, program: &str, args: &[&str]) -> CoreCommandRunResult {
        let res = self.run_with_options(
            program,
            args,
            &CommandRunOptions {
                timeout_ms: Some(10_000),
                ..CommandRunOptions::default()
            },
        );
        CoreCommandRunResult {
            status: res.status,
            stdout: res.stdout,
            stderr: res.stderr,
        }
    }
}

/// Git branch and detached state detected at a working directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitBranchInfo {
    pub branch: Option<String>,
    pub detached: Option<bool>,
}

/// Reads the git branch checked out at `cwd` (`src/realPorts.ts::resolveGitBranch`).
#[must_use]
pub fn resolve_git_branch(run: &RealRunPort, cwd: &str) -> GitBranchInfo {
    let result = run.run_with_options(
        "git",
        &["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"],
        &CommandRunOptions {
            timeout_ms: Some(3_000),
            ..CommandRunOptions::default()
        },
    );
    if result.status != Some(0) {
        return GitBranchInfo::default();
    }
    let name = result.stdout.trim();
    if name.is_empty() {
        return GitBranchInfo::default();
    }
    if name == "HEAD" {
        return GitBranchInfo {
            branch: None,
            detached: Some(true),
        };
    }
    GitBranchInfo {
        branch: Some(name.to_owned()),
        detached: Some(false),
    }
}

/// Resolves the git top-level repository root containing `cwd` (`src/realPorts.ts::resolveGitRoot`).
#[must_use]
pub fn resolve_git_root(run: &RealRunPort, cwd: &str) -> Option<String> {
    let result = run.run_with_options(
        "git",
        &["-C", cwd, "rev-parse", "--show-toplevel"],
        &CommandRunOptions {
            timeout_ms: Some(3_000),
            ..CommandRunOptions::default()
        },
    );
    if result.status != Some(0) {
        return None;
    }
    let root = result.stdout.trim();
    (!root.is_empty()).then(|| root.to_owned())
}

/// Determines whether an identity has a stored login without launching `claude` (`src/usage/signIn.ts`).
#[must_use]
pub fn identity_sign_in(
    fs: &dyn FarmFs,
    run: &dyn CoreCommandRunPort,
    farm_root: &str,
    has_credential_block: bool,
    provider: Option<&str>,
) -> SignInAnswer {
    let is_darwin = cfg!(target_os = "macos");
    let probing = !has_credential_block && provider.is_none();
    let keychain_item = if probing && is_darwin {
        Some(keychain_has_item(run, farm_root))
    } else {
        None
    };
    let credentials_file = probing && fs.lstat(&credentials_file_path(farm_root)).is_some();
    decide_sign_in(&SignInFacts {
        has_credential_block,
        provider,
        keychain_item,
        credentials_file,
        is_darwin,
    })
}

/// Checks via `claude auth status` whether the stored login in `config_dir` is usable/refreshable.
/// Returns `None` if `claude` could not answer (`src/usage/signIn.ts::storedLoginUsable`).
#[must_use]
pub fn stored_login_usable(
    run: &RealRunPort,
    claude_bin: &str,
    config_dir: &str,
    env: &BTreeMap<String, String>,
) -> Option<bool> {
    let mut child_env = env.clone();
    child_env.insert("CLAUDE_CONFIG_DIR".to_owned(), config_dir.to_owned());
    for var in AMBIENT_CREDENTIAL_VARS {
        child_env.remove(var);
    }
    let res = run.run_with_options(
        claude_bin,
        &["auth", "status"],
        &CommandRunOptions {
            env: Some(child_env),
            timeout_ms: Some(AUTH_STATUS_TIMEOUT_MS),
            ..CommandRunOptions::default()
        },
    );
    res.status?;
    let parsed: Value = serde_json::from_str(&res.stdout).ok()?;
    parsed.get("loggedIn").and_then(Value::as_bool)
}

// ---------------------------------------------------------------------------
// RealCredentialCachePort & RealCredentialPort
// ---------------------------------------------------------------------------

/// Production [`CredentialCachePort`] supporting both owner-isolated file cache and macOS Keychain.
#[derive(Clone, Debug)]
pub struct RealCredentialCachePort {
    paths: LayoutPaths,
}

impl RealCredentialCachePort {
    #[must_use]
    pub fn new(paths: LayoutPaths) -> Self {
        Self { paths }
    }

    fn with_file_cache<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&FileCredentialCache<'_>) -> R,
    {
        let fs = RealConfigFs;
        let is_running = real_is_process_running;
        let cache = FileCredentialCache::new(&fs, &self.paths, std::process::id(), &is_running);
        f(&cache)
    }
}

impl CredentialCachePort for RealCredentialCachePort {
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredential>, String> {
        match store {
            CredentialCacheStore::File => {
                self.with_file_cache(|c| c.read(CredentialCacheStore::File, owner))
            }
            CredentialCacheStore::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    use agent_shim_host::keychain::{RealSecurityRunner, read_cached_credential};
                    Ok(read_cached_credential(&RealSecurityRunner, owner)
                        .and_then(|raw| entry_for_owner(&raw, owner)))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (owner, entry_for_owner as fn(&str, &str) -> _);
                    Err(
                        "the keychain credential store needs macOS; use --credential-cache-store file"
                            .to_owned(),
                    )
                }
            }
        }
    }

    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredential,
    ) -> Result<(), String> {
        match store {
            CredentialCacheStore::File => {
                self.with_file_cache(|c| c.write(CredentialCacheStore::File, owner, entry))
            }
            CredentialCacheStore::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    use agent_shim_host::keychain::{RealSecurityRunner, write_cached_credential};
                    write_cached_credential(
                        &RealSecurityRunner,
                        owner,
                        &stored_entry(store, entry, owner),
                    )
                    .map_err(|e| e.message)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (
                        owner,
                        entry,
                        stored_entry as fn(CredentialCacheStore, &CachedCredential, &str) -> _,
                    );
                    Err(
                        "the keychain credential store needs macOS; use --credential-cache-store file"
                            .to_owned(),
                    )
                }
            }
        }
    }

    fn remove(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String> {
        match store {
            CredentialCacheStore::File => {
                self.with_file_cache(|c| c.remove(CredentialCacheStore::File, owner))
            }
            CredentialCacheStore::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    use agent_shim_host::keychain::{RealSecurityRunner, delete_cached_credential};
                    delete_cached_credential(&RealSecurityRunner, owner, None)
                        .map_err(|e| e.message)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = owner;
                    Err(
                        "the keychain credential store needs macOS; use --credential-cache-store file"
                            .to_owned(),
                    )
                }
            }
        }
    }
}

/// Production [`CredentialPort`] reading owner-checked files, running direct commands, and caching.
#[derive(Clone, Debug)]
pub struct RealCredentialPort {
    home: String,
    cache_port: Option<RealCredentialCachePort>,
}

impl RealCredentialPort {
    /// Constructs a live credential port with home directory resolution and credential cache.
    #[must_use]
    pub fn with_cache(paths: LayoutPaths, home: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            cache_port: Some(RealCredentialCachePort::new(paths)),
        }
    }

    /// Constructs a live credential port with caching disabled.
    #[must_use]
    pub fn without_cache(home: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            cache_port: None,
        }
    }
}

fn has_desktop_session() -> bool {
    if cfg!(target_os = "macos") {
        // SSH sessions without a local GUI session cannot prompt GUI password dialogs.
        return std::env::var_os("SSH_CONNECTION").is_none()
            || std::env::var_os("TERM_PROGRAM").is_some();
    }
    #[cfg(unix)]
    {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(windows)]
    {
        true
    }
}

impl CredentialPort for RealCredentialPort {
    fn read_secret_file(&self, file_path: &str) -> SecretFileRead {
        let expanded = expand_tilde(file_path, &self.home);
        let path = Path::new(&expanded);
        let Ok(meta) = std::fs::metadata(path) else {
            return SecretFileRead::Missing;
        };
        let Ok(content) = std::fs::read_to_string(path) else {
            return SecretFileRead::Missing;
        };
        #[cfg(unix)]
        let mode = Some(meta.mode() & MODE_PERM_MASK);
        #[cfg(not(unix))]
        let mode = {
            let _ = meta;
            None
        };
        SecretFileRead::Found { content, mode }
    }

    fn run_command(
        &self,
        argv: &[String],
        options: CredentialCommandOptions,
    ) -> CredentialCommandResult {
        let Some((program, rest)) = argv.split_first() else {
            return CredentialCommandResult {
                status: None,
                stdout: String::new(),
                stderr: "empty credential command".to_owned(),
                timed_out: false,
            };
        };
        let arg_refs: Vec<&str> = rest.iter().map(String::as_str).collect();
        let res = RealRunPort.run_with_options(
            program,
            &arg_refs,
            &CommandRunOptions {
                env: None,
                timeout_ms: Some(options.timeout_ms),
                cwd: None,
                interactive: options.interactive,
            },
        );
        if res.timed_out {
            return CredentialCommandResult {
                status: res.status,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
            };
        }
        CredentialCommandResult {
            status: res.status,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: false,
        }
    }

    fn person_present(&self) -> bool {
        #[cfg(unix)]
        let tty = agent_shim_os::tty::isatty_stdin();
        #[cfg(windows)]
        let tty = agent_shim_win::console::is_console_stdin();
        tty || has_desktop_session()
    }

    fn cache(&self) -> Option<CredentialCacheEnv<'_>> {
        self.cache_port.as_ref().map(|port| CredentialCacheEnv {
            port,
            is_macos: cfg!(target_os = "macos"),
            now_ms: &now_epoch_ms_u64,
        })
    }
}

// ---------------------------------------------------------------------------
// RealHoldPort (HoldPort implementation via agent_shim_os / agent_shim_win)
// ---------------------------------------------------------------------------

/// Production [`HoldPort`] pausing or waiting on attended TTYs without unsafe code.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealHoldPort;

impl HoldPort for RealHoldPort {
    fn attended(&self) -> bool {
        #[cfg(unix)]
        {
            agent_shim_os::tty::isatty_stdin() && agent_shim_os::tty::isatty_stdout()
        }
        #[cfg(windows)]
        {
            agent_shim_win::console::is_console_stdin()
                && agent_shim_win::console::is_console_stdout()
        }
    }

    fn sleep(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn wait_for_key(&self) -> HoldKey {
        #[cfg(unix)]
        let _raw_guard = agent_shim_os::tty::RawModeGuard::enter_stdin().ok();
        #[cfg(windows)]
        let _raw_guard = agent_shim_win::console::ConsoleRawModeGuard::enter_stdin().ok();

        let mut buf = [0u8; 1];
        loop {
            match std::io::stdin().read(&mut buf) {
                Ok(0) => return HoldKey::Key,
                Ok(_) => {
                    return if buf[0] == CTRL_C_BYTE {
                        HoldKey::Interrupt
                    } else {
                        HoldKey::Key
                    };
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return HoldKey::Key,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Executable discovery, RealShimFs & own-binary exclusion
// ---------------------------------------------------------------------------

/// Production [`ShimFs`] backed by `std::fs` and `agent_shim_os`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealShimFs;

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
        #[cfg(windows)]
        {
            let _ = meta;
            let id = agent_shim_win::fs::file_identity(path).ok()?;
            Some((u64::from(id.volume_serial), id.file_index))
        }
    }

    fn stat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            Some((meta.dev(), meta.ino()))
        }
        #[cfg(windows)]
        {
            let _ = meta;
            let id = agent_shim_win::fs::file_identity(path).ok()?;
            Some((u64::from(id.volume_serial), id.file_index))
        }
    }

    fn realpath(&self, path: &Path) -> Result<PathBuf, String> {
        std::fs::canonicalize(path).map_err(|e| e.to_string())
    }

    fn read_prefix_bytes(&self, path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::IsADirectory
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        };
        let mut buf = vec![0u8; max_bytes];
        match file.read(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                Ok(Some(buf))
            }
            Err(_) => Ok(None),
        }
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn write_file_atomic(&self, path: &Path, contents: &str) -> Result<(), String> {
        atomic_write_private_real(path, contents, false).map_err(|e| e.to_string())
    }

    fn mkdir_p(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<(), ShimLinkError> {
        match std::fs::hard_link(src, dst) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                Err(ShimLinkError::CrossDevice)
            }
            Err(err) => Err(ShimLinkError::Other(err.to_string())),
        }
    }

    fn copy_file(&self, src: &Path, dst: &Path) -> Result<(), String> {
        std::fs::copy(src, dst)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn set_executable(&self, path: &Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            agent_shim_os::fs::chmod_mode(path, EXECUTABLE_FILE_MODE).map_err(|e| e.to_string())
        }
        #[cfg(not(unix))]
        {
            let _ = (path, EXECUTABLE_FILE_MODE);
            Ok(())
        }
    }

    fn remove_entry(&self, path: &Path) -> Result<(), String> {
        remove_recursive_real(path).map_err(|e| e.to_string())
    }
}

fn real_stat_file_mode(candidate: &Path) -> Option<u32> {
    let meta = std::fs::metadata(candidate).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        Some(meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        Some(0o644)
    }
}

/// Platform-agnostic pure decision logic for finding a runnable executable in `dir`
/// (`src/realPorts.ts::resolveExecutableCandidate`).
#[must_use]
pub fn resolve_executable_candidate(
    dir: &Path,
    name: &str,
    is_windows: bool,
    pathext: Option<&str>,
    stat_file_mode: &dyn Fn(&Path) -> Option<u32>,
) -> Option<PathBuf> {
    let candidate = dir.join(name);
    if is_windows {
        let extensions: Vec<&str> = pathext
            .unwrap_or(WINDOWS_DEFAULT_PATHEXT)
            .split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .collect();
        let lower = name.to_ascii_lowercase();
        let has_ext = extensions
            .iter()
            .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));
        if has_ext {
            return stat_file_mode(&candidate).map(|_| candidate);
        }
        for ext in extensions {
            let with_ext = dir.join(format!("{name}{ext}"));
            if stat_file_mode(&with_ext).is_some() {
                return Some(with_ext);
            }
        }
        return None;
    }
    let mode = stat_file_mode(&candidate)?;
    ((mode & EXECUTE_BITS_MASK) != 0).then_some(candidate)
}

/// Searches `dir` for a runnable binary `name`.
#[must_use]
pub fn find_executable_in_dir(
    dir: &Path,
    name: &str,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    resolve_executable_candidate(
        dir,
        name,
        cfg!(windows),
        env.get("PATHEXT").map(String::as_str),
        &real_stat_file_mode,
    )
}

/// Checks whether `candidate` points to `agent-shim`'s own executable or shim wrapper script.
#[must_use]
pub fn is_own_shim_binary(paths: &LayoutPaths, candidate: &Path) -> bool {
    let shim_state = agent_shim_core::claude_shim::read_claude_shim_state(
        &RealShimFs,
        Path::new(&paths.claude_shim_file),
    );
    let recorded_target = shim_state.as_ref().map(|s| PathBuf::from(&s.target_path));
    let Ok(own_exe) = std::env::current_exe() else {
        return false;
    };
    is_own_binary(&RealShimFs, candidate, &own_exe, recorded_target.as_deref())
}

fn list_versions_dir(dir: &Path) -> Vec<VersionsDirEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let full = entry.path();
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        let is_executable = (meta.permissions().mode() & EXECUTE_BITS_MASK) != 0;
        #[cfg(not(unix))]
        let is_executable = true;
        out.push(VersionsDirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file: true,
            is_executable,
            size_bytes: meta.len(),
        });
    }
    out
}

/// Canonical Claude home (`AGENT_SHIM_CLAUDE_HOME` if non-empty, else `<home>/.claude`).
#[must_use]
pub fn resolve_claude_home(env: &BTreeMap<String, String>, home: &str) -> String {
    env.get("AGENT_SHIM_CLAUDE_HOME")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| agent_shim_core::path_join::join_path(home, ".claude"))
}

/// Default Claude Code versions directory (`<home>/.local/share/claude/versions`).
#[must_use]
pub fn default_versions_dir(home: &str) -> PathBuf {
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("claude")
        .join("versions")
}

/// Discovers the real `claude` executable under `versions_dir` or `PATH`, skipping own binaries.
///
/// # Errors
///
/// Returns [`VersionDiscoveryError`] when a pinned version is missing or no `claude` executable exists.
pub fn resolve_real_claude_binary(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    versions_dir_override: Option<&Path>,
    pinned_version: Option<&str>,
) -> Result<DiscoveredClaudeBinary, VersionDiscoveryError> {
    let home = resolve_home_dir(env);
    let versions_dir = versions_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| default_versions_dir(&home));
    let entries = list_versions_dir(&versions_dir);
    let path_dirs: Vec<PathBuf> = env
        .get("PATH")
        .map(OsStr::new)
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    discover_claude_binary(
        &versions_dir,
        &entries,
        &path_dirs,
        &|dir, name| find_executable_in_dir(dir, name, env),
        pinned_version,
        &|cand| is_own_shim_binary(paths, cand),
    )
}

/// The directories a `PATH` value names, the empty entries that would mean the working directory left out.
fn named_path_entries(path: &str) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(OsStr::new(path)).filter(|dir| !dir.as_os_str().is_empty())
}

/// Discovers the real `codex` binary (`AGENT_SHIM_CODEX_BIN`, resolved against `cwd`, or else `PATH`), skipping own binaries.
///
/// # Errors
///
/// Returns [`LaunchError::Usage`] if no external `codex` executable is found.
pub fn resolve_real_codex_binary(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    cwd: &str,
) -> Result<String, LaunchError> {
    if let Some(explicit) = env.get("AGENT_SHIM_CODEX_BIN") {
        let candidate = if Path::new(explicit).is_absolute() {
            resolve_absolute(explicit)
        } else {
            resolve_absolute(&join_path(cwd, explicit))
        };
        if !is_own_shim_binary(paths, Path::new(&candidate)) {
            return Ok(candidate);
        }
    } else if let Some(path_val) = env.get("PATH") {
        // An empty entry names no directory: read as the working directory it would run whatever `codex` a project holds.
        for dir in named_path_entries(path_val) {
            if let Some(candidate) = find_executable_in_dir(&dir, "codex", env)
                && !is_own_shim_binary(paths, &candidate)
            {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }
    Err(LaunchError::Usage(
        "No real Codex CLI found on PATH. Install Codex or set AGENT_SHIM_CODEX_BIN to its executable."
            .to_owned(),
    ))
}

// ---------------------------------------------------------------------------
// Launch loop guard & child exit codes
// ---------------------------------------------------------------------------

/// Records this launcher's PID in `env` so a child accidentally resolving back to this shim
/// refuses immediately (`src/launcher/launchLoop.ts`).
#[must_use]
pub fn mark_launched_child(env: &BTreeMap<String, String>, pid: u32) -> BTreeMap<String, String> {
    let mut next = env.clone();
    next.insert(AGENT_SHIM_LAUNCHER_PID.to_owned(), pid.to_string());
    next
}

/// Refuses a launch made by the very program the parent launcher started: a script reaches this tool by replacing itself, which keeps its process id and so its parent.
///
/// # Errors
///
/// Returns a refusal for such a launch.
pub fn refuse_launch_loop(env: &BTreeMap<String, String>, ppid: u32) -> Result<(), LaunchError> {
    if env.get(AGENT_SHIM_LAUNCHER_PID) == Some(&ppid.to_string()) {
        return Err(LaunchError::refused(
            "the program agent-shim started as the real binary started agent-shim again, which would repeat without end. It is a script or link that leads back here: remove it from PATH, or point PATH at the real binary ahead of it.",
        ));
    }
    Ok(())
}

/// Current process's parent PID (0 when unavailable).
#[must_use]
pub fn current_ppid() -> u32 {
    #[cfg(unix)]
    {
        agent_shim_os::process::process_comm_and_ppid(std::process::id())
            .map_or(0, |(_, ppid)| ppid)
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Translates [`ExitStatus`] into a POSIX exit code (`code`, else `128 + signal`, else `1`).
#[must_use]
pub fn child_exit_code(status: &ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(sig) = status.signal() {
        return 128 + sig;
    }
    1
}

// ---------------------------------------------------------------------------
// Identity names lock (src/identityNamesLock.ts)
// ---------------------------------------------------------------------------

/// Dependencies required to acquire the workspace-wide `identity-names` lock under `paths.root`.
pub struct IdentityNamesLockPorts<'a> {
    pub fs: &'a dyn FarmFs,
    pub now_ms: &'a dyn Fn() -> f64,
    pub pid: u32,
    pub token: &'a str,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep: &'a dyn Fn(u64),
    pub max_attempts: Option<usize>,
}

/// Production waiting lock ports backed by [`RealFarmFs`], wall clock, and zombie-aware PID checks.
pub fn real_identity_names_lock_ports<'a>(
    fs: &'a dyn FarmFs,
    token: &'a str,
) -> IdentityNamesLockPorts<'a> {
    IdentityNamesLockPorts {
        fs,
        now_ms: &now_epoch_ms,
        pid: std::process::id(),
        token,
        is_running: &real_is_process_running,
        sleep: &sleep_sync_u64,
        max_attempts: None,
    }
}

/// Production non-waiting lock ports (`max_attempts = Some(1)`) used inside background/door probes.
pub fn non_waiting_identity_names_lock_ports<'a>(
    fs: &'a dyn FarmFs,
    token: &'a str,
) -> IdentityNamesLockPorts<'a> {
    IdentityNamesLockPorts {
        fs,
        now_ms: &now_epoch_ms,
        pid: std::process::id(),
        token,
        is_running: &real_is_process_alive,
        sleep: &|_ms| {},
        max_attempts: Some(1),
    }
}

/// Acquires `<paths.root>/.identity-names.lock` matching `src/identityNamesLock.ts`.
///
/// # Errors
///
/// Returns [`IdentityLockError`] if the lock is held and retries are exhausted.
pub fn acquire_identity_names_lock(
    paths: &LayoutPaths,
    ports: &IdentityNamesLockPorts<'_>,
) -> Result<IdentityLockHandle, IdentityLockError> {
    acquire_identity_lock(&AcquireIdentityLockParams {
        identity: IDENTITY_NAMES_LOCK_NAME,
        dir: &paths.root,
        fs: ports.fs,
        now_ms: ports.now_ms,
        pid: ports.pid,
        token: ports.token,
        is_running: ports.is_running,
        sleep: ports.sleep,
        stale_after_ms: Some(f64::INFINITY),
        retry_delay_ms: None,
        max_attempts: ports.max_attempts,
    })
    .map_err(|error| match error {
        // What holds this lock is another identity operation, not a resync of an identity.
        IdentityLockError::Busy {
            identity,
            lock_path,
            holder_pid,
            ..
        } => {
            let holder = holder_pid.map_or_else(String::new, |pid| format!(" (pid {pid})"));
            IdentityLockError::Busy {
                message: format!(
                    "Another agent-shim identity operation{holder} holds the lock at {lock_path} after the full retry budget; nothing was changed."
                ),
                identity,
                lock_path,
                holder_pid,
            }
        }
        lost @ IdentityLockError::Lost { .. } => lost,
    })
}

/// Runs `work` while holding `<paths.root>/.identity-names.lock`, always releasing the lock afterwards.
///
/// # Errors
///
/// Returns [`IdentityLockError`] if lock acquisition fails, or propagates `work`'s error.
pub fn with_identity_names_lock<T>(
    paths: &LayoutPaths,
    ports: &IdentityNamesLockPorts<'_>,
    work: impl FnOnce() -> T,
) -> Result<T, IdentityLockError> {
    let lock = acquire_identity_names_lock(paths, ports)?;
    struct ReleaseGuard<'a> {
        lock: IdentityLockHandle,
        fs: &'a dyn FarmFs,
    }
    impl Drop for ReleaseGuard<'_> {
        fn drop(&mut self) {
            self.lock.release(self.fs);
        }
    }
    let _guard = ReleaseGuard { lock, fs: ports.fs };
    Ok(work())
}

// ---------------------------------------------------------------------------
// Provider reachability background probes (src/providerReachability.ts)
// ---------------------------------------------------------------------------

/// Runs non-blocking TCP accept probes across `targets` safely inside or outside a Tokio runtime.
#[must_use]
pub fn probe_addresses_accept_sync(targets: &[AddressProbeTarget]) -> Vec<ListenerVerdict> {
    if targets.is_empty() {
        return Vec::new();
    }
    let owned = targets.to_vec();
    run_async_sync(move || async move {
        let lookup =
            Arc::new(DoorLookup::system().unwrap_or_else(|_| {
                DoorLookup::with_custom_resolver(|_| async { Ok(Vec::new()) })
            }));
        probe_addresses_accept(&owned, lookup, None).await
    })
}

/// Runs a single non-blocking TCP accept probe to a provider `base_url` within `timeout`.
#[must_use]
pub fn probe_base_url_sync(base_url: &str, timeout: Duration) -> ListenerVerdict {
    let (host, port) = match dial_target_of(base_url) {
        Ok(target) => target,
        Err(reason) => return ListenerVerdict::Failed { reason },
    };
    let target = AddressProbeTarget {
        host,
        port,
        timeout,
    };
    probe_addresses_accept_sync(&[target])
        .into_iter()
        .next()
        .unwrap_or_else(|| ListenerVerdict::Failed {
            reason: "probe returned no verdict".to_owned(),
        })
}

/// Background reachability probe started before daemon bring-up (`StartedProviderReachability`).
pub struct StartedProviderReachability {
    name: String,
    base_url: String,
    handle: Option<std::thread::JoinHandle<ListenerVerdict>>,
}

impl std::fmt::Debug for StartedProviderReachability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedProviderReachability")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl StartedProviderReachability {
    /// Joins the background probe and returns the warning line if unreachable.
    #[must_use]
    pub fn line(mut self) -> Option<String> {
        let handle = self.handle.take()?;
        let verdict = match handle.join() {
            Ok(v) => v,
            Err(_) => ListenerVerdict::Failed {
                reason: "probe thread panicked".to_owned(),
            },
        };
        match verdict {
            ListenerVerdict::Ok => None,
            ListenerVerdict::Failed { reason } => Some(could_not_connect_message(
                &format!("provider {}", self.name),
                &self.base_url,
                &reason,
            )),
        }
    }

    /// Detaches/discards the background worker without waiting for it.
    pub fn cancel(mut self) {
        self.handle.take();
    }
}

/// Starts a background reachability probe for `provider` if it is an `http` provider.
#[must_use]
pub fn start_provider_reachability(
    name: &str,
    provider: &Value,
) -> Option<StartedProviderReachability> {
    let kind = provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    if kind != "http" {
        return None;
    }
    let base_url = provider.get("baseUrl").and_then(Value::as_str)?.to_owned();
    let timeout_ms = provider_connect_timeout_ms(provider);
    let url_for_thread = base_url.clone();
    let handle = std::thread::spawn(move || {
        probe_base_url_sync(&url_for_thread, Duration::from_millis(timeout_ms))
    });
    Some(StartedProviderReachability {
        name: name.to_owned(),
        base_url,
        handle: Some(handle),
    })
}

/// Probes all HTTP providers in a single concurrent batch, returning warning lines by name.
#[must_use]
pub fn probe_all_provider_reachabilities(
    providers: &[(String, Value)],
) -> BTreeMap<String, String> {
    let mut http_entries: Vec<(String, String, Duration)> = Vec::new();
    for (name, provider) in providers {
        let kind = provider
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("http");
        if kind == "http"
            && let Some(base_url) = provider.get("baseUrl").and_then(Value::as_str)
        {
            http_entries.push((
                name.clone(),
                base_url.to_owned(),
                Duration::from_millis(provider_connect_timeout_ms(provider)),
            ));
        }
    }
    let mut out = BTreeMap::new();
    let mut valid_entries: Vec<(String, String)> = Vec::new();
    let mut targets: Vec<AddressProbeTarget> = Vec::new();
    for (name, url, timeout) in http_entries {
        match dial_target_of(&url) {
            Ok((host, port)) => {
                valid_entries.push((name, url));
                targets.push(AddressProbeTarget {
                    host,
                    port,
                    timeout,
                });
            }
            Err(reason) => {
                out.insert(
                    name.clone(),
                    could_not_connect_message(&format!("provider {name}"), &url, &reason),
                );
            }
        }
    }
    let verdicts = probe_addresses_accept_sync(&targets);
    for ((name, url), verdict) in valid_entries.into_iter().zip(verdicts) {
        if let ListenerVerdict::Failed { reason } = verdict {
            out.insert(
                name.clone(),
                could_not_connect_message(&format!("provider {name}"), &url, &reason),
            );
        }
    }
    out
}

/// Helper building an OS child command that sets `env` cleanly (used for `--native` & `claude`).
pub(crate) fn configure_command_env(cmd: &mut Command, env: &BTreeMap<String, String>) {
    cmd.env_clear();
    for (k, v) in env {
        cmd.env(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn launch_loop_guard_detects_matching_ppid_only() {
        let env = BTreeMap::from([(AGENT_SHIM_LAUNCHER_PID.to_owned(), "4242".to_owned())]);
        assert!(refuse_launch_loop(&env, 4242).is_err());
        assert!(refuse_launch_loop(&env, 4243).is_ok());
        assert!(refuse_launch_loop(&BTreeMap::new(), 4242).is_ok());

        let marked = mark_launched_child(&BTreeMap::new(), 9001);
        assert_eq!(
            marked.get(AGENT_SHIM_LAUNCHER_PID).map(String::as_str),
            Some("9001")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_deadline_is_not_held_up_by_what_it_started() {
        const HELD_FOR: Duration = Duration::from_secs(60);
        let script = format!("echo partial; sleep {} & wait", HELD_FOR.as_secs());
        let started = Instant::now();
        let result = RealRunPort.run_with_options(
            "/bin/sh",
            &["-c", &script],
            &CommandRunOptions {
                timeout_ms: Some(200),
                ..CommandRunOptions::default()
            },
        );
        assert!(result.timed_out);
        assert_eq!((result.stdout.as_str(), result.stderr.as_str()), ("", ""));
        assert!(started.elapsed() < HELD_FOR);
    }

    #[test]
    fn an_empty_path_entry_names_no_directory() {
        let named: Vec<PathBuf> = named_path_entries(":/usr/bin::./tools:").collect();
        assert_eq!(named, [PathBuf::from("/usr/bin"), PathBuf::from("./tools")]);
    }

    #[test]
    fn an_explicit_codex_is_resolved_from_the_working_directory_even_when_empty() {
        let paths = LayoutPaths::build("/nowhere/layout");
        let resolved = |explicit: &str| {
            let env = BTreeMap::from([("AGENT_SHIM_CODEX_BIN".to_owned(), explicit.to_owned())]);
            resolve_real_codex_binary(&paths, &env, "/work/project").expect("taken as named")
        };
        assert_eq!(resolved("../bin/codex"), "/work/bin/codex");
        assert_eq!(resolved("/opt/codex/./codex"), "/opt/codex/codex");
        assert_eq!(resolved(""), "/work/project");
    }

    #[test]
    fn resolve_executable_candidate_covers_unix_and_windows_rules() {
        let mut files = HashSet::new();
        files.insert(PathBuf::from("/bin/claude"));
        files.insert(PathBuf::from("/win/codex.EXE"));
        files.insert(PathBuf::from("/win/nonexec"));

        let stat = |p: &Path| -> Option<u32> {
            if p == Path::new("/bin/claude") {
                Some(0o755)
            } else if files.contains(p) {
                Some(0o644)
            } else {
                None
            }
        };

        assert_eq!(
            resolve_executable_candidate(Path::new("/bin"), "claude", false, None, &stat),
            Some(PathBuf::from("/bin/claude"))
        );
        assert_eq!(
            resolve_executable_candidate(Path::new("/win"), "nonexec", false, None, &stat),
            None
        );
        assert_eq!(
            resolve_executable_candidate(
                Path::new("/win"),
                "codex",
                true,
                Some(".COM;.EXE;.CMD"),
                &stat
            ),
            Some(PathBuf::from("/win/codex.EXE"))
        );
        assert_eq!(
            resolve_executable_candidate(
                Path::new("/win"),
                "codex.EXE",
                true,
                Some(".COM;.EXE"),
                &stat
            ),
            Some(PathBuf::from("/win/codex.EXE"))
        );
    }
}
