//! Pool supervision session registry, session turn state, control plugin pointers, model-move requests, Remote Control bridge lookups, and `FarmFs` adapters.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, FsEntryKind, io_error_with_code};
use agent_shim_core::iso_time::{iso_of, parse_iso_ms};
use agent_shim_core::launcher_core::claude_session::context_tokens_of_transcript;
use agent_shim_core::launcher_core::farm::{FarmFs, FarmNodeKind};
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::shape::is_instant;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_core::usage::pool_pick::IdentityIdOf;
use agent_shim_core::usage::windows::UsageRecord;
use serde_json::{Map, Value, json};

use super::control::{SessionControlPluginPaths, session_control_plugin_paths};
use super::transcript::TranscriptFollower;

/// Turn execution mark stored in [`SessionState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnMark {
    Busy,
    Idle,
}

impl TurnMark {
    /// Wire string representation (`"busy"` or `"idle"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
        }
    }

    /// Parses `"busy"` or `"idle"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "busy" => Some(Self::Busy),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

/// Validates hyphenated lowercase/mixed hex UUID strings matching `z.uuid()` coverage in TS tests.
#[must_use]
pub fn is_uuid_str(text: &str) -> bool {
    let mut parts = text.split('-');
    let lengths = [8usize, 4, 4, 4, 12];
    for expected in lengths {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.len() != expected || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn non_negative_whole_u64(val: &Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Some(f as u64);
    }
    None
}

fn positive_u32(val: &Value) -> Option<u32> {
    let n = non_negative_whole_u64(val)?;
    (n > 0).then(|| u32::try_from(n).ok()).flatten()
}

fn non_empty_str(val: &Value) -> Option<String> {
    val.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// One live supervised session registered for peer launchers in the same pool (`SupervisedSession`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisedSession {
    pub pid: u32,
    pub session_id: String,
    pub pool: String,
    pub identity: String,
    pub cwd: String,
    pub since: String,
    pub carried_tokens: Option<u64>,
}

impl SupervisedSession {
    /// Parses a strict JSON representation matching `SupervisedSessionSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let allowed = [
            "pid",
            "sessionId",
            "pool",
            "identity",
            "cwd",
            "since",
            "carriedTokens",
        ];
        if !obj.keys().all(|k| allowed.contains(&k.as_str())) {
            return None;
        }
        let pid = positive_u32(obj.get("pid")?)?;
        let session_id = non_empty_str(obj.get("sessionId")?)?;
        let pool = non_empty_str(obj.get("pool")?)?;
        let identity = non_empty_str(obj.get("identity")?)?;
        let cwd = non_empty_str(obj.get("cwd")?)?;
        let since = obj
            .get("since")
            .and_then(Value::as_str)
            .filter(|s| is_instant(s))?
            .to_owned();
        let carried_tokens = match obj.get("carriedTokens") {
            None => None,
            Some(v) => Some(non_negative_whole_u64(v)?),
        };
        Some(Self {
            pid,
            session_id,
            pool,
            identity,
            cwd,
            since,
            carried_tokens,
        })
    }

    /// Serializes to strict `SupervisedSession` JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("pid".to_owned(), json!(self.pid));
        obj.insert(
            "sessionId".to_owned(),
            Value::String(self.session_id.clone()),
        );
        obj.insert("pool".to_owned(), Value::String(self.pool.clone()));
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        obj.insert("cwd".to_owned(), Value::String(self.cwd.clone()));
        obj.insert("since".to_owned(), Value::String(self.since.clone()));
        if let Some(tokens) = self.carried_tokens {
            obj.insert("carriedTokens".to_owned(), json!(tokens));
        }
        Value::Object(obj)
    }
}

/// Hook- and supervisor-recorded state for a supervised session (`SessionState`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionState {
    pub mark: TurnMark,
    pub conversation_id: Option<String>,
    pub transcript_path: Option<String>,
    pub prompt_id: Option<String>,
    pub unavailable: bool,
    pub context_tokens: Option<u64>,
    pub compacted: bool,
    pub at: String,
}

