//! Self-update channel classification, version comparison, lock coordination, and atomic
//! binary replacement matching `src/update/update.ts` (including first-class native
//! `agent-shim-macos-x64` binary support).

use std::cmp::Ordering;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use agent_shim_core::sha256::{hex, sha256};
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Value, json};

/// Redirect URL resolving the latest GitHub Release tag (`LATEST_RELEASE_URL`).
pub const LATEST_RELEASE_URL: &str = "https://github.com/ExaDev/agent-shim/releases/latest";
/// Base URL for release binary and `.sha256` sidecar downloads (`DOWNLOAD_BASE_URL`).
pub const DOWNLOAD_BASE_URL: &str = "https://github.com/ExaDev/agent-shim/releases/latest/download";

/// File permission mode left on an updated release binary matching `install.sh` (`0o755`).
pub const EXECUTABLE_MODE: u32 = 0o755;

const BREW_PREFIXES: [&str; 3] = [
    "/opt/homebrew",
    "/usr/local/Cellar",
    "/home/linuxbrew/.linuxbrew",
];

/// Errors raised during `agent-shim update` (`UpdateChannelError`, `UpdateConflictError`,
/// `UpdateDownloadError`, and local I/O errors).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
    /// Managed by Homebrew, npm, or Scoop, or lacking a standalone release asset.
    Channel(String),
    /// Another `agent-shim update` process holds `update.lock`.
    Conflict(String),
    /// Release discovery, download, or SHA-256 verification failed.
    Download(String),
    /// Unexpected local filesystem error.
    Io(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(msg) | Self::Conflict(msg) | Self::Download(msg) | Self::Io(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for UpdateError {}

/// Boxed `Send` future returned by async update HTTP ports.
pub type UpdateFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Network operations needed by [`run_self_update`] (`UpdateHttpPort`).
pub trait UpdateHttpPort: Send + Sync {
    /// Follows HTTP redirects on `url` and returns the effective final URL.
    fn effective_url<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<String, String>>;
    /// Downloads all response bytes for `url` (erroring on non-2xx status or transport failure).
    fn download<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<Vec<u8>, String>>;
}

/// Filesystem operations needed by [`run_self_update`] and [`acquire_update_lock`] (`UpdateFsPort`).
pub trait UpdateFsPort: Send + Sync {
    /// Resolves symlinks on `target` (`fs::canonicalize`).
    ///
    /// # Errors
    ///
    /// Returns an error message if canonicalization fails.
    fn realpath(&self, target: &str) -> Result<String, String>;
    /// Reads UTF-8 text from `file_path`, returning `Ok(None)` on `ENOENT`.
    ///
    /// # Errors
    ///
    /// Returns an error message for non-`ENOENT` read failures.
    fn read_file_utf8(&self, file_path: &str) -> Result<Option<String>, String>;
    /// Reads raw bytes from `file_path`, returning `Ok(None)` on `ENOENT`.
    ///
    /// # Errors
    ///
    /// Returns an error message for non-`ENOENT` read failures.
    fn read_file_bytes(&self, file_path: &str) -> Result<Option<Vec<u8>>, String>;
    /// Reads up to `length` leading bytes decoded losslessly/Latin-1 (for `#!` shebang detection),
    /// returning `Ok(None)` on `ENOENT`.
    ///
    /// # Errors
    ///
    /// Returns an error message for non-`ENOENT` read failures.
    fn read_file_head(&self, file_path: &str, length: usize) -> Result<Option<String>, String>;
    /// Writes UTF-8 text to `file_path`.
    ///
    /// # Errors
    ///
    /// Returns an error message if writing fails.
    fn write_file_utf8(&self, file_path: &str, contents: &str) -> Result<(), String>;
    /// Writes raw bytes to `file_path`.
    ///
    /// # Errors
    ///
    /// Returns an error message if writing fails.
    fn write_file_bytes(&self, file_path: &str, contents: &[u8]) -> Result<(), String>;
    /// Atomically creates `file_path` iff absent (`O_EXCL`), returning `Ok(false)` on `AlreadyExists`.
    ///
    /// # Errors
    ///
    /// Returns an error message for other creation failures.
    fn write_file_exclusive(&self, file_path: &str, contents: &str) -> Result<bool, String>;
    /// Deletes `file_path`, succeeding silently if already absent.
    ///
    /// # Errors
    ///
    /// Returns an error message on non-`ENOENT` failure.
    fn unlink(&self, file_path: &str) -> Result<(), String>;
    /// Renames `from` to `to` atomically.
    ///
    /// # Errors
    ///
    /// Returns an error message if renaming fails.
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;
    /// Sets file permission bits `mode` on `file_path`.
    ///
    /// # Errors
    ///
    /// Returns an error message if changing permissions fails.
    fn chmod(&self, file_path: &str, mode: u32) -> Result<(), String>;
    /// Creates and returns a unique temporary directory path.
    ///
    /// # Errors
    ///
    /// Returns an error message if directory creation fails.
    fn mkdtemp(&self) -> Result<String, String>;
    /// Recursively removes `target_path`, succeeding silently if already absent.
    ///
    /// # Errors
    ///
    /// Returns an error message if cleanup fails.
    fn rm_recursive(&self, target_path: &str) -> Result<(), String>;
}

/// Host ports supplied to [`run_self_update`] (`UpdatePorts`).
pub struct UpdatePorts<'a> {
    pub http: &'a dyn UpdateHttpPort,
    pub fs: &'a dyn UpdateFsPort,
    pub is_process_alive: &'a dyn Fn(u32) -> bool,
}

/// Action reported by [`run_self_update`] (`UpdateReport["action"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateAction {
    Current,
    Available,
    Updated,
}

