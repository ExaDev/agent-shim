//! Remote Control session tracker, owner-only credential store, live usage state, Claude Code session registry reader, and WebSocket frame reader.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim_core::agents::live_tasks::{LiveTask, apply_agent_task_event};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sha256::{hex, sha256};
use bytes::Bytes;
use http::HeaderMap;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use agent_shim_net::http_client::channel_body;

use crate::events::{
    DOOR_EVENT_SOURCE_RC, DoorEventHub, DoorSubscriptionGuard, RcPendingRetireReason,
    RcSessionEndReason, RcSessionEventLog, RcSessionTransition, RcStreamEvent,
};
use crate::rc_questions::{RcPendingQuestion, RcQuestionParse, rc_questions_of_tool_request};
use crate::rc_writes::{
    RcObservedCredential, RcPendingAnswerMeta, RcPendingClaimToken, RcWriteStatePort,
    inject_rc_client_payload,
};
use crate::route::{FrontDoorRoute, ModelChoice, RoutedRequest, RoutedResponse};
use crate::state::DoorFs;

/// Header name returned on 409 conflict when a Remote Control worker is superseded.
pub const CONFLICT_REASON_HEADER: &str = "x-ccr-conflict-reason";
/// Authorization prefix distinguishing user OAuth bearers from worker JWTs.
pub const OAUTH_AUTHORIZATION_PREFIX: &str = "Bearer sk-ant-oat";
/// The shortest a session is held with nothing observed of it, and the bound for one that has announced no heartbeat interval: two missed heartbeats at the service's first interval, and the margin.
pub const RC_IDLE_EXPIRY_MS: f64 = 45_000.0;
/// How many heartbeats in a row a session may miss before the door stops holding it.
const RC_MISSED_HEARTBEATS_TOLERATED: f64 = 2.0;
/// The slack over the missed heartbeats tolerated.
const RC_IDLE_MARGIN_MS: f64 = 5_000.0;
/// The most of a session create's answer that is read for the session's id.
const RC_CREATE_RESPONSE_CAP_BYTES: usize = 8_192;
/// Maximum simultaneous pending control requests held per session.
pub const RC_PENDING_PER_SESSION_MAX: usize = 64;
/// Maximum UTF-16 code units kept verbatim as a pending request ID before hashing for tombstones.
pub const RC_REQUEST_ID_MAX_CHARS: usize = 128;
/// Maximum retired/dropped request tombstones retained per session in FIFO order.
pub const RC_RETIRED_TOMBSTONES_MAX: usize = 128;
/// Maximum UTF-16 code units retained in a pending request summary excerpt.
pub const RC_PENDING_SUMMARY_EXCERPT_CHARS: usize = 300;
/// Maximum request/response body bytes buffered for metadata inspection (`64 KiB`).
pub const RC_REQUEST_PARSE_CAP_BYTES: usize = 64 * 1024;
/// Maximum Claude Code registry file size (`8 KiB`) before ignoring as untrusted/corrupt.
pub const RC_REGISTRY_ENTRY_MAX_BYTES: usize = 8192;

#[must_use]
fn system_now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor())
}

#[must_use]
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `text` kept to `max_chars` UTF-16 code units, as `rcExcerpt` keeps it: one that is longer is cut on a code point boundary and marked with `...`.
#[must_use]
pub fn rc_excerpt(text: &str, max_chars: usize) -> String {
    if utf16_len(text) <= max_chars {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut units = 0_usize;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > max_chars {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

#[must_use]
fn is_safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[must_use]
pub fn is_oauth_authorization(auth: &str) -> bool {
    auth.starts_with(OAUTH_AUTHORIZATION_PREFIX)
}

// ===========================================================================
// 1. Credential & Sequence Cursor Store
// ===========================================================================

/// Durable per-session storage for client-half OAuth credentials and highest confirmed stream sequence cursor.
pub trait RcCredentialStore: Send + Sync {
    fn read(&self, session_id: &str) -> Option<RcObservedCredential>;
    fn write(&self, session_id: &str, credential: &RcObservedCredential);
    fn read_cursor(&self, session_id: &str) -> Option<u64>;
    fn write_cursor(&self, session_id: &str, highest_sequence_num: u64);
    fn remove(&self, session_id: &str);
}

/// Owner-only (`0o600` / `0o700`) JSON credential store backed by [`DoorFs`].
pub struct FsRcCredentialStore {
    fs: Arc<dyn DoorFs>,
    dir: PathBuf,
    io_lock: Mutex<()>,
}

impl FsRcCredentialStore {
    /// Creates the store under `dir`, ensuring `dir` exists with private permissions.
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, dir: PathBuf) -> Self {
        let _ = fs.mkdir_private(&dir);
        Self {
            fs,
            dir,
            io_lock: Mutex::new(()),
        }
    }

    fn file_for(&self, session_id: &str) -> PathBuf {
        self.dir.join(format!("{session_id}.json"))
    }

    fn read_parsed(&self, session_id: &str) -> Option<Map<String, Value>> {
        if !is_safe_session_id(session_id) {
            return None;
        }
        let raw = self.fs.read_file_utf8(&self.file_for(session_id)).ok()??;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        parsed.as_object().cloned()
    }

    fn cred_from_map(map: &Map<String, Value>) -> Option<RcObservedCredential> {
        let auth = map
            .get("authorization")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_owned();
        let anthropic_version = map
            .get("anthropicVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let anthropic_client_platform = map
            .get("anthropicClientPlatform")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(RcObservedCredential {
            authorization: Some(auth),
            anthropic_version,
            anthropic_client_platform,
        })
    }

    fn cursor_from_map(map: &Map<String, Value>) -> Option<u64> {
        map.get("highestSequenceNum").and_then(Value::as_u64)
    }

    fn write_record(
        &self,
        session_id: &str,
        cred: Option<&RcObservedCredential>,
        cursor: Option<u64>,
    ) {
        let mut obj = Map::new();
        if let Some(c) = cred {
            if let Some(ref auth) = c.authorization {
                obj.insert("authorization".to_owned(), Value::String(auth.clone()));
            }
            if let Some(ref ver) = c.anthropic_version {
                obj.insert("anthropicVersion".to_owned(), Value::String(ver.clone()));
            }
            if let Some(ref plat) = c.anthropic_client_platform {
                obj.insert(
                    "anthropicClientPlatform".to_owned(),
                    Value::String(plat.clone()),
                );
            }
        }
        if let Some(seq) = cursor {
            obj.insert("highestSequenceNum".to_owned(), Value::from(seq));
        }
        {
            let mut json_text = agent_shim_core::config_store::json_pretty(&Value::Object(obj));
            json_text.push('\n');
            let _ = self
                .fs
                .write_file_private(&self.file_for(session_id), &json_text);
        }
    }
}

impl RcCredentialStore for FsRcCredentialStore {
    fn read(&self, session_id: &str) -> Option<RcObservedCredential> {
        let _guard = self.io_lock.lock().ok()?;
        let map = self.read_parsed(session_id)?;
        Self::cred_from_map(&map)
    }

    fn write(&self, session_id: &str, credential: &RcObservedCredential) {
        if !is_safe_session_id(session_id) {
            return;
        }
        if credential
            .authorization
            .as_deref()
            .is_none_or(str::is_empty)
        {
            return;
        }
        let Ok(_guard) = self.io_lock.lock() else {
            return;
        };
        let existing_cursor = self
            .read_parsed(session_id)
            .and_then(|m| Self::cursor_from_map(&m));
        self.write_record(session_id, Some(credential), existing_cursor);
    }

    fn read_cursor(&self, session_id: &str) -> Option<u64> {
        let _guard = self.io_lock.lock().ok()?;
        let map = self.read_parsed(session_id)?;
        Self::cursor_from_map(&map)
    }

    fn write_cursor(&self, session_id: &str, highest_sequence_num: u64) {
        if !is_safe_session_id(session_id) {
            return;
        }
        let Ok(_guard) = self.io_lock.lock() else {
            return;
        };
        let existing_cred = self
            .read_parsed(session_id)
            .and_then(|m| Self::cred_from_map(&m));
        self.write_record(
            session_id,
            existing_cred.as_ref(),
            Some(highest_sequence_num),
        );
    }

    fn remove(&self, session_id: &str) {
        if !is_safe_session_id(session_id) {
            return;
        }
        let Ok(_guard) = self.io_lock.lock() else {
            return;
        };
        let _ = self.fs.remove_recursive(&self.file_for(session_id));
    }
}

// ===========================================================================
// 2. Live Rate-Limit State from RC Stream
// ===========================================================================

/// Extracts validated `rate_limit_info` from a published [`RcStreamEvent`] (`rcRateLimitInfoOf`),
/// preserving known fields and any additional fields verbatim.
#[must_use]
pub fn rc_rate_limit_info_of(event: &RcStreamEvent) -> Option<Value> {
    let env_obj = event.envelope.as_object()?;
    let payload = env_obj.get("payload")?.as_object()?;
    if payload.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = payload.get("rate_limit_info")?.as_object()?;
    info.get("status")?.as_str()?;
    // A field the schema types must hold that type when present; the rest of the family rides through unread.
    let typed = |object: &Map<String, Value>, keys: &[&str], holds: fn(&Value) -> bool| {
        keys.iter().all(|key| object.get(*key).is_none_or(holds))
    };
    let numbers = ["resetsAt", "utilization", "overageResetsAt"];
    let texts = ["rateLimitType", "overageStatus"];
    if !typed(info, &numbers, Value::is_number)
        || !typed(info, &texts, Value::is_string)
        || !typed(info, &["isUsingOverage"], Value::is_boolean)
    {
        return None;
    }
    if let Some(windows) = info.get("unifiedWindows") {
        let windows = windows.as_object()?;
        for name in ["five_hour", "seven_day", "seven_day_overage_included"] {
            let Some(window) = windows.get(name) else {
                continue;
            };
            if !typed(
                window.as_object()?,
                &["utilization", "resetsAt"],
                Value::is_number,
            ) {
                return None;
            }
        }
    }
    Some(Value::Object(info.clone()))
}

#[derive(Default)]
struct LiveUsageState {
    entries: Vec<Value>,
}

/// Live per-session rate-limit tracker subscribed to [`DoorEventHub`] (`createRcLiveUsage`).
pub struct RcLiveUsage {
    state: Arc<Mutex<LiveUsageState>>,
    _sub: DoorSubscriptionGuard,
}

impl RcLiveUsage {
    /// Subscribes to `hub`'s `"rc"` source and files every valid `rate_limit_event`.
    #[must_use]
    pub fn new(hub: &DoorEventHub, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        let state = Arc::new(Mutex::new(LiveUsageState::default()));
        let state_cb = Arc::clone(&state);
        let sub = hub.subscribe(Some(&[DOOR_EVENT_SOURCE_RC.to_owned()]), move |event| {
            let Some(session) = event.payload.get("session").and_then(Value::as_str) else {
                return;
            };
            let Some(envelope) = event.payload.get("envelope") else {
                return;
            };
            let stream_event = RcStreamEvent {
                session: session.to_owned(),
                envelope: envelope.clone(),
            };
            let Some(rate_limit) = rc_rate_limit_info_of(&stream_event) else {
                return;
            };
            let entry = json!({
                "session": session,
                "observedAt": now_ms(),
                "rateLimit": rate_limit,
            });
            if let Ok(mut guard) = state_cb.lock() {
                guard
                    .entries
                    .retain(|e| e.get("session").and_then(Value::as_str) != Some(session));
                guard.entries.push(entry);
            }
        });
        Self { state, _sub: sub }
    }

    #[must_use]
    pub fn live_of(&self, session_id: Option<&str>) -> Vec<Value> {
        let Ok(guard) = self.state.lock() else {
            return Vec::new();
        };
        match session_id {
            None => guard.entries.clone(),
            Some(sid) => guard
                .entries
                .iter()
                .filter(|e| e.get("session").and_then(Value::as_str) == Some(sid))
                .cloned()
                .collect(),
        }
    }

    #[must_use]
    pub fn latest_of(&self) -> Option<Value> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.entries.last().cloned())
    }
}

// ===========================================================================
// 3. Claude Code Session Registry Reader
// ===========================================================================

/// Stat summary returned by [`RcSessionRegistryFs::stat_entry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryStat {
    pub regular: bool,
    pub size_bytes: u64,
}

