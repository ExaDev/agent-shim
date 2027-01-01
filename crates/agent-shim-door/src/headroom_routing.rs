//! Headroom routing: its settings, the unix socket and allowlist checks, the per-session warm-cache decision, and the hop over the socket with credential custody and pre-response reset replay.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
#[cfg(unix)]
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
#[cfg(unix)]
use http::HeaderMap;
use http::{HeaderName, HeaderValue};
#[cfg(unix)]
use http::{Method, Request, Uri};
#[cfg(unix)]
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};

use agent_shim_core::config_store::{
    ConfigFs, ConfigStoreError, IgnoredKeys, format_json_pretty, read_json_file,
    restore_ignored_text, write_text_file_atomic,
};
use agent_shim_core::numbers::json_number;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::runtime_shapes::routing_setting_result;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::usage::pick::PROMPT_CACHE_TTL_MS;
use agent_shim_core::usage::windows::UsageRecord;
#[cfg(unix)]
use agent_shim_net::error::NetError;
#[cfg(unix)]
use agent_shim_net::http_client::full_body;
use agent_shim_net::http_client::{empty_body, forwardable_headers};

use crate::custody::CredentialCustody;
use crate::lineage::{Lineage, lineage_of};
use crate::pipeline::RoutedResponseEvent;
use crate::request_scan::{CappedBody, read_capped_body};
#[cfg(unix)]
use crate::route::SERVED_MODEL_HEADER;
use crate::route::{
    CLIENT_SESSION_HEADER, HEADROOM_BASE_URL_HEADER, HOP_ID_HEADER, HOP_SECRET_HEADER,
    PROJECT_ID_HEADER, PROVIDER_HEADER, RoutedRequest, RoutedResponse, error_body,
    insert_header_str, parse_provider_path,
};
use crate::state::{DoorFs, FileFingerprint, is_transient_read_error};

/// Required directory mode (`0700`) for headroom's Unix socket directory.
pub const HEADROOM_SOCKET_DIR_MODE: u32 = 0o700;
/// Portable Unix `sockaddr_un.sun_path` NUL-terminated limit (`103` bytes on macOS/BSD).
pub const UNIX_SOCKET_PATH_MAX_BYTES: usize = 103;
/// Maximum request body size buffered across the headroom UDS hop (`32 MiB`).
pub const HEADROOM_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Consecutive prompt-cache misses through headroom before pinning the session direct.
const CONSECUTIVE_PREFIX_MISSES: u32 = 2;
/// Anthropic shortest prompt-cache TTL (`300_000 ms` = 5 minutes).
const SHORTEST_PROMPT_CACHE_TTL_MS: u64 = 300_000;
#[cfg(unix)]
const HOP_RESET_RETRIES: usize = 1;
const GROUP_OR_OTHER_BITS: u32 = 0o077;
const GROUP_OR_OTHER_WRITE_BITS: u32 = 0o022;
const STICKY_BIT: u32 = 0o1000;
const ROOT_UID: u32 = 0;
const MAX_SYMLINK_HOPS: usize = 40;
const HEADROOM_SOCKET_SUFFIX: &str = ".sock";
/// Where the socket goes when a path under the state root is too long for a unix socket address: a short fixed path. Only the socket moves, never the allowlist, which headroom refuses under a shared directory such as this.
const SHORT_SOCKET_PARENT: &str = "/tmp";
/// Starts the name of a short socket directory, before the digest of the directory it stands in for.
const SHORT_SOCKET_DIR_PREFIX: &str = "agent-shim-headroom-";
/// Hex digits of the digest in a short socket directory's name, enough that two state roots do not share one.
const SHORT_SOCKET_DIGEST_DIGITS: usize = 16;

/// Single headroom routing rule (`viaHeadroom` + optional `--now` force token).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoutingChoice {
    pub via_headroom: bool,
    pub force: Option<f64>,
}

impl RoutingChoice {
    fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "viaHeadroom" | "force"))
        {
            return None;
        }
        let via_headroom = obj.get("viaHeadroom")?.as_bool()?;
        let force = match obj.get("force") {
            Some(v) => Some(v.as_f64().filter(|n| n.is_finite())?),
            None => None,
        };
        Some(Self {
            via_headroom,
            force,
        })
    }

    /// The choice as the routing setting document writes it.
    #[must_use]
    pub fn to_json(self) -> Value {
        let mut obj = Map::new();
        obj.insert("viaHeadroom".to_owned(), Value::Bool(self.via_headroom));
        if let Some(force) = self.force.filter(|force| force.is_finite()) {
            obj.insert("force".to_owned(), json_number(force));
        }
        Value::Object(obj)
    }
}

/// Persisted live headroom routing settings (`RoutingSettingSchema` v1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoutingSetting {
    pub global: Option<RoutingChoice>,
    pub sessions: BTreeMap<String, RoutingChoice>,
}

/// Default empty routing setting (`{ schemaVersion: 1, sessions: {} }`).
#[must_use]
pub fn empty_routing_setting() -> RoutingSetting {
    RoutingSetting::default()
}

impl RoutingSetting {
    /// Strictly parses a `RoutingSetting` JSON value.
    #[must_use]
    pub fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "schemaVersion" | "global" | "sessions"))
        {
            return None;
        }
        if obj.get("schemaVersion")?.as_u64() != Some(1) {
            return None;
        }
        let global = match obj.get("global") {
            Some(g) => Some(RoutingChoice::from_json(g)?),
            None => None,
        };
        let sess_obj = obj.get("sessions")?.as_object()?;
        let mut sessions = BTreeMap::new();
        for (k, v) in sess_obj {
            sessions.insert(k.clone(), RoutingChoice::from_json(v)?);
        }
        Some(Self { global, sessions })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("schemaVersion".to_owned(), Value::from(1u64));
        if let Some(g) = self.global {
            obj.insert("global".to_owned(), g.to_json());
        }
        let mut sess = Map::new();
        for (k, v) in &self.sessions {
            sess.insert(k.clone(), v.to_json());
        }
        obj.insert("sessions".to_owned(), Value::Object(sess));
        Value::Object(obj)
    }
}

/// Target scope of a routing setting change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutingScope {
    Global,
    Session(String),
}

/// Reads and strictly validates `headroomRoutingFile` (`readRoutingSetting`).
///
/// # Errors
///
/// Returns an error string on I/O errors or schema-invalid contents.
pub fn read_routing_setting(fs: &dyn DoorFs, file: &Path) -> Result<RoutingSetting, String> {
    let Some(raw) = fs.read_file_utf8(file).map_err(|e| e.to_string())? else {
        return Ok(empty_routing_setting());
    };
    if raw.trim().is_empty() {
        return Err(format!("{} is empty", file.display()));
    }
    let val: Value = serde_json::from_str(&raw)
        .map_err(|err| format!("{}: invalid JSON ({err})", file.display()))?;
    RoutingSetting::from_json(&val).ok_or_else(|| {
        format!(
            "{} is not a valid routing setting (schemaVersion 1)",
            file.display()
        )
    })
}

