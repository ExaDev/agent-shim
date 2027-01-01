//! Durable front-door state, session registry records, launch route context, direct-port records, draining markers, and Codex home records.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::config_parse::parse_global_config;
use agent_shim_core::config_store::{is_file_fault_code, system_error_code};
use serde_json::{Map, Value, json};

use crate::provider_route::LocalStateFault;

/// Launcher-to-door wire protocol spoken by this release (`FRONT_DOOR_PROTOCOL`).
pub const FRONT_DOOR_PROTOCOL: u64 = 12;
/// Lowest protocol version supporting `SIGUSR2` / socket handover (`FRONT_DOOR_HANDOVER_PROTOCOL`).
pub const FRONT_DOOR_HANDOVER_PROTOCOL: u64 = 6;
/// Maximum byte length of a model name or credential description kept in launch route context files.
pub const MAX_CONTEXT_TEXT_LENGTH: usize = 256;
/// Schema version of `<pid>.route.json`.
pub const LAUNCH_ROUTE_FILE_VERSION: u64 = 1;
/// Schema version of `<pid>.context.json`.
pub const LAUNCH_FACTS_FILE_VERSION: u64 = 1;
const MAX_TCP_PORT: u64 = 65_535;

/// Minimal stat fingerprint used by [`crate::LiveSessionRegistry`] and [`FsMainLoopRouteStore`]
/// to detect rewrites without rereading unchanged files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileFingerprint {
    pub mtime_ms: i64,
    pub size_bytes: u64,
}

/// Abstract filesystem seam used across `state`, `registry`, `supervisor`, and `ensure` so tests can
/// run against either `RealDoorFs` in temp directories or synthetic/fault-injecting stores.
pub trait DoorFs: Send + Sync {
    /// Reads UTF-8 text from `path`. Returns `Ok(None)` when absent; returns `Err` for other I/O errors.
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>>;
    /// Atomically writes `content` with owner-only permissions (`0600` on Unix).
    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()>;
    /// Atomically creates `path` iff absent (`O_EXCL`), returning `true` when created or `false` on `AlreadyExists`.
    fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool>;
    /// Recursively ensures `dir` exists.
    fn mkdirp(&self, dir: &Path) -> io::Result<()>;
    /// Ensures `dir` exists with owner-only permissions (`0700` on Unix).
    fn mkdir_private(&self, dir: &Path) -> io::Result<()>;
    /// Lists immediate entry names in `dir`, returning empty vec if `dir` does not exist.
    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>>;
    /// Removes a file or directory tree if present; no error when absent.
    fn remove_recursive(&self, path: &Path) -> io::Result<()>;
    /// Inspects `path` without following symlinks (`lstat`). Returns `Ok(None)` when absent.
    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>>;
    /// What names the contents of `path`, following symlinks, as they are now: two reads under one revision read the same file. `Ok(None)` when absent.
    fn revision(&self, path: &Path) -> io::Result<Option<String>> {
        Ok(self
            .lstat_fingerprint(path)?
            .map(|stat| format!("{}:{}", stat.mtime_ms, stat.size_bytes)))
    }
    /// Returns `true` iff `path` exists and is a directory without following symlinks (`lstat`).
    fn is_dir(&self, path: &Path) -> bool;
}

/// Production OS filesystem implementation delegating private ops to `agent-shim-os` on Unix.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealDoorFs;

impl DoorFs for RealDoorFs {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            agent_shim_os::fs::write_private_file(path, content.as_bytes())
        }
        #[cfg(not(unix))]
        {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, content.as_bytes())
        }
    }

    fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(path) {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)
    }

    fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            agent_shim_os::fs::ensure_private_dir(dir)
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir)
        }
    }

    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        match std::fs::read_dir(dir) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        names.push(name.to_owned());
                    }
                }
                Ok(names)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    fn remove_recursive(&self, path: &Path) -> io::Result<()> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        if meta.file_type().is_dir() {
            match std::fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        } else {
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        }
    }

    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
        #[cfg(unix)]
        {
            let info = agent_shim_os::fs::lstat(path)?;
            #[allow(clippy::cast_possible_truncation)]
            Ok(info.map(|s| FileFingerprint {
                mtime_ms: (s.mtime_ns / 1_000_000) as i64,
                size_bytes: s.size,
            }))
        }
        #[cfg(not(unix))]
        {
            match std::fs::symlink_metadata(path) {
                Ok(meta) => {
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .and_then(|d| i64::try_from(d.as_millis()).ok())
                        .unwrap_or(0);
                    Ok(Some(FileFingerprint {
                        mtime_ms,
                        size_bytes: meta.len(),
                    }))
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }
    }

    #[cfg(unix)]
    fn revision(&self, path: &Path) -> io::Result<Option<String>> {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            // The change time and inode tell apart two writes of one size within a clock tick, and a permission change that makes a file readable.
            Ok(meta) => Ok(Some(format!(
                "{}.{}:{}.{}:{}:{}",
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
                meta.ino(),
                meta.size()
            ))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn is_dir(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
    }
}

/// Whether the system refused the read for a reason of the moment, one that says nothing about the file as it stands: any system error but a fault of the file itself.
#[must_use]
pub fn is_transient_read_error(err: &io::Error) -> bool {
    system_error_code(err).is_some_and(|code| !is_file_fault_code(code))
}
fn check_allowed_keys(obj: &Map<String, Value>, allowed: &[&str]) -> bool {
    obj.keys().all(|k| allowed.contains(&k.as_str()))
}

fn parse_u32_pos(obj: &Map<String, Value>, key: &str) -> Result<Option<u32>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let n = val.as_u64().ok_or(())?;
    if n == 0 {
        return Err(());
    }
    u32::try_from(n).map(Some).map_err(|_| ())
}

fn parse_port(obj: &Map<String, Value>, key: &str) -> Result<Option<u16>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let n = val.as_u64().ok_or(())?;
    if n == 0 || n > MAX_TCP_PORT {
        return Err(());
    }
    u16::try_from(n).map(Some).map_err(|_| ())
}

fn parse_u64_nonneg(obj: &Map<String, Value>, key: &str) -> Result<Option<u64>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    val.as_u64().map(Some).ok_or(())
}