impl SessionState {
    /// Parses a strict JSON representation matching `SessionStateSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let allowed = [
            "mark",
            "conversationId",
            "transcriptPath",
            "promptId",
            "unavailable",
            "contextTokens",
            "compacted",
            "at",
        ];
        if !obj.keys().all(|k| allowed.contains(&k.as_str())) {
            return None;
        }
        let mark = TurnMark::parse(obj.get("mark")?.as_str()?)?;
        let conversation_id = match obj.get("conversationId") {
            None => None,
            Some(v) => {
                let s = v.as_str()?;
                if !is_uuid_str(s) {
                    return None;
                }
                Some(s.to_owned())
            }
        };
        let transcript_path = match obj.get("transcriptPath") {
            None => None,
            Some(v) => Some(non_empty_str(v)?),
        };
        let prompt_id = match obj.get("promptId") {
            None => None,
            Some(v) => {
                let s = v.as_str()?;
                if !is_uuid_str(s) {
                    return None;
                }
                Some(s.to_owned())
            }
        };
        let unavailable = match obj.get("unavailable") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return None,
        };
        let context_tokens = match obj.get("contextTokens") {
            None => None,
            Some(v) => Some(non_negative_whole_u64(v)?),
        };
        let compacted = match obj.get("compacted") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return None,
        };
        let at = obj
            .get("at")
            .and_then(Value::as_str)
            .filter(|s| is_instant(s))?
            .to_owned();
        Some(Self {
            mark,
            conversation_id,
            transcript_path,
            prompt_id,
            unavailable,
            context_tokens,
            compacted,
            at,
        })
    }

    /// Serializes to strict `SessionState` JSON matching TS field omission.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "mark".to_owned(),
            Value::String(self.mark.as_str().to_owned()),
        );
        if let Some(ref cid) = self.conversation_id {
            obj.insert("conversationId".to_owned(), Value::String(cid.clone()));
        }
        if let Some(ref tp) = self.transcript_path {
            obj.insert("transcriptPath".to_owned(), Value::String(tp.clone()));
        }
        if let Some(ref pid) = self.prompt_id {
            obj.insert("promptId".to_owned(), Value::String(pid.clone()));
        }
        if self.unavailable {
            obj.insert("unavailable".to_owned(), Value::Bool(true));
        }
        if let Some(tokens) = self.context_tokens {
            obj.insert("contextTokens".to_owned(), json!(tokens));
        }
        if self.compacted {
            obj.insert("compacted".to_owned(), Value::Bool(true));
        }
        obj.insert("at".to_owned(), Value::String(self.at.clone()));
        Value::Object(obj)
    }
}

/// Supervised control plugin pointer written for the front door (`SessionControl`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionControl {
    pub pid: u32,
    pub directory: String,
}

impl SessionControl {
    /// Parses a strict JSON representation matching `SessionControlSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "pid" | "directory"))
        {
            return None;
        }
        let pid = positive_u32(obj.get("pid")?)?;
        let directory = non_empty_str(obj.get("directory")?)?;
        Some(Self { pid, directory })
    }

    /// Serializes to strict `SessionControl` JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "directory": self.directory,
        })
    }
}

/// Model-move request left by the front door for a supervised session (`ModelMoveRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelMoveRequest {
    pub session_id: String,
    pub to: String,
    pub model: String,
    pub at: String,
}

impl ModelMoveRequest {
    /// Parses a strict JSON representation matching `ModelMoveRequestSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "sessionId" | "to" | "model" | "at"))
        {
            return None;
        }
        let session_id = non_empty_str(obj.get("sessionId")?)?;
        let to = non_empty_str(obj.get("to")?)?;
        let model = non_empty_str(obj.get("model")?)?;
        let at = obj
            .get("at")
            .and_then(Value::as_str)
            .filter(|s| is_instant(s))?
            .to_owned();
        Some(Self {
            session_id,
            to,
            model,
            at,
        })
    }

    /// Serializes to strict `ModelMoveRequest` JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "sessionId": self.session_id,
            "to": self.to,
            "model": self.model,
            "at": self.at,
        })
    }
}

/// Shared directory holding one pool's supervision state (`superviseDirOf`).
#[must_use]
pub fn supervise_dir_of(paths: &LayoutPaths, pool: &str) -> String {
    join_path(&paths.supervise_dir, pool)
}

fn sessions_dir_of(paths: &LayoutPaths, pool: &str) -> String {
    join_path(&supervise_dir_of(paths, pool), "sessions")
}