/// Abstract filesystem interface for [`RcSessionRegistryReader`] preventing blocks on FIFOs or
/// following untrusted symlinks (`RcSessionRegistryFs`).
pub trait RcSessionRegistryFs: Send + Sync {
    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>>;
    fn read_file_utf8(&self, file: &Path) -> io::Result<Option<String>>;
    fn realpath(&self, candidate: &Path) -> Option<PathBuf>;
    fn stat_entry(&self, candidate: &Path) -> io::Result<Option<RegistryStat>>;
}

/// Production registry filesystem using `symlink_metadata` (`lstat`) so symlinks, FIFOs,
/// sockets, devices, and directories are never opened.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealRcSessionRegistryFs;

impl RcSessionRegistryFs for RealRcSessionRegistryFs {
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

    fn read_file_utf8(&self, file: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(file) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn realpath(&self, candidate: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(candidate).ok()
    }

    fn stat_entry(&self, candidate: &Path) -> io::Result<Option<RegistryStat>> {
        #[cfg(unix)]
        {
            match agent_shim_os::fs::lstat(candidate) {
                Ok(None) => Ok(None),
                Ok(Some(info)) => Ok(Some(RegistryStat {
                    regular: matches!(info.kind, agent_shim_os::fs::StatKind::File),
                    size_bytes: info.size,
                })),
                Err(err) => Err(err),
            }
        }
        #[cfg(not(unix))]
        {
            match std::fs::symlink_metadata(candidate) {
                Ok(meta) => Ok(Some(RegistryStat {
                    regular: meta.file_type().is_file(),
                    size_bytes: meta.len(),
                })),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }
    }
}

/// Checks whether a single PID is currently alive on this OS.
#[must_use]
pub fn is_pid_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        agent_shim_os::process::running_among(&[pid]).contains(&pid)
    }
    #[cfg(windows)]
    {
        agent_shim_win::process::running_among(&[pid]).contains(&pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// One configured identity's name + Claude configuration directory searched by
/// [`RcSessionRegistryReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcRegistryIdentity {
    pub name: String,
    pub config_dir: PathBuf,
}

/// Facts joined from `<configDir>/sessions/<pid>.json` for a tracked `cse_...` session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcRegisteredSession {
    pub pid: u32,
    pub local_session_id: Option<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub identity: Option<String>,
}

/// Lists identity config directories under `paths.identities_dir`, tolerating malformed or
/// duplicate-named entries (`rcRegistryIdentitiesOf`).
#[must_use]
pub fn rc_registry_identities_of(paths: &LayoutPaths) -> Vec<RcRegistryIdentity> {
    let base = Path::new(&paths.identities_dir);
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let id_file = dir.join("identity.json");
        let name = std::fs::read_to_string(&id_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
            .filter(|s| !s.is_empty())
            .or_else(|| entry.file_name().to_str().map(str::to_owned));
        if let Some(name) = name {
            out.push(RcRegistryIdentity {
                name,
                config_dir: dir,
            });
        }
    }
    out
}

/// Reads `<configDir>/sessions/<pid>.json` across configured identities, mapping `cse_...` ->
/// [`RcRegisteredSession`].
pub struct RcSessionRegistryReader {
    fs: Arc<dyn RcSessionRegistryFs>,
    identities: Arc<dyn Fn() -> Vec<RcRegistryIdentity> + Send + Sync>,
    is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
}

impl RcSessionRegistryReader {
    #[must_use]
    pub fn new(
        fs: Arc<dyn RcSessionRegistryFs>,
        identities: Arc<dyn Fn() -> Vec<RcRegistryIdentity> + Send + Sync>,
        is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            fs,
            identities,
            is_running,
        }
    }

    /// Reads all live registry entries, deduplicating shared canonical directories and preferring
    /// higher `updatedAt` timestamps when two live files claim the same `cse_` ID.
    #[must_use]
    pub fn read(&self) -> HashMap<String, RcRegisteredSession> {
        let listed = (self.identities)();
        // Group identities by canonicalized sessions dir so symlink-shared dirs emit identity = None.
        let mut dir_owners: Vec<(PathBuf, Option<String>, usize)> = Vec::new();
        let mut by_real: HashMap<PathBuf, usize> = HashMap::new();
        for ident in listed {
            let sessions_dir = ident.config_dir.join("sessions");
            let canonical = self
                .fs
                .realpath(&sessions_dir)
                .unwrap_or_else(|| sessions_dir.clone());
            if let Some(&idx) = by_real.get(&canonical) {
                dir_owners[idx].2 += 1;
                dir_owners[idx].1 = None;
            } else {
                let idx = dir_owners.len();
                by_real.insert(canonical.clone(), idx);
                dir_owners.push((canonical, Some(ident.name), 1));
            }
        }

        let mut winners: HashMap<String, (f64, RcRegisteredSession)> = HashMap::new();
        for (dir, owner, _count) in dir_owners {
            let Ok(names) = self.fs.readdir(&dir) else {
                continue;
            };
            for file_name in names {
                if !is_registry_entry_filename(&file_name) {
                    continue;
                }
                let entry_path = dir.join(&file_name);
                let Ok(Some(stat)) = self.fs.stat_entry(&entry_path) else {
                    continue;
                };
                if !stat.regular || stat.size_bytes > RC_REGISTRY_ENTRY_MAX_BYTES as u64 {
                    continue;
                }
                let Ok(Some(raw)) = self.fs.read_file_utf8(&entry_path) else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let Some(obj) = parsed.as_object() else {
                    continue;
                };
                let Some(pid_u64) = obj.get("pid").and_then(Value::as_u64) else {
                    continue;
                };
                let Ok(pid) = u32::try_from(pid_u64) else {
                    continue;
                };
                if pid == 0 || !(self.is_running)(pid) {
                    continue;
                }
                let Some(bridge_raw) = obj
                    .get("bridgeSessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let cse_id = if let Some(rest) = bridge_raw.strip_prefix("session_") {
                    format!("cse_{rest}")
                } else {
                    bridge_raw.to_owned()
                };
                let updated_at = obj
                    .get("updatedAt")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                let rec = RcRegisteredSession {
                    pid,
                    local_session_id: obj
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    cwd: obj
                        .get("cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    name: obj
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    identity: owner.clone(),
                };
                match winners.get(&cse_id) {
                    Some((prev_ts, _)) if *prev_ts > updated_at => {}
                    _ => {
                        winners.insert(cse_id, (updated_at, rec));
                    }
                }
            }
        }

        winners.into_iter().map(|(k, (_, v))| (k, v)).collect()
    }
}

fn is_registry_entry_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())
}

/// Enriches status JSON objects with `pid`, `name`, `cwd`, and `identity` from `registry`
/// (`withRegisteredSessionFacts`), preserving door-observed `identity` and init-stated `cwd`.
#[must_use]
pub fn with_registered_session_facts(
    statuses: Vec<Value>,
    registry: &HashMap<String, RcRegisteredSession>,
) -> Vec<Value> {
    statuses
        .into_iter()
        .map(|mut status| {
            let Some(obj) = status.as_object_mut() else {
                return status;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_owned) else {
                return status;
            };
            let Some(reg) = registry.get(&id) else {
                return status;
            };
            if !obj.contains_key("pid") {
                obj.insert("pid".to_owned(), Value::from(reg.pid));
            }
            if !obj.contains_key("cwd")
                && let Some(ref cwd) = reg.cwd
            {
                obj.insert("cwd".to_owned(), Value::String(cwd.clone()));
            }
            if !obj.contains_key("name")
                && let Some(ref name) = reg.name
            {
                obj.insert("name".to_owned(), Value::String(name.clone()));
            }
            if !obj.contains_key("identity")
                && let Some(ref identity) = reg.identity
            {
                obj.insert("identity".to_owned(), Value::String(identity.clone()));
            }
            status
        })
        .collect()
}

/// Resolves stored identity directory IDs on status items to human-readable identity names,
/// dropping unknown/stale identity IDs (`withIdentityNames`).
#[must_use]
pub fn with_identity_names(
    statuses: Vec<Value>,
    name_of: impl Fn(&str) -> Option<String>,
) -> Vec<Value> {
    statuses
        .into_iter()
        .map(|mut status| {
            if let Some(obj) = status.as_object_mut()
                && let Some(raw_id) = obj
                    .get("identity")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            {
                if let Some(resolved) = name_of(&raw_id) {
                    obj.insert("identity".to_owned(), Value::String(resolved));
                } else {
                    obj.shift_remove("identity");
                }
            }
            status
        })
        .collect()
}

/// Lazily enriches tracker statuses with identity names first, then registry facts only when
/// `statuses` is non-empty (`rcStatusWithRegistry`).
#[must_use]
pub fn rc_status_with_registry(
    statuses: Vec<Value>,
    read_registry: impl FnOnce() -> HashMap<String, RcRegisteredSession>,
    name_of: impl Fn(&str) -> Option<String>,
) -> Vec<Value> {
    if statuses.is_empty() {
        return statuses;
    }
    let named = with_identity_names(statuses, name_of);
    let reg = read_registry();
    with_registered_session_facts(named, &reg)
}

// ===========================================================================
// 4. WebSocket Frame Reader
// ===========================================================================

/// WebSocket opcode per RFC 6455 section 5.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsOpcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl WsOpcode {
    #[must_use]
    pub fn from_nibble(n: u8) -> Option<Self> {
        match n & 0x0F {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }
}

/// One assembled WebSocket data/control message delivered by [`WsFrameReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsFrame {
    pub opcode: WsOpcode,
    pub payload: Vec<u8>,
}

/// Default cap (`16 MiB`) on buffered bytes or assembled WebSocket message payload.
pub const WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Streaming RFC 6455 frame reader handling arbitrary TCP/TLS chunking, masking, and fragmented text/binary messages.
pub struct WsFrameReader {
    buf: Vec<u8>,
    frag_opcode: Option<WsOpcode>,
    frag_buf: Vec<u8>,
    max_bytes: usize,
}

impl Default for WsFrameReader {
    fn default() -> Self {
        Self::new(WS_MAX_MESSAGE_BYTES)
    }
}