/// The routing setting document as the configuration store reads it, with the settings a newer release put in it: no file is the empty setting, and a file that is not JSON or not a routing setting is refused in the store's words.
///
/// # Errors
///
/// Returns the store's refusal for a file that cannot be read or is not valid.
pub fn read_routing_document(
    fs: &dyn ConfigFs,
    file: &Path,
) -> Result<(Value, Vec<IgnoredKeys>), ConfigStoreError> {
    Ok(
        read_json_file(fs, file, &routing_setting_result)?.map_or_else(
            || (RoutingSetting::default().to_json(), Vec::new()),
            |outcome| (in_schema_order(&outcome.value), outcome.ignored),
        ),
    )
}

/// `document` with its keys in the order the schema declares them, which is the order agent-shim 18's parse hands them back in whatever order the file wrote them.
fn in_schema_order(document: &Value) -> Value {
    let mut ordered = Map::new();
    for key in ["schemaVersion", "global", "sessions"] {
        if let Some(member) = document.get(key) {
            ordered.insert(key.to_owned(), member.clone());
        }
    }
    Value::Object(ordered)
}

/// `document` with one change applied, in the order the document keeps its keys: an existing key is replaced where it stands and a new one goes last (`withRoutingChoice`).
#[must_use]
pub fn with_routing_choice_document(
    document: &Value,
    scope: &RoutingScope,
    via_headroom: bool,
    immediately: bool,
    now_ms: f64,
) -> Value {
    let choice = RoutingChoice {
        via_headroom,
        force: immediately.then_some(now_ms),
    }
    .to_json();
    let mut next = document.clone();
    let Some(members) = next.as_object_mut() else {
        return next;
    };
    match scope {
        RoutingScope::Global => {
            members.insert("global".to_owned(), choice);
        }
        RoutingScope::Session(id) => {
            let mut sessions = members
                .get("sessions")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            sessions.insert(id.clone(), choice);
            members.insert("sessions".to_owned(), Value::Object(sessions));
        }
    }
    next
}

/// Atomically writes the routing setting `document` to `file` through the configuration store, putting back the settings a newer release had there (`writeRoutingSetting`).
///
/// # Errors
///
/// Returns the store's refusal when the directory or the file cannot be written.
pub fn write_routing_document(
    fs: &dyn ConfigFs,
    file: &Path,
    document: &Value,
    ignored: &[IgnoredKeys],
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let text = format_json_pretty(document);
    let text = if ignored.is_empty() {
        text
    } else {
        restore_ignored_text(&text, ignored).map_or(text, |restored| {
            format!("{}\n", restored.trim_end_matches('\n'))
        })
    };
    write_text_file_atomic(fs, file, &text, pid, token)
}

/// Produces an updated [`RoutingSetting`] applying `change` to `scope` (`withRoutingChoice`).
#[must_use]
pub fn with_routing_choice(
    setting: &RoutingSetting,
    scope: &RoutingScope,
    via_headroom: bool,
    immediately: bool,
    now_ms: f64,
) -> RoutingSetting {
    let choice = RoutingChoice {
        via_headroom,
        force: immediately.then_some(now_ms),
    };
    let mut next = setting.clone();
    match scope {
        RoutingScope::Global => next.global = Some(choice),
        RoutingScope::Session(id) => {
            next.sessions.insert(id.clone(), choice);
        }
    }
    next
}

/// Resolves the [`RoutingChoice`] governing `session_id`: session entry first, then `global`.
#[must_use]
pub fn choice_for(setting: &RoutingSetting, session_id: Option<&str>) -> Option<RoutingChoice> {
    session_id
        .and_then(|id| setting.sessions.get(id).copied())
        .or(setting.global)
}

/// Whether any global or per-session rule currently enables headroom (`asksForHeadroom`).
#[must_use]
pub fn asks_for_headroom(setting: &RoutingSetting) -> bool {
    setting.global.is_some_and(|g| g.via_headroom)
        || setting.sessions.values().any(|c| c.via_headroom)
}

struct CachedSetting {
    fingerprint: Option<FileFingerprint>,
    setting: RoutingSetting,
}

/// Stat-cached reader re-parsing `headroomRoutingFile` only when `(mtime_ms, size_bytes)` changes
/// (`createRoutingSettingReader`).
pub struct RoutingSettingReader {
    fs: Arc<dyn DoorFs>,
    file: PathBuf,
    cache: Mutex<CachedSetting>,
}

impl std::fmt::Debug for RoutingSettingReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingSettingReader")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

impl RoutingSettingReader {
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, file: PathBuf) -> Self {
        Self {
            fs,
            file,
            cache: Mutex::new(CachedSetting {
                fingerprint: None,
                setting: empty_routing_setting(),
            }),
        }
    }

    /// Reads the current setting, re-using the previous value cleanly on transient I/O errors.
    ///
    /// # Errors
    ///
    /// Returns a validation error if the file exists with invalid JSON/schema.
    pub fn read(&self) -> Result<RoutingSetting, String> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|_| "routing setting reader lock poisoned".to_owned())?;
        let fp = match self.fs.lstat_fingerprint(&self.file) {
            Ok(Some(fp)) => fp,
            Ok(None) => {
                guard.fingerprint = None;
                guard.setting = empty_routing_setting();
                return Ok(guard.setting.clone());
            }
            Err(err) if is_transient_read_error(&err) => {
                return Ok(guard.setting.clone());
            }
            Err(_) => {
                guard.fingerprint = None;
                guard.setting = empty_routing_setting();
                return Ok(guard.setting.clone());
            }
        };
        if guard.fingerprint == Some(fp) {
            return Ok(guard.setting.clone());
        }
        match read_routing_setting(self.fs.as_ref(), &self.file) {
            Ok(setting) => {
                guard.fingerprint = Some(fp);
                guard.setting = setting.clone();
                Ok(setting)
            }
            Err(_) => {
                // Re-try on transient file read failures vs fail loudly on corrupt schema.
                match self.fs.read_file_utf8(&self.file) {
                    Err(e) if is_transient_read_error(&e) => Ok(guard.setting.clone()),
                    _ => read_routing_setting(self.fs.as_ref(), &self.file),
                }
            }
        }
    }
}

/// Entry kind observed without following symlinks (`SocketPathStat.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketKind {
    Dir,
    File,
    Socket,
    Symlink,
    Other,
}

impl SocketKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Dir => "directory",
            Self::File => "file",
            Self::Socket => "socket",
            Self::Symlink | Self::Other => "other",
        }
    }
}

/// Non-following stat metadata needed to authenticate headroom's Unix socket and allowlist path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketPathStat {
    pub kind: SocketKind,
    pub uid: u32,
    pub mode: u32,
}

/// Platform and filesystem metadata seam for authenticating Unix domain sockets and allowlist files.
pub trait HeadroomSocketTrustPorts: Send + Sync {
    fn platform(&self) -> &str;
    fn current_uid(&self) -> u32;
    fn lstat(&self, target: &Path) -> Option<SocketPathStat>;
    fn readlink(&self, target: &Path) -> Option<PathBuf>;
}

/// Production [`HeadroomSocketTrustPorts`] backed by the host OS.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealHeadroomSocketTrust;