fn parse_non_empty_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let s = val.as_str().ok_or(())?;
    if s.is_empty() {
        return Err(());
    }
    Ok(Some(s.to_owned()))
}

fn parse_opt_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    val.as_str().map(|s| Some(s.to_owned())).ok_or(())
}

fn parse_context_text(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let s = val.as_str().ok_or(())?;
    let char_count = s.chars().count();
    if char_count == 0 || char_count > MAX_CONTEXT_TEXT_LENGTH {
        return Err(());
    }
    Ok(Some(s.to_owned()))
}

/// Coordination state file (`frontdoor/state.json`), matching `FrontDoorStateSchema`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontDoorState {
    pub protocol: Option<u64>,
    pub supervisor_pid: Option<u32>,
    pub port: Option<u16>,
    pub last_port: Option<u16>,
    pub connect_port: Option<u16>,
    pub last_connect_port: Option<u16>,
    pub direct_port: Option<u16>,
    pub last_direct_port: Option<u16>,
    pub last_error: Option<String>,
}

impl FrontDoorState {
    /// Strictly parses `frontdoor/state.json`, rejecting unknown fields and invalid ports/PIDs.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !check_allowed_keys(
            obj,
            &[
                "protocol",
                "supervisorPid",
                "port",
                "lastPort",
                "connectPort",
                "lastConnectPort",
                "directPort",
                "lastDirectPort",
                "lastError",
            ],
        ) {
            return None;
        }
        Some(Self {
            protocol: parse_u64_nonneg(obj, "protocol").ok()?,
            supervisor_pid: parse_u32_pos(obj, "supervisorPid").ok()?,
            port: parse_port(obj, "port").ok()?,
            last_port: parse_port(obj, "lastPort").ok()?,
            connect_port: parse_port(obj, "connectPort").ok()?,
            last_connect_port: parse_port(obj, "lastConnectPort").ok()?,
            direct_port: parse_port(obj, "directPort").ok()?,
            last_direct_port: parse_port(obj, "lastDirectPort").ok()?,
            last_error: parse_opt_string(obj, "lastError").ok()?,
        })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(p) = self.protocol {
            obj.insert("protocol".to_owned(), Value::from(p));
        }
        if let Some(pid) = self.supervisor_pid {
            obj.insert("supervisorPid".to_owned(), Value::from(pid));
        }
        if let Some(p) = self.port {
            obj.insert("port".to_owned(), Value::from(p));
        }
        if let Some(p) = self.last_port {
            obj.insert("lastPort".to_owned(), Value::from(p));
        }
        if let Some(p) = self.connect_port {
            obj.insert("connectPort".to_owned(), Value::from(p));
        }
        if let Some(p) = self.last_connect_port {
            obj.insert("lastConnectPort".to_owned(), Value::from(p));
        }
        if let Some(p) = self.direct_port {
            obj.insert("directPort".to_owned(), Value::from(p));
        }
        if let Some(p) = self.last_direct_port {
            obj.insert("lastDirectPort".to_owned(), Value::from(p));
        }
        if let Some(ref e) = self.last_error {
            obj.insert("lastError".to_owned(), Value::String(e.clone()));
        }
        Value::Object(obj)
    }
}

/// Registered launch entry in `frontdoor/sessions/<pid>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct FrontDoorSession {
    pub pid: u32,
    pub started_at: u64,
    pub token: String,
    pub supervisor_pid: Option<u32>,
    pub session_id: Option<String>,
    pub identity: Option<String>,
    pub models: Option<Value>,
    pub config_dir: Option<String>,
    pub claude_version: Option<String>,
}

impl FrontDoorSession {
    /// Strictly parses a session registry record, validating `models` against `GlobalConfigSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !check_allowed_keys(
            obj,
            &[
                "pid",
                "startedAt",
                "token",
                "supervisorPid",
                "sessionId",
                "identity",
                "models",
                "configDir",
                "claudeVersion",
            ],
        ) {
            return None;
        }
        let pid = parse_u32_pos(obj, "pid").ok()??;
        let started_at = parse_u64_nonneg(obj, "startedAt").ok()??;
        let token = parse_non_empty_string(obj, "token").ok()??;
        let supervisor_pid = parse_u32_pos(obj, "supervisorPid").ok()?;
        let session_id = parse_non_empty_string(obj, "sessionId").ok()?;
        let identity = parse_non_empty_string(obj, "identity").ok()?;
        let models = match obj.get("models") {
            Some(m) => {
                if !validate_models_value(m) {
                    return None;
                }
                Some(m.clone())
            }
            None => None,
        };
        let config_dir = parse_non_empty_string(obj, "configDir").ok()?;
        let claude_version = parse_non_empty_string(obj, "claudeVersion").ok()?;

        Some(Self {
            pid,
            started_at,
            token,
            supervisor_pid,
            session_id,
            identity,
            models,
            config_dir,
            claude_version,
        })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("pid".to_owned(), Value::from(self.pid));
        obj.insert("startedAt".to_owned(), Value::from(self.started_at));
        obj.insert("token".to_owned(), Value::String(self.token.clone()));
        if let Some(sp) = self.supervisor_pid {
            obj.insert("supervisorPid".to_owned(), Value::from(sp));
        }
        if let Some(ref sid) = self.session_id {
            obj.insert("sessionId".to_owned(), Value::String(sid.clone()));
        }
        if let Some(ref id) = self.identity {
            obj.insert("identity".to_owned(), Value::String(id.clone()));
        }
        if let Some(ref m) = self.models {
            obj.insert("models".to_owned(), m.clone());
        }
        if let Some(ref cd) = self.config_dir {
            obj.insert("configDir".to_owned(), Value::String(cd.clone()));
        }
        if let Some(ref cv) = self.claude_version {
            obj.insert("claudeVersion".to_owned(), Value::String(cv.clone()));
        }
        Value::Object(obj)
    }
}

fn validate_models_value(value: &Value) -> bool {
    parse_global_config(&json!({ "models": value }), &agent_shim_host::is_time_zone).is_ok()
}

/// Unique launch identity (`pid`, `startedAt`) pairing `FrontDoorLaunch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrontDoorLaunch {
    pub pid: u32,
    pub started_at: u64,
}

impl FrontDoorLaunch {
    #[must_use]
    pub const fn key_parts(self) -> (u32, u64) {
        (self.pid, self.started_at)
    }
}