impl WsFrameReader {
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            frag_opcode: None,
            frag_buf: Vec::new(),
            max_bytes,
        }
    }

    /// Feeds incoming bytes and returns all complete WebSocket messages decoded so far.
    ///
    /// # Errors
    ///
    /// Returns an error on malformed opcodes, fragmented control frames, unexpected continuation
    /// frames, or payloads exceeding `max_bytes`.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<WsFrame>, String> {
        if self.buf.len().saturating_add(chunk.len()) > self.max_bytes * 2 {
            return Err("WebSocket read buffer exceeded limit".to_owned());
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut offset = 0_usize;

        while self.buf.len().saturating_sub(offset) >= 2 {
            let b0 = self.buf[offset];
            let b1 = self.buf[offset + 1];
            let fin = (b0 & 0x80) != 0;
            let Some(opcode) = WsOpcode::from_nibble(b0) else {
                return Err(format!("unsupported WebSocket opcode 0x{:x}", b0 & 0x0F));
            };
            let masked = (b1 & 0x80) != 0;
            let mut len_code = usize::from(b1 & 0x7F);
            let mut hdr_len = 2_usize;

            if len_code == 126 {
                if self.buf.len() - offset < 4 {
                    break;
                }
                len_code = usize::from(u16::from_be_bytes([
                    self.buf[offset + 2],
                    self.buf[offset + 3],
                ]));
                hdr_len = 4;
            } else if len_code == 127 {
                if self.buf.len() - offset < 10 {
                    break;
                }
                let raw = u64::from_be_bytes([
                    self.buf[offset + 2],
                    self.buf[offset + 3],
                    self.buf[offset + 4],
                    self.buf[offset + 5],
                    self.buf[offset + 6],
                    self.buf[offset + 7],
                    self.buf[offset + 8],
                    self.buf[offset + 9],
                ]);
                let Ok(as_usize) = usize::try_from(raw) else {
                    return Err("WebSocket frame length overflows usize".to_owned());
                };
                len_code = as_usize;
                hdr_len = 10;
            }
            if len_code > self.max_bytes {
                return Err(format!(
                    "WebSocket frame length {len_code} exceeds cap {}",
                    self.max_bytes
                ));
            }
            let mask_len = if masked { 4 } else { 0 };
            let Some(total_len) = hdr_len
                .checked_add(mask_len)
                .and_then(|v| v.checked_add(len_code))
            else {
                return Err("WebSocket frame length arithmetic overflow".to_owned());
            };
            if self.buf.len() - offset < total_len {
                break;
            }

            let mut payload = self.buf[offset + hdr_len + mask_len..offset + total_len].to_vec();
            if masked {
                let mask = &self.buf[offset + hdr_len..offset + hdr_len + 4];
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            offset += total_len;

            let is_control = matches!(opcode, WsOpcode::Close | WsOpcode::Ping | WsOpcode::Pong);
            if is_control {
                if !fin {
                    return Err("fragmented WebSocket control frame".to_owned());
                }
                out.push(WsFrame { opcode, payload });
                continue;
            }

            match opcode {
                WsOpcode::Continuation => {
                    let Some(initial_op) = self.frag_opcode else {
                        return Err("unexpected WebSocket continuation frame".to_owned());
                    };
                    if self.frag_buf.len().saturating_add(payload.len()) > self.max_bytes {
                        return Err("fragmented WebSocket message exceeds cap".to_owned());
                    }
                    self.frag_buf.extend_from_slice(&payload);
                    if fin {
                        self.frag_opcode = None;
                        out.push(WsFrame {
                            opcode: initial_op,
                            payload: std::mem::take(&mut self.frag_buf),
                        });
                    }
                }
                WsOpcode::Text | WsOpcode::Binary => {
                    if self.frag_opcode.is_some() {
                        return Err(
                            "new WebSocket data frame while fragmented message open".to_owned()
                        );
                    }
                    if fin {
                        out.push(WsFrame { opcode, payload });
                    } else {
                        self.frag_opcode = Some(opcode);
                        self.frag_buf = payload;
                    }
                }
                WsOpcode::Close | WsOpcode::Ping | WsOpcode::Pong => unreachable!(),
            }
        }

        if offset > 0 {
            self.buf.drain(..offset);
        }
        Ok(out)
    }
}

// ===========================================================================
// 5. Remote Control Session Tracker
// ===========================================================================

/// HTTP headers/metadata captured on one exchange targeting Remote Control endpoints.
#[derive(Clone, Debug)]
pub struct ObservedRcExchangeInput {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub identity: Option<String>,
}

/// Streaming exchange observer returned by [`RcSessionTracker::observe_exchange`].
pub trait RcExchangeObserver: Send + Sync {
    fn on_request_chunk(&self, chunk: &[u8]);
    fn on_request_end(&self);
    fn on_response(&self, status: u16, headers: &BTreeMap<String, String>);
    fn on_body_chunk(&self, chunk: &[u8]);
    fn on_end(&self);
}

#[derive(Clone, Debug)]
struct PendingEntry {
    request_id: String,
    kind: String,
    summary: String,
    tool_input: Option<Value>,
    is_question: bool,
    questions: Vec<RcPendingQuestion>,
    unanswerable: Option<String>,
    oversized: bool,
    observed_at: f64,
    /// Its place among everything the tracker has seen born, which tells a request a report came before from one it came after.
    observed_sequence: u64,
}

impl PendingEntry {
    fn to_summary_json(&self, session_id: &str) -> Value {
        let mut obj = Map::new();
        obj.insert("sessionId".to_owned(), Value::String(session_id.to_owned()));
        obj.insert(
            "requestId".to_owned(),
            Value::String(self.request_id.clone()),
        );
        obj.insert("type".to_owned(), Value::String(self.kind.clone()));
        obj.insert("summary".to_owned(), Value::String(self.summary.clone()));
        if !self.questions.is_empty() {
            obj.insert(
                "questions".to_owned(),
                Value::Array(
                    self.questions
                        .iter()
                        .map(RcPendingQuestion::to_json)
                        .collect(),
                ),
            );
        }
        if self.oversized {
            obj.insert("oversized".to_owned(), Value::Bool(true));
        }
        if let Some(ref reason) = self.unanswerable {
            obj.insert("unanswerable".to_owned(), Value::String(reason.clone()));
        }
        obj.insert("observedAt".to_owned(), Value::from(self.observed_at));
        Value::Object(obj)
    }

    fn to_answer_meta(&self) -> RcPendingAnswerMeta {
        RcPendingAnswerMeta {
            request_id: self.request_id.clone(),
            summary: self.summary.clone(),
            kind: self.kind.clone(),
            tool_input: self.tool_input.clone(),
            is_question: self.is_question,
            questions: self.questions.clone(),
            unanswerable: self.unanswerable.clone(),
            oversized: self.oversized,
        }
    }
}

#[derive(Default)]
struct BoundedTombstones {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl BoundedTombstones {
    fn key_for(request_id: &str) -> String {
        if utf16_len(request_id) <= RC_REQUEST_ID_MAX_CHARS {
            request_id.to_owned()
        } else {
            hex(&sha256(request_id.as_bytes()))
        }
    }

    fn contains(&self, request_id: &str) -> bool {
        let key = Self::key_for(request_id);
        self.set.contains(&key)
    }

    fn insert(&mut self, request_id: &str) {
        let key = Self::key_for(request_id);
        if self.set.contains(&key) {
            return;
        }
        if self.order.len() >= RC_RETIRED_TOMBSTONES_MAX
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.set.insert(key);
    }
}

struct SessionEntry {
    id: String,
    created_at: f64,
    last_seen_at: f64,
    oauth_authorization: Option<String>,
    anthropic_version: Option<String>,
    anthropic_client_platform: Option<String>,
    worker_state: Option<(String, f64)>,
    worker_idle_seconds: Option<(f64, f64)>,
    heartbeat_interval_ms: Option<f64>,
    worker_epoch: Option<f64>,
    identity: Option<String>,
    model: Option<String>,
    cwd: Option<String>,
    pending: Vec<PendingEntry>,
    pending_dropped: u64,
    retired: BoundedTombstones,
    dropped: BoundedTombstones,
    highest_sequence_num: Option<u64>,
}

impl SessionEntry {
    /// How long the session is held with nothing observed: longer for one whose own heartbeats are further apart.
    fn idle_bound_ms(&self, idle_ms: f64) -> f64 {
        self.heartbeat_interval_ms.map_or(idle_ms, |interval| {
            idle_ms.max(RC_MISSED_HEARTBEATS_TOLERATED * interval + RC_IDLE_MARGIN_MS)
        })
    }

    /// Pending requests, oldest first.
    fn pending_sorted(&self) -> Vec<&PendingEntry> {
        let mut pending: Vec<&PendingEntry> = self.pending.iter().collect();
        pending.sort_by(|a, b| {
            a.observed_at
                .total_cmp(&b.observed_at)
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        pending
    }

    fn to_summary_json(&self) -> Value {
        json!({
            "id": self.id,
            "createdAt": self.created_at,
            "lastSeenAt": self.last_seen_at,
        })
    }

    fn to_status_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        obj.insert("createdAt".to_owned(), Value::from(self.created_at));
        obj.insert("lastSeenAt".to_owned(), Value::from(self.last_seen_at));
        if let Some((ref state, at)) = self.worker_state {
            obj.insert(
                "workerState".to_owned(),
                json!({ "value": state, "observedAt": at }),
            );
        }
        if let Some((idle_sec, at)) = self.worker_idle_seconds {
            obj.insert(
                "workerIdleSeconds".to_owned(),
                json!({ "value": idle_sec, "observedAt": at }),
            );
        }
        let pending_vals: Vec<Value> = self
            .pending_sorted()
            .into_iter()
            .map(|p| p.to_summary_json(&self.id))
            .collect();
        obj.insert("pending".to_owned(), Value::Array(pending_vals));
        if let Some(ref ident) = self.identity {
            obj.insert("identity".to_owned(), Value::String(ident.clone()));
        }
        if let Some(ref model) = self.model {
            obj.insert("model".to_owned(), Value::String(model.clone()));
        }
        if let Some(ref cwd) = self.cwd {
            obj.insert("cwd".to_owned(), Value::String(cwd.clone()));
        }
        if self.pending_dropped > 0 {
            obj.insert(
                "pendingDropped".to_owned(),
                Value::from(self.pending_dropped),
            );
        }
        Value::Object(obj)
    }

    fn credential(&self) -> RcObservedCredential {
        RcObservedCredential {
            authorization: self.oauth_authorization.clone(),
            anthropic_version: self.anthropic_version.clone(),
            anthropic_client_platform: self.anthropic_client_platform.clone(),
        }
    }
}

/// Callback invoked on every [`RcSessionTransition`] produced by the tracker.
pub type RcTransitionHookFn = Arc<dyn Fn(&RcSessionTransition) + Send + Sync>;
/// Callback invoked on every accepted `worker/events` payload (`(session_id, identity, payload)`).
pub type RcWorkerEventHookFn = Arc<dyn Fn(&str, Option<&str>, &Map<String, Value>) + Send + Sync>;

/// Optional callbacks fired on Remote Control session lifecycle events (used by `RcStreamHub`
/// and [`crate::rc_mirror::RcTapMirror`]).
#[derive(Clone, Default)]
pub struct RcTrackerHooks {
    pub on_transition: Option<RcTransitionHookFn>,
    pub on_worker_event: Option<RcWorkerEventHookFn>,
}

/// Configuration for [`RcSessionTracker`].
pub struct RcTrackerConfig {
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub idle_ms: f64,
    pub store: Option<Arc<dyn RcCredentialStore>>,
    pub event_log: Option<Arc<RcSessionEventLog>>,
    pub hooks: RcTrackerHooks,
}

impl Default for RcTrackerConfig {
    fn default() -> Self {
        Self {
            now_ms: Arc::new(system_now_ms),
            idle_ms: RC_IDLE_EXPIRY_MS,
            store: None,
            event_log: None,
            hooks: RcTrackerHooks::default(),
        }
    }
}

struct TrackerInner {
    sessions: HashMap<String, SessionEntry>,
    tasks: HashMap<String, Vec<LiveTask>>,
    claimed: HashSet<(String, String)>,
    observation_sequence: u64,
}

impl TrackerInner {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            tasks: HashMap::new(),
            claimed: HashSet::new(),
            observation_sequence: 0,
        }
    }
}

