//! Managing and identifying the optional `claude` command shim (`agent-shim shim enable|disable`)
//! and checking `PATH` resolution / shadowing.
//!
//! Pure over [`ShimFs`] and path strings so native binaries, doctor/check diagnostics, and tests
//! share the exact same ownership and safety checks without touching OS primitives directly.

use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_store::strip_unknown_keys_and_parse;
use crate::config_store::{ConfigStoreError, config_fault_of};
use crate::path_join::{dirname, resolve_absolute};
use crate::runtime_shapes::claude_shim_state_result;
use crate::sanitise::is_js_space;

/// Upper bound read from a candidate executable to detect a launcher wrapper script.
pub const SCRIPT_HEAD_BYTES: usize = 4096;

/// Mechanism used to install the `claude` shim beside `agent-shim`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimMethod {
    Hardlink,
    Copy,
}

impl ShimMethod {
    /// Wire string written into `claude-shim.json`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlink",
            Self::Copy => "copy",
        }
    }
}

/// Marker stored in `<home>/claude-shim.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeShimState {
    pub target_path: String,
    pub method: ShimMethod,
    pub installed_at_ms: f64,
}

impl ClaudeShimState {
    /// Serializes this marker to the strict JSON object expected by `claude-shim.json`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "targetPath": self.target_path,
            "method": self.method.as_str(),
            "installedAtMs": self.installed_at_ms,
        })
    }

    /// Parses and validates a `claude-shim.json` JSON value.
    ///
    /// # Errors
    ///
    /// Returns a human-readable schema error message if the JSON is not a valid shim state.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let validated = claude_shim_state_result(value).map_err(|issues| {
            issues
                .into_iter()
                .map(|issue| {
                    if issue.path.is_empty() {
                        issue.message
                    } else {
                        format!("{}: {}", issue.path.join("."), issue.message)
                    }
                })
                .collect::<Vec<_>>()
                .join("; ")
        })?;
        let obj = validated
            .as_object()
            .ok_or_else(|| "claude-shim.json must be an object".to_owned())?;
        let target_path = obj
            .get("targetPath")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing targetPath".to_owned())?
            .to_owned();
        let method = match obj.get("method").and_then(Value::as_str) {
            Some("hardlink") => ShimMethod::Hardlink,
            Some("copy") => ShimMethod::Copy,
            _ => return Err("invalid shim method".to_owned()),
        };
        let installed_at_ms = obj
            .get("installedAtMs")
            .and_then(Value::as_f64)
            .ok_or_else(|| "missing installedAtMs".to_owned())?;
        Ok(Self {
            target_path,
            method,
            installed_at_ms,
        })
    }
}

/// Errors produced by [`enable_claude_shim`], [`disable_claude_shim`], or [`resolve_claude_target_path`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeShimError {
    ForeignClaudeEntry { path: PathBuf, action: &'static str },
    UnsupportedShimSource { path: PathBuf },
    InvalidState(String),
    Io(String),
}

impl fmt::Display for ClaudeShimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignClaudeEntry { path, action } => write!(
                f,
                "{} already exists and does not look like something agent-shim created. Refusing to {} it automatically — inspect it yourself, or pass --force if you're sure.",
                path.display(),
                if *action == "enable" {
                    "overwrite"
                } else {
                    "remove"
                }
            ),
            Self::UnsupportedShimSource { path } => write!(
                f,
                "Cannot create a working `claude` command from {} on Windows: an npm install puts a script on PATH and keeps agent-shim.exe inside node_modules, where a `claude.exe` would not be found. Install agent-shim via Scoop instead (see README), which puts agent-shim.exe on PATH.",
                path.display()
            ),
            Self::InvalidState(msg) | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ClaudeShimError {}

/// Hardlink creation failure mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShimLinkError {
    CrossDevice,
    Other(String),
}

/// Result of [`enable_claude_shim`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableShimAction {
    Enabled,
    Reenabled,
}

/// Outcome returned by [`enable_claude_shim`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnableShimResult {
    pub action: EnableShimAction,
    pub target_path: PathBuf,
    pub method: ShimMethod,
}

/// Result of [`disable_claude_shim`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisableShimAction {
    Disabled,
    NotEnabled,
}

/// Outcome returned by [`disable_claude_shim`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisableShimResult {
    pub action: DisableShimAction,
    pub target_path: PathBuf,
}