/// Token-free session projection safe for logs, `status`, idle checks, and events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontDoorSessionSummary {
    pub pid: u32,
    pub started_at: u64,
    pub supervisor_pid: Option<u32>,
}

/// Extra details attached when a launcher registers a session with the front door.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrontDoorSessionDetails {
    pub session_id: String,
    pub identity: Option<String>,
    pub models: Option<Value>,
    pub config_dir: Option<String>,
    pub claude_version: Option<String>,
}

/// Direct listener port record for one supervisor (`<pid>.json` in `frontdoor/direct`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontDoorDirectRecord {
    pub pid: u32,
    pub direct_port: u16,
}

/// Codex home record for one supervisor (`frontdoor/codex-homes/<pid>.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorCodexRecord {
    pub codex_home: String,
    pub generation: String,
}

/// Start-lock holder record (`frontdoor/start.lock`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartLockRecord {
    pub pid: u32,
    pub at: u64,
}

/// Main-loop route target recorded beside a launch's session file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchRouteKind {
    Anthropic,
    Provider { provider: String },
}

/// Route and metadata facts about a launch's main loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteContext {
    pub kind: LaunchRouteKind,
    pub credential: Option<String>,
    pub requested_model: Option<String>,
    pub served_model: Option<String>,
    pub moved_by_override: bool,
    pub chosen_provider: Option<String>,
}

impl RouteContext {
    #[must_use]
    pub fn anthropic() -> Self {
        Self {
            kind: LaunchRouteKind::Anthropic,
            credential: None,
            requested_model: None,
            served_model: None,
            moved_by_override: false,
            chosen_provider: None,
        }
    }

    #[must_use]
    pub fn provider(name: impl Into<String>) -> Self {
        Self {
            kind: LaunchRouteKind::Provider {
                provider: name.into(),
            },
            credential: None,
            requested_model: None,
            served_model: None,
            moved_by_override: false,
            chosen_provider: None,
        }
    }

    fn validate_context_text(val: &Option<String>, field: &str) -> Result<(), String> {
        if let Some(s) = val {
            let count = s.chars().count();
            if count == 0 || count > MAX_CONTEXT_TEXT_LENGTH {
                return Err(format!("route context field {field} out of bounds"));
            }
        }
        Ok(())
    }

    fn route_json(&self) -> Result<Value, String> {
        match &self.kind {
            LaunchRouteKind::Anthropic => Ok(json!({ "kind": "anthropic" })),
            LaunchRouteKind::Provider { provider } => {
                if provider.is_empty() {
                    return Err("provider name in route context cannot be empty".to_owned());
                }
                Ok(json!({ "kind": "provider", "provider": provider }))
            }
        }
    }

    fn facts_json(&self) -> Result<Map<String, Value>, String> {
        Self::validate_context_text(&self.credential, "credential")?;
        Self::validate_context_text(&self.requested_model, "requestedModel")?;
        Self::validate_context_text(&self.served_model, "servedModel")?;
        Self::validate_context_text(&self.chosen_provider, "chosenProvider")?;
        let mut facts = Map::new();
        if let Some(ref v) = self.credential {
            facts.insert("credential".to_owned(), Value::String(v.clone()));
        }
        if let Some(ref v) = self.requested_model {
            facts.insert("requestedModel".to_owned(), Value::String(v.clone()));
        }
        if let Some(ref v) = self.served_model {
            facts.insert("servedModel".to_owned(), Value::String(v.clone()));
        }
        if self.moved_by_override {
            facts.insert("movedBy".to_owned(), Value::String("override".to_owned()));
        }
        if let Some(ref v) = self.chosen_provider {
            facts.insert("chosenProvider".to_owned(), Value::String(v.clone()));
        }
        Ok(facts)
    }
}

/// Store abstraction for reading/writing per-launch main-loop route files.
pub trait MainLoopRouteStore: Send + Sync {
    /// Reads the stored route for `launch`, or `None` when absent / belonging to a prior start.
    ///
    /// # Errors
    ///
    /// Returns an error description when a route file exists but is unreadable, malformed, or newer.
    fn read(
        &self,
        launch: FrontDoorLaunch,
        log: &dyn Fn(&str),
    ) -> Result<Option<RouteContext>, LocalStateFault>;
    /// Persists `context` for `launch` iff the session record still matches `launch.started_at`.
    fn write(&self, launch: FrontDoorLaunch, context: &RouteContext) -> Result<(), String>;
    /// Returns a cheap `(route_stat)|(facts_stat)` fingerprint without reading JSON.
    fn identity(&self, launch: FrontDoorLaunch, log: &dyn Fn(&str)) -> Option<String>;
}

/// Filesystem-backed main-loop route store with deduplicated diagnostic logging per launch.
pub struct FsMainLoopRouteStore {
    fs: Arc<dyn DoorFs>,
    sessions_dir: PathBuf,
    failing_stat: std::sync::Mutex<HashSet<String>>,
    bad_facts: std::sync::Mutex<HashSet<String>>,
}

impl std::fmt::Debug for FsMainLoopRouteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsMainLoopRouteStore")
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

impl FsMainLoopRouteStore {
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, sessions_dir: PathBuf) -> Self {
        Self {
            fs,
            sessions_dir,
            failing_stat: std::sync::Mutex::new(HashSet::new()),
            bad_facts: std::sync::Mutex::new(HashSet::new()),
        }
    }
}

impl MainLoopRouteStore for FsMainLoopRouteStore {
    fn read(
        &self,
        launch: FrontDoorLaunch,
        log: &dyn Fn(&str),
    ) -> Result<Option<RouteContext>, LocalStateFault> {
        let key = launch_key_of(launch);
        read_launch_route(self.fs.as_ref(), &self.sessions_dir, launch, &|msg| {
            let first = self
                .bad_facts
                .lock()
                .map(|mut s| s.insert(key.clone()))
                .unwrap_or(true);
            if first {
                log(&format!(
                    "front door: could not read the facts recorded for launch {}'s main loop ({msg}), so its route is used without them",
                    launch.pid
                ));
            }
        })
    }

    fn write(&self, launch: FrontDoorLaunch, context: &RouteContext) -> Result<(), String> {
        write_launch_route(self.fs.as_ref(), &self.sessions_dir, launch, context)
    }