/// Thread-safe Remote Control session tracker observing wire traffic, client stream events, and WebSocket frames.
pub struct RcSessionTracker {
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    idle_ms: f64,
    store: Option<Arc<dyn RcCredentialStore>>,
    event_log: Option<Arc<RcSessionEventLog>>,
    hooks: Arc<Mutex<RcTrackerHooks>>,
    inner: Arc<Mutex<TrackerInner>>,
}

#[derive(Default)]
struct DeferredEffects {
    transitions: Vec<RcSessionTransition>,
    remove_store: Vec<String>,
    write_store: Vec<(String, RcObservedCredential)>,
    worker_events: Vec<(String, Option<String>, Map<String, Value>)>,
}

impl RcSessionTracker {
    #[must_use]
    pub fn new(config: RcTrackerConfig) -> Arc<Self> {
        Arc::new(Self {
            now_ms: config.now_ms,
            idle_ms: config.idle_ms,
            store: config.store,
            event_log: config.event_log,
            hooks: Arc::new(Mutex::new(config.hooks)),
            inner: Arc::new(Mutex::new(TrackerInner::new())),
        })
    }

    /// Replaces or attaches lifecycle hooks (used once `RcStreamHub` is constructed after
    /// tracker creation).
    pub fn set_hooks(&self, hooks: RcTrackerHooks) {
        if let Ok(mut guard) = self.hooks.lock() {
            *guard = hooks;
        }
    }

    fn flush_effects(&self, effects: DeferredEffects) {
        for id in effects.remove_store {
            if let Some(ref store) = self.store {
                store.remove(&id);
            }
        }
        for (id, cred) in effects.write_store {
            if let Some(ref store) = self.store {
                store.write(&id, &cred);
            }
        }
        if let Some(ref log) = self.event_log {
            for t in &effects.transitions {
                log.append(t.clone());
            }
        }
        let hooks = self.hooks.lock().ok().map(|h| h.clone());
        if let Some(h) = hooks {
            if let Some(ref cb) = h.on_transition {
                for t in &effects.transitions {
                    cb(t);
                }
            }
            if let Some(ref cb) = h.on_worker_event {
                for (session_id, identity, payload) in &effects.worker_events {
                    cb(session_id, identity.as_deref(), payload);
                }
            }
        }
    }