/// Pure filesystem abstraction required by the `claude` shim manager and ownership checks.
pub trait ShimFs {
    /// Returns `Ok(true)` if an entry (including a symlink) exists at `path` (`lstat`).
    ///
    /// # Errors
    ///
    /// Returns an error description on non-ENOENT filesystem failures.
    fn lstat_exists(&self, path: &Path) -> Result<bool, String>;

    /// Returns `Some((dev, ino))` via `lstat` (not following symlinks), or `None` if absent.
    fn lstat_file_id(&self, path: &Path) -> Option<(u64, u64)>;

    /// Returns `Some((dev, ino))` via `stat` (following symlinks), or `None` if absent.
    fn stat_file_id(&self, path: &Path) -> Option<(u64, u64)>;

    /// Resolves `path` through symlinks (`realpathSync`).
    ///
    /// # Errors
    ///
    /// Returns an error if `path` cannot be resolved.
    fn realpath(&self, path: &Path) -> Result<PathBuf, String>;

    /// Reads up to `max_bytes` from `path`. Returns `Ok(None)` for ENOENT/EISDIR/EACCES/unreadable
    /// local file faults matching `fileFaultCodeOf`.
    ///
    /// # Errors
    ///
    /// Returns an error message only on unexpected transient I/O errors.
    fn read_prefix_bytes(&self, path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String>;

    /// Reads UTF-8 file text (`Ok(None)` when absent).
    ///
    /// # Errors
    ///
    /// Returns an error description when an existing file cannot be read.
    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String>;

    /// Writes `contents` atomically to `path`.
    ///
    /// # Errors
    ///
    /// Returns an error description when writing fails.
    fn write_file_atomic(&self, path: &Path, contents: &str) -> Result<(), String>;

    /// Ensures `dir` and all parent directories exist.
    ///
    /// # Errors
    ///
    /// Returns an error description when directory creation fails.
    fn mkdir_p(&self, dir: &Path) -> Result<(), String>;

    /// Creates a hard link at `dst` pointing to `src`.
    ///
    /// # Errors
    ///
    /// Returns [`ShimLinkError::CrossDevice`] on `EXDEV` so callers can fall back to copying.
    fn hard_link(&self, src: &Path, dst: &Path) -> Result<(), ShimLinkError>;

    /// Copies file `src` to `dst`.
    ///
    /// # Errors
    ///
    /// Returns an error description when copying fails.
    fn copy_file(&self, src: &Path, dst: &Path) -> Result<(), String>;

    /// Marks `path` executable (`0o755` on POSIX).
    ///
    /// # Errors
    ///
    /// Returns an error description when updating permissions fails.
    fn set_executable(&self, path: &Path) -> Result<(), String>;

    /// Removes `path` recursively if present (`rmSync(..., { recursive: true, force: true })`).
    ///
    /// # Errors
    ///
    /// Returns an error description when removal fails.
    fn remove_entry(&self, path: &Path) -> Result<(), String>;
}

/// Filename a command shim takes alongside `own_exec` (`<base>.exe` when `.exe` / Windows, else `<base>`).
#[must_use]
pub fn command_filename(own_exec: &str, base: &str, is_windows: bool) -> String {
    if is_windows || own_exec.to_ascii_lowercase().ends_with(".exe") {
        format!("{base}.exe")
    } else {
        base.to_owned()
    }
}

/// Whether a `claude.exe` beside `own_exec` can be linked and then found on Windows: it must be an executable, and not one inside `node_modules`, where an npm install keeps the binary while `PATH` holds only a script that runs it.
fn links_from(own_exec: &str) -> bool {
    own_exec.to_ascii_lowercase().ends_with(".exe")
        && !own_exec
            .split(['/', '\\'])
            .any(|segment| segment == "node_modules")
}

/// Filename of the `claude` shim corresponding to `own_exec` (`claude.exe` or `claude`).
#[must_use]
pub fn claude_target_filename(own_exec: &str, is_windows: bool) -> String {
    command_filename(own_exec, "claude", is_windows)
}

/// Returns `true` when `invoked_name` selects the `claude` launcher mode (`claude` or `claude.exe`,
/// ASCII case-insensitive for Windows executables).
#[must_use]
pub fn is_invoked_as_claude(invoked_name: &str) -> bool {
    invoked_name == "claude" || invoked_name.eq_ignore_ascii_case("claude.exe")
}

fn is_regex_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let mut start = 0usize;
    while let Some(offset) = haystack[start..].find(word) {
        let idx = start + offset;
        let before_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_regex_word_char(c));
        let end = idx + word.len();
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_regex_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Returns `true` when `head` begins like an interpreter script naming `agent-shim` or `claude-use` and executing `run`.
#[must_use]
pub fn is_launcher_script(head: &[u8]) -> bool {
    let slice = &head[..head.len().min(SCRIPT_HEAD_BYTES)];
    let text = String::from_utf8_lossy(slice);
    if !text.starts_with("#!") {
        return false;
    }
    if !(contains_word(&text, "agent-shim") || contains_word(&text, "claude-use")) {
        return false;
    }
    text.split('\n').any(|line| {
        let trimmed = line.trim_start_matches(is_js_space);
        let Some(after_exec) = trimmed.strip_prefix("exec") else {
            return false;
        };
        let Some(first_after) = after_exec.chars().next() else {
            return false;
        };
        if !is_js_space(first_after) {
            return false;
        }
        let cmd = &after_exec[first_after.len_utf8()..];
        let before_comment = cmd.split('#').next().unwrap_or(cmd);
        contains_word(before_comment, "run")
    })
}

/// Whether two absolute paths name one place, by their text alone.
fn same_path(left: &Path, right: &Path) -> bool {
    same_path_on(
        &left.to_string_lossy(),
        &right.to_string_lossy(),
        cfg!(windows),
    )
}

/// Windows takes either separator and ignores case, so a shim recorded as `claude.exe` is the `claude.EXE` a search by `PATHEXT` finds.
fn same_path_on(left: &str, right: &str, is_windows: bool) -> bool {
    let comparable = |path: &str| {
        if is_windows {
            resolve_absolute(&path.replace('\\', "/")).to_lowercase()
        } else {
            resolve_absolute(path)
        }
    };
    comparable(left) == comparable(right)
}

/// Checks whether a `claude` candidate on `PATH` is actually this tool (`claude-shim.json` target,
/// same inode via `stat`, or a wrapper script execing `agent-shim run`).
#[must_use]
pub fn is_own_binary(
    fs: &dyn ShimFs,
    candidate: &Path,
    own_source: &Path,
    recorded_target: Option<&Path>,
) -> bool {
    if recorded_target.is_some_and(|target| same_path(candidate, target)) {
        return true;
    }
    if let (Some(own_id), Some(cand_id)) = (fs.stat_file_id(own_source), fs.stat_file_id(candidate))
        && own_id.1 != 0
        && cand_id.1 != 0
        && own_id == cand_id
    {
        return true;
    }
    if let Ok(Some(bytes)) = fs.read_prefix_bytes(candidate, SCRIPT_HEAD_BYTES) {
        return is_launcher_script(&bytes);
    }
    false
}

/// Reads and parses `claude-shim.json`, returning `Ok(None)` when absent or malformed/invalid.
#[must_use]
pub fn read_claude_shim_state(fs: &dyn ShimFs, shim_file: &Path) -> Option<ClaudeShimState> {
    let raw = fs.read_file_utf8(shim_file).ok()??;
    let val: Value = serde_json::from_str(&raw).ok()?;
    // A key a newer release added is dropped, so the target it records is still honoured.
    let (val, _) = strip_unknown_keys_and_parse(&val, &claude_shim_state_result).ok()?;
    ClaudeShimState::from_json(&val).ok()
}

/// Computes where `shim enable` places the `claude` binary, enforcing Windows `.exe` constraints.
///
/// # Errors
///
/// Returns [`ClaudeShimError::UnsupportedShimSource`] on Windows when `own_exec` does not end
/// with `.exe`.
pub fn resolve_claude_target_path(
    own_exec: &str,
    explicit_dir: Option<&str>,
    is_windows: bool,
) -> Result<PathBuf, ClaudeShimError> {
    if is_windows && !links_from(own_exec) {
        return Err(ClaudeShimError::UnsupportedShimSource {
            path: PathBuf::from(own_exec),
        });
    }
    let filename = claude_target_filename(own_exec, is_windows);
    let base_dir = match explicit_dir {
        Some(dir) => dir.to_owned(),
        None => dirname_any(own_exec),
    };
    Ok(join_any_path(&base_dir, &filename))
}

fn dirname_any(p: &str) -> String {
    if p.contains('\\') && !p.starts_with('/') {
        let trimmed = p.trim_end_matches(['\\', '/']);
        if let Some(pos) = trimmed.rfind(['\\', '/']) {
            if pos == 0 {
                return trimmed[..1].to_owned();
            }
            return trimmed[..pos].to_owned();
        }
        return ".".to_owned();
    }
    dirname(p)
}

fn join_any_path(dir: &str, file: &str) -> PathBuf {
    if dir.contains('\\') && !dir.starts_with('/') {
        let trimmed = dir.trim_end_matches(['\\', '/']);
        PathBuf::from(format!("{trimmed}\\{file}"))
    } else {
        Path::new(dir).join(file)
    }
}

/// Creates or refreshes the `claude` shim next to `own_executable_path` (or inside `dir`).
///
/// # Errors
///
/// Returns [`ClaudeShimError`] when a foreign entry blocks placement (unless `force` is true),
/// on Windows with a non-`.exe` content source, or on underlying filesystem failure.
#[allow(clippy::too_many_arguments)]
pub fn enable_claude_shim(
    fs: &dyn ShimFs,
    shim_file: &Path,
    own_executable_path: &str,
    content_source_path: &str,
    is_windows: bool,
    dir: Option<&str>,
    force: bool,
    now_ms: f64,
) -> Result<EnableShimResult, ClaudeShimError> {
    let real_content = fs
        .realpath(Path::new(content_source_path))
        .map_err(ClaudeShimError::Io)?;
    let real_content_str = real_content.to_string_lossy();
    if is_windows && !real_content_str.to_ascii_lowercase().ends_with(".exe") {
        return Err(ClaudeShimError::UnsupportedShimSource {
            path: real_content.clone(),
        });
    }

    if is_windows && !links_from(own_executable_path) {
        return Err(ClaudeShimError::UnsupportedShimSource {
            path: PathBuf::from(own_executable_path),
        });
    }

    let filename = claude_target_filename(own_executable_path, is_windows);
    let target_dir = match dir {
        Some(d) => d.to_owned(),
        None => dirname_any(own_executable_path),
    };
    let target_path = join_any_path(&target_dir, &filename);
    if let Some(parent) = target_path.parent() {
        fs.mkdir_p(parent).map_err(ClaudeShimError::Io)?;
    }

    let existing = fs.lstat_exists(&target_path).map_err(ClaudeShimError::Io)?;
    if existing {
        let existing_id = fs.lstat_file_id(&target_path);
        let own_id = fs.stat_file_id(&real_content);
        let state = read_claude_shim_state(fs, shim_file);
        let same_inode = matches!((existing_id, own_id), (Some(e), Some(o)) if e == o);
        let marker_matches = state
            .as_ref()
            .is_some_and(|s| same_path(Path::new(&s.target_path), &target_path));
        if !same_inode && !marker_matches && !force {
            return Err(ClaudeShimError::ForeignClaudeEntry {
                path: target_path,
                action: "enable",
            });
        }
        fs.remove_entry(&target_path).map_err(ClaudeShimError::Io)?;
    }

    let method = match fs.hard_link(&real_content, &target_path) {
        Ok(()) => ShimMethod::Hardlink,
        Err(ShimLinkError::CrossDevice) => {
            fs.copy_file(&real_content, &target_path)
                .map_err(ClaudeShimError::Io)?;
            fs.set_executable(&target_path)
                .map_err(ClaudeShimError::Io)?;
            ShimMethod::Copy
        }
        Err(ShimLinkError::Other(msg)) => return Err(ClaudeShimError::Io(msg)),
    };

    let state = ClaudeShimState {
        target_path: target_path.to_string_lossy().into_owned(),
        method,
        installed_at_ms: now_ms,
    };
    let serialized = format!("{}\n", crate::config_store::json_pretty(&state.to_json()));
    if let Some(parent) = shim_file.parent() {
        fs.mkdir_p(parent).map_err(ClaudeShimError::Io)?;
    }
    fs.write_file_atomic(shim_file, &serialized)
        .map_err(ClaudeShimError::Io)?;

    Ok(EnableShimResult {
        action: if existing {
            EnableShimAction::Reenabled
        } else {
            EnableShimAction::Enabled
        },
        target_path,
        method,
    })
}

/// Removes an installed `claude` shim after verifying ownership (unless `force` is true).
///
/// # Errors
///
/// Returns [`ClaudeShimError`] when a foreign entry exists at the target path or on I/O failure.
pub fn disable_claude_shim(
    fs: &dyn ShimFs,
    shim_file: &Path,
    own_executable_path: &str,
    content_source_path: &str,
    is_windows: bool,
    dir: Option<&str>,
    force: bool,
) -> Result<DisableShimResult, ClaudeShimError> {
    let real_content = fs
        .realpath(Path::new(content_source_path))
        .map_err(ClaudeShimError::Io)?;
    let state = read_claude_shim_state(fs, shim_file);
    let target_path = match dir {
        Some(d) => join_any_path(d, &claude_target_filename(own_executable_path, is_windows)),
        None => state.as_ref().map_or_else(
            || {
                let target_dir = dirname_any(own_executable_path);
                join_any_path(
                    &target_dir,
                    &claude_target_filename(own_executable_path, is_windows),
                )
            },
            |s| PathBuf::from(&s.target_path),
        ),
    };

    if !fs.lstat_exists(&target_path).map_err(ClaudeShimError::Io)? {
        if state.is_some() {
            fs.remove_entry(shim_file).map_err(ClaudeShimError::Io)?;
        }
        return Ok(DisableShimResult {
            action: DisableShimAction::NotEnabled,
            target_path,
        });
    }

    let existing_id = fs.lstat_file_id(&target_path);
    let own_id = fs.stat_file_id(&real_content);
    let same_inode = matches!((existing_id, own_id), (Some(e), Some(o)) if e == o);
    let marker_matches = state
        .as_ref()
        .is_some_and(|s| same_path(Path::new(&s.target_path), &target_path));
    if !same_inode && !marker_matches && !force {
        return Err(ClaudeShimError::ForeignClaudeEntry {
            path: target_path,
            action: "disable",
        });
    }

    fs.remove_entry(&target_path).map_err(ClaudeShimError::Io)?;
    fs.remove_entry(shim_file).map_err(ClaudeShimError::Io)?;
    Ok(DisableShimResult {
        action: DisableShimAction::Disabled,
        target_path,
    })
}

/// Resolution status of a bare command (`agent-shim` or `claude`) on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathShadowStatus {
    Ok,
    NotOnPath,
    Shadowed { by: String },
}