fn session_file_of(paths: &LayoutPaths, pool: &str, session_id: &str) -> String {
    join_path(&sessions_dir_of(paths, pool), &format!("{session_id}.json"))
}

/// Directory holding session mark state files for `pool` (`stateDirOf`).
#[must_use]
pub fn state_dir_of(paths: &LayoutPaths, pool: &str) -> String {
    join_path(&supervise_dir_of(paths, pool), "state")
}

/// Path to `session_id`'s state file (`sessionStatePath`).
#[must_use]
pub fn session_state_path(paths: &LayoutPaths, pool: &str, session_id: &str) -> String {
    join_path(&state_dir_of(paths, pool), &format!("{session_id}.json"))
}

fn control_file_of(paths: &LayoutPaths, pool: &str, session_id: &str) -> String {
    join_path(
        &join_path(&supervise_dir_of(paths, pool), "control"),
        &format!("{session_id}.json"),
    )
}

fn model_move_file_of(paths: &LayoutPaths, session_id: &str) -> String {
    join_path(&paths.model_moves_dir, &format!("{session_id}.json"))
}

/// The JSON value in `raw`, or none when there is no text or it is not JSON.
fn json_of(raw: Option<&str>) -> Option<Value> {
    raw.and_then(|raw| serde_json::from_str(raw).ok())
}

/// Writes a supervised session's mark state (`writeSessionState`).
///
/// # Errors
///
/// Returns the fault of the write.
pub fn write_session_state(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
    state: &SessionState,
) -> Result<(), SystemFault> {
    fs.mkdir_private(&state_dir_of(paths, pool))?;
    fs.write_file_private(
        &session_state_path(paths, pool, session_id),
        &format!("{}\n", state.to_json()),
        false,
    )
}

/// Reads and validates a session's mark state (`readSessionState`).
///
/// # Errors
///
/// Returns the fault of a state that cannot be read; one that is not a state is none.
pub fn read_session_state(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
) -> Result<Option<SessionState>, SystemFault> {
    let raw = fs.read_file_utf8(&session_state_path(paths, pool, session_id))?;
    Ok(json_of(raw.as_deref()).and_then(|val| SessionState::from_json(&val)))
}

/// Records where a supervised session's control plugin listens (`writeSessionControl`).
///
/// # Errors
///
/// Returns the fault of the write.
pub fn write_session_control(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
    control: &SessionControl,
) -> Result<(), SystemFault> {
    let file = control_file_of(paths, pool, session_id);
    if let Some(parent) = Path::new(&file).parent() {
        fs.mkdir_private(&parent.to_string_lossy())?;
    }
    fs.write_file_private(&file, &format!("{}\n", control.to_json()), false)
}

/// Reads a supervised session's control plugin pointer (`readSessionControl`).
///
/// # Errors
///
/// Returns the fault of a pointer that cannot be read; one that is not a pointer is none.
pub fn read_session_control(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
) -> Result<Option<SessionControl>, SystemFault> {
    let raw = fs.read_file_utf8(&control_file_of(paths, pool, session_id))?;
    Ok(json_of(raw.as_deref()).and_then(|val| SessionControl::from_json(&val)))
}

/// Registers or updates a live supervised session entry (`registerSupervised`).
///
/// # Errors
///
/// Returns the fault of the write.
pub fn register_supervised(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    session: &SupervisedSession,
) -> Result<(), SystemFault> {
    fs.mkdir_private(&sessions_dir_of(paths, &session.pool))?;
    fs.write_file_private(
        &session_file_of(paths, &session.pool, &session.session_id),
        &format!("{}\n", session.to_json()),
        false,
    )
}

/// Removes a supervised session's registry entry, state, and control record (`unregisterSupervised`).
///
/// # Errors
///
/// Returns the fault of the first file that cannot be removed.
pub fn unregister_supervised(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
) -> Result<(), SystemFault> {
    fs.remove_recursive(&session_file_of(paths, pool, session_id))?;
    fs.remove_recursive(&session_state_path(paths, pool, session_id))?;
    fs.remove_recursive(&control_file_of(paths, pool, session_id))
}

struct ListedSupervised {
    file: String,
    session: SupervisedSession,
}