    /// Drops expired sessions (`now - last_seen_at >= idle_ms`), keeping stored credentials intact.
    pub fn sweep_expired(&self) {
        let now = (self.now_ms)();
        let mut effects = DeferredEffects::default();
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            Self::prune_expired_locked(&mut inner, now, self.idle_ms, &mut effects);
        }
        self.flush_effects(effects);
    }

    fn prune_expired_locked(
        inner: &mut TrackerInner,
        now: f64,
        idle_ms: f64,
        effects: &mut DeferredEffects,
    ) {
        let expired_ids: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, s)| now - s.last_seen_at >= s.idle_bound_ms(idle_ms))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            Self::remove_session_locked(inner, &id, RcSessionEndReason::Expired, now, effects);
        }
    }

    fn remove_session_locked(
        inner: &mut TrackerInner,
        session_id: &str,
        reason: RcSessionEndReason,
        at: f64,
        effects: &mut DeferredEffects,
    ) {
        let Some(entry) = inner.sessions.remove(session_id) else {
            return;
        };
        inner.tasks.remove(session_id);
        inner.claimed.retain(|(sid, _)| sid != session_id);
        for p in entry.pending {
            effects
                .transitions
                .push(RcSessionTransition::PendingRetired {
                    session: session_id.to_owned(),
                    request_id: p.request_id,
                    reason: RcPendingRetireReason::SessionEnded,
                    at,
                });
        }
        effects.transitions.push(RcSessionTransition::SessionEnded {
            session: session_id.to_owned(),
            reason,
            at,
        });
    }

    fn touch_or_insert_session(
        inner: &mut TrackerInner,
        store: Option<&dyn RcCredentialStore>,
        session_id: &str,
        now: f64,
        facts: &ExchangeFacts,
        effects: &mut DeferredEffects,
    ) {
        let is_new = !inner.sessions.contains_key(session_id);
        if is_new {
            let seeded = store.and_then(|s| s.read(session_id));
            let seeded_seq = store.and_then(|s| s.read_cursor(session_id));
            inner.sessions.insert(
                session_id.to_owned(),
                SessionEntry {
                    id: session_id.to_owned(),
                    created_at: now,
                    last_seen_at: now,
                    oauth_authorization: seeded.as_ref().and_then(|c| c.authorization.clone()),
                    anthropic_version: seeded.as_ref().and_then(|c| c.anthropic_version.clone()),
                    anthropic_client_platform: seeded
                        .as_ref()
                        .and_then(|c| c.anthropic_client_platform.clone()),
                    worker_state: None,
                    worker_idle_seconds: None,
                    heartbeat_interval_ms: None,
                    worker_epoch: None,
                    identity: facts.identity.clone(),
                    model: None,
                    cwd: None,
                    pending: Vec::new(),
                    pending_dropped: 0,
                    retired: BoundedTombstones::default(),
                    dropped: BoundedTombstones::default(),
                    highest_sequence_num: seeded_seq,
                },
            );
            effects
                .transitions
                .push(RcSessionTransition::SessionAppeared {
                    session: session_id.to_owned(),
                    at: now,
                });
        }

        let Some(entry) = inner.sessions.get_mut(session_id) else {
            return;
        };
        entry.last_seen_at = now;
        if let Some(ref ident) = facts.identity {
            entry.identity = Some(ident.clone());
        }
        let before = entry.credential();
        // A worker's own token is refused by the client half, so it never stands for the session's bearer.
        if let Some(ref auth) = facts.authorization
            && is_oauth_authorization(auth)
        {
            entry.oauth_authorization = Some(auth.clone());
        }
        if let Some(ref version) = facts.anthropic_version {
            entry.anthropic_version = Some(version.clone());
        }
        // A client's write names the client's platform and not the session's.
        if !facts.is_client_write
            && let Some(ref platform) = facts.anthropic_client_platform
        {
            entry.anthropic_client_platform = Some(platform.clone());
        }
        let after = entry.credential();
        if after.authorization.is_some() && after != before {
            effects.write_store.push((session_id.to_owned(), after));
        }
    }

    /// Files payloads sent together by one side. Requests are added before any is retired, so an answer beside its own request settles it. A cancellation is the worker's alone to make.
    fn apply_payloads(
        inner: &mut TrackerInner,
        session_id: &str,
        payloads: &[&Map<String, Value>],
        from_worker: bool,
        now: f64,
        effects: &mut DeferredEffects,
    ) {
        for payload in payloads {
            if let Some(request) = pending_of_control_request(payload) {
                Self::add_pending_locked(inner, session_id, request, now, effects);
            }
        }
        for payload in payloads {
            let retired = match payload.get("type").and_then(Value::as_str) {
                Some("control_response") => payload
                    .get("response")
                    .and_then(Value::as_object)
                    .and_then(|response| non_empty(response, "request_id"))
                    .or_else(|| non_empty(payload, "request_id"))
                    .or_else(|| non_empty(payload, "uuid"))
                    .map(|id| (id, RcPendingRetireReason::Answered)),
                Some("control_cancel_request") if from_worker => non_empty(payload, "request_id")
                    .map(|id| (id, RcPendingRetireReason::Withdrawn)),
                _ => None,
            };
            if let Some((request_id, reason)) = retired {
                Self::retire_pending_locked(inner, session_id, request_id, reason, now, effects);
            }
        }
        for payload in payloads {
            Self::note_facts_locked(inner, session_id, payload, now);
        }
    }

    /// Notes what a payload says of the session itself: its model and directory, and its tasks.
    fn note_facts_locked(
        inner: &mut TrackerInner,
        session_id: &str,
        payload: &Map<String, Value>,
        now: f64,
    ) {
        let Some(entry) = inner.sessions.get_mut(session_id) else {
            return;
        };
        if payload.get("type").and_then(Value::as_str) != Some("system") {
            return;
        }
        if payload.get("subtype").and_then(Value::as_str) == Some("init") {
            if let Some(cwd) = non_empty(payload, "cwd") {
                entry.cwd = Some(cwd.to_owned());
            }
            if let Some(model) = non_empty(payload, "model") {
                entry.model = Some(model.to_owned());
            }
        }
        let tasks = inner.tasks.entry(session_id.to_owned()).or_default();
        apply_agent_task_event(tasks, session_id, &Value::Object(payload.clone()), now);
    }

    fn add_pending_locked(
        inner: &mut TrackerInner,
        session_id: &str,
        request: PendingEntry,
        now: f64,
        effects: &mut DeferredEffects,
    ) {
        let Some(entry) = inner.sessions.get_mut(session_id) else {
            return;
        };
        let id = request.request_id.as_str();
        if entry.retired.contains(id) || entry.dropped.contains(id) {
            return;
        }
        // The same request on both the wire and the stream is one request, held since it was first seen.
        if let Some(held) = entry.pending.iter_mut().find(|held| held.request_id == id) {
            *held = PendingEntry {
                observed_at: held.observed_at,
                observed_sequence: held.observed_sequence,
                ..request
            };
            return;
        }
        if utf16_len(id) > RC_REQUEST_ID_MAX_CHARS
            || entry.pending.len() >= RC_PENDING_PER_SESSION_MAX
        {
            entry.pending_dropped += 1;
            entry.dropped.insert(id);
            return;
        }
        inner.observation_sequence += 1;
        effects.transitions.push(RcSessionTransition::PendingBorn {
            session: session_id.to_owned(),
            request_id: request.request_id.clone(),
            kind: request.kind.clone(),
            summary: request.summary.clone(),
            at: now,
        });
        entry.pending.push(PendingEntry {
            observed_at: now,
            observed_sequence: inner.observation_sequence,
            ..request
        });
    }

    fn retire_pending_locked(
        inner: &mut TrackerInner,
        session_id: &str,
        request_id: &str,
        reason: RcPendingRetireReason,
        at: f64,
        effects: &mut DeferredEffects,
    ) -> bool {
        let Some(entry) = inner.sessions.get_mut(session_id) else {
            return false;
        };
        let Some(held) = entry
            .pending
            .iter()
            .position(|held| held.request_id == request_id)
        else {
            return false;
        };
        entry.pending.remove(held);
        entry.retired.insert(request_id);
        inner
            .claimed
            .remove(&(session_id.to_owned(), request_id.to_owned()));
        effects
            .transitions
            .push(RcSessionTransition::PendingRetired {
                session: session_id.to_owned(),
                request_id: request_id.to_owned(),
                reason,
                at,
            });
        true
    }

    /// Inspects an HTTP request targeting Remote Control endpoints and returns a streaming observer
    /// when the URL matches `/v1/code/sessions*`, or `None` otherwise.
    #[must_use]
    pub fn observe_exchange(
        self: &Arc<Self>,
        input: &ObservedRcExchangeInput,
    ) -> Option<Arc<dyn RcExchangeObserver>> {
        self.sweep_expired();
        let path_only = pathname_of_url(&input.url);
        let route = classify_rc_path(&input.method, path_only)?;
        let facts = extract_exchange_facts(
            &input.headers,
            input.identity.clone(),
            route.is_client_write,
        );
        let now = (self.now_ms)();
        let mut effects = DeferredEffects::default();
        let started_at = {
            let mut inner = self.inner.lock().ok()?;
            // A call is the session's own sign of life when it is made, however long its answer takes to end.
            if let Some(session_id) = route.kind.session_id()
                && inner.sessions.contains_key(session_id)
            {
                Self::touch_or_insert_session(
                    &mut inner,
                    self.store.as_deref(),
                    session_id,
                    now,
                    &facts,
                    &mut effects,
                );
            }
            inner.observation_sequence
        };
        self.flush_effects(effects);
        Some(Arc::new(ExchangeStateObserver {
            tracker: Arc::clone(self),
            route,
            facts,
            started_at,
            inner: Mutex::new(ExchangeBufs::default()),
        }))
    }

    /// Files one parsed `client_event` SSE envelope pushed by `RcStreamHub`.
    pub fn file_stream_event(&self, session_id: &str, envelope: &Value) {
        let now = (self.now_ms)();
        let mut effects = DeferredEffects::default();
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            Self::prune_expired_locked(&mut inner, now, self.idle_ms, &mut effects);
            if !inner.sessions.contains_key(session_id) {
                return;
            }
            if let Some(seq) = envelope.get("sequence_num").and_then(parse_envelope_seq)
                && let Some(entry) = inner.sessions.get_mut(session_id)
            {
                entry.highest_sequence_num =
                    Some(entry.highest_sequence_num.map_or(seq, |prev| prev.max(seq)));
            }
            if let Some(payload) = envelope.get("payload").and_then(Value::as_object) {
                let from_worker = envelope.get("source").and_then(Value::as_str) == Some("worker");
                let asks = payload.get("type").and_then(Value::as_str) == Some("control_request");
                if asks && !from_worker {
                    // A client's request, the door's own among them, is the worker's to answer and nobody's here.
                    Self::note_facts_locked(&mut inner, session_id, payload, now);
                } else {
                    Self::apply_payloads(
                        &mut inner,
                        session_id,
                        &[payload],
                        from_worker,
                        now,
                        &mut effects,
                    );
                }
            }
        }
        self.flush_effects(effects);
    }

    #[must_use]
    pub fn list(&self) -> Vec<Value> {
        self.sweep_expired();
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut items: Vec<&SessionEntry> = inner.sessions.values().collect();
        items.sort_by(|a, b| {
            a.created_at
                .total_cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
            .into_iter()
            .map(SessionEntry::to_summary_json)
            .collect()
    }

    #[must_use]
    pub fn status_of(&self, session_id: Option<&str>) -> Vec<Value> {
        self.sweep_expired();
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut items: Vec<&SessionEntry> = match session_id {
            Some(sid) => inner.sessions.get(sid).into_iter().collect(),
            None => inner.sessions.values().collect(),
        };
        items.sort_by(|a, b| {
            a.created_at
                .total_cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
            .into_iter()
            .map(SessionEntry::to_status_json)
            .collect()
    }

    #[must_use]
    pub fn pending_of(&self, session_id: Option<&str>) -> Vec<Value> {
        self.sweep_expired();
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut items: Vec<&SessionEntry> = match session_id {
            Some(sid) => inner.sessions.get(sid).into_iter().collect(),
            None => inner.sessions.values().collect(),
        };
        items.sort_by(|a, b| {
            a.created_at
                .total_cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut out = Vec::new();
        for s in items {
            for p in s.pending_sorted() {
                out.push(p.to_summary_json(&s.id));
            }
        }
        out
    }

    #[must_use]
    pub fn highest_sequence_num_of(&self, session_id: &str) -> Option<u64> {
        self.inner
            .lock()
            .ok()?
            .sessions
            .get(session_id)
            .and_then(|s| s.highest_sequence_num)
    }

    #[must_use]
    pub fn has_session(&self, session_id: &str) -> bool {
        self.sweep_expired();
        self.inner
            .lock()
            .ok()
            .is_some_and(|inner| inner.sessions.contains_key(session_id))
    }

    #[must_use]
    pub fn live_tasks(&self) -> Vec<LiveTask> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for list in inner.tasks.values() {
            all.extend(list.iter().cloned());
        }
        all
    }
}

impl RcWriteStatePort for RcSessionTracker {
    fn credential_of(&self, session_id: &str) -> Option<RcObservedCredential> {
        self.sweep_expired();
        self.inner
            .lock()
            .ok()?
            .sessions
            .get(session_id)
            .map(SessionEntry::credential)
    }

    fn note_sequence_nums(&self, session_id: &str, sequence_nums: &[f64]) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(entry) = inner.sessions.get_mut(session_id) {
            for &n in sequence_nums {
                if n.is_finite() && n >= 0.0 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let u = n as u64;
                    entry.highest_sequence_num =
                        Some(entry.highest_sequence_num.map_or(u, |prev| prev.max(u)));
                }
            }
        }
    }

    fn pending_meta_of(&self, session_id: &str, request_id: &str) -> Option<RcPendingAnswerMeta> {
        let inner = self.inner.lock().ok()?;
        let entry = inner.sessions.get(session_id)?;
        entry
            .pending
            .iter()
            .find(|p| p.request_id == request_id)
            .map(PendingEntry::to_answer_meta)
    }

    fn claim_pending(&self, session_id: &str, request_id: &str) -> Option<RcPendingClaimToken> {
        let key = (session_id.to_owned(), request_id.to_owned());
        {
            let mut inner = self.inner.lock().ok()?;
            let held = inner
                .sessions
                .get(session_id)
                .is_some_and(|entry| entry.pending.iter().any(|p| p.request_id == request_id));
            if !held || inner.claimed.contains(&key) {
                return None;
            }
            inner.claimed.insert(key.clone());
        }
        let inner_ref = Arc::clone(&self.inner);
        Some(RcPendingClaimToken::new(move || {
            if let Ok(mut inner) = inner_ref.lock() {
                inner.claimed.remove(&key);
            }
        }))
    }

    fn complete_pending(&self, session_id: &str, request_id: &str) -> bool {
        let now = (self.now_ms)();
        let mut effects = DeferredEffects::default();
        let retired = {
            let Ok(mut inner) = self.inner.lock() else {
                return false;
            };
            Self::retire_pending_locked(
                &mut inner,
                session_id,
                request_id,
                RcPendingRetireReason::Answered,
                now,
                &mut effects,
            )
        };
        self.flush_effects(effects);
        retired
    }
}

/// Wrapper providing `&dyn RcWriteStatePort` over `Arc<RcSessionTracker>`.
#[derive(Clone)]
pub struct TrackerWritePort(pub Arc<RcSessionTracker>);

impl RcWriteStatePort for TrackerWritePort {
    fn credential_of(&self, session_id: &str) -> Option<RcObservedCredential> {
        self.0.credential_of(session_id)
    }

    fn note_sequence_nums(&self, session_id: &str, sequence_nums: &[f64]) {
        self.0.note_sequence_nums(session_id, sequence_nums);
    }

    fn pending_meta_of(&self, session_id: &str, request_id: &str) -> Option<RcPendingAnswerMeta> {
        self.0.pending_meta_of(session_id, request_id)
    }

    fn claim_pending(&self, session_id: &str, request_id: &str) -> Option<RcPendingClaimToken> {
        self.0.claim_pending(session_id, request_id)
    }

    fn complete_pending(&self, session_id: &str, request_id: &str) -> bool {
        self.0.complete_pending(session_id, request_id)
    }
}

#[derive(Clone, Debug)]
enum RcExchangeKind {
    CreateSession,
    WorkerPut { session_id: String },
    WorkerHeartbeat { session_id: String },
    WorkerEvents { session_id: String },
    ClientEvents { session_id: String },
    Archive { session_id: String },
    Other { session_id: String },
}

impl RcExchangeKind {
    fn session_id(&self) -> Option<&str> {
        match self {
            Self::CreateSession => None,
            Self::WorkerPut { session_id }
            | Self::WorkerHeartbeat { session_id }
            | Self::WorkerEvents { session_id }
            | Self::ClientEvents { session_id }
            | Self::Archive { session_id }
            | Self::Other { session_id } => Some(session_id),
        }
    }

    /// Whether the request's body says anything the tracker files.
    fn reads_request(&self) -> bool {
        matches!(
            self,
            Self::WorkerPut { .. }
                | Self::WorkerHeartbeat { .. }
                | Self::WorkerEvents { .. }
                | Self::ClientEvents { .. }
        )
    }

    /// The most of the answer's body that is read, for the two whose answer says something.
    fn answer_cap(&self) -> usize {
        match self {
            Self::CreateSession => RC_CREATE_RESPONSE_CAP_BYTES,
            Self::WorkerHeartbeat { .. } => RC_REQUEST_PARSE_CAP_BYTES,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug)]
struct ClassifiedRoute {
    kind: RcExchangeKind,
    is_client_write: bool,
}

/// Extracts the URL pathname without scheme, authority, query string, or fragment.
#[must_use]
fn pathname_of_url(raw_url: &str) -> &str {
    let no_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    if let Some(idx) = no_query.find("://") {
        let after = &no_query[idx + 3..];
        after.find('/').map_or("/", |slash| &after[slash..])
    } else if no_query.is_empty() {
        "/"
    } else {
        no_query
    }
}

/// Whether `url` targets `/v1/code/sessions` or one of its child resources (`isRcSessionExchange`).
#[must_use]
pub fn is_rc_session_exchange(url: &str) -> bool {
    let path = pathname_of_url(url);
    path == "/v1/code/sessions" || path.starts_with("/v1/code/sessions/")
}

fn classify_rc_path(method: &str, path: &str) -> Option<ClassifiedRoute> {
    let suffix = path.strip_prefix("/v1/code/sessions")?;
    if suffix.is_empty() || suffix == "/" {
        if method.eq_ignore_ascii_case("POST") {
            return Some(ClassifiedRoute {
                kind: RcExchangeKind::CreateSession,
                is_client_write: false,
            });
        }
        return None;
    }
    let after_slash = suffix.strip_prefix('/')?;
    let (raw_id, rest) = match after_slash.split_once('/') {
        Some((id, r)) => (id, r),
        None => (after_slash, ""),
    };
    if !raw_id.starts_with("cse_") {
        return None;
    }
    let session_id = raw_id.to_owned();
    let kind = match (method.to_ascii_uppercase().as_str(), rest) {
        ("PUT", "worker") => RcExchangeKind::WorkerPut { session_id },
        ("POST", "worker/heartbeat") => RcExchangeKind::WorkerHeartbeat { session_id },
        ("POST", "worker/events") => RcExchangeKind::WorkerEvents { session_id },
        ("POST", "events") => {
            return Some(ClassifiedRoute {
                kind: RcExchangeKind::ClientEvents { session_id },
                is_client_write: true,
            });
        }
        ("POST", "teleport-events") => {
            return Some(ClassifiedRoute {
                kind: RcExchangeKind::Other { session_id },
                is_client_write: true,
            });
        }
        ("POST", "archive") => RcExchangeKind::Archive { session_id },
        _ => RcExchangeKind::Other { session_id },
    };
    Some(ClassifiedRoute {
        kind,
        is_client_write: false,
    })
}

#[derive(Clone)]
struct ExchangeFacts {
    authorization: Option<String>,
    anthropic_version: Option<String>,
    anthropic_client_platform: Option<String>,
    identity: Option<String>,
    is_client_write: bool,
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, target: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target))
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty())
}

fn extract_exchange_facts(
    headers: &BTreeMap<String, String>,
    identity: Option<String>,
    is_client_write: bool,
) -> ExchangeFacts {
    ExchangeFacts {
        authorization: header_ci(headers, "authorization").map(str::to_owned),
        anthropic_version: header_ci(headers, "anthropic-version").map(str::to_owned),
        anthropic_client_platform: header_ci(headers, "anthropic-client-platform")
            .map(str::to_owned),
        identity,
        is_client_write,
    }
}