impl UpdateAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Available => "available",
            Self::Updated => "updated",
        }
    }
}

/// Result reported by [`run_self_update`] (`UpdateReport`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateReport {
    pub current: String,
    pub latest: String,
    pub action: UpdateAction,
}

impl UpdateReport {
    /// Serializes to CLI `--json` format matching TS `UpdateReport`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "current": self.current,
            "latest": self.latest,
            "action": self.action.as_str(),
        })
    }
}

/// Options controlling one self-update run (`SelfUpdateOptions`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfUpdateOptions {
    pub current_version: String,
    pub platform: String,
    pub arch: String,
    pub executable_path: String,
    pub lock_path: String,
    pub check_only: bool,
    pub pid: u32,
}

fn parse_plain_semver(version: &str) -> Result<(u64, u64, u64), String> {
    let mut parts = version.split('.');
    let Some(a) = parts.next() else {
        return Err(format!("not a plain release version: {version}"));
    };
    let Some(b) = parts.next() else {
        return Err(format!("not a plain release version: {version}"));
    };
    let Some(c) = parts.next() else {
        return Err(format!("not a plain release version: {version}"));
    };
    if parts.next().is_some()
        || a.is_empty()
        || b.is_empty()
        || c.is_empty()
        || !a.bytes().all(|ch| ch.is_ascii_digit())
        || !b.bytes().all(|ch| ch.is_ascii_digit())
        || !c.bytes().all(|ch| ch.is_ascii_digit())
    {
        return Err(format!("not a plain release version: {version}"));
    }
    let maj = a
        .parse::<u64>()
        .map_err(|_| format!("not a plain release version: {version}"))?;
    let min = b
        .parse::<u64>()
        .map_err(|_| format!("not a plain release version: {version}"))?;
    let pat = c
        .parse::<u64>()
        .map_err(|_| format!("not a plain release version: {version}"))?;
    Ok((maj, min, pat))
}

/// Compares two plain `major.minor.patch` semantic versions numerically (`compareVersions`).
///
/// # Errors
///
/// Returns an error string when either string is not a plain three-part numeric version.
pub fn compare_versions(left: &str, right: &str) -> Result<Ordering, String> {
    let l = parse_plain_semver(left)?;
    let r = parse_plain_semver(right)?;
    Ok(l.cmp(&r))
}

/// Extracts a plain `major.minor.patch` version from a GitHub release redirect URL
/// (`.../tag/v19.0.0` -> `Some("19.0.0")`) (`releaseTagFromUrl`).
#[must_use]
pub fn release_tag_from_url(url: &str) -> Option<String> {
    let without_query = url.split('?').next().unwrap_or(url);
    let segment = without_query.rsplit('/').next()?;
    let candidate = segment.strip_prefix('v')?;
    parse_plain_semver(candidate).ok()?;
    Some(candidate.to_owned())
}