/// Determines whether `target_filename` inside `target_dir` is shadowed on `path_dirs`.
#[must_use]
pub fn find_path_shadow(
    path_dirs: &[PathBuf],
    target_dir: &Path,
    target_filename: &str,
    find_executable_in_dir: &dyn Fn(&Path, &str) -> Option<PathBuf>,
) -> PathShadowStatus {
    for dir in path_dirs {
        if let Some(found) = find_executable_in_dir(dir, target_filename) {
            if same_path(dir, target_dir) {
                return PathShadowStatus::Ok;
            }
            return PathShadowStatus::Shadowed {
                by: found.to_string_lossy().into_owned(),
            };
        }
    }
    if path_dirs.iter().any(|dir| same_path(dir, target_dir)) {
        PathShadowStatus::Ok
    } else {
        PathShadowStatus::NotOnPath
    }
}

/// Callback resolving a shadowed PATH executable to an underlying dispatcher target.
pub type DispatcherResolver<'a> = &'a dyn Fn(&Path) -> Option<PathBuf>;

/// Collapses a `Shadowed` status to `Ok` if symlinks/dispatchers still reach `own_executable_path`.
#[must_use]
pub fn refine_path_shadow(
    status: PathShadowStatus,
    own_executable_path: &Path,
    realpath_or_self: &dyn Fn(&Path) -> PathBuf,
    resolve_dispatcher: Option<DispatcherResolver<'_>>,
) -> PathShadowStatus {
    let PathShadowStatus::Shadowed { ref by } = status else {
        return status;
    };
    let by_path = Path::new(by);
    let dispatched = resolve_dispatcher
        .and_then(|resolver| resolver(by_path))
        .unwrap_or_else(|| by_path.to_path_buf());
    if realpath_or_self(&dispatched) == realpath_or_self(own_executable_path) {
        PathShadowStatus::Ok
    } else {
        status
    }
}