    fn identity(&self, launch: FrontDoorLaunch, log: &dyn Fn(&str)) -> Option<String> {
        let key = launch_key_of(launch);
        let route_path = self.sessions_dir.join(launch_route_name(launch.pid));
        let facts_path = self.sessions_dir.join(launch_facts_name(launch.pid));
        match (
            self.fs.lstat_fingerprint(&route_path),
            self.fs.lstat_fingerprint(&facts_path),
        ) {
            (Ok(route_fp), Ok(facts_fp)) => {
                if let Ok(mut guard) = self.failing_stat.lock() {
                    guard.remove(&key);
                }
                let fmt = |fp: Option<FileFingerprint>| match fp {
                    Some(f) => format!("{}:{}", f.mtime_ms, f.size_bytes),
                    None => "-".to_owned(),
                };
                route_fp.map(|_| format!("{}|{}", fmt(route_fp), fmt(facts_fp)))
            }
            (Err(err), _) | (_, Err(err)) => {
                let first = self
                    .failing_stat
                    .lock()
                    .map(|mut s| s.insert(key))
                    .unwrap_or(true);
                if first {
                    log(&format!(
                        "front door: could not stat where launch {}'s main loop went, so a route another door writes may go unseen until its next main-loop request: {err}",
                        launch.pid
                    ));
                }
                None
            }
        }
    }
}

/// Returns `"<pid>-<startedAt>"`.
#[must_use]
pub fn launch_key_of(launch: FrontDoorLaunch) -> String {
    format!("{}-{}", launch.pid, launch.started_at)
}

/// Filename of a PID's session record (`<pid>.json`).
#[must_use]
pub fn session_record_name(pid: u32) -> String {
    format!("{pid}.json")
}

/// Returns `true` iff `name` matches `<positive-pid>.json`.
#[must_use]
pub fn is_session_record_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    !stem.is_empty() && !stem.starts_with('0') && stem.bytes().all(|b| b.is_ascii_digit())
}

fn launch_route_name(pid: u32) -> String {
    format!("{pid}.route.json")
}

fn launch_facts_name(pid: u32) -> String {
    format!("{pid}.context.json")
}

/// `http://127.0.0.1:<port>`
#[must_use]
pub fn direct_origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Direct loopback origin from `state.direct_port` or `state.last_direct_port`.
#[must_use]
pub fn front_door_origin(state: Option<&FrontDoorState>) -> Option<String> {
    let s = state?;
    s.direct_port.or(s.last_direct_port).map(direct_origin)
}

/// Strips secret token from a session record, keeping `(pid, startedAt, supervisorPid)`.
#[must_use]
pub const fn summary_of(session: &FrontDoorSession) -> FrontDoorSessionSummary {
    FrontDoorSessionSummary {
        pid: session.pid,
        started_at: session.started_at,
        supervisor_pid: session.supervisor_pid,
    }
}

/// Reads `frontdoor/state.json`. Passes transient errors through when `pass_transient` is `true`.
///
/// # Errors
///
/// Only returns `Err` if `pass_transient` is `true` and the read failed transiently.
pub fn read_front_door_state(
    fs: &dyn DoorFs,
    state_file: &Path,
    pass_transient: bool,
) -> io::Result<Option<FrontDoorState>> {
    let raw = match fs.read_file_utf8(state_file) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            if pass_transient && is_transient_read_error(&err) {
                return Err(err);
            }
            return Ok(None);
        }
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    Ok(FrontDoorState::from_json(&val))
}

/// Writes `frontdoor/state.json` atomically with private permissions.
///
/// # Errors
///
/// Returns any underlying filesystem error.
pub fn write_front_door_state(
    fs: &dyn DoorFs,
    state_file: &Path,
    state: &FrontDoorState,
) -> io::Result<()> {
    if let Some(parent) = state_file.parent() {
        fs.mkdirp(parent)?;
    }
    let text = agent_shim_core::config_store::json_pretty(&state.to_json());
    fs.write_file_private(state_file, &format!("{text}\n"))
}

/// Reads one session record file (`sessions_dir/<name>`).
///
/// # Errors
///
/// Only returns `Err` when `pass_transient` is `true` and reading failed transiently.
pub fn read_front_door_session_record(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    name: &str,
    pass_transient: bool,
) -> io::Result<Option<FrontDoorSession>> {
    let path = sessions_dir.join(name);
    let raw = match fs.read_file_utf8(&path) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            if pass_transient && is_transient_read_error(&err) {
                return Err(err);
            }
            return Ok(None);
        }
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    Ok(FrontDoorSession::from_json(&val))
}

/// Writes a session record atomically (`0700` dir, `0600` file), removing any prior `.route.json`
/// and `.context.json` left by an earlier launch that held the same PID.
///
/// # Errors
///
/// Returns any underlying filesystem error.
pub fn write_front_door_session(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    session: &FrontDoorSession,
) -> io::Result<()> {
    fs.mkdir_private(sessions_dir)?;
    fs.remove_recursive(&sessions_dir.join(launch_route_name(session.pid)))?;
    fs.remove_recursive(&sessions_dir.join(launch_facts_name(session.pid)))?;
    let text = agent_shim_core::config_store::json_pretty(&session.to_json());
    fs.write_file_private(
        &sessions_dir.join(session_record_name(session.pid)),
        &format!("{text}\n"),
    )
}

/// Lists all valid session summaries sorted ascending by PID (never exposes capability tokens), and none when the registry does not exist.
///
/// # Errors
///
/// Returns the filesystem error when the registry cannot be listed, which says nothing about whether a launch is using the door.
pub fn list_front_door_sessions(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
) -> io::Result<Vec<FrontDoorSessionSummary>> {
    let entries = fs.readdir(sessions_dir)?;
    let mut sessions = Vec::new();
    for name in entries {
        if !is_session_record_name(&name) {
            continue;
        }
        if let Ok(Some(record)) = read_front_door_session_record(fs, sessions_dir, &name, false) {
            sessions.push(summary_of(&record));
        }
    }
    sessions.sort_by_key(|s| s.pid);
    Ok(sessions)
}