/// Maps `platform` and `arch` (supporting both Node and Rust target labels) to the GitHub
/// Release standalone binary asset name (`selectAsset`).
///
/// Native `x86_64` / `x64` macOS binaries (`agent-shim-macos-x64`) are supported directly as a
/// first-class native Rust target.
#[must_use]
pub fn select_asset(platform: &str, arch: &str) -> Option<&'static str> {
    match platform {
        "darwin" | "macos" => match arch {
            "arm64" | "aarch64" => Some("agent-shim-macos-arm64"),
            "x64" | "x86_64" => Some("agent-shim-macos-x64"),
            _ => None,
        },
        "linux" => match arch {
            "arm64" | "aarch64" => Some("agent-shim-linux-arm64"),
            "x64" | "x86_64" => Some("agent-shim-linux-x64"),
            _ => None,
        },
        _ => None,
    }
}

/// Why an installation was classified under the `npm` channel (`UpdateChannel::Npm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NpmChannelReason {
    NodeModules,
    Script,
}

/// Package-manager ownership of the running binary (`UpdateChannel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateChannel {
    SelfManaged,
    Brew,
    Npm(NpmChannelReason),
    Scoop,
}

/// Returns the upgrade command for a package-manager-managed channel (`channelUpgradeCommand`).
#[must_use]
pub const fn channel_upgrade_command(channel: UpdateChannel) -> Option<&'static str> {
    match channel {
        UpdateChannel::SelfManaged => None,
        UpdateChannel::Brew => Some("brew upgrade agent-shim"),
        UpdateChannel::Npm(_) => Some("npm install -g agent-shim@latest"),
        UpdateChannel::Scoop => Some("scoop update agent-shim"),
    }
}

/// Returns the user-facing refusal message for a managed channel (`channelRefusalMessage`).
#[must_use]
pub fn channel_refusal_message(channel: UpdateChannel) -> Option<String> {
    let command = channel_upgrade_command(channel)?;
    let msg = match channel {
        UpdateChannel::SelfManaged => return None,
        UpdateChannel::Brew => {
            format!(
                "this agent-shim was installed by Homebrew, so it updates through Homebrew instead: {command}"
            )
        }
        UpdateChannel::Npm(NpmChannelReason::NodeModules) => {
            format!(
                "this agent-shim was installed by npm, so it updates through npm instead: {command}"
            )
        }
        UpdateChannel::Npm(NpmChannelReason::Script) => {
            format!(
                "the running agent-shim is a script rather than a release binary, so it updates through npm instead: {command}"
            )
        }
        UpdateChannel::Scoop => {
            format!(
                "this agent-shim was installed by Scoop, so it updates through Scoop instead: {command}"
            )
        }
    };
    Some(msg)
}

fn under_brew_prefix(executable_real_path: &str) -> bool {
    BREW_PREFIXES.iter().any(|prefix| {
        executable_real_path == *prefix
            || executable_real_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn in_homebrew_keg(executable_real_path: &str) -> bool {
    under_brew_prefix(executable_real_path)
        && executable_real_path
            .split(['/', '\\'])
            .any(|seg| seg == "Cellar")
}

/// Classifies how this binary was installed (`detectChannel`).
#[must_use]
pub fn detect_channel(
    platform: &str,
    _arch: &str,
    executable_real_path: &str,
    file_head: Option<&str>,
) -> UpdateChannel {
    if matches!(platform, "win32" | "windows") {
        return UpdateChannel::Scoop;
    }
    if in_homebrew_keg(executable_real_path) {
        return UpdateChannel::Brew;
    }
    if executable_real_path
        .split(['/', '\\'])
        .any(|seg| seg == "node_modules")
    {
        return UpdateChannel::Npm(NpmChannelReason::NodeModules);
    }
    if under_brew_prefix(executable_real_path) {
        return UpdateChannel::Brew;
    }
    if file_head.unwrap_or("").starts_with("#!") {
        return UpdateChannel::Npm(NpmChannelReason::Script);
    }
    UpdateChannel::SelfManaged
}

/// The pid a lock file holds, read as `Number` reads it: a whole number above zero.
fn lock_holder(contents: Option<&str>) -> Option<u32> {
    let pid = agent_shim_core::numbers::js_number(contents?.trim())?;
    (pid.fract() == 0.0 && pid > 0.0 && pid <= f64::from(u32::MAX)).then_some(pid as u32)
}

/// Exclusive `update.lock` guard releasing the lock file idempotently on release or drop.
pub struct UpdateLockGuard<'a> {
    fs: &'a dyn UpdateFsPort,
    lock_path: String,
    released: bool,
}

impl UpdateLockGuard<'_> {
    /// Unlinks `update.lock` idempotently.
    pub fn release(mut self) {
        if !self.released {
            self.released = true;
            let _ = self.fs.unlink(&self.lock_path);
        }
    }
}

impl Drop for UpdateLockGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            let _ = self.fs.unlink(&self.lock_path);
        }
    }
}