impl HeadroomSocketTrustPorts for RealHeadroomSocketTrust {
    fn platform(&self) -> &str {
        if cfg!(windows) {
            "win32"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        }
    }

    fn current_uid(&self) -> u32 {
        #[cfg(unix)]
        {
            agent_shim_os::current_uid()
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    fn lstat(&self, target: &Path) -> Option<SocketPathStat> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let meta = std::fs::symlink_metadata(target).ok()?;
            let ft = meta.file_type();
            let kind = if ft.is_symlink() {
                SocketKind::Symlink
            } else if ft.is_dir() {
                SocketKind::Dir
            } else if ft.is_file() {
                SocketKind::File
            } else if ft.is_socket() {
                SocketKind::Socket
            } else {
                SocketKind::Other
            };
            Some(SocketPathStat {
                kind,
                uid: meta.uid(),
                mode: meta.mode() & 0o7777,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            None
        }
    }

    fn readlink(&self, target: &Path) -> Option<PathBuf> {
        std::fs::read_link(target).ok()
    }
}

/// Outcome of validating a supervisor's headroom Unix domain socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadroomSocketTarget {
    SocketPath(String),
    Refused(String),
}

impl HeadroomSocketTarget {
    #[must_use]
    pub fn socket_path(&self) -> Option<&str> {
        match self {
            Self::SocketPath(p) => Some(p),
            Self::Refused(_) => None,
        }
    }

    #[must_use]
    pub fn refused(&self) -> Option<&str> {
        match self {
            Self::SocketPath(_) => None,
            Self::Refused(r) => Some(r),
        }
    }
}

/// Allowlist file or parent-directory trust problem and whether the supervisor can repair it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowlistFileProblem {
    pub message: String,
    pub repairable: bool,
}

/// Socket path for supervisor `supervisor_pid`: `<headroomSocketDir>/<pid>.sock`, or the same name in a short directory named after `headroomSocketDir` when that path is longer than [`UNIX_SOCKET_PATH_MAX_BYTES`].
#[must_use]
pub fn headroom_socket_path(paths: &LayoutPaths, supervisor_pid: u32) -> PathBuf {
    let name = format!("{supervisor_pid}{HEADROOM_SOCKET_SUFFIX}");
    let under_root = Path::new(&paths.headroom_socket_dir).join(&name);
    if under_root.as_os_str().len() <= UNIX_SOCKET_PATH_MAX_BYTES {
        return under_root;
    }
    let digest = hex(&sha256(paths.headroom_socket_dir.as_bytes()));
    Path::new(SHORT_SOCKET_PARENT)
        .join(format!(
            "{SHORT_SOCKET_DIR_PREFIX}{}",
            &digest[..SHORT_SOCKET_DIGEST_DIGITS]
        ))
        .join(name)
}

/// Makes `directory` mode `0700` and holds it to the owner-only rules, returning why it cannot hold a socket.
fn private_socket_dir_refusal(
    fs: &dyn DoorFs,
    ports: &dyn HeadroomSocketTrustPorts,
    directory: &Path,
) -> Option<String> {
    if ports
        .lstat(directory)
        .is_some_and(|s| s.kind == SocketKind::Symlink)
    {
        return Some(format!(
            "the headroom socket directory {} is a symlink; it must be the real directory",
            directory.display()
        ));
    }
    if let Err(err) = fs.mkdir_private(directory) {
        return Some(format!(
            "could not prepare headroom socket directory {}: {err}",
            directory.display()
        ));
    }
    owner_only_refusal(
        "socket directory",
        directory,
        ports.lstat(directory),
        SocketKind::Dir,
        ports.current_uid(),
    )
}

fn platform_refusal(platform: &str) -> Option<String> {
    (platform == "win32").then(|| {
        format!(
            "headroom routing needs a unix domain socket, which headroom cannot serve on {platform}; agent-shim never falls back to a TCP port for this hop"
        )
    })
}

fn owner_only_refusal(
    label: &str,
    target: &Path,
    stat: Option<SocketPathStat>,
    expected: SocketKind,
    uid: u32,
) -> Option<String> {
    let t = target.display();
    let Some(stat) = stat else {
        return Some(format!("the headroom {label} {t} does not exist"));
    };
    if stat.kind == SocketKind::Symlink {
        return Some(format!(
            "the headroom {label} {t} is a symlink; it must be the real {}",
            expected.label()
        ));
    }
    if stat.kind != expected {
        return Some(format!(
            "the headroom {label} {t} is not a {}",
            expected.label()
        ));
    }
    if stat.uid != uid {
        return Some(format!(
            "the headroom {label} {t} is owned by uid {}, not by this user (uid {uid})",
            stat.uid
        ));
    }
    let perm = stat.mode & 0o777;
    if (perm & GROUP_OR_OTHER_BITS) != 0 {
        let mode = stat.mode & PERMISSION_AND_STICKY_BITS;
        return Some(format!(
            "the headroom {label} {t} has mode {mode:04o}, which lets other users reach it; it must be accessible to its owner only"
        ));
    }
    None
}

/// Authenticates `socket_path` against owner-only non-symlink checks (`verifyHeadroomSocket`).
#[must_use]
pub fn verify_headroom_socket(
    socket_path: &Path,
    ports: &dyn HeadroomSocketTrustPorts,
) -> HeadroomSocketTarget {
    if let Some(reason) = platform_refusal(ports.platform()) {
        return HeadroomSocketTarget::Refused(reason);
    }
    let uid = ports.current_uid();
    let dir = socket_path.parent().unwrap_or_else(|| Path::new("/"));
    let refusal = owner_only_refusal(
        "socket directory",
        dir,
        ports.lstat(dir),
        SocketKind::Dir,
        uid,
    )
    .or_else(|| {
        owner_only_refusal(
            "socket",
            socket_path,
            ports.lstat(socket_path),
            SocketKind::Socket,
            uid,
        )
    });
    match refusal {
        Some(r) => HeadroomSocketTarget::Refused(r),
        None => HeadroomSocketTarget::SocketPath(socket_path.to_string_lossy().into_owned()),
    }
}

fn posix_join(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn posix_dirname(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => "/",
        Some(idx) => &path[..idx],
    }
}

fn path_directories(
    target: &Path,
    ports: &dyn HeadroomSocketTrustPorts,
) -> Result<Vec<PathBuf>, String> {
    let raw = target.to_string_lossy();
    let mut pending: Vec<String> = raw.split('/').rev().map(ToOwned::to_owned).collect();
    let mut current = "/".to_owned();
    let mut directories: Vec<String> = Vec::new();
    let mut hops = 0usize;

    while let Some(name) = pending.pop() {
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            current = posix_dirname(&current).to_owned();
            continue;
        }
        if !directories.contains(&current) {
            directories.push(current.clone());
        }
        let entry = posix_join(&current, &name);
        if !pending.is_empty()
            && ports
                .lstat(Path::new(&entry))
                .is_some_and(|s| s.kind == SocketKind::Symlink)
        {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return Err(format!(
                    "the symlinks on the allowlist file's path go more than {MAX_SYMLINK_HOPS} deep"
                ));
            }
            let Some(link_target) = ports.readlink(Path::new(&entry)) else {
                return Err(format!(
                    "the symlink {entry} on the allowlist file's path cannot be read"
                ));
            };
            let lt_str = link_target.to_string_lossy();
            if lt_str.starts_with('/') {
                current = "/".to_owned();
            }
            for part in lt_str.split('/').rev() {
                pending.push(part.to_owned());
            }
        } else if !pending.is_empty() {
            current = entry;
        }
    }

    Ok(directories.into_iter().map(PathBuf::from).collect())
}