fn list_supervised(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
) -> Result<Vec<ListedSupervised>, SystemFault> {
    let mut listed = Vec::new();
    let dir = sessions_dir_of(paths, pool);
    for name in fs.readdir(&dir)? {
        let file = join_path(&dir, &name);
        let Some(raw) = fs.read_file_utf8(&file)? else {
            continue;
        };
        let parsed = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|val| SupervisedSession::from_json(&val));
        match parsed {
            Some(session) => listed.push(ListedSupervised { file, session }),
            None => fs.remove_recursive(&file)?,
        }
    }
    Ok(listed)
}

/// Returns live supervised sessions in `pool`, reaping stale entries whose launcher PID exited
/// (`liveSupervised`).
///
/// # Errors
///
/// Returns the fault of an entry that cannot be read or removed.
pub fn live_supervised(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    is_running: &dyn Fn(u32) -> bool,
) -> Result<Vec<SupervisedSession>, SystemFault> {
    let mut live = Vec::new();
    for entry in list_supervised(fs, paths, pool)? {
        if is_running(entry.session.pid) {
            live.push(entry.session);
        } else {
            fs.remove_recursive(&entry.file)?;
        }
    }
    Ok(live)
}

/// Computes uncommitted context tokens already moved onto each identity (`committedContextTokens`).
#[must_use]
pub fn committed_context_tokens(
    sessions: &[SupervisedSession],
    records: &[UsageRecord],
) -> BTreeMap<String, f64> {
    let mut committed: BTreeMap<String, f64> = BTreeMap::new();
    for session in sessions {
        let Some(tokens) = session.carried_tokens else {
            continue;
        };
        let since_ms = parse_iso_ms(&session.since).unwrap_or(f64::NAN);
        let written = records.iter().any(|record| {
            record.session_id.as_deref() == Some(session.session_id.as_str())
                && record.identity.as_deref() == Some(session.identity.as_str())
                && parse_iso_ms(&record.at).is_some_and(|at_ms| at_ms >= since_ms)
        });
        if !written {
            #[allow(clippy::cast_precision_loss)]
            let added = tokens as f64;
            let entry = committed.entry(session.identity.clone()).or_insert(0.0);
            *entry += added;
        }
    }
    committed
}

/// Writes or replaces a model-move request, in a directory of its own only the owner can read.
///
/// # Errors
///
/// Returns the store error of the write, with the system's code, when the request was not left.
pub fn write_model_move(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    request: &ModelMoveRequest,
) -> Result<(), ConfigStoreError> {
    let file = PathBuf::from(model_move_file_of(paths, &request.session_id));
    fs.write_private(&file, &format!("{}\n", request.to_json()), false)
        .map_err(|error| io_error_with_code(&file, fs, error))
}

/// Reads a session's pending model-move request (`readModelMove`).
///
/// # Errors
///
/// Returns the fault of a request that cannot be read; one that is not a request is none.
pub fn read_model_move(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    session_id: &str,
) -> Result<Option<ModelMoveRequest>, SystemFault> {
    let raw = fs.read_file_utf8(&model_move_file_of(paths, session_id))?;
    Ok(json_of(raw.as_deref()).and_then(|val| ModelMoveRequest::from_json(&val)))
}

/// Removes a session's pending model-move request (`removeModelMove`).
///
/// # Errors
///
/// Returns the fault of a request that cannot be removed.
pub fn remove_model_move(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    session_id: &str,
) -> Result<(), SystemFault> {
    fs.remove_recursive(&model_move_file_of(paths, session_id))
}

/// Leaves a model-move request if `session_id` has a live supervisor and `to` resolves via `id_of`
/// (`requestAccountMove`), returning whether one was left.
///
/// # Errors
///
/// Returns the store error when the request could not be written.
#[allow(clippy::too_many_arguments)]
pub async fn request_account_move<Fs, F, Fut>(
    fs: &Fs,
    config_fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    running_among: &mut F,
    id_of: &IdentityIdOf<'_>,
    now_ms: &dyn Fn() -> f64,
    session_id: &str,
    to: &str,
    model: &str,
) -> Result<bool, ConfigStoreError>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    if supervised_session_of(fs, paths, session_id, running_among)
        .await
        .map_err(|fault| ConfigStoreError::Io {
            path: PathBuf::from(&paths.supervise_dir),
            code: fault.code.map(str::to_owned),
            message: fault.message,
        })?
        .is_none()
    {
        return Ok(false);
    }
    let Some(to_id) = id_of(to)? else {
        return Ok(false);
    };
    let Some(at) = iso_of(now_ms()) else {
        return Ok(false);
    };
    write_model_move(
        config_fs,
        paths,
        &ModelMoveRequest {
            session_id: session_id.to_owned(),
            to: to_id,
            model: model.to_owned(),
            at,
        },
    )?;
    Ok(true)
}