#[derive(Default)]
struct ExchangeBufs {
    request: Vec<u8>,
    request_over_cap: bool,
    request_ended: bool,
    accepted: bool,
    answer: Vec<u8>,
    filed: bool,
    finished: bool,
}

/// One exchange of a session with the service. What its request says is filed once the service has accepted it and the whole body has gone.
struct ExchangeStateObserver {
    tracker: Arc<RcSessionTracker>,
    route: ClassifiedRoute,
    facts: ExchangeFacts,
    /// How much had been observed when the exchange began.
    started_at: u64,
    inner: Mutex<ExchangeBufs>,
}

impl ExchangeStateObserver {
    fn file_request(&self) {
        let body = {
            let Ok(mut bufs) = self.inner.lock() else {
                return;
            };
            if bufs.filed
                || !bufs.accepted
                || !bufs.request_ended
                || !self.route.kind.reads_request()
            {
                return;
            }
            bufs.filed = true;
            if bufs.request_over_cap {
                return;
            }
            std::mem::take(&mut bufs.request)
        };
        let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body) else {
            return;
        };
        let now = (self.tracker.now_ms)();
        let mut effects = DeferredEffects::default();
        if let Ok(mut inner) = self.tracker.inner.lock() {
            self.file_body(&mut inner, &body, now, &mut effects);
        }
        self.tracker.flush_effects(effects);
    }

    fn file_body(
        &self,
        inner: &mut TrackerInner,
        body: &Map<String, Value>,
        now: f64,
        effects: &mut DeferredEffects,
    ) {
        let Some(session_id) = self.route.kind.session_id() else {
            return;
        };
        let Some(entry) = inner.sessions.get_mut(session_id) else {
            return;
        };
        let number = |name: &str| body.get(name).and_then(Value::as_f64);
        match &self.route.kind {
            RcExchangeKind::WorkerHeartbeat { .. } => {
                if let Some(idle) = number("idle_seconds") {
                    entry.worker_idle_seconds = Some((idle, now));
                }
                if let Some(interval) = number("current_interval_seconds").filter(|s| *s > 0.0) {
                    entry.heartbeat_interval_ms = Some(interval * MS_PER_SECOND);
                }
            }
            RcExchangeKind::WorkerPut { .. } => {
                if let Some(model) = body
                    .get("external_metadata")
                    .and_then(Value::as_object)
                    .and_then(|metadata| non_empty(metadata, "model"))
                {
                    entry.model = Some(model.to_owned());
                }
                let status = non_empty(body, "worker_status");
                if let Some(status) = status {
                    let previous = entry.worker_state.replace((status.to_owned(), now));
                    let previous = previous.map(|(state, _)| state);
                    if previous.as_deref() != Some(status) {
                        effects.transitions.push(RcSessionTransition::WorkerState {
                            session: session_id.to_owned(),
                            state: status.to_owned(),
                            previous,
                            at: now,
                        });
                    }
                }
                let epoch = number("worker_epoch");
                let replaced =
                    epoch.is_some() && entry.worker_epoch.is_some() && epoch != entry.worker_epoch;
                entry.worker_epoch = epoch.or(entry.worker_epoch);
                // An idle worker, or a new one, waits on nothing asked before its report set out. What was asked since is still open.
                if replaced || status == Some("idle") {
                    let stale: Vec<String> = entry
                        .pending
                        .iter()
                        .filter(|held| held.observed_sequence <= self.started_at)
                        .map(|held| held.request_id.clone())
                        .collect();
                    for request_id in stale {
                        RcSessionTracker::retire_pending_locked(
                            inner,
                            session_id,
                            &request_id,
                            RcPendingRetireReason::WorkerStopped,
                            now,
                            effects,
                        );
                    }
                }
            }
            RcExchangeKind::WorkerEvents { .. } | RcExchangeKind::ClientEvents { .. } => {
                let from_worker = matches!(self.route.kind, RcExchangeKind::WorkerEvents { .. });
                let identity = entry.identity.clone();
                let payloads: Vec<&Map<String, Value>> = body
                    .get("events")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|event| event.get("payload")?.as_object())
                    .collect();
                RcSessionTracker::apply_payloads(
                    inner,
                    session_id,
                    &payloads,
                    from_worker,
                    now,
                    effects,
                );
                if from_worker {
                    effects.worker_events.extend(
                        payloads.into_iter().map(|payload| {
                            (session_id.to_owned(), identity.clone(), payload.clone())
                        }),
                    );
                }
            }
            RcExchangeKind::CreateSession
            | RcExchangeKind::Archive { .. }
            | RcExchangeKind::Other { .. } => {}
        }
    }

    /// Holds the session an accepted exchange belongs to, which the door may be seeing for the first time.
    fn hold(&self, session_id: &str) {
        let now = (self.tracker.now_ms)();
        let mut effects = DeferredEffects::default();
        if let Ok(mut inner) = self.tracker.inner.lock() {
            RcSessionTracker::touch_or_insert_session(
                &mut inner,
                self.tracker.store.as_deref(),
                session_id,
                now,
                &self.facts,
                &mut effects,
            );
        }
        self.tracker.flush_effects(effects);
    }

    fn end_session(&self, session_id: &str, reason: RcSessionEndReason) {
        let now = (self.tracker.now_ms)();
        let mut effects = DeferredEffects::default();
        effects.remove_store.push(session_id.to_owned());
        if let Ok(mut inner) = self.tracker.inner.lock() {
            RcSessionTracker::remove_session_locked(
                &mut inner,
                session_id,
                reason,
                now,
                &mut effects,
            );
        }
        self.tracker.flush_effects(effects);
    }
}

impl RcExchangeObserver for ExchangeStateObserver {
    fn on_request_chunk(&self, chunk: &[u8]) {
        if !self.route.kind.reads_request() {
            return;
        }
        let Ok(mut bufs) = self.inner.lock() else {
            return;
        };
        if bufs.request_over_cap {
            return;
        }
        bufs.request.extend_from_slice(chunk);
        if bufs.request.len() > RC_REQUEST_PARSE_CAP_BYTES {
            bufs.request_over_cap = true;
            bufs.request = Vec::new();
        }
    }

    fn on_request_end(&self) {
        if let Ok(mut bufs) = self.inner.lock() {
            bufs.request_ended = true;
        }
        self.file_request();
    }

    fn on_response(&self, status: u16, headers: &BTreeMap<String, String>) {
        let accepted = (200..300).contains(&status);
        if let Ok(mut bufs) = self.inner.lock() {
            bufs.accepted = accepted;
        }
        let Some(session_id) = self.route.kind.session_id() else {
            return;
        };
        let ended = if header_ci(headers, CONFLICT_REASON_HEADER).is_some() {
            Some(RcSessionEndReason::Conflict)
        } else if accepted && matches!(self.route.kind, RcExchangeKind::Archive { .. }) {
            Some(RcSessionEndReason::Archived)
        } else {
            None
        };
        if let Some(reason) = ended {
            if let Ok(mut bufs) = self.inner.lock() {
                bufs.filed = true;
            }
            self.end_session(session_id, reason);
            return;
        }
        if accepted {
            self.hold(session_id);
        }
        self.file_request();
    }

    fn on_body_chunk(&self, chunk: &[u8]) {
        let cap = self.route.kind.answer_cap();
        let Ok(mut bufs) = self.inner.lock() else {
            return;
        };
        let room = cap.saturating_sub(bufs.answer.len());
        bufs.answer
            .extend_from_slice(&chunk[..chunk.len().min(room)]);
    }

    fn on_end(&self) {
        let (accepted, answer) = {
            let Ok(mut bufs) = self.inner.lock() else {
                return;
            };
            if bufs.finished {
                return;
            }
            bufs.finished = true;
            (bufs.accepted, std::mem::take(&mut bufs.answer))
        };
        if !accepted || answer.is_empty() {
            return;
        }
        let Ok(answer) = serde_json::from_slice::<Value>(&answer) else {
            return;
        };
        match &self.route.kind {
            RcExchangeKind::CreateSession => {
                if let Some(id) = answer
                    .get("session")
                    .and_then(|session| session.get("id"))
                    .or_else(|| answer.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| id.starts_with("cse_"))
                {
                    self.hold(id);
                }
            }
            RcExchangeKind::WorkerHeartbeat { session_id } => {
                // The interval the service asks for next, which the worker keeps to from here.
                if let Some(interval) = answer
                    .get("heartbeat_interval_seconds")
                    .and_then(Value::as_f64)
                    .filter(|seconds| *seconds > 0.0)
                    && let Ok(mut inner) = self.tracker.inner.lock()
                    && let Some(entry) = inner.sessions.get_mut(session_id)
                {
                    entry.heartbeat_interval_ms = Some(interval * MS_PER_SECOND);
                }
            }
            _ => {}
        }
    }
}

const MS_PER_SECOND: f64 = 1_000.0;

fn non_empty<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    object
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// The pending request a `control_request` payload is, or none for any other payload. Its place and time are its holder's to give.
fn pending_of_control_request(payload: &Map<String, Value>) -> Option<PendingEntry> {
    if payload.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request_id = non_empty(payload, "request_id").or_else(|| non_empty(payload, "uuid"))?;
    let request = payload.get("request").and_then(Value::as_object);
    let subtype = request.and_then(|request| non_empty(request, "subtype"));
    let excerpt = |value: &Value| rc_excerpt(&value.to_string(), RC_PENDING_SUMMARY_EXCERPT_CHARS);
    let mut pending = PendingEntry {
        request_id: request_id.to_owned(),
        kind: subtype.unwrap_or("control_request").to_owned(),
        summary: String::new(),
        tool_input: None,
        is_question: false,
        questions: Vec::new(),
        unanswerable: None,
        oversized: false,
        observed_at: 0.0,
        observed_sequence: 0,
    };
    let Some(request) = request else {
        return Some(pending);
    };
    if subtype != Some("can_use_tool") {
        pending.summary = excerpt(&Value::Object(request.clone()));
        return Some(pending);
    }
    let tool = non_empty(request, "tool_name");
    let input = request.get("input");
    let named = tool.unwrap_or("unknown tool");
    pending.summary = input.map_or_else(
        || named.to_owned(),
        |input| format!("{named} {}", excerpt(input)),
    );
    match rc_questions_of_tool_request(tool.unwrap_or_default(), input) {
        RcQuestionParse::NotAskUserQuestion => return Some(pending),
        RcQuestionParse::Questions(questions) => {
            pending.questions = questions;
            pending.tool_input = input.cloned();
        }
        RcQuestionParse::Invalid(reason) => pending.unanswerable = Some(reason),
    }
    pending.is_question = true;
    // A question is answered with its own input, so one too large to hold can only be dismissed.
    if Value::Object(payload.clone()).to_string().len() > RC_REQUEST_PARSE_CAP_BYTES {
        pending.oversized = true;
        pending.questions = Vec::new();
        pending.tool_input = None;
        pending.unanswerable.get_or_insert_with(|| {
            format!(
                "the request is past the door's parse cap of {RC_REQUEST_PARSE_CAP_BYTES} bytes"
            )
        });
    }
    Some(pending)
}

#[must_use]
fn parse_envelope_seq(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u64>().ok()
        }
        _ => None,
    }
}

// ===========================================================================
// 6. FrontDoorRoute Observation Adapter + Tap Mirror
// ===========================================================================

fn header_map_to_btree(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(val_str) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), val_str.to_owned());
        }
    }
    out
}

/// Optional callback invoked once an observed Remote Control exchange finishes settling.
pub type OnExchangeSettledFn = Arc<dyn Fn() + Send + Sync>;