/// Takes `update.lock` atomically, reaping stale/corrupt locks left by dead PIDs
/// (`acquireUpdateLock`).
///
/// # Errors
///
/// Returns [`UpdateError::Conflict`] if a live update holds the lock or races during stale cleanup.
pub fn acquire_update_lock<'a>(
    fs: &'a dyn UpdateFsPort,
    is_process_alive: &dyn Fn(u32) -> bool,
    pid: u32,
    lock_path: &str,
) -> Result<UpdateLockGuard<'a>, UpdateError> {
    let payload = format!("{pid}\n");
    if fs
        .write_file_exclusive(lock_path, &payload)
        .map_err(UpdateError::Io)?
    {
        return Ok(UpdateLockGuard {
            fs,
            lock_path: lock_path.to_owned(),
            released: false,
        });
    }

    let existing = fs.read_file_utf8(lock_path).map_err(UpdateError::Io)?;
    if let Some(holder) = lock_holder(existing.as_deref())
        && holder != pid
        && is_process_alive(holder)
    {
        return Err(UpdateError::Conflict(format!(
            "another agent-shim update (pid {holder}) is already running"
        )));
    }

    fs.unlink(lock_path).map_err(UpdateError::Io)?;
    if !fs
        .write_file_exclusive(lock_path, &payload)
        .map_err(UpdateError::Io)?
    {
        return Err(UpdateError::Conflict(
            "another agent-shim update took the lock while it was being replaced".to_owned(),
        ));
    }

    Ok(UpdateLockGuard {
        fs,
        lock_path: lock_path.to_owned(),
        released: false,
    })
}

fn expected_sha256(sidecar: &str) -> Option<&str> {
    sidecar.split_whitespace().next().filter(|s| !s.is_empty())
}

struct TempDirCleanup<'a> {
    fs: &'a dyn UpdateFsPort,
    dir: String,
}

impl Drop for TempDirCleanup<'_> {
    fn drop(&mut self) {
        let _ = self.fs.rm_recursive(&self.dir);
    }
}

async fn must_download(http: &dyn UpdateHttpPort, url: &str) -> Result<Vec<u8>, UpdateError> {
    http.download(url)
        .await
        .map_err(|err| UpdateError::Download(format!("could not download {url}: {err}")))
}