/// The permission bits with the set-id and sticky bits, which the messages name a mode by.
const PERMISSION_AND_STICKY_BITS: u32 = 0o7777;

const MOVE_ROOT_REMEDY: &str = "move the agent-shim root (AGENT_SHIM_HOME) to where every directory above it is owned by this user or root and not writable by group or others";

fn headroom_directory_refusal(
    directory: &Path,
    stat: Option<SocketPathStat>,
    uid: u32,
    remedy: bool,
) -> Option<String> {
    let d = directory.display();
    let Some(stat) = stat else {
        return Some(format!(
            "the directory {d} on the allowlist file's path is missing, so headroom refuses the file"
        ));
    };
    if stat.kind != SocketKind::Dir {
        return Some(format!(
            "the directory {d} on the allowlist file's path is not a directory, so headroom refuses the file"
        ));
    }
    if stat.uid != uid && stat.uid != ROOT_UID {
        let suffix = if remedy {
            format!("; {MOVE_ROOT_REMEDY}")
        } else {
            String::new()
        };
        return Some(format!(
            "the directory {d} on the allowlist file's path is owned by uid {}, not by this user (uid {uid}) or root, so headroom refuses the file{suffix}",
            stat.uid
        ));
    }
    let perm = stat.mode & 0o777;
    if (perm & GROUP_OR_OTHER_WRITE_BITS) != 0 {
        let suffix = if remedy {
            if stat.uid == uid && (stat.mode & STICKY_BIT) == 0 {
                format!("; run `chmod go-w {d}`")
            } else {
                format!("; {MOVE_ROOT_REMEDY}")
            }
        } else {
            String::new()
        };
        let mode = stat.mode & PERMISSION_AND_STICKY_BITS;
        return Some(format!(
            "the directory {d} on the allowlist file's path is writable by group or others (mode {mode:04o}), so headroom refuses the file{suffix}"
        ));
    }
    None
}

/// Verifies every directory along `allowlist_file` (following symlinks up to 40 hops) plus the
/// file itself against headroom's directory-permission rules (`verifyAllowlistFile`).
#[must_use]
pub fn verify_allowlist_file(
    allowlist_file: &Path,
    ports: &dyn HeadroomSocketTrustPorts,
) -> Option<AllowlistFileProblem> {
    if platform_refusal(ports.platform()).is_some() {
        return None;
    }
    let uid = ports.current_uid();
    let directories = match path_directories(allowlist_file, ports) {
        Ok(dirs) => dirs,
        Err(message) => {
            return Some(AllowlistFileProblem {
                message,
                repairable: false,
            });
        }
    };
    let socket_directory = directories.last().cloned();
    let headroom_directory = socket_directory
        .as_deref()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    for directory in &directories {
        let stat = ports.lstat(directory);
        if socket_directory.as_ref() == Some(directory) {
            if let Some(refusal) =
                owner_only_refusal("allowlist directory", directory, stat, SocketKind::Dir, uid)
            {
                return Some(AllowlistFileProblem {
                    message: refusal,
                    repairable: true,
                });
            }
            continue;
        }
        let own = headroom_directory.as_ref() == Some(directory);
        if let Some(refusal) = headroom_directory_refusal(directory, stat, uid, !own) {
            return Some(AllowlistFileProblem {
                message: refusal,
                repairable: own,
            });
        }
    }

    let file_stat = ports.lstat(allowlist_file);
    let refusal = owner_only_refusal(
        "allowlist file",
        allowlist_file,
        file_stat,
        SocketKind::File,
        uid,
    )?;
    let replaceable = file_stat.is_none()
        || matches!(
            file_stat.map(|s| s.kind),
            Some(SocketKind::File | SocketKind::Symlink)
        );
    Some(AllowlistFileProblem {
        message: refusal,
        repairable: replaceable,
    })
}

/// Returns a problem worth reporting by `headroom status` or `doctor` (`reportableAllowlistFileProblem`).
#[must_use]
pub fn reportable_allowlist_file_problem(
    allowlist_file: &Path,
    ports: &dyn HeadroomSocketTrustPorts,
    served: bool,
) -> Option<AllowlistFileProblem> {
    let problem = verify_allowlist_file(allowlist_file, ports)?;
    (!problem.repairable || served).then_some(problem)
}

/// Ensures `headroom_socket_dir` (which holds the allowlist) and the directory of the socket for `supervisor_pid` exist with mode `0700`, and returns the authenticated socket path (`prepareHeadroomSocket`).
#[must_use]
pub fn prepare_headroom_socket(
    fs: &dyn DoorFs,
    ports: &dyn HeadroomSocketTrustPorts,
    paths: &LayoutPaths,
    supervisor_pid: u32,
) -> HeadroomSocketTarget {
    if let Some(reason) = platform_refusal(ports.platform()) {
        return HeadroomSocketTarget::Refused(reason);
    }
    let socket_path = headroom_socket_path(paths, supervisor_pid);
    let root_dir = Path::new(&paths.headroom_socket_dir);
    let short_dir = socket_path.parent().filter(|dir| *dir != root_dir);
    for directory in std::iter::once(root_dir).chain(short_dir) {
        if let Some(reason) = private_socket_dir_refusal(fs, ports, directory) {
            return HeadroomSocketTarget::Refused(reason);
        }
    }
    HeadroomSocketTarget::SocketPath(socket_path.to_string_lossy().into_owned())
}

/// Removes stale `<pid>.sock` sockets whose supervisor PIDs are no longer live from the directory under the state root and from the one holding `socket_path`, the socket just prepared (`pruneStaleHeadroomSockets`).
pub fn prune_stale_headroom_sockets(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    socket_path: &Path,
    is_running: &dyn Fn(u32) -> bool,
) -> Vec<String> {
    let root_dir = Path::new(&paths.headroom_socket_dir);
    let short_dir = socket_path.parent().filter(|dir| *dir != root_dir);
    let mut removed = Vec::new();
    for dir in std::iter::once(root_dir).chain(short_dir) {
        let Ok(entries) = fs.readdir(dir) else {
            continue;
        };
        for name in entries {
            let Some(stem) = name.strip_suffix(HEADROOM_SOCKET_SUFFIX) else {
                continue;
            };
            if stem.is_empty()
                || !stem.bytes().all(|b| b.is_ascii_digit())
                || stem.parse::<u32>().ok().is_none_or(is_running)
            {
                continue;
            }
            let _ = fs.remove_recursive(&dir.join(&name));
            removed.push(name);
        }
    }
    removed
}

/// Token counts extracted for one finished response to inform prompt-cache continuity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheTokens {
    pub read_tokens: u64,
    pub written_tokens: u64,
    pub uncached_tokens: u64,
}