/// Finds the live supervised session entry matching `session_id` across all pools
/// (`supervisedSessionOf`).
pub async fn supervised_session_of<Fs, F, Fut>(
    fs: &Fs,
    paths: &LayoutPaths,
    session_id: &str,
    running_among: &mut F,
) -> Result<Option<SupervisedSession>, SystemFault>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    let mut listed = Vec::new();
    for pool in fs.readdir(&paths.supervise_dir)? {
        listed.extend(list_supervised(fs, paths, &pool)?);
    }
    let pids: Vec<u32> = listed.iter().map(|entry| entry.session.pid).collect();
    let running = running_among(pids).await;
    let mut found = None;
    for entry in listed {
        if !running.contains(&entry.session.pid) {
            fs.remove_recursive(&entry.file)?;
            continue;
        }
        if found.is_none() && entry.session.session_id == session_id {
            found = Some(entry.session);
        }
    }
    Ok(found)
}

/// Matched live supervised session plus its state and control plugin pointer (`SupervisedBridgeSession`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisedBridgeSession {
    pub session: SupervisedSession,
    pub state: Option<SessionState>,
    pub control: Option<SessionControl>,
}

/// Result of joining a Remote Control `cse_` id against live supervised sessions (`SupervisedBridgeLookup`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisedBridgeLookup {
    Found(Box<SupervisedBridgeSession>),
    None,
    Ambiguous(Vec<String>),
}

/// Indexes every live supervised session, across every pool, by the Remote Control `cse_` id its transcript's latest `bridge-session` row names, with one scan of the registry, one liveness check and one read per transcript (`supervisedSessionsByBridge`). Two live launches that name one id are [`SupervisedBridgeLookup::Ambiguous`]. Entries whose launcher has gone are removed.
///
/// # Errors
///
/// Propagates transcript reading errors other than a missing file.
pub async fn supervised_sessions_by_bridge<Fs, F, Fut>(
    fs: &Fs,
    paths: &LayoutPaths,
    running_among: &mut F,
    follower: &TranscriptFollower,
) -> io::Result<HashMap<String, SupervisedBridgeLookup>>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    let mut listed = Vec::new();
    for pool in fs.readdir(&paths.supervise_dir)? {
        listed.extend(list_supervised(fs, paths, &pool)?);
    }
    if listed.is_empty() {
        return Ok(HashMap::new());
    }
    let pids: Vec<u32> = listed.iter().map(|entry| entry.session.pid).collect();
    let running = running_among(pids).await;
    let mut claims: HashMap<String, Vec<SupervisedBridgeSession>> = HashMap::new();
    for entry in listed {
        let session = entry.session;
        if !running.contains(&session.pid) {
            unregister_supervised(fs, paths, &session.pool, &session.session_id)?;
            continue;
        }
        let state = read_session_state(fs, paths, &session.pool, &session.session_id)?;
        let Some(transcript) = state.as_ref().and_then(|s| s.transcript_path.as_deref()) else {
            continue;
        };
        let Some(bridge) = follower
            .facts_of(transcript)
            .await?
            .and_then(|facts| facts.bridge_session_id)
        else {
            continue;
        };
        let control = read_session_control(fs, paths, &session.pool, &session.session_id)?
            .filter(|c| c.pid == session.pid);
        claims
            .entry(bridge)
            .or_default()
            .push(SupervisedBridgeSession {
                session,
                state,
                control,
            });
    }
    Ok(claims
        .into_iter()
        .map(|(bridge, mut held)| {
            let lookup = match held.pop() {
                Some(only) if held.is_empty() => SupervisedBridgeLookup::Found(Box::new(only)),
                last => {
                    let mut ids: Vec<String> = held
                        .into_iter()
                        .chain(last)
                        .map(|claim| claim.session.session_id)
                        .collect();
                    ids.sort();
                    SupervisedBridgeLookup::Ambiguous(ids)
                }
            };
            (bridge, lookup)
        })
        .collect())
}