/// Formats a [`ConfigStoreError`] to a short diagnostic string for unreadable marker reads.
#[must_use]
pub fn shim_read_fault_note(err: &ConfigStoreError) -> String {
    config_fault_of(err)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::*;

    struct FakeShimFs {
        files: RefCell<BTreeMap<PathBuf, Vec<u8>>>,
        ids: RefCell<BTreeMap<PathBuf, (u64, u64)>>,
        realpaths: RefCell<BTreeMap<PathBuf, PathBuf>>,
        next_ino: Cell<u64>,
        force_exdev: Cell<bool>,
    }

    impl Default for FakeShimFs {
        fn default() -> Self {
            Self {
                files: RefCell::new(BTreeMap::new()),
                ids: RefCell::new(BTreeMap::new()),
                realpaths: RefCell::new(BTreeMap::new()),
                next_ino: Cell::new(100),
                force_exdev: Cell::new(false),
            }
        }
    }

    impl FakeShimFs {
        fn alloc_id(&self) -> (u64, u64) {
            let ino = self.next_ino.get();
            self.next_ino.set(ino + 1);
            (1, ino)
        }

        fn put_file(&self, path: &str, bytes: &[u8]) {
            let p = PathBuf::from(path);
            self.files.borrow_mut().insert(p.clone(), bytes.to_vec());
            let id = self.alloc_id();
            self.ids.borrow_mut().insert(p, id);
        }
    }

    impl ShimFs for FakeShimFs {
        fn lstat_exists(&self, path: &Path) -> Result<bool, String> {
            Ok(self.files.borrow().contains_key(path) || self.ids.borrow().contains_key(path))
        }

        fn lstat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
            self.ids.borrow().get(path).copied()
        }

        fn stat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
            let target = self
                .realpaths
                .borrow()
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_path_buf());
            self.ids.borrow().get(&target).copied()
        }

        fn realpath(&self, path: &Path) -> Result<PathBuf, String> {
            Ok(self
                .realpaths
                .borrow()
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_path_buf()))
        }

        fn read_prefix_bytes(
            &self,
            path: &Path,
            max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, String> {
            let resolved = self
                .realpaths
                .borrow()
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_path_buf());
            Ok(self
                .files
                .borrow()
                .get(&resolved)
                .map(|b| b[..b.len().min(max_bytes)].to_vec()))
        }

        fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
            Ok(self
                .files
                .borrow()
                .get(path)
                .map(|b| String::from_utf8_lossy(b).into_owned()))
        }

        fn write_file_atomic(&self, path: &Path, contents: &str) -> Result<(), String> {
            self.files
                .borrow_mut()
                .insert(path.to_path_buf(), contents.as_bytes().to_vec());
            let id = self.alloc_id();
            self.ids.borrow_mut().insert(path.to_path_buf(), id);
            Ok(())
        }

        fn mkdir_p(&self, _dir: &Path) -> Result<(), String> {
            Ok(())
        }

        fn hard_link(&self, src: &Path, dst: &Path) -> Result<(), ShimLinkError> {
            if self.force_exdev.get() {
                return Err(ShimLinkError::CrossDevice);
            }
            let bytes = self
                .files
                .borrow()
                .get(src)
                .cloned()
                .ok_or_else(|| ShimLinkError::Other("missing src".to_owned()))?;
            let id = self
                .ids
                .borrow()
                .get(src)
                .copied()
                .ok_or_else(|| ShimLinkError::Other("missing id".to_owned()))?;
            self.files.borrow_mut().insert(dst.to_path_buf(), bytes);
            self.ids.borrow_mut().insert(dst.to_path_buf(), id);
            Ok(())
        }

        fn copy_file(&self, src: &Path, dst: &Path) -> Result<(), String> {
            let bytes = self
                .files
                .borrow()
                .get(src)
                .cloned()
                .ok_or_else(|| "missing src".to_owned())?;
            self.files.borrow_mut().insert(dst.to_path_buf(), bytes);
            let id = self.alloc_id();
            self.ids.borrow_mut().insert(dst.to_path_buf(), id);
            Ok(())
        }

        fn set_executable(&self, _path: &Path) -> Result<(), String> {
            Ok(())
        }

        fn remove_entry(&self, path: &Path) -> Result<(), String> {
            self.files.borrow_mut().remove(path);
            self.ids.borrow_mut().remove(path);
            Ok(())
        }
    }

    #[test]
    fn filenames_and_invocation_names() {
        assert_eq!(claude_target_filename("/bin/agent-shim", false), "claude");
        assert_eq!(
            claude_target_filename("C:\\bin\\agent-shim.exe", true),
            "claude.exe"
        );
        assert_eq!(
            command_filename("C:\\bin\\agent-shim.exe", "agent-shim", true),
            "agent-shim.exe"
        );
        assert!(is_invoked_as_claude("claude"));
        assert!(is_invoked_as_claude("Claude.EXE"));
        assert!(!is_invoked_as_claude("agent-shim.exe"));
    }

    #[test]
    fn launcher_script_detection() {
        assert!(is_launcher_script(
            b"#!/bin/sh\nexec agent-shim run \"$@\"\n"
        ));
        assert!(is_launcher_script(
            b"#!/usr/bin/env bash\nbin=$(command -v claude-use)\nexec \"$bin\" run \"$@\"\n"
        ));
        assert!(!is_launcher_script(b"\x7fELFbinary"));
        assert!(!is_launcher_script(
            b"#!/bin/sh\n# exec agent-shim run\necho hi\n"
        ));
        assert!(!is_launcher_script(
            b"#!/bin/sh\nexec /usr/bin/claude \"$@\"\n"
        ));
    }

    #[test]
    fn enable_disable_exdev_fallback_and_own_binary_check() {
        let fs = FakeShimFs::default();
        let shim_file = Path::new("/state/claude-shim.json");
        fs.put_file("/bin/agent-shim", b"elf-v1");

        let res = enable_claude_shim(
            &fs,
            shim_file,
            "/bin/agent-shim",
            "/bin/agent-shim",
            false,
            None,
            false,
            1_000.0,
        )
        .expect("enable");
        assert_eq!(res.action, EnableShimAction::Enabled);
        assert_eq!(res.method, ShimMethod::Hardlink);
        assert_eq!(res.target_path, PathBuf::from("/bin/claude"));
        assert!(is_own_binary(
            &fs,
            Path::new("/bin/claude"),
            Path::new("/bin/agent-shim"),
            Some(Path::new("/bin/claude"))
        ));

        // Foreign file blocked unless forced
        fs.put_file("/other/claude", b"foreign");
        let err = enable_claude_shim(
            &fs,
            shim_file,
            "/bin/agent-shim",
            "/bin/agent-shim",
            false,
            Some("/other"),
            false,
            2_000.0,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ClaudeShimError::ForeignClaudeEntry {
                action: "enable",
                ..
            }
        ));

        // EXDEV falls back to copy and validates ClaudeShimState schema
        fs.force_exdev.set(true);
        let copied = enable_claude_shim(
            &fs,
            shim_file,
            "/bin/agent-shim",
            "/bin/agent-shim",
            false,
            Some("/other"),
            true,
            3_000.0,
        )
        .expect("forced exdev copy");
        assert_eq!(copied.action, EnableShimAction::Reenabled);
        assert_eq!(copied.method, ShimMethod::Copy);
        let state = read_claude_shim_state(&fs, shim_file).expect("state stored");
        assert!(claude_shim_state_result(&state.to_json()).is_ok());

        // Windows refuses where npm keeps the binary or puts only a script on PATH.
        for own in [
            "C:\\npm\\agent-shim.cmd",
            "C:\\npm\\node_modules\\@exadev\\agent-shim-win32-x64\\bin\\agent-shim.exe",
        ] {
            fs.put_file("/own/agent-shim.exe", b"pe");
            let refused = enable_claude_shim(
                &fs,
                shim_file,
                own,
                "/own/agent-shim.exe",
                true,
                None,
                false,
                4_000.0,
            )
            .unwrap_err();
            assert!(
                matches!(refused, ClaudeShimError::UnsupportedShimSource { .. }),
                "{own}"
            );
        }

        // Windows non-.exe refused
        let win_err = resolve_claude_target_path("/npm/cli.mjs", None, true).unwrap_err();
        assert!(matches!(
            win_err,
            ClaudeShimError::UnsupportedShimSource { .. }
        ));

        // Disable removes recorded shim
        let disabled = disable_claude_shim(
            &fs,
            shim_file,
            "/bin/agent-shim",
            "/bin/agent-shim",
            false,
            None,
            false,
        )
        .expect("disable");
        assert_eq!(disabled.action, DisableShimAction::Disabled);
        assert!(!fs.lstat_exists(Path::new("/other/claude")).unwrap());
    }

    #[test]
    fn windows_paths_are_one_place_whatever_their_case_and_separators() {
        for (left, right) in [
            (r"C:\shims\claude.EXE", r"C:\shims\claude.exe"),
            (r"C:\shims\", r"C:\shims"),
            ("C:/shims", r"c:\Shims"),
            (r"C:\apps\..\shims", r"C:\shims"),
        ] {
            assert!(same_path_on(left, right, true), "{left} {right}");
            assert!(!same_path_on(left, right, false), "{left} {right}");
        }
        assert!(!same_path_on(r"C:\shims", r"D:\shims", true));
        assert!(same_path_on("/own/bin/", "/own/bin", false));
        assert!(!same_path_on("/own/Bin", "/own/bin", false));
    }

    #[test]
    fn the_shim_goes_beside_the_program_on_path_and_links_the_real_executable() {
        let fs = FakeShimFs::default();
        let state = Path::new("/state/claude-shim.json");
        let forwarder = r"C:\scoop\shims\agent-shim.exe";
        let real = r"C:\scoop\apps\agent-shim\current\agent-shim.exe";
        fs.put_file(forwarder, b"forwarder");
        fs.put_file(real, b"real");

        let enabled = enable_claude_shim(&fs, state, forwarder, real, true, None, false, 1.0)
            .expect("enabled");
        let shim = Path::new(r"C:\scoop\shims\claude.exe");
        assert_eq!(enabled.target_path, shim);
        assert_eq!(fs.lstat_file_id(shim), fs.lstat_file_id(Path::new(real)));
        assert!(is_own_binary(&fs, shim, Path::new(real), None));

        // Without the record the shared contents still say whose it is.
        fs.remove_entry(state).expect("removed");
        let disabled =
            disable_claude_shim(&fs, state, forwarder, real, true, None, false).expect("disabled");
        assert_eq!(disabled.action, DisableShimAction::Disabled);
        assert!(!fs.lstat_exists(shim).expect("looked up"));
    }

    #[test]
    fn path_shadow_and_refinement() {
        let path_dirs = vec![PathBuf::from("/first/bin"), PathBuf::from("/own/bin")];
        let shadowed =
            find_path_shadow(&path_dirs, Path::new("/own/bin"), "claude", &|dir, name| {
                Some(dir.join(name))
            });
        assert_eq!(
            shadowed,
            PathShadowStatus::Shadowed {
                by: Path::new("/first/bin")
                    .join("claude")
                    .to_string_lossy()
                    .into_owned()
            }
        );

        let refined = refine_path_shadow(
            shadowed,
            Path::new("/own/bin/agent-shim"),
            &|p| {
                if p == Path::new("/first/bin/claude") {
                    PathBuf::from("/own/bin/agent-shim")
                } else {
                    p.to_path_buf()
                }
            },
            None,
        );
        assert_eq!(refined, PathShadowStatus::Ok);

        let not_on_path = find_path_shadow(
            &[PathBuf::from("/elsewhere")],
            Path::new("/own/bin"),
            "claude",
            &|_, _| None,
        );
        assert_eq!(not_on_path, PathShadowStatus::NotOnPath);
    }

    #[test]
    fn a_record_with_a_newer_key_still_names_the_installed_shim() {
        let fs = FakeShimFs::default();
        let file = Path::new("/layout/claude-shim.json");
        fs.files.borrow_mut().insert(
            file.to_path_buf(),
            br#"{"targetPath":"/bin/claude","method":"copy","installedAtMs":1,"later":true}"#
                .to_vec(),
        );
        let state = read_claude_shim_state(&fs, file).expect("the record is honoured");
        assert_eq!(state.target_path, "/bin/claude");
    }

    #[test]
    fn a_missing_setting_of_the_record_is_worded_by_the_type_it_should_have_had() {
        let issues =
            claude_shim_state_result(&serde_json::json!({})).expect_err("nothing is there");
        let worded: Vec<(String, String)> = issues
            .into_iter()
            .map(|issue| (issue.path.join("."), issue.message))
            .collect();
        for (path, message) in [
            (
                "targetPath",
                "Invalid input: expected string, received undefined",
            ),
            (
                "method",
                "Invalid option: expected one of \"hardlink\"|\"copy\"",
            ),
            (
                "installedAtMs",
                "Invalid input: expected number, received undefined",
            ),
        ] {
            assert!(
                worded.contains(&(path.to_owned(), message.to_owned())),
                "{worded:?}"
            );
        }
    }
}