/// Wraps an inner [`FrontDoorRoute`] to tap Remote Control exchanges into [`RcSessionTracker`]
/// without delaying or failing the proxied HTTP stream (`observingRoutedRoute`).
pub struct ObservingRoutedRoute {
    inner: Arc<dyn FrontDoorRoute>,
    tracker: Arc<RcSessionTracker>,
    on_exchange_settled: Option<OnExchangeSettledFn>,
    force_no_headroom: bool,
}

impl ObservingRoutedRoute {
    #[must_use]
    pub fn new(inner: Arc<dyn FrontDoorRoute>, tracker: Arc<RcSessionTracker>) -> Self {
        Self::with_options(inner, tracker, None, false)
    }

    #[must_use]
    pub fn with_options(
        inner: Arc<dyn FrontDoorRoute>,
        tracker: Arc<RcSessionTracker>,
        on_exchange_settled: Option<OnExchangeSettledFn>,
        force_no_headroom: bool,
    ) -> Self {
        Self {
            inner,
            tracker,
            on_exchange_settled,
            force_no_headroom,
        }
    }
}

struct ObservingRoutedResponse {
    inner: Arc<dyn RoutedResponse>,
    observer: Arc<dyn RcExchangeObserver>,
    on_exchange_settled: Option<OnExchangeSettledFn>,
    settled: std::sync::atomic::AtomicBool,
}

impl ObservingRoutedResponse {
    fn mark_settled(&self) {
        if !self.settled.swap(true, std::sync::atomic::Ordering::SeqCst)
            && let Some(ref cb) = self.on_exchange_settled
        {
            cb();
        }
    }
}

impl RoutedResponse for ObservingRoutedResponse {
    fn headers_sent(&self) -> bool {
        self.inner.headers_sent()
    }

    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        self.observer.on_response(status, &headers);
        self.inner.start(status, headers);
    }

    fn flush(&self) {
        self.inner.flush();
    }

    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.observer.on_body_chunk(&chunk);
        self.inner.write(chunk)
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let obs = Arc::clone(&self.observer);
        let settled_cb = self.on_exchange_settled.clone();
        let already = self.settled.swap(true, std::sync::atomic::Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            obs.on_end();
            if !already && let Some(ref cb) = settled_cb {
                cb();
            }
            inner.end().await;
        })
    }

    fn destroy(&self) {
        self.observer.on_end();
        self.mark_settled();
        self.inner.destroy();
    }

    fn note_model_choice(&self, choice: ModelChoice) {
        self.inner.note_model_choice(choice);
    }
}

impl FrontDoorRoute for ObservingRoutedRoute {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn headroom_eligible(&self) -> bool {
        !self.force_no_headroom && self.inner.headroom_eligible()
    }

    fn headroom_upstream(&self) -> Option<&str> {
        self.inner.headroom_upstream()
    }

    fn observe_dispatch(&self, request: &RoutedRequest) -> Result<(), String> {
        self.inner.observe_dispatch(request)
    }