fn route_file_pid(name: &str) -> Option<u32> {
    let stem = name
        .strip_suffix(".route.json")
        .or_else(|| name.strip_suffix(".context.json"))?;
    if stem.is_empty() || stem.starts_with('0') || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// Removes `<pid>.json`, `<pid>.route.json`, and `<pid>.context.json`. Idempotent.
pub fn remove_front_door_session(fs: &dyn DoorFs, sessions_dir: &Path, pid: u32) {
    let _ = fs.remove_recursive(&sessions_dir.join(session_record_name(pid)));
    let _ = fs.remove_recursive(&sessions_dir.join(launch_route_name(pid)));
    let _ = fs.remove_recursive(&sessions_dir.join(launch_facts_name(pid)));
}

/// Prunes every listed session whose PID is no longer live according to `is_running`, plus any
/// orphaned `<pid>.route.json` / `<pid>.context.json` files without a sibling `<pid>.json` record.
#[must_use]
pub fn prune_dead_front_door_sessions(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    listed: &[FrontDoorSessionSummary],
    is_running: &dyn Fn(u32) -> bool,
) -> Vec<u32> {
    let mut removed = Vec::new();
    for session in listed {
        if !is_running(session.pid) {
            remove_front_door_session(fs, sessions_dir, session.pid);
            removed.push(session.pid);
        }
    }
    if let Ok(names) = fs.readdir(sessions_dir) {
        let present: HashSet<&str> = names.iter().map(String::as_str).collect();
        for name in &names {
            if let Some(pid) = route_file_pid(name)
                && !present.contains(session_record_name(pid).as_str())
            {
                let _ = fs.remove_recursive(&sessions_dir.join(name));
            }
        }
    }
    removed
}

/// Writes `<pid>.context.json` (if any facts) followed by `<pid>.route.json`, only while
/// `<pid>.json` still matches `launch.started_at`.
///
/// # Errors
///
/// Returns an error if validation fails or disk writes fail.
pub fn write_launch_route(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    launch: FrontDoorLaunch,
    context: &RouteContext,
) -> Result<(), String> {
    let facts = context.facts_json()?;
    let route = context.route_json()?;

    let existing =
        read_front_door_session_record(fs, sessions_dir, &session_record_name(launch.pid), false)
            .ok()
            .flatten();
    if existing.is_none_or(|s| s.started_at != launch.started_at) {
        return Ok(());
    }

    fs.mkdir_private(sessions_dir)
        .map_err(|err| err.to_string())?;
    let facts_file = sessions_dir.join(launch_facts_name(launch.pid));
    if facts.is_empty() {
        // Facts left behind would be read as this route's.
        fs.remove_recursive(&facts_file)
            .map_err(|err| err.to_string())?;
    } else {
        let facts_doc = json!({
            "version": LAUNCH_FACTS_FILE_VERSION,
            "startedAt": launch.started_at,
            "facts": Value::Object(facts),
        });
        fs.write_file_private(&facts_file, &format!("{facts_doc}\n"))
            .map_err(|err| err.to_string())?;
    }
    let route_doc = json!({
        "version": LAUNCH_ROUTE_FILE_VERSION,
        "startedAt": launch.started_at,
        "route": route,
    });
    fs.write_file_private(
        &sessions_dir.join(launch_route_name(launch.pid)),
        &format!("{route_doc}\n"),
    )
    .map_err(|err| err.to_string())
}

/// Reads `<pid>.route.json` and optional `<pid>.context.json` for `launch`.
///
/// # Errors
///
/// Returns an error if the route file exists and cannot be read, is invalid JSON, has a newer
/// version than [`LAUNCH_ROUTE_FILE_VERSION`], or violates the route schema.
pub fn read_launch_route(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    launch: FrontDoorLaunch,
    facts_problem: &dyn Fn(&str),
) -> Result<Option<RouteContext>, LocalStateFault> {
    let name = launch_route_name(launch.pid);
    let Some(text) = fs
        .read_file_utf8(&sessions_dir.join(&name))
        .map_err(|err| LocalStateFault::from_io(&err))?
    else {
        return Ok(None);
    };
    let unusable =
        || LocalStateFault::Config(format!("{name} is not a route file this door reads"));
    let json: Value = serde_json::from_str(&text)
        .map_err(|_| LocalStateFault::Config(format!("{name} is not JSON")))?;
    let obj = json.as_object().ok_or_else(unusable)?;
    if let Some(ver) = obj.get("version").and_then(Value::as_u64)
        && ver > LAUNCH_ROUTE_FILE_VERSION
    {
        return Err(LocalStateFault::Config(format!(
            "{name} is version {ver}, written by a newer door than this one reads (version {LAUNCH_ROUTE_FILE_VERSION})"
        )));
    }
    if !check_allowed_keys(obj, &["version", "startedAt", "route"])
        || obj.get("version").and_then(Value::as_u64) != Some(LAUNCH_ROUTE_FILE_VERSION)
    {
        return Err(unusable());
    }
    let Some(started_at) = obj.get("startedAt").and_then(Value::as_u64) else {
        return Err(unusable());
    };
    let Some(route_obj) = obj.get("route").and_then(Value::as_object) else {
        return Err(unusable());
    };
    let kind = match route_obj.get("kind").and_then(Value::as_str) {
        Some("anthropic") if check_allowed_keys(route_obj, &["kind"]) => LaunchRouteKind::Anthropic,
        Some("provider") if check_allowed_keys(route_obj, &["kind", "provider"]) => {
            let Some(p) = parse_non_empty_string(route_obj, "provider").ok().flatten() else {
                return Err(unusable());
            };
            LaunchRouteKind::Provider { provider: p }
        }
        _ => return Err(unusable()),
    };
    if started_at != launch.started_at {
        return Ok(None);
    }

    let mut ctx = RouteContext {
        kind,
        credential: None,
        requested_model: None,
        served_model: None,
        moved_by_override: false,
        chosen_provider: None,
    };
    read_launch_facts_into(fs, sessions_dir, launch, facts_problem, &mut ctx)?;
    Ok(Some(ctx))
}

fn read_launch_facts_into(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    launch: FrontDoorLaunch,
    facts_problem: &dyn Fn(&str),
    ctx: &mut RouteContext,
) -> Result<(), LocalStateFault> {
    let name = launch_facts_name(launch.pid);
    let Some(text) = fs
        .read_file_utf8(&sessions_dir.join(&name))
        .map_err(|err| LocalStateFault::from_io(&err))?
    else {
        return Ok(());
    };
    let Ok(json) = serde_json::from_str::<Value>(&text) else {
        facts_problem(&format!("{name} is not JSON"));
        return Ok(());
    };
    let Some(obj) = json.as_object() else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    if !check_allowed_keys(obj, &["version", "startedAt", "facts"])
        || obj.get("version").and_then(Value::as_u64) != Some(LAUNCH_FACTS_FILE_VERSION)
    {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    }
    let Some(started_at) = obj.get("startedAt").and_then(Value::as_u64) else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    let Some(facts) = obj.get("facts").and_then(Value::as_object) else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    if !check_allowed_keys(
        facts,
        &[
            "credential",
            "requestedModel",
            "servedModel",
            "movedBy",
            "chosenProvider",
        ],
    ) {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    }
    let Ok(credential) = parse_context_text(facts, "credential") else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    let Ok(requested_model) = parse_context_text(facts, "requestedModel") else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    let Ok(served_model) = parse_context_text(facts, "servedModel") else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    let Ok(chosen_provider) = parse_context_text(facts, "chosenProvider") else {
        facts_problem(&format!("{name} is not a facts file this door reads"));
        return Ok(());
    };
    let moved_by_override = match facts.get("movedBy") {
        Some(v) => {
            if v.as_str() != Some("override") {
                facts_problem(&format!("{name} is not a facts file this door reads"));
                return Ok(());
            }
            true
        }
        None => false,
    };

    if started_at == launch.started_at {
        ctx.credential = credential;
        ctx.requested_model = requested_model;
        ctx.served_model = served_model;
        ctx.moved_by_override = moved_by_override;
        ctx.chosen_provider = chosen_provider;
    }
    Ok(())
}

/// Records one door's direct listener port under `<records_dir>/<pid>.json`.
///
/// # Errors
///
/// Returns any underlying filesystem error.
pub fn write_front_door_direct_record(
    fs: &dyn DoorFs,
    records_dir: &Path,
    record: FrontDoorDirectRecord,
) -> io::Result<()> {
    fs.mkdirp(records_dir)?;
    let doc = json!({ "directPort": record.direct_port });
    fs.write_file_private(
        &records_dir.join(format!("{}.json", record.pid)),
        &format!("{doc}\n"),
    )
}

/// Removes a door's direct record. Idempotent.
pub fn remove_front_door_direct_record(fs: &dyn DoorFs, records_dir: &Path, pid: u32) {
    let _ = fs.remove_recursive(&records_dir.join(format!("{pid}.json")));
}

fn record_pid(file: &str) -> Option<u32> {
    let stem = file.strip_suffix(".json")?;
    if stem.is_empty() || stem.starts_with('0') || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// Lists all valid `frontdoor/direct/<pid>.json` records sorted ascending by PID, and none when the directory does not exist.
///
/// # Errors
///
/// Returns the filesystem error when the directory cannot be listed, which says nothing about which doors are running.
pub fn list_front_door_direct_records(
    fs: &dyn DoorFs,
    records_dir: &Path,
) -> io::Result<Vec<FrontDoorDirectRecord>> {
    let entries = fs.readdir(records_dir)?;
    let mut records = Vec::new();
    for file in entries {
        let Some(pid) = record_pid(&file) else {
            continue;
        };
        let Ok(Some(raw)) = fs.read_file_utf8(&records_dir.join(&file)) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        if check_allowed_keys(obj, &["directPort"])
            && let Ok(Some(direct_port)) = parse_port(obj, "directPort")
        {
            records.push(FrontDoorDirectRecord { pid, direct_port });
        }
    }
    records.sort_by_key(|r| r.pid);
    Ok(records)
}

fn direct_temp_writer_pid(file: &str) -> Option<u32> {
    let rest = file.strip_suffix(".tmp")?;
    let (pid_part, writer_part) = rest.split_once(".json.")?;
    if pid_part.is_empty()
        || pid_part.starts_with('0')
        || !pid_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if writer_part.is_empty()
        || writer_part.starts_with('0')
        || !writer_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    writer_part.parse().ok()
}

/// Removes malformed `<pid>.json` direct records and stale `<pid>.json.<writer>.tmp` files.
pub fn prune_malformed_front_door_direct_files(
    fs: &dyn DoorFs,
    records_dir: &Path,
    is_running: &dyn Fn(u32) -> bool,
) {
    let Ok(files) = fs.readdir(records_dir) else {
        return;
    };
    for file in files {
        let stale_tmp = direct_temp_writer_pid(&file).is_some_and(|w| !is_running(w));
        let malformed = record_pid(&file).is_some()
            && fs
                .read_file_utf8(&records_dir.join(&file))
                .ok()
                .flatten()
                .is_some_and(|raw| {
                    serde_json::from_str::<Value>(&raw)
                        .ok()
                        .and_then(|v| {
                            let obj = v.as_object()?;
                            check_allowed_keys(obj, &["directPort"])
                                .then(|| parse_port(obj, "directPort").ok().flatten())
                                .flatten()
                        })
                        .is_none()
                });
        if stale_tmp || malformed {
            let _ = fs.remove_recursive(&records_dir.join(&file));
        }
    }
}

/// Marks `pid` as draining under `markers_dir/<pid>`.
///
/// # Errors
///
/// Returns any underlying filesystem error.
pub fn mark_front_door_draining(fs: &dyn DoorFs, markers_dir: &Path, pid: u32) -> io::Result<()> {
    fs.mkdirp(markers_dir)?;
    fs.write_file_private(&markers_dir.join(pid.to_string()), "\n")
}

/// Removes draining marker for `pid`. Idempotent.
pub fn unmark_front_door_draining(fs: &dyn DoorFs, markers_dir: &Path, pid: u32) {
    let _ = fs.remove_recursive(&markers_dir.join(pid.to_string()));
}

/// Returns sorted PIDs currently marked draining and alive, and none when no door has ever drained.
///
/// # Errors
///
/// Returns the filesystem error when the markers cannot be listed.
pub fn list_draining_front_doors(
    fs: &dyn DoorFs,
    markers_dir: &Path,
    is_running: &dyn Fn(u32) -> bool,
) -> io::Result<Vec<u32>> {
    let mut pids: Vec<u32> = fs
        .readdir(markers_dir)?
        .into_iter()
        .filter_map(|f| {
            (!f.is_empty() && !f.starts_with('0') && f.bytes().all(|b| b.is_ascii_digit()))
                .then(|| f.parse::<u32>().ok())
                .flatten()
        })
        .filter(|&pid| is_running(pid))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// Writes `frontdoor/codex-homes/<pid>.json`.
///
/// # Errors
///
/// Returns any underlying filesystem error.
pub fn write_front_door_codex_home(
    fs: &dyn DoorFs,
    frontdoor_dir: &Path,
    pid: u32,
    codex_home: &str,
    generation: &str,
) -> io::Result<()> {
    let dir = frontdoor_dir.join("codex-homes");
    fs.mkdirp(&dir)?;
    let doc = json!({ "codexHome": codex_home, "generation": generation });
    fs.write_file_private(&dir.join(format!("{pid}.json")), &format!("{doc}\n"))
}

pub(crate) fn is_uuid_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

/// Reads `frontdoor/codex-homes/<pid>.json`, validating UUID format and absolute `codexHome`.
///
/// # Errors
///
/// Only returns `Err` if `pass_transient` is `true` and reading failed transiently.
pub fn read_front_door_codex_record(
    fs: &dyn DoorFs,
    frontdoor_dir: &Path,
    pid: u32,
    pass_transient: bool,
) -> io::Result<Option<FrontDoorCodexRecord>> {
    let path = frontdoor_dir
        .join("codex-homes")
        .join(format!("{pid}.json"));
    let raw = match fs.read_file_utf8(&path) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            if pass_transient && is_transient_read_error(&err) {
                return Err(err);
            }
            return Ok(None);
        }
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    if !check_allowed_keys(obj, &["codexHome", "generation"]) {
        return Ok(None);
    }
    let Ok(Some(codex_home)) = parse_non_empty_string(obj, "codexHome") else {
        return Ok(None);
    };
    let Ok(Some(generation)) = parse_non_empty_string(obj, "generation") else {
        return Ok(None);
    };
    if !is_uuid_like(&generation) || !Path::new(&codex_home).is_absolute() {
        return Ok(None);
    }
    Ok(Some(FrontDoorCodexRecord {
        codex_home,
        generation,
    }))
}

/// Removes `frontdoor/codex-homes/<pid>.json`. Idempotent.
pub fn remove_front_door_codex_home(fs: &dyn DoorFs, frontdoor_dir: &Path, pid: u32) {
    let _ = fs.remove_recursive(
        &frontdoor_dir
            .join("codex-homes")
            .join(format!("{pid}.json")),
    );
}

/// Reads `frontdoor/start.lock` (`{"pid": <u32>, "at": <u64>}`), or `None` if absent/invalid.
#[must_use]
pub fn read_start_lock(fs: &dyn DoorFs, lock_file: &Path) -> Option<StartLockRecord> {
    let raw = fs.read_file_utf8(lock_file).ok()??;
    let val = serde_json::from_str::<Value>(&raw).ok()?;
    let obj = val.as_object()?;
    let pid = parse_u32_pos(obj, "pid").ok()??;
    let at = parse_u64_nonneg(obj, "at").ok()??;
    Some(StartLockRecord { pid, at })
}

/// Converts a map of `FrontDoorSession` keyed by PID into sorted summaries.
#[must_use]
pub fn sorted_summaries(by_pid: &BTreeMap<u32, FrontDoorSession>) -> Vec<FrontDoorSessionSummary> {
    by_pid.values().map(summary_of).collect()
}

/// The catalogue directory owned by one supervisor generation (`catalogue/supervisors/<pid>/<uuid>`).
///
/// # Errors
///
/// Returns `io::ErrorKind::InvalidInput` if `generation` is not UUID-shaped.
pub fn catalogue_generation_dir(
    catalogue_dir: &Path,
    supervisor_pid: u32,
    generation: &str,
) -> io::Result<PathBuf> {
    if !is_uuid_like(generation) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid supervisor catalogue generation id: {generation}"),
        ));
    }
    Ok(catalogue_dir
        .join("supervisors")
        .join(supervisor_pid.to_string())
        .join(generation))
}