/// Response facts recorded by [`HeadroomDecision::observe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedResponse {
    pub session_id: Option<String>,
    pub started_at_ms: u64,
    pub lineage: Option<Lineage>,
    pub via_headroom: bool,
    pub ended_at_ms: u64,
    pub cache: Option<CacheTokens>,
}

impl ObservedResponse {
    /// What a finished request's usage record and its response event say of the session's prompt cache.
    #[must_use]
    pub fn of(record: &UsageRecord, event: &RoutedResponseEvent) -> Self {
        Self {
            session_id: record.session_id.clone(),
            started_at_ms: event.received_at,
            lineage: event.lineage.clone(),
            via_headroom: record.via_headroom == Some(true),
            ended_at_ms: event.received_at.saturating_add(record.duration_ms),
            cache: record.usage.as_ref().map(|usage| CacheTokens {
                read_tokens: usage.cache_read_input_tokens.unwrap_or(0),
                written_tokens: usage.cache_creation_input_tokens.unwrap_or(0),
                uncached_tokens: usage.input_tokens.unwrap_or(0),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SessionCacheState {
    via_headroom: bool,
    last_ended_at_ms: u64,
    cache_surplus_tokens: i128,
    applied_force: Option<f64>,
    prefix_misses: u32,
    prefix_broken: bool,
}

#[derive(Clone, Copy, Debug)]
struct ThreadPoint {
    cached_tokens: u64,
    ended_at_ms: u64,
    via_headroom: bool,
}

/// Per-session cache-boundary & prefix-breakage arbiter for headroom routing (`HeadroomDecision`).
pub struct HeadroomDecision {
    setting: Arc<dyn Fn() -> RoutingSetting + Send + Sync>,
    sessions: Mutex<HashMap<String, SessionCacheState>>,
    threads: Mutex<HashMap<String, ThreadPoint>>,
}

impl std::fmt::Debug for HeadroomDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadroomDecision").finish_non_exhaustive()
    }
}

impl HeadroomDecision {
    #[must_use]
    pub fn new(setting: Arc<dyn Fn() -> RoutingSetting + Send + Sync>) -> Self {
        Self {
            setting,
            sessions: Mutex::new(HashMap::new()),
            threads: Mutex::new(HashMap::new()),
        }
    }

    /// Decides whether the next request of `session_id` crosses the headroom daemon.
    pub async fn decide(
        &self,
        session_id: Option<&str>,
        launch_flag: bool,
        now_ms: u64,
        available: Pin<Box<dyn Future<Output = bool> + Send>>,
    ) -> bool {
        let cur_setting = (self.setting)();
        let choice = choice_for(&cur_setting, session_id);
        let wanted = choice.map_or(launch_flag, |c| c.via_headroom);
        let Some(sid) = session_id else {
            return wanted && available.await;
        };

        let snapshot = self.sessions.lock().ok().and_then(|g| g.get(sid).copied());

        let forced = choice
            .and_then(|c| c.force)
            .is_some_and(|f| snapshot.and_then(|s| s.applied_force) != Some(f));
        let ttl_ms = PROMPT_CACHE_TTL_MS as u64;
        let at_boundary = forced
            || snapshot.is_none()
            || snapshot.is_some_and(|s| {
                now_ms.saturating_sub(s.last_ended_at_ms) > ttl_ms || s.cache_surplus_tokens <= 0
            });
        let prefix_broken = snapshot.is_some_and(|s| s.prefix_broken);

        let via_headroom = if at_boundary {
            wanted && !prefix_broken && available.await
        } else {
            snapshot.is_some_and(|s| s.via_headroom)
        };

        if let Ok(mut g) = self.sessions.lock() {
            let prev = g.get(sid).copied();
            g.insert(
                sid.to_owned(),
                SessionCacheState {
                    via_headroom,
                    last_ended_at_ms: prev.map_or(now_ms, |s| s.last_ended_at_ms),
                    cache_surplus_tokens: prev.map_or(0, |s| s.cache_surplus_tokens),
                    applied_force: choice
                        .and_then(|c| c.force)
                        .or_else(|| prev.and_then(|s| s.applied_force)),
                    prefix_misses: prev.map_or(0, |s| s.prefix_misses),
                    prefix_broken,
                },
            );
        }
        via_headroom
    }

    /// Records a finished response's cache accounting and thread prefix continuity (`observe`).
    pub fn observe(&self, resp: ObservedResponse) {
        let (Some(ref sid), Some(cache)) = (resp.session_id, resp.cache) else {
            return;
        };
        let surplus = i128::from(cache.read_tokens)
            - i128::from(cache.written_tokens)
            - i128::from(cache.uncached_tokens);

        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        let Ok(mut threads) = self.threads.lock() else {
            return;
        };

        let existing = sessions.get(sid).copied();
        let (mut misses, mut broken) =
            existing.map_or((0, false), |s| (s.prefix_misses, s.prefix_broken));

        if let Some(ref lineage) = resp.lineage {
            if let Some(ref parent_key) = lineage.parent_key
                && let Some(prev) = threads.get(&format!("{sid}:{parent_key}")).copied()
                && prev.via_headroom
                && resp.via_headroom
                && resp.started_at_ms.saturating_sub(prev.ended_at_ms)
                    <= SHORTEST_PROMPT_CACHE_TTL_MS
            {
                if cache.read_tokens < prev.cached_tokens {
                    misses = misses.saturating_add(1);
                } else {
                    misses = 0;
                }
                broken = broken || misses >= CONSECUTIVE_PREFIX_MISSES;
            }
            threads.insert(
                format!("{sid}:{}", lineage.own_key),
                ThreadPoint {
                    cached_tokens: cache.read_tokens.saturating_add(cache.written_tokens),
                    ended_at_ms: resp.ended_at_ms,
                    via_headroom: resp.via_headroom,
                },
            );
        }

        if let Some(mut st) = existing {
            st.last_ended_at_ms = resp.ended_at_ms;
            st.cache_surplus_tokens = surplus;
            st.prefix_misses = misses;
            st.prefix_broken = broken;
            sessions.insert(sid.clone(), st);
        }

        let ttl_ms = PROMPT_CACHE_TTL_MS as u64;
        sessions.retain(|_, held| resp.ended_at_ms.saturating_sub(held.last_ended_at_ms) <= ttl_ms);
        threads.retain(|_, pt| resp.ended_at_ms.saturating_sub(pt.ended_at_ms) <= ttl_ms);
    }
}

/// Hop dependencies injected into [`apply_headroom_hop`] and [`headroom_ready`].
pub struct HeadroomHopDeps {
    pub headroom_socket: Arc<dyn Fn() -> Option<HeadroomSocketTarget> + Send + Sync>,
    pub hop_secret: String,
    pub custody: Arc<CredentialCustody>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for HeadroomHopDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadroomHopDeps").finish_non_exhaustive()
    }
}

/// Request facts extracted cleanly during the hop before forwarding response headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HopFacts {
    pub lineage: Option<Lineage>,
    pub requested_model: Option<String>,
}

/// Probes the headroom daemon over its authenticated Unix domain socket (`GET /health`).
pub async fn headroom_ready(deps: &HeadroomHopDeps) -> bool {
    let Some(HeadroomSocketTarget::SocketPath(socket_path)) = (deps.headroom_socket)() else {
        return false;
    };
    #[cfg(unix)]
    {
        let Ok(req) = Request::builder()
            .method(Method::GET)
            .uri("/health")
            .body(empty_body())
        else {
            return false;
        };
        let Ok(resp) = agent_shim_net::http_client::send_uds(Path::new(&socket_path), req).await
        else {
            return false;
        };
        if resp.status().as_u16() != 200 {
            return false;
        }
        let Ok(collected) = resp.into_body().collect().await else {
            return false;
        };
        let bytes = collected.to_bytes();
        serde_json::from_slice::<Value>(&bytes).is_ok_and(|v| {
            v.as_object()
                .and_then(|o| o.get("ready"))
                .and_then(Value::as_bool)
                == Some(true)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        false
    }
}

struct CustodyGuard {
    custody: Arc<CredentialCustody>,
    hop_id: Option<String>,
}

impl Drop for CustodyGuard {
    fn drop(&mut self) {
        if let Some(ref id) = self.hop_id {
            self.custody.release(id);
        }
    }
}

fn requested_model_of(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()?
        .as_object()?
        .get("model")?
        .as_str()
        .map(ToOwned::to_owned)
}

#[cfg(unix)]
fn served_model_of(headers: &HeaderMap) -> Option<String> {
    let mut all = headers.get_all(SERVED_MODEL_HEADER).iter();
    let first = all.next()?;
    if all.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?;
    if raw.is_empty() {
        return None;
    }
    // Percent-decode UTF-8 model identifiers safely.
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let h = (bytes[i + 1] as char).to_digit(16)?;
            let l = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((h << 4) | l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(unix)]
fn header_map_to_btree(headers: &HeaderMap) -> BTreeMap<String, String> {
    let clean = forwardable_headers(headers);
    let mut out = BTreeMap::new();
    for (k, v) in &clean {
        let key = k.as_str().to_owned();
        let val = v.to_str().unwrap_or_default();
        out.entry(key)
            .and_modify(|s: &mut String| {
                s.push_str(", ");
                s.push_str(val);
            })
            .or_insert_with(|| val.to_owned());
    }
    out
}

#[cfg(unix)]
fn is_retryable_pre_response_reset(err: &NetError) -> bool {
    match err {
        NetError::Io(io_err) => {
            matches!(
                io_err.kind(),
                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
            )
        }
        NetError::Http(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("connection reset")
                || lower.contains("broken pipe")
                || lower.contains("connection closed")
                || lower.contains("channel closed")
                || lower.contains("unexpected eof")
                || lower.contains("incomplete message")
                || lower.contains("error writing a body")
                || lower.contains("canceled")
        }
        _ => false,
    }
}

/// Which send of the request an attempt with `retries_left` replays after it was.
#[cfg(unix)]
fn attempt_name(retries_left: usize) -> &'static str {
    if retries_left > 0 {
        "first attempt"
    } else {
        "replay"
    }
}

/// Why a hop failed, as its client is told: a daemon that answered with something that is no HTTP response is running, so it is never called unreachable.
#[cfg(unix)]
fn hop_failure_summary(error: &NetError) -> String {
    let unreadable = matches!(error, NetError::Http(message) if message.contains("invalid HTTP") || message.contains("invalid content-length") || message.contains("message head is too large"));
    if unreadable {
        format!("the headroom daemon sent a response the front door could not read ({error})")
    } else {
        format!("the headroom daemon is unreachable ({error})")
    }
}

async fn answer_bad_gateway(response: &Arc<dyn RoutedResponse>, message: &str) {
    let mut h = BTreeMap::new();
    h.insert("content-type".to_owned(), "application/json".to_owned());
    response.start(502, h);
    response.write(Bytes::from(error_body(502, message))).await;
    response.end().await;
}

/// Forwards an Anthropic-shaped request across the headroom UDS daemon while holding provider
/// credentials in memory custody, extracting request facts, and replaying once on pre-response
/// socket reset (`applyHeadroomHop`).
///
/// # Errors
///
/// Returns an error string only if a route invariant fails (e.g. `upstream` set without provider).
#[allow(clippy::too_many_lines)]
pub async fn apply_headroom_hop(
    mut request: RoutedRequest,
    response: Arc<dyn RoutedResponse>,
    upstream: Option<&str>,
    deps: &HeadroomHopDeps,
    on_facts: impl FnOnce(HopFacts) + Send,
    on_served_model: impl FnMut(&str) + Send,
) -> Result<(), String> {
    let Some(target) = (deps.headroom_socket)() else {
        answer_bad_gateway(
            &response,
            "agent-shim front door: the headroom daemon is restarting",
        )
        .await;
        return Ok(());
    };
    let socket_path = match target {
        HeadroomSocketTarget::SocketPath(p) => p,
        HeadroomSocketTarget::Refused(refused) => {
            let pathname = request.url.split('?').next().unwrap_or(&request.url);
            (deps.log)(&format!(
                "front door: refusing the headroom hop ({} {pathname}): {refused}",
                request.method
            ));
            answer_bad_gateway(
                &response,
                &format!(
                    "agent-shim front door: refusing to send this request to headroom: {refused}"
                ),
            )
            .await;
            return Ok(());
        }
    };

    let mut headers = forwardable_headers(&request.headers);
    let mut hop_id_opt: Option<String> = None;

    if let Some(up) = upstream {
        let pathname = request.url.split('?').next().unwrap_or(&request.url);
        let provider = parse_provider_path(pathname)
            .map(|(p, _)| p)
            .or_else(|| request.session.provider.clone())
            .ok_or_else(|| {
                format!(
                    "headroom hop for {} names an upstream but no provider",
                    request.url
                )
            })?;
        let sequestered = deps.custody.sequester(&headers, &provider);
        headers = sequestered.headers;
        insert_header_str(&mut headers, HOP_ID_HEADER, &sequestered.hop_id);
        insert_header_str(&mut headers, HEADROOM_BASE_URL_HEADER, up);
        hop_id_opt = Some(sequestered.hop_id);
    }

    let _custody_guard = CustodyGuard {
        custody: Arc::clone(&deps.custody),
        hop_id: hop_id_opt,
    };

    if let Some(ref provider) = request.session.provider {
        insert_header_str(&mut headers, PROVIDER_HEADER, provider);
    }
    if let Some(ref project_id) = request.session.project_id {
        insert_header_str(&mut headers, PROJECT_ID_HEADER, project_id);
    }
    if let Some(ref sid) = request.session.session_id
        && let Ok(hn) = HeaderName::from_bytes(CLIENT_SESSION_HEADER.as_bytes())
        && !headers.contains_key(&hn)
        && let Ok(hv) = HeaderValue::from_str(sid)
    {
        headers.insert(hn, hv);
    }
    insert_header_str(&mut headers, HOP_SECRET_HEADER, &deps.hop_secret);

    let req_body = std::mem::replace(&mut request.body, empty_body());
    let collected = match read_capped_body(req_body, HEADROOM_MAX_BODY_BYTES).await {
        Ok(CappedBody::Read(b)) => b,
        Ok(CappedBody::TooLarge) => {
            let mut h = BTreeMap::new();
            h.insert("content-type".to_owned(), "application/json".to_owned());
            response.start(413, h);
            let msg = json!({
                "type": "error",
                "error": {
                    "type": "request_too_large",
                    "message": "agent-shim front door: the request body is larger than the Messages API accepts"
                }
            })
            .to_string();
            response.write(Bytes::from(msg)).await;
            response.end().await;
            return Ok(());
        }
        Err(_) => {
            response.destroy();
            return Ok(());
        }
    };

    on_facts(HopFacts {
        lineage: lineage_of(&collected),
        requested_model: requested_model_of(&collected),
    });

    #[cfg(not(unix))]
    {
        let _ = (&socket_path, &headers, &collected, on_served_model);
        answer_bad_gateway(
            &response,
            "agent-shim front door: headroom routing requires a unix domain socket",
        )
        .await;
        Ok(())
    }

    #[cfg(unix)]
    {
        let mut on_served_model = on_served_model;
        let mut abort_rx = request.abort;
        let pathname = request
            .url
            .split('?')
            .next()
            .unwrap_or(&request.url)
            .to_owned();
        let Ok(uri) = request.url.parse::<Uri>() else {
            answer_bad_gateway(&response, "agent-shim front door: invalid request target").await;
            return Ok(());
        };

        for retries_left in (0..=HOP_RESET_RETRIES).rev() {
            let mut builder = Request::builder()
                .method(request.method.clone())
                .uri(uri.clone());
            if let Some(h) = builder.headers_mut() {
                *h = headers.clone();
            }
            let Ok(outbound) = builder.body(full_body(collected.clone())) else {
                response.destroy();
                return Ok(());
            };

            let send_fut = agent_shim_net::http_client::send_uds(Path::new(&socket_path), outbound);
            let resp_res = tokio::select! {
                biased;
                () = async {
                    loop {
                        if *abort_rx.borrow_and_update() {
                            return;
                        }
                        if abort_rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => {
                    // Dropping the exchange closes its connection, which is what stops the daemon's own work for it.
                    let attempt = attempt_name(retries_left);
                    (deps.log)(&format!(
                        "front door: headroom hop to {socket_path} failed ({} {pathname}, before the response started, {attempt}, client had gone): the client left before headroom answered",
                        request.method
                    ));
                    answer_bad_gateway(&response, "agent-shim front door: the client has gone").await;
                    return Ok(());
                }
                r = send_fut => r,
            };

            match resp_res {
                Ok(upstream_resp) => {
                    if let Some(served) = served_model_of(upstream_resp.headers()) {
                        on_served_model(&served);
                    }
                    let status = upstream_resp.status().as_u16();
                    let head = header_map_to_btree(upstream_resp.headers());
                    response.start(status, head);
                    response.flush();

                    let mut body = upstream_resp.into_body();
                    loop {
                        let frame_res = tokio::select! {
                            biased;
                            () = async {
                                loop {
                                    if *abort_rx.borrow_and_update() {
                                        return;
                                    }
                                    if abort_rx.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => {
                                return Ok(());
                            }
                            res = body.frame() => res,
                        };
                        match frame_res {
                            Some(Ok(frame)) => {
                                if let Some(data) = frame.into_data().ok()
                                    && !data.is_empty()
                                {
                                    response.write(data).await;
                                }
                            }
                            Some(Err(err)) => {
                                if !*abort_rx.borrow() {
                                    (deps.log)(&format!(
                                        "front door: headroom hop to {socket_path} ended mid-stream ({} {pathname}): {err}",
                                        request.method
                                    ));
                                }
                                response.destroy();
                                return Ok(());
                            }
                            None => break,
                        }
                    }
                    if !*abort_rx.borrow() {
                        response.end().await;
                    }
                    return Ok(());
                }
                Err(err) => {
                    if retries_left > 0
                        && !response.headers_sent()
                        && !*abort_rx.borrow()
                        && is_retryable_pre_response_reset(&err)
                    {
                        (deps.log)(&format!(
                            "front door: headroom hop to {socket_path} reset before the response started ({} {pathname}, {} request bytes): {err}; replaying once",
                            request.method,
                            collected.len()
                        ));
                        continue;
                    }
                    let phase = if response.headers_sent() {
                        "mid-stream"
                    } else {
                        "before the response started"
                    };
                    let attempt = attempt_name(retries_left);
                    let client = if *abort_rx.borrow() {
                        "client had gone"
                    } else {
                        "client still waiting"
                    };
                    (deps.log)(&format!(
                        "front door: headroom hop to {socket_path} failed ({} {pathname}, {phase}, {attempt}, {client}): {err}",
                        request.method
                    ));
                    if !response.headers_sent() {
                        answer_bad_gateway(
                            &response,
                            &format!("agent-shim front door: {}", hop_failure_summary(&err)),
                        )
                        .await;
                    } else {
                        response.destroy();
                    }
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::route::SessionIdentity;
    #[cfg(unix)]
    use crate::state::RealDoorFs;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use tokio::sync::watch;

    #[test]
    fn a_routing_change_keeps_the_order_of_the_document_and_puts_a_new_key_last() {
        let empty = empty_routing_setting().to_json();
        let global = with_routing_choice_document(&empty, &RoutingScope::Global, false, false, 5.0);
        assert_eq!(
            global.to_string(),
            r#"{"schemaVersion":1,"sessions":{},"global":{"viaHeadroom":false}}"#
        );
        let session = with_routing_choice_document(
            &in_schema_order(&global),
            &RoutingScope::Session("s".to_owned()),
            true,
            true,
            7.0,
        );
        assert_eq!(
            session.to_string(),
            r#"{"schemaVersion":1,"global":{"viaHeadroom":false},"sessions":{"s":{"viaHeadroom":true,"force":7}}}"#
        );
    }

    #[test]
    fn routing_setting_and_allowlist_verification_match_ts() {
        let s = empty_routing_setting();
        assert!(!asks_for_headroom(&s));
        let s2 = with_routing_choice(
            &s,
            &RoutingScope::Session("s1".to_owned()),
            true,
            true,
            500.0,
        );
        assert!(asks_for_headroom(&s2));
        assert_eq!(choice_for(&s2, Some("s1")).unwrap().force, Some(500.0));
        assert_eq!(choice_for(&s2, Some("other")), None);

        let rt_val = s2.to_json();
        assert_eq!(RoutingSetting::from_json(&rt_val).unwrap(), s2);

        // Allowlist verification flags sticky /tmp as unrepairable
        struct MockTrust(HashMap<String, SocketPathStat>, HashMap<String, PathBuf>);
        impl HeadroomSocketTrustPorts for MockTrust {
            fn platform(&self) -> &str {
                "linux"
            }
            fn current_uid(&self) -> u32 {
                1000
            }
            fn lstat(&self, target: &Path) -> Option<SocketPathStat> {
                self.0.get(&target.to_string_lossy().into_owned()).copied()
            }
            fn readlink(&self, target: &Path) -> Option<PathBuf> {
                self.1.get(&target.to_string_lossy().into_owned()).cloned()
            }
        }
        let mut stats = HashMap::new();
        stats.insert(
            "/".into(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 0,
                mode: 0o40755,
            },
        );
        stats.insert(
            "/tmp".into(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 0,
                mode: 0o41777,
            },
        );
        stats.insert(
            "/tmp/shim".into(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 1000,
                mode: 0o40755,
            },
        );
        stats.insert(
            "/tmp/shim/hr".into(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 1000,
                mode: 0o40755,
            },
        );
        stats.insert(
            "/tmp/shim/hr/sock".into(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 1000,
                mode: 0o40700,
            },
        );
        stats.insert(
            "/tmp/shim/hr/sock/allow".into(),
            SocketPathStat {
                kind: SocketKind::File,
                uid: 1000,
                mode: 0o100600,
            },
        );
        let trust = MockTrust(stats, HashMap::new());
        let prob = verify_allowlist_file(Path::new("/tmp/shim/hr/sock/allow"), &trust).unwrap();
        assert!(!prob.repairable);
        assert!(prob.message.contains("(mode 1777)"));
        assert!(prob.message.contains("AGENT_SHIM_HOME"));
    }

    #[tokio::test]
    async fn headroom_decision_latches_prefix_broken_after_two_consecutive_misses() {
        let decision = HeadroomDecision::new(Arc::new(empty_routing_setting));
        assert!(
            decision
                .decide(Some("s1"), true, 1_000, Box::pin(async { true }))
                .await
        );

        // First response caches 500 tokens
        decision.observe(ObservedResponse {
            session_id: Some("s1".to_owned()),
            started_at_ms: 1_000,
            lineage: Some(Lineage {
                own_key: "k1".to_owned(),
                parent_key: None,
            }),
            via_headroom: true,
            ended_at_ms: 2_000,
            cache: Some(CacheTokens {
                read_tokens: 400,
                written_tokens: 100,
                uncached_tokens: 10,
            }),
        });
        // Two misses against k1 -> prefix_broken becomes true
        for (i, parent, own) in [(0u64, "k1", "k2"), (1u64, "k2", "k3")] {
            decision.observe(ObservedResponse {
                session_id: Some("s1".to_owned()),
                started_at_ms: 3_000 + i * 2_000,
                lineage: Some(Lineage {
                    own_key: own.to_owned(),
                    parent_key: Some(parent.to_owned()),
                }),
                via_headroom: true,
                ended_at_ms: 4_000 + i * 2_000,
                cache: Some(CacheTokens {
                    read_tokens: 50,
                    written_tokens: 400,
                    uncached_tokens: 20,
                }),
            });
        }
        // Cache surplus is negative (boundary!), and prefix_broken keeps it direct forever
        assert!(
            !decision
                .decide(Some("s1"), true, 10_000, Box::pin(async { true }))
                .await
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_headroom_hop_sequesters_replays_on_reset_and_extracts_served_model() {
        let tmp = std::env::temp_dir().join(format!("agent-shim-hop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("hr.sock");

        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let ac = Arc::clone(&accept_count);
        let custody = Arc::new(CredentialCustody::new());
        let custody_srv = Arc::clone(&custody);

        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let n = ac.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // First connection: reset before HTTP response
                    drop(stream);
                    continue;
                }
                let cs = Arc::clone(&custody_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let read = stream.read(&mut tmp).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..read]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head_text = std::str::from_utf8(&buf[..head_end]).unwrap();
                    let mut headers_ci = std::collections::HashMap::new();
                    for line in head_text.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            headers_ci.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let content_len: usize = headers_ci
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + 4 + content_len {
                        let read = stream.read(&mut tmp).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..read]);
                    }
                    let hop_id = headers_ci.get(HOP_ID_HEADER).unwrap().clone();
                    assert_eq!(
                        headers_ci.get("authorization").map(String::as_str),
                        Some("Bearer agent-shim-sequestered")
                    );
                    assert_eq!(
                        headers_ci.get(HOP_SECRET_HEADER).map(String::as_str),
                        Some("sec-1")
                    );
                    assert_eq!(
                        headers_ci.get(HEADROOM_BASE_URL_HEADER).map(String::as_str),
                        Some("http://127.0.0.1:9191")
                    );
                    let real = cs.redeem(&hop_id, "z.ai").unwrap();
                    assert!(!real.is_empty());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n{SERVED_MODEL_HEADER}: glm%2F5\r\nconnection: close\r\n\r\nok"
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                    stream.flush().await.unwrap();
                    let _ = stream.shutdown().await;
                    let mut discard = [0u8; 16];
                    let _ = stream.read(&mut discard).await;
                });
            }
        });

        let sock_str = sock.to_string_lossy().into_owned();
        let deps = HeadroomHopDeps {
            headroom_socket: Arc::new(move || {
                Some(HeadroomSocketTarget::SocketPath(sock_str.clone()))
            }),
            hop_secret: "sec-1".to_owned(),
            custody: Arc::clone(&custody),
            log: Arc::new(|_| {}),
        };

        struct CapResp(Mutex<u16>, Mutex<Vec<u8>>);
        impl RoutedResponse for CapResp {
            fn headers_sent(&self) -> bool {
                *self.0.lock().unwrap() != 0
            }
            fn start(&self, s: u16, _: BTreeMap<String, String>) {
                *self.0.lock().unwrap() = s;
            }
            fn flush(&self) {}
            fn write(&self, c: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                self.1.lock().unwrap().extend_from_slice(&c);
                Box::pin(async {})
            }
            fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
            fn destroy(&self) {}
        }

        let (_tx, abort) = watch::channel(false);
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Bearer top-secret"),
        );
        let body_bytes =
            Bytes::from_static(br#"{"model":"auto","messages":[{"role":"user","content":"hi"}]}"#);
        let req = RoutedRequest {
            method: Method::POST,
            url: "/providers/z.ai/v1/messages".to_owned(),
            headers: h,
            body: full_body(body_bytes),
            abort,
            session: SessionIdentity {
                session_id: Some("sess-1".to_owned()),
                provider: Some("z.ai".to_owned()),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        };
        let resp = Arc::new(CapResp(Mutex::new(0), Mutex::new(Vec::new())));
        let mut facts_seen = None;
        let mut served_seen = None;
        apply_headroom_hop(
            req,
            Arc::clone(&resp) as Arc<dyn RoutedResponse>,
            Some("http://127.0.0.1:9191"),
            &deps,
            |facts| facts_seen = Some(facts),
            |m| served_seen = Some(m.to_owned()),
        )
        .await
        .unwrap();

        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        assert_eq!(*resp.0.lock().unwrap(), 200);
        assert_eq!(resp.1.lock().unwrap().as_slice(), b"ok");
        assert_eq!(served_seen.as_deref(), Some("glm/5"));
        let facts = facts_seen.unwrap();
        assert_eq!(facts.requested_model.as_deref(), Some("auto"));
        assert!(facts.lineage.is_some());
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = RealDoorFs;
    }
}