async fn download_and_install(
    ports: &UpdatePorts<'_>,
    asset: &str,
    target: &str,
    pid: u32,
) -> Result<(), UpdateError> {
    let temp_dir = ports.fs.mkdtemp().map_err(UpdateError::Io)?;
    let _dir_cleanup = TempDirCleanup {
        fs: ports.fs,
        dir: temp_dir.clone(),
    };

    let asset_url = format!("{DOWNLOAD_BASE_URL}/{asset}");
    let sha_url = format!("{asset_url}.sha256");
    let asset_bytes = must_download(ports.http, &asset_url).await?;
    let sha_bytes = must_download(ports.http, &sha_url).await?;
    let sha_text = String::from_utf8_lossy(&sha_bytes).into_owned();

    let staged_asset = Path::new(&temp_dir).join(asset);
    let staged_sha = Path::new(&temp_dir).join(format!("{asset}.sha256"));
    let staged_asset_str = staged_asset.to_string_lossy().into_owned();
    let staged_sha_str = staged_sha.to_string_lossy().into_owned();

    ports
        .fs
        .write_file_bytes(&staged_asset_str, &asset_bytes)
        .map_err(UpdateError::Io)?;
    ports
        .fs
        .write_file_utf8(&staged_sha_str, &sha_text)
        .map_err(UpdateError::Io)?;

    // Re-read from temp storage so the exact verified bytes are what rename promotes.
    let downloaded = ports
        .fs
        .read_file_bytes(&staged_asset_str)
        .map_err(UpdateError::Io)?
        .ok_or_else(|| {
            UpdateError::Download(format!(
                "the downloaded files for {asset} are missing from {temp_dir}"
            ))
        })?;
    let sidecar = ports
        .fs
        .read_file_utf8(&staged_sha_str)
        .map_err(UpdateError::Io)?
        .ok_or_else(|| {
            UpdateError::Download(format!(
                "the downloaded files for {asset} are missing from {temp_dir}"
            ))
        })?;

    let expected = expected_sha256(&sidecar);
    let actual = hex(&sha256(&downloaded));
    if expected != Some(actual.as_str()) {
        return Err(UpdateError::Download(format!(
            "checksum mismatch for {asset} (expected {}, got {actual})",
            expected.unwrap_or("(none)")
        )));
    }

    let target_path = Path::new(target);
    let target_parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let target_name = target_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agent-shim".to_owned());
    let temp_binary = target_parent
        .join(format!(".{target_name}.{pid}.{}.tmp", random_uuid_v4()))
        .to_string_lossy()
        .into_owned();

    ports
        .fs
        .write_file_bytes(&temp_binary, &downloaded)
        .map_err(UpdateError::Io)?;
    if let Err(err) = ports
        .fs
        .chmod(&temp_binary, EXECUTABLE_MODE)
        .and_then(|()| ports.fs.rename(&temp_binary, target))
    {
        let _ = ports.fs.unlink(&temp_binary);
        return Err(UpdateError::Io(err));
    }
    Ok(())
}

/// Executes `agent-shim update`'s complete channel check, version resolution, lock, download,
/// SHA-256 verification, and same-filesystem atomic binary swap (`runSelfUpdate`).
///
/// # Errors
///
/// Returns [`UpdateError::Channel`], [`UpdateError::Conflict`], [`UpdateError::Download`], or
/// [`UpdateError::Io`].
pub async fn run_self_update(
    ports: &UpdatePorts<'_>,
    options: &SelfUpdateOptions,
) -> Result<UpdateReport, UpdateError> {
    let real_executable = ports
        .fs
        .realpath(&options.executable_path)
        .map_err(UpdateError::Io)?;
    let head = ports
        .fs
        .read_file_head(&real_executable, 2)
        .map_err(UpdateError::Io)?;
    let channel = detect_channel(
        &options.platform,
        &options.arch,
        &real_executable,
        head.as_deref(),
    );
    if let Some(refusal) = channel_refusal_message(channel) {
        return Err(UpdateError::Channel(refusal));
    }

    let asset = select_asset(&options.platform, &options.arch).ok_or_else(|| {
        UpdateError::Channel(format!(
            "no release binary exists for {} {}; install agent-shim through one of the documented channels instead (see docs/installation.md)",
            options.platform, options.arch
        ))
    })?;

    let effective_url = ports
        .http
        .effective_url(LATEST_RELEASE_URL)
        .await
        .map_err(|err| {
            UpdateError::Download(format!(
                "could not resolve the latest release from {LATEST_RELEASE_URL}: {err}"
            ))
        })?;
    let latest = release_tag_from_url(&effective_url).ok_or_else(|| {
        UpdateError::Download(format!(
            "could not read the latest release version from {effective_url}"
        ))
    })?;

    if compare_versions(&latest, &options.current_version).map_err(UpdateError::Download)?
        != Ordering::Greater
    {
        return Ok(UpdateReport {
            current: options.current_version.clone(),
            latest: options.current_version.clone(),
            action: UpdateAction::Current,
        });
    }

    if options.check_only {
        return Ok(UpdateReport {
            current: options.current_version.clone(),
            latest,
            action: UpdateAction::Available,
        });
    }

    let lock = acquire_update_lock(
        ports.fs,
        ports.is_process_alive,
        options.pid,
        &options.lock_path,
    )?;
    download_and_install(ports, asset, &real_executable, options.pid).await?;
    lock.release();

    Ok(UpdateReport {
        current: options.current_version.clone(),
        latest,
        action: UpdateAction::Updated,
    })
}