/// Removes abandoned supervisor catalogue generation directories while preserving the current
/// generation, other live supervisors, and unrecognised entries (`pruneAbandonedCatalogueGenerations`).
pub async fn prune_abandoned_catalogue_generations<F, Fut>(
    fs: &dyn DoorFs,
    catalogue_dir: &Path,
    own_pid: u32,
    generation: &str,
    running_among: F,
) where
    F: FnOnce(Vec<u32>) -> Fut,
    Fut: Future<Output = HashSet<u32>>,
{
    let root = catalogue_dir.join("supervisors");
    let entries = fs.readdir(&root).unwrap_or_default();
    let mut owners = Vec::new();
    for entry in entries {
        if let Ok(pid) = entry.parse::<u32>()
            && pid > 0
            && pid.to_string() == entry
            && fs.is_dir(&root.join(&entry))
        {
            owners.push(pid);
        }
    }
    let running = running_among(owners.clone()).await;
    for pid in owners {
        if pid != own_pid && running.contains(&pid) {
            continue;
        }
        let dir = root.join(pid.to_string());
        for entry in fs.readdir(&dir).unwrap_or_default() {
            let candidate = dir.join(&entry);
            if is_uuid_like(&entry)
                && (pid != own_pid || entry != generation)
                && fs.is_dir(&candidate)
            {
                let _ = fs.remove_recursive(&candidate);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(name: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "agent-shim-door-state-{name}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&p);
            Self(p)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn state_and_session_roundtrip_and_strict_rejection() {
        let tmp = TempRoot::new("roundtrip");
        let fs = RealDoorFs;
        let state_file = tmp.0.join("frontdoor").join("state.json");
        let state = FrontDoorState {
            protocol: Some(FRONT_DOOR_PROTOCOL),
            supervisor_pid: Some(4242),
            port: Some(47_001),
            last_port: Some(47_001),
            connect_port: Some(47_002),
            last_connect_port: Some(47_002),
            direct_port: Some(47_003),
            last_direct_port: Some(47_003),
            last_error: None,
        };
        write_front_door_state(&fs, &state_file, &state).unwrap();
        assert_eq!(
            read_front_door_state(&fs, &state_file, false).unwrap(),
            Some(state.clone())
        );
        assert_eq!(
            front_door_origin(Some(&state)),
            Some("http://127.0.0.1:47003".to_owned())
        );

        // Reject unknown field / bad port
        assert_eq!(FrontDoorState::from_json(&json!({"port": 70_000})), None);
        assert_eq!(FrontDoorState::from_json(&json!({"extra": 1})), None);

        let sessions_dir = tmp.0.join("frontdoor").join("sessions");
        let session = FrontDoorSession {
            pid: 99,
            started_at: 1_700_000_000,
            token: "cap-secret".to_owned(),
            supervisor_pid: Some(4242),
            session_id: Some("sess-1".to_owned()),
            identity: Some("id-work".to_owned()),
            models: Some(json!({"hide": ["claude-2"]})),
            config_dir: Some("/home/u/.claude".to_owned()),
            claude_version: Some("2.1.100".to_owned()),
        };
        write_front_door_session(&fs, &sessions_dir, &session).unwrap();
        let summaries = list_front_door_sessions(&fs, &sessions_dir).unwrap();
        assert_eq!(
            summaries,
            vec![FrontDoorSessionSummary {
                pid: 99,
                started_at: 1_700_000_000,
                supervisor_pid: Some(4242),
            }]
        );
        // Invalid models rejected strictly
        assert_eq!(
            FrontDoorSession::from_json(&json!({
                "pid": 99,
                "startedAt": 1,
                "token": "t",
                "models": {"unknownField": true}
            })),
            None
        );
    }

    #[test]
    fn route_store_persists_separately_and_prunes_dead_and_orphans() {
        let tmp = TempRoot::new("routes");
        let fs = Arc::new(RealDoorFs);
        let sessions_dir = tmp.0.join("sessions");
        let s1 = FrontDoorSession {
            pid: 100,
            started_at: 500,
            token: "tok-100".to_owned(),
            supervisor_pid: Some(10),
            session_id: Some("s100".to_owned()),
            identity: None,
            models: None,
            config_dir: None,
            claude_version: None,
        };
        write_front_door_session(fs.as_ref(), &sessions_dir, &s1).unwrap();

        let store =
            FsMainLoopRouteStore::new(Arc::clone(&fs) as Arc<dyn DoorFs>, sessions_dir.clone());
        let launch = FrontDoorLaunch {
            pid: 100,
            started_at: 500,
        };
        let mut ctx = RouteContext::provider("openrouter");
        ctx.requested_model = Some("sonnet".to_owned());
        ctx.served_model = Some("openai/gpt-5".to_owned());
        ctx.moved_by_override = true;
        ctx.chosen_provider = Some("anthropic".to_owned());
        store.write(launch, &ctx).unwrap();
        assert!(store.identity(launch, &|_| {}).is_some());
        assert_eq!(store.read(launch, &|_| {}).unwrap(), Some(ctx));

        // Mismatched startedAt returns None
        assert_eq!(
            store
                .read(
                    FrontDoorLaunch {
                        pid: 100,
                        started_at: 999
                    },
                    &|_| {}
                )
                .unwrap(),
            None
        );

        // Orphan route file without session record is pruned cleanly
        fs.write_file_private(
            &sessions_dir.join("777.route.json"),
            r#"{"version":1,"startedAt":1,"route":{"kind":"anthropic"}}"#,
        )
        .unwrap();
        let listed = list_front_door_sessions(fs.as_ref(), &sessions_dir).unwrap();
        let pruned =
            prune_dead_front_door_sessions(fs.as_ref(), &sessions_dir, &listed, &|pid| pid != 100);
        assert_eq!(pruned, vec![100]);
        assert!(
            list_front_door_sessions(fs.as_ref(), &sessions_dir)
                .unwrap()
                .is_empty()
        );
        assert!(fs.readdir(&sessions_dir).unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_abandoned_catalogue_generations_preserves_live_and_non_uuid_entries() {
        let tmp = TempRoot::new("catalogue-prune");
        let fs = RealDoorFs;
        let catalogue_dir = tmp.0.join("catalogue");
        let supervisors = catalogue_dir.join("supervisors");
        let own_pid = 400u32;
        let own_gen = "11111111-1111-4111-8111-111111111111";
        let old_own_gen = "22222222-2222-4222-8222-222222222222";
        let live_other_gen = "33333333-3333-4333-8333-333333333333";
        let dead_other_gen = "44444444-4444-4444-8444-444444444444";

        let own_current = catalogue_generation_dir(&catalogue_dir, own_pid, own_gen).unwrap();
        let own_old = catalogue_generation_dir(&catalogue_dir, own_pid, old_own_gen).unwrap();
        let live_dir = catalogue_generation_dir(&catalogue_dir, 401, live_other_gen).unwrap();
        let dead_dir = catalogue_generation_dir(&catalogue_dir, 402, dead_other_gen).unwrap();
        let dead_non_uuid = supervisors.join("402").join("notes");
        let bogus_owner = supervisors.join("not-a-pid");
        let file_under_dead = supervisors
            .join("402")
            .join("55555555-5555-4555-8555-555555555555");

        for d in [
            &own_current,
            &own_old,
            &live_dir,
            &dead_dir,
            &dead_non_uuid,
            &bogus_owner,
        ] {
            fs.mkdirp(d).unwrap();
        }
        fs.write_file_private(&file_under_dead, "not a dir\n")
            .unwrap();

        prune_abandoned_catalogue_generations(
            &fs,
            &catalogue_dir,
            own_pid,
            own_gen,
            |pids| async move {
                assert!(pids.contains(&400));
                assert!(pids.contains(&401));
                assert!(pids.contains(&402));
                assert!(!pids.contains(&0));
                HashSet::from([401])
            },
        )
        .await;

        assert!(own_current.exists(), "own current generation kept");
        assert!(
            !own_old.exists(),
            "previous generation under own pid removed"
        );
        assert!(live_dir.exists(), "other live supervisor generation kept");
        assert!(!dead_dir.exists(), "dead supervisor uuid dir removed");
        assert!(dead_non_uuid.exists(), "non-uuid dir preserved");
        assert!(bogus_owner.exists(), "non-pid owner dir preserved");
        assert!(file_under_dead.exists(), "non-dir uuid entry preserved");
    }
}