    fn serve<'a>(
        &'a self,
        mut request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let headers = header_map_to_btree(&request.headers);
        let identity = request.session.identity.clone();
        let observer = self.tracker.observe_exchange(&ObservedRcExchangeInput {
            method: request.method.to_string(),
            url: request.url.clone(),
            headers,
            identity,
        });
        if let Some(obs) = observer {
            let (tx, rx) = mpsc::channel(16);
            let src = std::mem::replace(&mut request.body, channel_body(rx));
            let obs_req = Arc::clone(&obs);
            tokio::spawn(async move {
                let mut src = src;
                while let Some(frame_res) = src.frame().await {
                    match frame_res {
                        Ok(frame) => {
                            if let Some(data) = frame.data_ref() {
                                obs_req.on_request_chunk(data);
                                if tx.send(Ok(data.clone())).await.is_err() {
                                    obs_req.on_request_end();
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            obs_req.on_request_end();
                            return;
                        }
                    }
                }
                obs_req.on_request_end();
            });
            let wrapped_resp: Arc<dyn RoutedResponse> = Arc::new(ObservingRoutedResponse {
                inner: response,
                observer: obs,
                on_exchange_settled: self.on_exchange_settled.clone(),
                settled: std::sync::atomic::AtomicBool::new(false),
            });
            return self.inner.serve(request, wrapped_resp);
        }
        self.inner.serve(request, response)
    }
}

/// Wraps a [`ResolveRouteFn`] so every resolved route observes Remote Control exchanges through
/// `tracker`, disables the headroom hop on `/v1/code/sessions*` routes, and notifies `hub` to
/// reconcile stream attachments once each observed exchange settles (`rcObservingResolver`).
#[must_use]
pub fn rc_observing_resolver(
    resolve: crate::pipeline::ResolveRouteFn,
    tracker: Arc<RcSessionTracker>,
    hub: Option<Arc<crate::rc_stream::RcStreamHub>>,
) -> crate::pipeline::ResolveRouteFn {
    Arc::new(move |request| {
        let resolve = Arc::clone(&resolve);
        let tracker = Arc::clone(&tracker);
        let hub = hub.clone();
        let req_url = request.url.clone();
        Box::pin(async move {
            match resolve(request).await {
                crate::pipeline::RouteResolution::Ok(mut resolved) => {
                    let on_settled: Option<OnExchangeSettledFn> = hub.map(|h| {
                        Arc::new(move || {
                            h.reconcile();
                        }) as OnExchangeSettledFn
                    });
                    let force_no_headroom = is_rc_session_exchange(&req_url);
                    let wrapped: Arc<dyn FrontDoorRoute> =
                        Arc::new(ObservingRoutedRoute::with_options(
                            Arc::clone(&resolved.route),
                            tracker,
                            on_settled,
                            force_no_headroom,
                        ));
                    resolved.route = wrapped;
                    crate::pipeline::RouteResolution::Ok(resolved)
                }
                err @ crate::pipeline::RouteResolution::Err { .. } => err,
            }
        })
    })
}

/// Best-effort mirror helper relaying controller client events onto one observed target session.
pub async fn relay_rc_client_payload(
    state: &dyn RcWriteStatePort,
    dial: &dyn crate::rc_writes::RcEventDial,
    target_session_id: &str,
    payload: Value,
) -> Result<Vec<f64>, String> {
    match inject_rc_client_payload(state, dial, target_session_id, payload).await {
        crate::control_api::RcWriteResult::Ok { sequence_nums, .. } => Ok(sequence_nums),
        crate::control_api::RcWriteResult::Err(err) => Err(err.message),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_excerpt_keeps_white_space_and_marks_only_what_it_cut() {
        assert_eq!(super::rc_excerpt(" a  b ", 6), " a  b ");
        assert_eq!(super::rc_excerpt("abcdef", 3), "abc...");
        assert_eq!(super::rc_excerpt("ab\u{1F600}c", 3), "ab...");
    }

    use super::*;
    use crate::events::rc_fanout_on_door_hub;
    use crate::rc_writes::RcDialAnswer;
    use crate::rc_writes::answer_rc_control_request;
    use crate::state::RealDoorFs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("agent-shim-rc-{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::create_dir_all(&p);
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_exchange(
        tracker: &Arc<RcSessionTracker>,
        method: &str,
        url: &str,
        auth: Option<&str>,
        extra_headers: &[(&str, &str)],
        req_body: Option<&str>,
        resp_status: u16,
        resp_body: &str,
        resp_headers: &[(&str, &str)],
    ) {
        let mut hdrs = BTreeMap::new();
        if let Some(a) = auth {
            hdrs.insert("authorization".to_owned(), a.to_owned());
        }
        for &(k, v) in extra_headers {
            hdrs.insert(k.to_owned(), v.to_owned());
        }
        let Some(obs) = tracker.observe_exchange(&ObservedRcExchangeInput {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: hdrs,
            identity: None,
        }) else {
            return;
        };
        if let Some(body) = req_body {
            let mid = body.len() / 2;
            obs.on_request_chunk(&body.as_bytes()[..mid]);
            obs.on_request_chunk(&body.as_bytes()[mid..]);
            obs.on_request_end();
        }
        let mut r_hdrs = BTreeMap::new();
        for &(k, v) in resp_headers {
            r_hdrs.insert(k.to_owned(), v.to_owned());
        }
        obs.on_response(resp_status, &r_hdrs);
        if !resp_body.is_empty() {
            obs.on_body_chunk(resp_body.as_bytes());
        }
        obs.on_end();
    }

    #[test]
    fn tracker_handles_create_jwt_isolation_client_platform_and_conflict_vs_idle() {
        let tmp = TempDir::new("tracker");
        let fs = Arc::new(RealDoorFs);
        let store = Arc::new(FsRcCredentialStore::new(fs, tmp.0.join("creds")));
        let clock = Arc::new(Mutex::new(1_000.0_f64));
        let clock_cb = Arc::clone(&clock);
        let log = Arc::new(RcSessionEventLog::new("gen-1".to_owned(), 64).unwrap());

        let tracker = RcSessionTracker::new(RcTrackerConfig {
            now_ms: Arc::new(move || *clock_cb.lock().unwrap()),
            idle_ms: RC_IDLE_EXPIRY_MS,
            store: Some(Arc::clone(&store) as Arc<dyn RcCredentialStore>),
            event_log: Some(Arc::clone(&log)),
            hooks: RcTrackerHooks::default(),
        });

        let sid = "cse_00000000-0000-4000-8000-000000000001";
        drive_exchange(
            &tracker,
            "POST",
            "/v1/code/sessions",
            Some("Bearer sk-ant-oat-1"),
            &[
                ("anthropic-version", "2023-06-01"),
                ("anthropic-client-platform", "claude_code_cli"),
            ],
            None,
            200,
            &json!({"session": {"id": sid}}).to_string(),
            &[],
        );

        // Worker JWT must not displace OAuth bearer.
        drive_exchange(
            &tracker,
            "POST",
            &format!("/v1/code/sessions/{sid}/worker/heartbeat"),
            Some("Bearer eyJhbGciOiJFUzI1NiJ9.worker"),
            &[],
            None,
            200,
            "{}",
            &[],
        );
        // Client event write must not overwrite stored platform with web_claude_ai.
        drive_exchange(
            &tracker,
            "POST",
            &format!("/v1/code/sessions/{sid}/events"),
            Some("Bearer sk-ant-oat-1"),
            &[("anthropic-client-platform", "web_claude_ai")],
            Some(r#"{"events":[]}"#),
            200,
            r#"{"results":[]}"#,
            &[],
        );

        let write_port = TrackerWritePort(Arc::clone(&tracker));
        let cred = write_port.credential_of(sid).unwrap();
        assert_eq!(cred.authorization.as_deref(), Some("Bearer sk-ant-oat-1"));
        assert_eq!(
            cred.anthropic_client_platform.as_deref(),
            Some("claude_code_cli")
        );
        assert!(store.read(sid).is_some());

        // Idle sweep drops from memory WITHOUT deleting persisted store credential.
        *clock.lock().unwrap() += RC_IDLE_EXPIRY_MS;
        assert!(tracker.list().is_empty());
        assert!(store.read(sid).is_some());

        // Next worker heartbeat re-seeds credential from store!
        drive_exchange(
            &tracker,
            "POST",
            &format!("/v1/code/sessions/{sid}/worker/heartbeat"),
            Some("Bearer eyJhbGciOiJFUzI1NiJ9.worker"),
            &[],
            None,
            200,
            "{}",
            &[],
        );
        assert_eq!(
            write_port
                .credential_of(sid)
                .unwrap()
                .authorization
                .as_deref(),
            Some("Bearer sk-ant-oat-1")
        );

        // 409 conflict removes persisted credential too.
        drive_exchange(
            &tracker,
            "PUT",
            &format!("/v1/code/sessions/{sid}/worker"),
            Some("Bearer eyJhbGciOiJFUzI1NiJ9.worker"),
            &[],
            None,
            409,
            "",
            &[(CONFLICT_REASON_HEADER, "superseded_by_worker")],
        );
        assert!(tracker.list().is_empty());
        assert!(store.read(sid).is_none());
    }

    #[tokio::test]
    async fn pending_bounds_idle_retirement_and_question_completion() {
        let tracker = RcSessionTracker::new(RcTrackerConfig::default());
        let sid = "cse_00000000-0000-4000-8000-000000000002";
        drive_exchange(
            &tracker,
            "POST",
            "/v1/code/sessions",
            Some("Bearer sk-ant-oat-2"),
            &[],
            None,
            200,
            &json!({"session": {"id": sid}}).to_string(),
            &[],
        );

        // Feed pending question via stream event.
        tracker.file_stream_event(
            sid,
            &json!({
                "event_type": "control_request",
                "sequence_num": 1,
                "source": "worker",
                "payload": {
                    "type": "control_request",
                    "request_id": "req_q1",
                    "request": {
                        "subtype": "can_use_tool",
                        "tool_name": "AskUserQuestion",
                        "input": {
                            "questions": [{
                                "question": "Proceed?",
                                "multiSelect": false,
                                "options": [{"label": "Yes"}, {"label": "No"}]
                            }]
                        }
                    }
                }
            }),
        );
        assert_eq!(tracker.pending_of(Some(sid)).len(), 1);
        assert_eq!(tracker.highest_sequence_num_of(sid), Some(1));

        // Answer via TrackerWritePort retires req_q1 cleanly.
        struct OkDial;
        impl crate::rc_writes::RcEventDial for OkDial {
            fn write_events<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _b: &'a str,
            ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
                Box::pin(async {
                    Ok(RcDialAnswer {
                        status: 200,
                        body: r#"{"results":[{"sequence_num":2}]}"#.to_owned(),
                    })
                })
            }
            fn write_teleport_events<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _b: &'a str,
            ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn read_session<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
            ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn post_session_lifecycle<'a>(
                &'a self,
                _s: &'a str,
                _a: crate::rc_writes::RcSessionLifecycleAction,
                _h: &'a BTreeMap<String, String>,
            ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn put_session_title<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _b: &'a str,
            ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
        }
        let port = TrackerWritePort(Arc::clone(&tracker));
        let ans = answer_rc_control_request(
            &port,
            &OkDial,
            sid,
            "req_q1",
            &crate::control_api::RcAnswerDecision {
                approve: true,
                message: None,
                choices: Some(json!([[1]])),
            },
        )
        .await;
        assert!(matches!(ans, crate::control_api::RcWriteResult::Ok { .. }));
        assert!(tracker.pending_of(Some(sid)).is_empty());
        assert_eq!(tracker.highest_sequence_num_of(sid), Some(2));

        // Exceed pending cap (64) -> sets pendingDropped cleanly.
        for i in 0..=RC_PENDING_PER_SESSION_MAX {
            tracker.file_stream_event(
                sid,
                &json!({
                    "event_type": "control_request",
                    "sequence_num": 10 + i,
                    "source": "worker",
                    "payload": {
                        "type": "control_request",
                        "request_id": format!("req_{i}"),
                        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "true" } }
                    }
                }),
            );
        }
        assert_eq!(
            tracker.pending_of(Some(sid)).len(),
            RC_PENDING_PER_SESSION_MAX
        );
        assert_eq!(
            tracker.status_of(Some(sid))[0].get("pendingDropped"),
            Some(&json!(1))
        );

        // Worker transitioning to idle withdraws remaining pending requests.
        drive_exchange(
            &tracker,
            "PUT",
            &format!("/v1/code/sessions/{sid}/worker"),
            Some("Bearer jwt"),
            &[],
            Some(r#"{"worker_status":"idle"}"#),
            200,
            "{}",
            &[],
        );
        assert!(tracker.pending_of(Some(sid)).is_empty());
    }

    #[test]
    fn registry_reader_skips_symlinks_oversized_and_dead_pids() {
        let tmp = TempDir::new("regfs");
        let sessions_dir = tmp.0.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let my_pid = std::process::id();
        std::fs::write(
            sessions_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": "local-1",
                "cwd": "/repo",
                "name": "live",
                "bridgeSessionId": "session_00000000-0000-4000-8000-000000000001"
            })
            .to_string(),
        )
        .unwrap();
        // Oversized entry ignored.
        std::fs::write(
            sessions_dir.join("999999.json"),
            "x".repeat(RC_REGISTRY_ENTRY_MAX_BYTES + 1),
        )
        .unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/zero", sessions_dir.join("2.json")).unwrap();
        }
        let reader = RcSessionRegistryReader::new(
            Arc::new(RealRcSessionRegistryFs),
            Arc::new({
                let root = tmp.0.clone();
                move || {
                    vec![RcRegistryIdentity {
                        name: "work".to_owned(),
                        config_dir: root.clone(),
                    }]
                }
            }),
            Arc::new(is_pid_running),
        );
        let map = reader.read();
        assert_eq!(map.len(), 1);
        let entry = map
            .get("cse_00000000-0000-4000-8000-000000000001")
            .expect("live entry");
        assert_eq!(entry.pid, my_pid);
        assert_eq!(entry.name.as_deref(), Some("live"));
        assert_eq!(entry.identity.as_deref(), Some("work"));
    }

    #[test]
    fn live_usage_records_valid_rate_limits_and_ws_reader_unmasks_fragmented_frames() {
        let hub = DoorEventHub::new();
        let live = RcLiveUsage::new(&hub, Arc::new(|| 1234.0));
        let fanout = rc_fanout_on_door_hub(&crate::events::RcEventFanout::new(), &hub);
        fanout.publish(&RcStreamEvent {
            session: "cse_1".to_owned(),
            envelope: json!({
                "event_type": "rate_limit_event",
                "sequence_num": 1,
                "source": "worker",
                "payload": {
                    "type": "rate_limit_event",
                    "rate_limit_info": { "status": "allowed_warning", "utilization": 0.75 }
                }
            }),
        });
        assert_eq!(live.live_of(Some("cse_1")).len(), 1);
        assert_eq!(
            live.latest_of().unwrap()["rateLimit"]["status"],
            json!("allowed_warning")
        );

        // Fragmented masked text frame ("hel" + "lo").
        let mut reader = WsFrameReader::default();
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        let mut f1 = vec![0x01, 0x80 | 3];
        f1.extend_from_slice(&mask);
        for (i, b) in b"hel".iter().enumerate() {
            f1.push(b ^ mask[i % 4]);
        }
        let mut f2 = vec![0x80, 2];
        f2.extend_from_slice(b"lo");
        assert!(reader.feed(&f1).unwrap().is_empty());
        let frames = reader.feed(&f2).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].opcode, WsOpcode::Text);
        assert_eq!(frames[0].payload, b"hello");
    }

    /// A dial that accepts every write and keeps what was written.
    #[derive(Default)]
    struct RecordingDial(Mutex<Vec<String>>);

    impl crate::rc_writes::RcEventDial for RecordingDial {
        fn write_events<'a>(
            &'a self,
            _s: &'a str,
            _h: &'a BTreeMap<String, String>,
            body: &'a str,
        ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
            self.0.lock().expect("lock").push(body.to_owned());
            Box::pin(async {
                Ok(RcDialAnswer {
                    status: 200,
                    body: r#"{"results":[{"sequence_num":1}]}"#.to_owned(),
                })
            })
        }
        fn write_teleport_events<'a>(
            &'a self,
            _s: &'a str,
            _h: &'a BTreeMap<String, String>,
            _b: &'a str,
        ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
            unreachable!("an answer never teleports")
        }
        fn read_session<'a>(
            &'a self,
            _s: &'a str,
            _h: &'a BTreeMap<String, String>,
        ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
            unreachable!("an answer reads no status")
        }
        fn post_session_lifecycle<'a>(
            &'a self,
            _s: &'a str,
            _a: crate::rc_writes::RcSessionLifecycleAction,
            _h: &'a BTreeMap<String, String>,
        ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
            unreachable!("an answer writes no lifecycle")
        }
        fn put_session_title<'a>(
            &'a self,
            _s: &'a str,
            _h: &'a BTreeMap<String, String>,
            _b: &'a str,
        ) -> crate::rc_writes::BoxFuture<'a, Result<RcDialAnswer, String>> {
            unreachable!("an answer writes no title")
        }
    }

    /// The question exchange captured from a real Claude Code 2.1.319 session: what the CLI sends when its agent asks, the answer it accepted and continued on, and what it emits when the question is dismissed in its terminal.
    fn captured() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/rc-question-2.1.319.json"))
            .expect("the captured exchange")
    }

    fn tracker_holding(sid: &str) -> Arc<RcSessionTracker> {
        let tracker = RcSessionTracker::new(RcTrackerConfig::default());
        drive_exchange(
            &tracker,
            "POST",
            "/v1/code/sessions",
            Some(concat!("Bearer sk-", "ant-oat-captured")),
            &[],
            None,
            200,
            &json!({"session": {"id": sid}}).to_string(),
            &[],
        );
        tracker
    }

    #[tokio::test]
    async fn the_captured_questions_are_listed_and_answered_in_the_captured_bytes() {
        let captured = captured();
        let sid = "cse_00000000-0000-4000-8000-000000000000";
        for (question, answer, choices) in [
            ("question", "answer", json!([["SQLite"], ["lint", "test"]])),
            (
                "freeTextQuestion",
                "freeTextAnswer",
                json!([[{"text": "CockroachDB"}], ["lint", {"text": "fmt check"}]]),
            ),
        ] {
            let tracker = tracker_holding(sid);
            tracker.file_stream_event(sid, &captured[question]);
            let payload = &captured[question]["payload"];
            let pending = tracker.pending_of(Some(sid));
            assert_eq!(
                pending[0]["questions"], payload["request"]["input"]["questions"],
                "{question}"
            );
            let dial = RecordingDial::default();
            let result = answer_rc_control_request(
                &TrackerWritePort(Arc::clone(&tracker)),
                &dial,
                sid,
                payload["request_id"].as_str().expect("an id"),
                &crate::control_api::RcAnswerDecision {
                    approve: true,
                    message: None,
                    choices: Some(choices),
                },
            )
            .await;
            assert!(matches!(
                result,
                crate::control_api::RcWriteResult::Ok { .. }
            ));
            // The service stamps its own receipt time on what it relays, so the comparison is with what the client wrote: the type and the response.
            let written: Value =
                serde_json::from_str(&dial.0.lock().expect("lock")[0]).expect("a body");
            let accepted = &captured[answer]["payload"];
            assert_eq!(
                written,
                json!({"events": [{"payload": {"type": accepted["type"], "response": accepted["response"]}}]}),
                "{answer}"
            );
        }
    }

    #[test]
    fn the_captured_dismissal_retires_the_question() {
        let captured = captured();
        let sid = "cse_00000000-0000-4000-8000-000000000000";
        for dismissal in ["dismissalCancel", "dismissalResponse"] {
            let tracker = tracker_holding(sid);
            tracker.file_stream_event(sid, &captured["dismissedQuestion"]);
            assert_eq!(tracker.pending_of(Some(sid)).len(), 1);
            tracker.file_stream_event(sid, &captured[dismissal]);
            assert!(tracker.pending_of(Some(sid)).is_empty(), "{dismissal}");
        }
    }
}