/// Resolves which live supervised session currently owns `bridge_session_id` (`supervisedSessionOfBridge`).
///
/// # Errors
///
/// As [`supervised_sessions_by_bridge`].
pub async fn supervised_session_of_bridge<Fs, F, Fut>(
    fs: &Fs,
    paths: &LayoutPaths,
    bridge_session_id: &str,
    running_among: &mut F,
    follower: &TranscriptFollower,
) -> io::Result<SupervisedBridgeLookup>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    Ok(
        supervised_sessions_by_bridge(fs, paths, running_among, follower)
            .await?
            .remove(bridge_session_id)
            .unwrap_or(SupervisedBridgeLookup::None),
    )
}

/// Resolves the live context size in tokens from a session's transcript when known.
///
/// # Errors
///
/// Returns the fault of the state or the transcript when it cannot be read.
pub fn read_supervised_context_tokens(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    launch_session_id: &str,
    conversation_id: &str,
) -> Result<Option<u64>, SystemFault> {
    let Some(state) = read_session_state(fs, paths, pool, launch_session_id)? else {
        return Ok(None);
    };
    let Some(transcript_path) = state.transcript_path.as_deref() else {
        return Ok(None);
    };
    let active_conv = state
        .conversation_id
        .as_deref()
        .unwrap_or(launch_session_id);
    if active_conv != conversation_id {
        return Ok(None);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(fs
        .read_file_utf8(transcript_path)?
        .as_deref()
        .and_then(context_tokens_of_transcript)
        .filter(|tokens| tokens.is_finite() && *tokens >= 0.0)
        .map(|tokens| tokens.trunc() as u64))
}

/// Helper converting a stored [`SessionControl`] into plugin paths.
#[must_use]
pub fn control_plugin_paths_of(control: &SessionControl) -> SessionControlPluginPaths {
    session_control_plugin_paths(&control.directory)
}

/// Adapter letting pure usage/store helpers run over an injected [`FarmFs`].
pub struct FarmConfigFsAdapter<'a>(pub &'a dyn FarmFs);

impl ConfigFs for FarmConfigFsAdapter<'_> {
    fn absolute(&self, path: &str) -> String {
        agent_shim_host::absolute(path)
    }

    fn read_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        let p = path.to_string_lossy();
        Ok(self.0.read_file_utf8(&p)?)
    }

    fn write_utf8(&self, path: &Path, text: &str) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.write_file_utf8(&p, text)?)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.mkdirp(&p)?)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let f = from.to_string_lossy();
        let t = to.to_string_lossy();
        Ok(self.0.rename(&f, &t)?)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.remove_recursive(&p)?)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.remove_recursive(&p)?)
    }

    fn list_dir(&self, path: &Path) -> io::Result<Option<Vec<String>>> {
        let p = path.to_string_lossy();
        if self.0.lstat(&p)?.is_none() {
            return Ok(None);
        }
        Ok(Some(self.0.readdir(&p)?))
    }

    fn lstat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        let p = path.to_string_lossy();
        Ok(self.0.lstat(&p)?.map(|st| match st.kind {
            FarmNodeKind::Dir => FsEntryKind::Dir,
            FarmNodeKind::File => FsEntryKind::File,
            FarmNodeKind::Symlink => FsEntryKind::Symlink,
        }))
    }

    fn stat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        let p = path.to_string_lossy();
        if !self.0.resolves(&p)? {
            return Ok(None);
        }
        Ok(self.0.lstat(&p)?.map(|st| match st.kind {
            FarmNodeKind::Dir => FsEntryKind::Dir,
            FarmNodeKind::File | FarmNodeKind::Symlink => FsEntryKind::File,
        }))
    }

    fn write_private(&self, path: &Path, text: &str, durable: bool) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.write_file_private(&p, text, durable)?)
    }

    fn write_exclusive(&self, path: &Path, text: &str) -> io::Result<bool> {
        let p = path.to_string_lossy();
        Ok(self.0.write_file_exclusive(&p, text)?)
    }

    fn create_dir_private(&self, path: &Path) -> io::Result<()> {
        let p = path.to_string_lossy();
        Ok(self.0.mkdir_private(&p)?)
    }
}
