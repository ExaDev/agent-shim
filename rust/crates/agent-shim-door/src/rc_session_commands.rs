//! Remote Control session commands (`goal`, `compact`, `turn`), transcript goal/plugin-turn
//! tracking, version-gated route selection, loopback self-host delivery, and live runtime wiring
//! matching `src/frontdoor/{doorSessionCommands,rcSelfHostCommands,rcSessionCommands}.ts` and
//! `src/supervise/{sessionGoal,sessionPluginTurns}.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Callback resolving a string property for a session or identity ID.
pub type RcSessionStringResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Asynchronous resolver locating the local supervised or launched target of each of many sessions in one pass; a session it holds no target for is absent.
pub type RcLocalLookupFn = Arc<
    dyn Fn(Vec<String>) -> BoxFuture<'static, HashMap<String, LocalTargetLookup>> + Send + Sync,
>;
type DialTargetResolver = Arc<dyn Fn() -> Option<RcDialTarget> + Send + Sync>;
type DialFactory = Arc<dyn Fn(RcDialTarget) -> Arc<dyn RcEventDial> + Send + Sync>;
type UnboundReasonFn = Arc<dyn Fn() -> String + Send + Sync>;
type CachedLoopbackDial = Option<(RcDialTarget, Arc<dyn RcEventDial>)>;
type WarnFn = Arc<dyn Fn(&str) + Send + Sync>;
type ObservedCheckFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

use agent_shim_core::agents::live_tasks::LiveTask;
use agent_shim_core::door_api_shapes::{
    RC_COMPACT_INSTRUCTIONS_MAX_CHARS, RC_GOAL_CONDITION_MAX_CHARS, RC_SESSION_COMMAND_MAX_WAIT_MS,
    RC_TURN_TEXT_MAX_CHARS,
};
use agent_shim_core::numbers::{js_number, js_number_string};
use agent_shim_core::version_discovery::{
    ClaudeCodeVersionGate, claude_code_version_gate, claude_code_versions_gated,
};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::control_api::{
    CONTROL_BODY_CAP_BYTES, RcAnswerDecision, RcCommandResult, RcFailure, RcLifecycleResult,
    RcReadFileOptions, RcRuntimePort, RcTitleResult, RcWriteResult,
};
use crate::events::{RcEventFanout, RcStreamEvent};
use crate::rc_sessions::{
    RcLiveUsage, RcSessionRegistryReader, RcSessionTracker, rc_status_with_registry,
};
use crate::rc_writes::{
    BoxFuture, RcDialAnswer, RcDialTarget, RcEventDial, RcObservedCredential, RcPendingAnswerMeta,
    RcPendingClaimToken, RcWriteStatePort, archive_rc_session, authenticate_rc_session_mcp_server,
    end_rc_session, get_rc_session_context_usage, get_rc_session_mcp_status, get_rc_session_usage,
    inject_rc_user_message, interrupt_rc_session, read_rc_server_state, read_rc_session_file,
    reconnect_rc_session_mcp_server, send_rc_keep_alive, set_rc_session_model,
    set_rc_session_permission_mode, set_rc_session_title, submit_rc_session_mcp_oauth_callback_url,
    suggest_rc_session_files, teleport_rc_session, unarchive_rc_session,
};

/// Default timeout waiting for a worker answer to a self-hosted slash command or turn (15 s).
pub const DEFAULT_SELF_HOST_WAIT_MS: u64 = 15_000;
const CLEAR_WORDS: [&str; 5] = ["clear", "stop", "off", "cancel", "reset"];

#[must_use]
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

// ===========================================================================
// 1. Transcript Goal & Plugin Turn Readers (sessionGoal.ts, sessionPluginTurns.ts)
// ===========================================================================

/// Structured goal state persisted inside a Claude Code transcript (`goal_status` attachment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGoal {
    pub condition: String,
    pub iterations: u64,
    pub last_check: Option<String>,
}

impl TranscriptGoal {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "condition".to_owned(),
            Value::String(self.condition.clone()),
        );
        obj.insert("iterations".to_owned(), Value::from(self.iterations));
        if let Some(ref check) = self.last_check {
            obj.insert("lastCheck".to_owned(), Value::String(check.clone()));
        }
        Value::Object(obj)
    }
}

/// Folds one raw JSONL transcript line into the running [`TranscriptGoal`] state (`goalAfterLine`).
#[must_use]
pub fn goal_after_line(current: Option<TranscriptGoal>, raw_line: &str) -> Option<TranscriptGoal> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return current;
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return current;
    };
    let Some(obj) = val.as_object() else {
        return current;
    };
    if obj.get("type").and_then(Value::as_str) != Some("attachment") {
        return current;
    }
    let Some(att) = obj.get("attachment").and_then(Value::as_object) else {
        return current;
    };
    if att.get("type").and_then(Value::as_str) != Some("goal_status") {
        return current;
    }
    if att.get("met") == Some(&Value::Bool(true)) {
        return None;
    }
    let condition = att
        .get("condition")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| current.as_ref().map(|g| g.condition.clone()))
        .unwrap_or_default();
    if condition.is_empty() {
        return None;
    }
    let iterations = att
        .get("iterations")
        .and_then(Value::as_u64)
        .or_else(|| att.get("turn").and_then(Value::as_u64))
        .unwrap_or(0);
    let last_check = att
        .get("lastCheck")
        .or_else(|| att.get("last_check"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(TranscriptGoal {
        condition,
        iterations,
        last_check,
    })
}

/// Computes the active goal state at the end of a full transcript string (`activeGoalOfTranscript`).
#[must_use]
pub fn active_goal_of_transcript(transcript_utf8: &str) -> Option<TranscriptGoal> {
    let mut state = None;
    for line in transcript_utf8.lines() {
        state = goal_after_line(state, line);
    }
    state
}

/// One user message row recorded in a Claude Code transcript (`sessionPluginTurns.ts`).
#[derive(Clone, Debug, PartialEq)]
pub struct PluginTurnEntry {
    pub uuid: String,
    pub text: String,
    pub origin: Option<Value>,
}

/// Cumulative map of transcript user rows indexed by UUID (`PluginTurns`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginTurns {
    pub by_uuid: HashMap<String, PluginTurnEntry>,
    pub order: Vec<String>,
}

#[must_use]
fn extract_message_text(msg: Option<&Map<String, Value>>) -> Option<String> {
    let msg = msg?;
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    match msg.get("content")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                let b_obj = block.as_object()?;
                if b_obj.get("type").and_then(Value::as_str) != Some("text") {
                    return None;
                }
                let text = b_obj.get("text").and_then(Value::as_str)?;
                parts.push(text.to_owned());
            }
            Some(parts.join("\n"))
        }
        _ => None,
    }
}

/// Folds one raw JSONL transcript line into [`PluginTurns`] (`pluginTurnsAfterLine`).
#[must_use]
pub fn plugin_turns_after_line(mut current: PluginTurns, raw_line: &str) -> PluginTurns {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return current;
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return current;
    };
    let Some(obj) = val.as_object() else {
        return current;
    };
    if obj.get("type").and_then(Value::as_str) != Some("user") {
        return current;
    }
    let Some(uuid) = obj
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return current;
    };
    let Some(text) = extract_message_text(obj.get("message").and_then(Value::as_object)) else {
        return current;
    };
    let entry = PluginTurnEntry {
        uuid: uuid.to_owned(),
        text,
        origin: obj.get("origin").cloned(),
    };
    if !current.by_uuid.contains_key(uuid) {
        current.order.push(uuid.to_owned());
    }
    current.by_uuid.insert(uuid.to_owned(), entry);
    current
}

// ===========================================================================
// 2. Version Resolver & Self-Host Loopback Guard (rcSelfHostCommands.ts)
// ===========================================================================

/// Why the door's own self-hosted surface is not bound, from the one input that decides whether it ever will be: `AGENT_SHIM_TRANSPARENT_SURFACE` as the door started with it. Unset or not a port, it never binds; set to a port, the listener has not bound it yet or could not (`selfHostSurfaceUnboundReason`).
#[must_use]
pub fn self_host_surface_unbound_reason(transparent_surface: Option<&str>) -> String {
    let Some(named) = transparent_surface else {
        return "AGENT_SHIM_TRANSPARENT_SURFACE is not set, so the door has no surface of its own to write to".to_owned();
    };
    match js_number(named) {
        Some(port) if port.is_finite() && port.fract() == 0.0 && port > 0.0 => format!(
            "the door's transparent surface on port {} is not bound: its listener has not started yet or could not bind the port (the door's log says which)",
            js_number_string(port)
        ),
        _ => format!(
            "AGENT_SHIM_TRANSPARENT_SURFACE is \"{named}\", which is not a port, so the door has no surface of its own to write to"
        ),
    }
}

#[must_use]
fn is_literal_loopback_host(host: &str) -> bool {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped == "127.0.0.1" || stripped == "::1"
}

/// Loopback-guarded dial wrapper ensuring self-hosted slash/turn writes NEVER leave the local
/// machine (`rcSelfHostEventDial`) and refuse unbound or non-loopback targets.
#[derive(Clone)]
pub struct RcSelfHostEventDial {
    resolve: DialTargetResolver,
    make_dial: DialFactory,
    unbound_reason: UnboundReasonFn,
    cached: Arc<Mutex<CachedLoopbackDial>>,
}

impl RcSelfHostEventDial {
    #[must_use]
    pub fn new(
        resolve: DialTargetResolver,
        make_dial: DialFactory,
        unbound_reason: Option<UnboundReasonFn>,
    ) -> Self {
        Self {
            resolve,
            make_dial,
            unbound_reason: unbound_reason
                .unwrap_or_else(|| Arc::new(|| self_host_surface_unbound_reason(None))),
            cached: Arc::new(Mutex::new(None)),
        }
    }

    fn resolve_loopback_dial(&self) -> Result<Arc<dyn RcEventDial>, String> {
        let Some(target) = (self.resolve)() else {
            return Err((self.unbound_reason)());
        };
        if !is_literal_loopback_host(&target.host) {
            return Err(format!(
                "the door's self-hosted surface resolved to {}, which is not this machine, so a command written as a person's app is not sent there",
                target.host
            ));
        }
        let mut guard = self.cached.lock().expect("selfhost dial lock");
        if let Some((ref existing, ref dial)) = *guard
            && *existing == target
        {
            return Ok(Arc::clone(dial));
        }
        let dial = (self.make_dial)(target.clone());
        *guard = Some((target, Arc::clone(&dial)));
        Ok(dial)
    }
}

impl RcEventDial for RcSelfHostEventDial {
    fn write_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let dial = self.resolve_loopback_dial()?;
            dial.write_events(session_id, headers, body).await
        })
    }

    fn write_teleport_events<'a>(
        &'a self,
        _s: &'a str,
        _h: &'a BTreeMap<String, String>,
        _b: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async { Err("self-host command dial does not teleport".to_owned()) })
    }

    fn read_session<'a>(
        &'a self,
        _s: &'a str,
        _h: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async { Err("self-host command dial does not read sessions".to_owned()) })
    }

    fn post_session_lifecycle<'a>(
        &'a self,
        _s: &'a str,
        _a: crate::rc_writes::RcSessionLifecycleAction,
        _h: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async {
            Err("self-host command dial does not change session lifecycle".to_owned())
        })
    }

    fn put_session_title<'a>(
        &'a self,
        _s: &'a str,
        _h: &'a BTreeMap<String, String>,
        _b: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async { Err("self-host command dial does not rename sessions".to_owned()) })
    }
}

/// Tracks Claude Code binary versions announced on worker `system/init` events
/// (`createRcClaudeCodeVersions`).
pub struct RcClaudeCodeVersions {
    versions: Arc<Mutex<HashMap<String, String>>>,
    _sub: crate::events::RcFanoutGuard,
}

impl RcClaudeCodeVersions {
    #[must_use]
    pub fn new(fanout: &RcEventFanout) -> Arc<Self> {
        let versions = Arc::new(Mutex::new(HashMap::new()));
        let versions_cb = Arc::clone(&versions);
        let sub = fanout.subscribe(None, move |event| {
            let Some(env) = event.envelope.as_object() else {
                return;
            };
            if env.get("source").and_then(Value::as_str) != Some("worker") {
                return;
            }
            let Some(payload) = env.get("payload").and_then(Value::as_object) else {
                return;
            };
            if payload.get("type").and_then(Value::as_str) != Some("system")
                || payload.get("subtype").and_then(Value::as_str) != Some("init")
            {
                return;
            }
            if let Some(ver) = payload
                .get("claude_code_version")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                && let Ok(mut map) = versions_cb.lock()
            {
                map.insert(event.session.clone(), ver.to_owned());
            }
        });
        Arc::new(Self {
            versions,
            _sub: sub,
        })
    }

    #[must_use]
    pub fn version_of(&self, session_id: &str) -> Option<String> {
        self.versions
            .lock()
            .ok()
            .and_then(|map| map.get(session_id).cloned())
    }

    pub fn sweep(&self, is_tracked: impl Fn(&str) -> bool) {
        if let Ok(mut map) = self.versions.lock() {
            map.retain(|sid, _| is_tracked(sid));
        }
    }
}

/// Resolves a self-hosted session's version preferring the worker's live `system/init` report over
/// the launch record, logging once per mismatched pair (`createSelfHostedSessionVersions`).
#[must_use]
pub fn create_self_hosted_session_versions(
    reported: RcSessionStringResolver,
    recorded: RcSessionStringResolver,
    warn: WarnFn,
) -> RcSessionStringResolver {
    let warned = Arc::new(Mutex::new(HashSet::<String>::new()));
    Arc::new(move |session_id: &str| {
        let rep = reported(session_id);
        let rec = recorded(session_id);
        match (rep, rec) {
            (Some(r), Some(l)) => {
                if r != l {
                    let key = format!("{session_id}\0{l}\0{r}");
                    if let Ok(mut seen) = warned.lock()
                        && seen.insert(key)
                    {
                        warn(&format!(
                            "rc selfhost {session_id}: its launch recorded Claude Code {l} and its worker reports {r}; the worker's report is the version its verbs are gated on"
                        ));
                    }
                }
                Some(r)
            }
            (Some(r), None) => Some(r),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        }
    })
}

// ===========================================================================
// 3. Self-Hosted Output Parsers & Command Engine (rcSelfHostCommands.ts)
// ===========================================================================

/// Parses Claude Code's `/goal` response text (`"No goal set..."` or
/// `"Goal active: <condition> (<N> turn[s])[\nLast check: <msg>]"`).
#[must_use]
pub fn parse_rc_goal_output(text: &str) -> Option<Option<TranscriptGoal>> {
    let trimmed = text.trim();
    if trimmed.starts_with("No goal set") {
        return Some(None);
    }
    let rest = trimmed.strip_prefix("Goal active: ")?;
    let (body, last_check) = if let Some(idx) = rest.rfind("\nLast check: ") {
        let check = rest[idx + "\nLast check: ".len()..].trim();
        (&rest[..idx], (!check.is_empty()).then(|| check.to_owned()))
    } else {
        (rest, None)
    };
    let open_idx = body.rfind(" (")?;
    let tail = &body[open_idx + 2..];
    let num_str = tail
        .strip_suffix(" turns)")
        .or_else(|| tail.strip_suffix(" turn)"))?;
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let iterations = num_str.parse::<u64>().ok()?;
    let condition = body[..open_idx].to_owned();
    if condition.is_empty() {
        return None;
    }
    Some(Some(TranscriptGoal {
        condition,
        iterations,
        last_check,
    }))
}

/// Checks if `event` is the worker's echo of a user turn authored as a human/asUser plugin row
/// matching `expected_text` verbatim (`rcPersonTurnOf`).
#[must_use]
pub fn rc_person_turn_of(event: &RcStreamEvent, expected_text: &str) -> Option<String> {
    let env = event.envelope.as_object()?;
    if env.get("source").and_then(Value::as_str) != Some("worker") {
        return None;
    }
    let payload = env.get("payload")?.as_object()?;
    if payload.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let uuid = payload
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let origin = payload.get("origin")?.as_object()?;
    let kind = origin.get("kind").and_then(Value::as_str);
    let is_person = kind == Some("human") || origin.get("asUser") == Some(&Value::Bool(true));
    if !is_person {
        return None;
    }
    let content = extract_message_text(payload.get("message").and_then(Value::as_object))?;
    (content == expected_text).then(|| uuid.to_owned())
}

/// Slash command dispatched over self-hosted CCR v2 loopback writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelfHostedSlashCommand<'a> {
    GoalGet,
    GoalSet(&'a str),
    GoalClear,
    Compact { instructions: Option<&'a str> },
}

/// Dependencies for [`run_self_hosted_slash_command`] and [`run_self_hosted_turn`].
pub struct RcSelfHostCommandDeps {
    /// Why the surface cannot take a command right now, when it cannot.
    pub unavailable: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub fanout: RcEventFanout,
    pub state: Arc<dyn RcWriteStatePort>,
    pub dial: Arc<dyn RcEventDial>,
    pub default_wait_ms: u64,
}

/// Wrapper stamping `anthropic-client-platform: "web_claude_ai"` onto credentials read for
/// self-hosted user commands.
struct PersonPlatformStatePort(Arc<dyn RcWriteStatePort>);

impl RcWriteStatePort for PersonPlatformStatePort {
    fn credential_of(&self, session_id: &str) -> Option<RcObservedCredential> {
        let mut cred = self.0.credential_of(session_id)?;
        cred.anthropic_client_platform = Some("web_claude_ai".to_owned());
        Some(cred)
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

fn check_self_host_write_size(text: &str) -> Result<(), RcFailure> {
    // Worst-case overhead of the {"events":[{"payload":...}]} user message wrapper plus JSON escaping.
    let estimated = serde_json::to_string(&json!({
        "events": [{
            "payload": {
                "type": "user",
                "uuid": "00000000-0000-4000-8000-000000000000",
                "session_id": "cse_00000000-0000-4000-8000-000000000000",
                "parent_tool_use_id": Value::Null,
                "message": { "role": "user", "content": text }
            }
        }]
    }))
    .map_or(usize::MAX, |s| s.len());
    if estimated > CONTROL_BODY_CAP_BYTES {
        return Err(RcFailure::invalid_input(format!(
            "encoded event write ({estimated} bytes) is over the {CONTROL_BODY_CAP_BYTES}-byte surface cap"
        )));
    }
    Ok(())
}

fn is_peer_message_payload(payload: &Map<String, Value>) -> bool {
    payload.get("type").and_then(Value::as_str) == Some("user")
        && payload
            .get("origin")
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            == Some("peer")
}

fn extract_local_command_answer(
    payload: &Map<String, Value>,
    command: &str,
    expected_args: &str,
) -> Option<(Result<(), String>, String)> {
    if payload.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let lcr = payload.get("local_command_run")?.as_object()?;
    if lcr.get("command").and_then(Value::as_str) != Some(command) {
        return None;
    }
    if lcr.get("args").and_then(Value::as_str).unwrap_or("") != expected_args {
        return None;
    }
    let text = payload
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .next()
        })
        .unwrap_or("")
        .to_owned();
    let failed = payload
        .get("local_command_outcome")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        == Some("failed");
    let status = if failed {
        Err(format!("the worker reported /{command} failed: {text}"))
    } else {
        Ok(())
    };
    Some((status, text))
}

async fn write_and_correlate_self_host<F>(
    deps: &RcSelfHostCommandDeps,
    session_id: &str,
    text: &str,
    action_label: &str,
    wait_ms: Option<u64>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    mut matcher: F,
) -> Result<Value, RcFailure>
where
    F: FnMut(&RcStreamEvent) -> Option<Result<Value, RcFailure>>,
{
    check_self_host_write_size(text)?;

    let wait_duration = Duration::from_millis(
        wait_ms
            .unwrap_or(deps.default_wait_ms)
            .clamp(1, RC_SESSION_COMMAND_MAX_WAIT_MS),
    );
    let buffer: Arc<Mutex<Vec<RcStreamEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(Notify::new());
    let buf_cb = Arc::clone(&buffer);
    let notify_cb = Arc::clone(&notify);
    let _sub = deps.fanout.subscribe(Some(session_id), move |ev| {
        if let Ok(mut b) = buf_cb.lock() {
            b.push(ev.clone());
        }
        notify_cb.notify_one();
    });

    let person_state = PersonPlatformStatePort(Arc::clone(&deps.state));
    let written = inject_rc_user_message(&person_state, &*deps.dial, session_id, text).await;
    let max_seq = match written {
        RcWriteResult::Ok { sequence_nums, .. } => {
            sequence_nums.iter().copied().fold(0.0_f64, f64::max)
        }
        RcWriteResult::Err(err) => return Err(err),
    };

    let deadline = tokio::time::Instant::now() + wait_duration;
    let mut processed = 0_usize;

    loop {
        let batch: Vec<RcStreamEvent> = {
            let b = buffer.lock().expect("selfhost buffer lock");
            b[processed..].to_vec()
        };
        for ev in batch {
            processed += 1;
            let Some(seq) = ev.sequence_num() else {
                continue;
            };
            #[allow(clippy::cast_precision_loss)]
            if (seq as f64) <= max_seq {
                continue;
            }
            if ev.envelope.get("source").and_then(Value::as_str) != Some("worker") {
                continue;
            }
            if let Some(res) = matcher(&ev) {
                return res;
            }
        }

        if *cancel.borrow() {
            return Err(RcFailure::upstream(format!(
                "{action_label} aborted before the worker answered"
            )));
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(RcFailure::upstream(format!(
                "{action_label} (delivered as sequence_num {max_seq}) produced no outcome within {} ms",
                wait_duration.as_millis()
            )));
        }

        tokio::select! {
            _ = notify.notified() => {}
            _ = tokio::time::sleep_until(deadline) => {
                // Drain one final time after timer fires before reporting timeout.
                let tail: Vec<RcStreamEvent> = {
                    let b = buffer.lock().expect("selfhost buffer lock");
                    b[processed..].to_vec()
                };
                for ev in tail {
                    let Some(seq) = ev.sequence_num() else {
                        continue;
                    };
                    #[allow(clippy::cast_precision_loss)]
                    if (seq as f64) <= max_seq {
                        continue;
                    }
                    if ev.envelope.get("source").and_then(Value::as_str) != Some("worker") {
                        continue;
                    }
                    if let Some(res) = matcher(&ev) {
                        return res;
                    }
                }
                return Err(RcFailure::upstream(format!(
                    "{action_label} (delivered as sequence_num {max_seq}) produced no outcome within {} ms",
                    wait_duration.as_millis()
                )));
            }
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    return Err(RcFailure::upstream(format!(
                        "{action_label} aborted before the worker answered"
                    )));
                }
            }
        }
    }
}

/// Runs `/goal`, `/goal <cond>`, `/goal clear`, or `/compact [instr]` over the loopback
/// self-hosted stream (`runSelfHostedSlashCommand`).
pub async fn run_self_hosted_slash_command(
    deps: &RcSelfHostCommandDeps,
    session_id: &str,
    command: SelfHostedSlashCommand<'_>,
    wait_ms: Option<u64>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Value, RcFailure> {
    let text = match command {
        SelfHostedSlashCommand::GoalGet => "/goal".to_owned(),
        SelfHostedSlashCommand::GoalSet(cond) => format!("/goal {cond}"),
        SelfHostedSlashCommand::GoalClear => "/goal clear".to_owned(),
        SelfHostedSlashCommand::Compact { instructions: None } => "/compact".to_owned(),
        SelfHostedSlashCommand::Compact {
            instructions: Some(i),
        } => format!("/compact {i}"),
    };

    write_and_correlate_self_host(deps, session_id, &text, &text, wait_ms, cancel, |ev| {
        let payload = ev.envelope.get("payload")?.as_object()?;
        if is_peer_message_payload(payload) {
            return Some(Err(RcFailure::session_state(format!(
                "the worker passed {text} to its model as a peer's message rather than running it"
            ))));
        }
        match command {
            SelfHostedSlashCommand::GoalGet => {
                let (status, out) = extract_local_command_answer(payload, "goal", "")?;
                if let Err(msg) = status {
                    return Some(Err(RcFailure::upstream(msg)));
                }
                let parsed = parse_rc_goal_output(&out)?;
                Some(Ok(json!({
                    "goal": parsed.map(|g| g.to_json()),
                })))
            }
            SelfHostedSlashCommand::GoalSet(cond) => {
                let (status, _out) = extract_local_command_answer(payload, "goal", cond)?;
                if let Err(msg) = status {
                    return Some(Err(RcFailure::upstream(msg)));
                }
                Some(Ok(json!({
                    "condition": cond,
                    "superseded": Value::Null,
                })))
            }
            SelfHostedSlashCommand::GoalClear => {
                let (status, out) = extract_local_command_answer(payload, "goal", "clear")?;
                if let Err(msg) = status {
                    return Some(Err(RcFailure::upstream(msg)));
                }
                let cleared = out
                    .trim()
                    .strip_prefix("Goal cleared: ")
                    .map(|s| Value::String(s.to_owned()))
                    .unwrap_or(Value::Null);
                Some(Ok(json!({ "cleared": cleared })))
            }
            SelfHostedSlashCommand::Compact { instructions } => {
                if payload.get("type").and_then(Value::as_str) == Some("system")
                    && payload.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
                {
                    let meta = payload.get("compact_metadata")?.as_object()?;
                    if meta.get("trigger").and_then(Value::as_str) == Some("manual") {
                        let mut report = Map::new();
                        report.insert("trigger".to_owned(), Value::String("manual".to_owned()));
                        if let Some(pre) = meta.get("pre_tokens").and_then(Value::as_f64) {
                            report.insert("preTokens".to_owned(), Value::from(pre));
                        }
                        if let Some(post) = meta.get("post_tokens").and_then(Value::as_f64) {
                            report.insert("postTokens".to_owned(), Value::from(post));
                        }
                        return Some(Ok(Value::Object(report)));
                    }
                    return None;
                }
                let expected_args = instructions.unwrap_or("");
                if let Some((_status, out)) =
                    extract_local_command_answer(payload, "compact", expected_args)
                {
                    return Some(Err(RcFailure::session_state(format!(
                        "the worker did not compact the session: {out}"
                    ))));
                }
                None
            }
        }
    })
    .await
}

/// Sends a user turn and resolves once the worker echoes it as a human-originated row
/// (`runSelfHostedTurn`).
pub async fn run_self_hosted_turn(
    deps: &RcSelfHostCommandDeps,
    session_id: &str,
    text: &str,
    wait_ms: Option<u64>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Value, RcFailure> {
    write_and_correlate_self_host(deps, session_id, text, "turn", wait_ms, cancel, |ev| {
        let payload = ev.envelope.get("payload")?.as_object()?;
        if is_peer_message_payload(payload) {
            return Some(Err(RcFailure::session_state(
                "the worker passed the text on as a peer's message rather than a person's turn"
                    .to_owned(),
            )));
        }
        let uuid = rc_person_turn_of(ev, text)?;
        Some(Ok(json!({ "uuid": uuid })))
    })
    .await
}

// ===========================================================================
// 4. Unified Command Router with Per-Session Serialization (rcSessionCommands.ts)
// ===========================================================================

/// Compaction report returned by a supervised/launched session target.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalCompactReport {
    pub trigger: String,
    pub pre_tokens: Option<f64>,
    pub post_tokens: Option<f64>,
}

/// Handle to a local supervised or launched session control plugin (`RcSupervisedTarget`).
pub trait RcLocalCommandTarget: Send + Sync {
    fn version(&self) -> Option<&str>;
    fn read_transcript<'a>(&'a self) -> BoxFuture<'a, Result<String, String>>;
    fn run_goal<'a>(
        &'a self,
        args: &'a str,
        wait_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn compact<'a>(
        &'a self,
        instructions: Option<&'a str>,
        wait_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<LocalCompactReport, String>>;
    fn submit_turn<'a>(
        &'a self,
        text: &'a str,
        wait_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// Lookup result returned by `supervised_of` / `launched_of` resolvers.
pub enum LocalTargetLookup {
    Found(Arc<dyn RcLocalCommandTarget>),
    Refused(String),
}

/// Dependencies backing [`RcSessionCommands`].
pub struct RcSessionCommandDeps {
    pub supervised_of: RcLocalLookupFn,
    pub launched_of: RcLocalLookupFn,
    pub self_host_version_of: RcSessionStringResolver,
    pub is_observed: ObservedCheckFn,
    /// The door's own surface, absent while the self-hosted mode is off.
    pub self_host: Option<Arc<RcSelfHostCommandDeps>>,
}

enum ResolvedRoute {
    Local {
        route_name: &'static str,
        target: Arc<dyn RcLocalCommandTarget>,
        warnings: Option<Vec<String>>,
    },
    SelfHosted {
        warnings: Option<Vec<String>>,
        surface: Arc<RcSelfHostCommandDeps>,
    },
}

/// What a session's version lets the verbs do; `source` says why none has been reported, for a session that has reported none.
fn gate_warnings(
    session_id: &str,
    version: Option<&str>,
    source: &str,
) -> Result<Option<Vec<String>>, String> {
    match claude_code_version_gate(version) {
        ClaudeCodeVersionGate::Verified => Ok(None),
        ClaudeCodeVersionGate::UnverifiedPatch { warning } => Ok(Some(vec![warning])),
        ClaudeCodeVersionGate::Refused => {
            let gated = claude_code_versions_gated();
            Err(version.map_or_else(
                || format!(
                    "session {session_id} has not reported its Claude Code version ({source}), and goal, compaction and turn control runs only on {gated}"
                ),
                |version| format!(
                    "session {session_id} runs Claude Code {version}, and goal, compaction and turn control runs only on {gated}: the door will not act on a version of a minor it has not verified. Start the session on one of those versions"
                ),
            ))
        }
    }
}

/// Why no in-process control plugin reaches a session: the start of both refusals that name it.
fn no_plugin_reason(session_id: &str) -> String {
    format!(
        "no agent-shim launch's in-process control plugin records session {session_id}: it was started outside the launcher (with claude's own command, or agent-shim run --native), with --bare, on a Claude Code version the gate refuses, or its plugin has not yet recorded its transcript, which it does from the session's first hook event"
    )
}

/// The refusal for a session no route reaches.
fn unsupported_message(session_id: &str) -> String {
    format!(
        "{}, so the door has no in-process channel into it, and it is not on the door's own self-hosted surface. Over the real Remote Control service, Claude Code takes a message as a person's (running it when it is a slash command) only when a person's app wrote it and treats any other writer as a peer, whose message the model reads as another session's, and the door does not claim to be a person's app on a service it does not run. Start the session through agent-shim run on {} without --bare, or run it against the door's self-hosted surface.",
        no_plugin_reason(session_id),
        claude_code_versions_gated()
    )
}

/// Per-session serialized command router (`createRcSessionCommands` in `src/frontdoor/rcSessionCommands.ts`).
pub struct RcSessionCommands {
    deps: RcSessionCommandDeps,
    queues: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl RcSessionCommands {
    #[must_use]
    pub fn new(deps: RcSessionCommandDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            queues: Mutex::new(HashMap::new()),
        })
    }

    fn lock_for(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.queues.lock().expect("session command queues lock");
        Arc::clone(
            map.entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Resolves the route of each session and gates its version, asking the supervised and the launched lookups once each however many sessions there are, and the launched one only about the sessions no supervisor holds.
    async fn resolve_routes(
        &self,
        session_ids: &[String],
    ) -> HashMap<String, Result<ResolvedRoute, RcFailure>> {
        let mut routes = HashMap::new();
        let mut unclaimed: Vec<String> = session_ids.to_vec();
        for (route_name, unreported, lookup) in [
            (
                "supervised",
                "its supervisor's control plugin has not loaded",
                &self.deps.supervised_of,
            ),
            (
                "launched",
                "its launch's control plugin has not loaded",
                &self.deps.launched_of,
            ),
        ] {
            if unclaimed.is_empty() {
                break;
            }
            for (session_id, found) in lookup(unclaimed.clone()).await {
                let resolved = match found {
                    LocalTargetLookup::Found(target) => {
                        gate_warnings(&session_id, target.version(), unreported)
                            .map(|warnings| ResolvedRoute::Local {
                                route_name,
                                target,
                                warnings,
                            })
                            .map_err(RcFailure::session_state)
                    }
                    LocalTargetLookup::Refused(message) => Err(RcFailure::session_state(message)),
                };
                routes.insert(session_id, resolved);
            }
            unclaimed.retain(|session_id| !routes.contains_key(session_id));
        }
        for session_id in unclaimed {
            let resolved = self.resolve_unclaimed(&session_id);
            routes.insert(session_id, resolved);
        }
        routes
    }

    /// The route of a session no launch's control plugin holds: the door's own surface, when it is on, bound and the session's version passes the gate.
    fn resolve_unclaimed(&self, session_id: &str) -> Result<ResolvedRoute, RcFailure> {
        if !(self.deps.is_observed)(session_id) {
            // These verbs refuse in fewer words than the reads and writes do.
            return Err(RcFailure::not_observed(format!(
                "the front door has not observed Remote Control session {session_id}"
            )));
        }
        let Some(surface) = &self.deps.self_host else {
            return Err(RcFailure::session_state(unsupported_message(session_id)));
        };
        if let Some(why) = (surface.unavailable)() {
            return Err(RcFailure::session_state(format!(
                "{}, and the door's self-hosted surface cannot take a command: {why}",
                no_plugin_reason(session_id)
            )));
        }
        gate_warnings(
            session_id,
            (self.deps.self_host_version_of)(session_id).as_deref(),
            "its launch recorded none and no system/init from its worker has been observed on its stream; send it a prompt so it reports one",
        )
        .map(|warnings| ResolvedRoute::SelfHosted {
            warnings,
            surface: Arc::clone(surface),
        })
        .map_err(RcFailure::session_state)
    }

    async fn resolve_route(&self, session_id: &str) -> Result<ResolvedRoute, RcFailure> {
        self.resolve_routes(&[session_id.to_owned()])
            .await
            .remove(session_id)
            .expect("every session asked about is resolved")
    }

    /// Inspects which command route applies to each session without acquiring any per-session lock (`routesOf`).
    pub async fn routes_of(&self, session_ids: &[String]) -> HashMap<String, Value> {
        let described = |route: &str, warnings: Option<Vec<String>>| {
            let mut obj = Map::new();
            obj.insert("route".to_owned(), Value::String(route.to_owned()));
            if let Some(w) = warnings {
                obj.insert(
                    "warnings".to_owned(),
                    Value::Array(w.into_iter().map(Value::String).collect()),
                );
            }
            Value::Object(obj)
        };
        self.resolve_routes(session_ids)
            .await
            .into_iter()
            .map(|(session_id, resolved)| {
                let value = match resolved {
                    Ok(ResolvedRoute::Local {
                        route_name,
                        warnings,
                        ..
                    }) => described(route_name, warnings),
                    Ok(ResolvedRoute::SelfHosted { warnings, .. }) => {
                        described("self-hosted", warnings)
                    }
                    Err(failure) => json!({ "route": Value::Null, "refused": failure.message }),
                };
                (session_id, value)
            })
            .collect()
    }

    fn decorate_ok(
        session_id: &str,
        route_name: &str,
        warnings: Option<Vec<String>>,
        mut payload: Value,
    ) -> RcCommandResult {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("session".to_owned(), Value::String(session_id.to_owned()));
            obj.insert("route".to_owned(), Value::String(route_name.to_owned()));
            if let Some(w) = warnings
                && !w.is_empty()
            {
                obj.insert(
                    "warnings".to_owned(),
                    Value::Array(w.into_iter().map(Value::String).collect()),
                );
            }
        }
        RcCommandResult::Ok(payload)
    }

    pub async fn goal_get(&self, session_id: &str, wait_ms: Option<u64>) -> RcCommandResult {
        let q = self.lock_for(session_id);
        let _guard = q.lock().await;
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        match self.resolve_route(session_id).await {
            Ok(ResolvedRoute::Local {
                route_name,
                target,
                warnings,
            }) => match target.read_transcript().await {
                Ok(text) => {
                    let goal = active_goal_of_transcript(&text).map(|g| g.to_json());
                    Self::decorate_ok(session_id, route_name, warnings, json!({ "goal": goal }))
                }
                Err(err) => RcCommandResult::Err(RcFailure::session_state(err)),
            },
            Ok(ResolvedRoute::SelfHosted { warnings, surface }) => {
                match run_self_hosted_slash_command(
                    &surface,
                    session_id,
                    SelfHostedSlashCommand::GoalGet,
                    wait_ms,
                    &mut cancel,
                )
                .await
                {
                    Ok(report) => Self::decorate_ok(session_id, "self-hosted", warnings, report),
                    Err(err) => RcCommandResult::Err(err),
                }
            }
            Err(err) => RcCommandResult::Err(err),
        }
    }

    pub async fn goal_set(
        &self,
        session_id: &str,
        condition: &str,
        wait_ms: Option<u64>,
    ) -> RcCommandResult {
        let trimmed = condition.trim();
        if trimmed.is_empty() {
            return RcCommandResult::Err(RcFailure::invalid_input(
                "a goal set needs a non-empty condition",
            ));
        }
        if trimmed.contains('\r') || trimmed.contains('\n') {
            return RcCommandResult::Err(RcFailure::invalid_input("a goal condition is one line"));
        }
        if CLEAR_WORDS.contains(&trimmed.to_ascii_lowercase().as_str()) {
            return RcCommandResult::Err(RcFailure::invalid_input(format!(
                "{trimmed:?} is a goal-clear keyword; use goal.clear to clear a goal"
            )));
        }
        if utf16_len(trimmed) > RC_GOAL_CONDITION_MAX_CHARS {
            return RcCommandResult::Err(RcFailure::invalid_input(format!(
                "a goal condition is limited to {RC_GOAL_CONDITION_MAX_CHARS} characters"
            )));
        }

        let q = self.lock_for(session_id);
        let _guard = q.lock().await;
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        match self.resolve_route(session_id).await {
            Ok(ResolvedRoute::Local {
                route_name,
                target,
                warnings,
            }) => {
                let before = target
                    .read_transcript()
                    .await
                    .ok()
                    .and_then(|t| active_goal_of_transcript(&t))
                    .map(|g| Value::String(g.condition))
                    .unwrap_or(Value::Null);
                if let Err(err) = target.run_goal(trimmed, wait_ms).await {
                    return RcCommandResult::Err(RcFailure::upstream(err));
                }
                Self::decorate_ok(
                    session_id,
                    route_name,
                    warnings,
                    json!({ "condition": trimmed, "superseded": before }),
                )
            }
            Ok(ResolvedRoute::SelfHosted { warnings, surface }) => {
                match run_self_hosted_slash_command(
                    &surface,
                    session_id,
                    SelfHostedSlashCommand::GoalSet(trimmed),
                    wait_ms,
                    &mut cancel,
                )
                .await
                {
                    Ok(report) => Self::decorate_ok(session_id, "self-hosted", warnings, report),
                    Err(err) => RcCommandResult::Err(err),
                }
            }
            Err(err) => RcCommandResult::Err(err),
        }
    }

    pub async fn goal_clear(&self, session_id: &str, wait_ms: Option<u64>) -> RcCommandResult {
        let q = self.lock_for(session_id);
        let _guard = q.lock().await;
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        match self.resolve_route(session_id).await {
            Ok(ResolvedRoute::Local {
                route_name,
                target,
                warnings,
            }) => {
                let cleared = target
                    .read_transcript()
                    .await
                    .ok()
                    .and_then(|t| active_goal_of_transcript(&t))
                    .map(|g| Value::String(g.condition))
                    .unwrap_or(Value::Null);
                if let Err(err) = target.run_goal("clear", wait_ms).await {
                    return RcCommandResult::Err(RcFailure::upstream(err));
                }
                Self::decorate_ok(
                    session_id,
                    route_name,
                    warnings,
                    json!({ "cleared": cleared }),
                )
            }
            Ok(ResolvedRoute::SelfHosted { warnings, surface }) => {
                match run_self_hosted_slash_command(
                    &surface,
                    session_id,
                    SelfHostedSlashCommand::GoalClear,
                    wait_ms,
                    &mut cancel,
                )
                .await
                {
                    Ok(report) => Self::decorate_ok(session_id, "self-hosted", warnings, report),
                    Err(err) => RcCommandResult::Err(err),
                }
            }
            Err(err) => RcCommandResult::Err(err),
        }
    }

    pub async fn compact(
        &self,
        session_id: &str,
        instructions: Option<&str>,
        wait_ms: Option<u64>,
    ) -> RcCommandResult {
        let normalized_instr = match instructions {
            Some(raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    return RcCommandResult::Err(RcFailure::invalid_input(
                        "compaction instructions must not be blank",
                    ));
                }
                if utf16_len(t) > RC_COMPACT_INSTRUCTIONS_MAX_CHARS {
                    return RcCommandResult::Err(RcFailure::invalid_input(format!(
                        "compaction instructions are limited to {RC_COMPACT_INSTRUCTIONS_MAX_CHARS} UTF-16 code units"
                    )));
                }
                Some(t)
            }
            None => None,
        };

        let q = self.lock_for(session_id);
        let _guard = q.lock().await;
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        match self.resolve_route(session_id).await {
            Ok(ResolvedRoute::Local {
                route_name,
                target,
                warnings,
            }) => match target.compact(normalized_instr, wait_ms).await {
                Ok(rep) => {
                    let mut obj = Map::new();
                    obj.insert("trigger".to_owned(), Value::String(rep.trigger));
                    if let Some(pre) = rep.pre_tokens {
                        obj.insert("preTokens".to_owned(), Value::from(pre));
                    }
                    if let Some(post) = rep.post_tokens {
                        obj.insert("postTokens".to_owned(), Value::from(post));
                    }
                    Self::decorate_ok(session_id, route_name, warnings, Value::Object(obj))
                }
                Err(err) => RcCommandResult::Err(RcFailure::upstream(err)),
            },
            Ok(ResolvedRoute::SelfHosted { warnings, surface }) => {
                match run_self_hosted_slash_command(
                    &surface,
                    session_id,
                    SelfHostedSlashCommand::Compact {
                        instructions: normalized_instr,
                    },
                    wait_ms,
                    &mut cancel,
                )
                .await
                {
                    Ok(report) => Self::decorate_ok(session_id, "self-hosted", warnings, report),
                    Err(err) => RcCommandResult::Err(err),
                }
            }
            Err(err) => RcCommandResult::Err(err),
        }
    }

    pub async fn turn(
        &self,
        session_id: &str,
        text: &str,
        wait_ms: Option<u64>,
    ) -> RcCommandResult {
        if text.trim().is_empty() {
            return RcCommandResult::Err(RcFailure::invalid_input("turn text must not be empty"));
        }
        if text.trim_start().starts_with('/') {
            return RcCommandResult::Err(RcFailure::invalid_input(
                "a turn cannot start with '/': run slash commands through their dedicated goal/compact procedures",
            ));
        }
        if utf16_len(text) > RC_TURN_TEXT_MAX_CHARS {
            return RcCommandResult::Err(RcFailure::invalid_input(format!(
                "turn text is limited to {RC_TURN_TEXT_MAX_CHARS} UTF-16 code units"
            )));
        }

        let q = self.lock_for(session_id);
        let _guard = q.lock().await;
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        match self.resolve_route(session_id).await {
            Ok(ResolvedRoute::Local {
                route_name,
                target,
                warnings,
            }) => match target.submit_turn(text, wait_ms).await {
                Ok(uuid) => {
                    Self::decorate_ok(session_id, route_name, warnings, json!({ "uuid": uuid }))
                }
                Err(err) => RcCommandResult::Err(RcFailure::upstream(err)),
            },
            Ok(ResolvedRoute::SelfHosted { warnings, surface }) => {
                match run_self_hosted_turn(&surface, session_id, text, wait_ms, &mut cancel).await {
                    Ok(report) => Self::decorate_ok(session_id, "self-hosted", warnings, report),
                    Err(err) => RcCommandResult::Err(err),
                }
            }
            Err(err) => RcCommandResult::Err(err),
        }
    }
}

// ===========================================================================
// 5. Live RcRuntimePort Implementation Wiring Door State to Control Plane
// ===========================================================================

/// Production [`RcRuntimePort`] connecting [`RcSessionTracker`], [`RcEventDial`],
/// [`RcSessionRegistryReader`], [`RcLiveUsage`], and [`RcSessionCommands`] to the frontdoor's
/// oRPC/REST/OpenAPI control plane (`control_api`).
pub struct LiveRcRuntime {
    pub tracker: Arc<RcSessionTracker>,
    pub dial: Arc<dyn RcEventDial>,
    pub registry: Option<Arc<RcSessionRegistryReader>>,
    pub identity_name_of: RcSessionStringResolver,
    pub live_usage: Arc<RcLiveUsage>,
    pub commands: Arc<RcSessionCommands>,
}

impl RcRuntimePort for LiveRcRuntime {
    fn list(&self) -> Vec<Value> {
        self.tracker.list()
    }

    fn status_of(&self, session_id: Option<&str>) -> Vec<Value> {
        let base = self.tracker.status_of(session_id);
        match &self.registry {
            Some(reader) => {
                rc_status_with_registry(base, || reader.read(), |id| (self.identity_name_of)(id))
            }
            None => crate::rc_sessions::with_identity_names(base, |id| (self.identity_name_of)(id)),
        }
    }

    fn pending_of(&self, session_id: Option<&str>) -> Vec<Value> {
        self.tracker.pending_of(session_id)
    }

    fn inject<'a>(&'a self, session_id: &'a str, text: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            inject_rc_user_message(&*self.tracker, &*self.dial, session_id, text).await
        })
    }

    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        decision: RcAnswerDecision,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            crate::rc_writes::answer_rc_control_request(
                &*self.tracker,
                &*self.dial,
                session_id,
                request_id,
                &decision,
            )
            .await
        })
    }

    fn interrupt<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { interrupt_rc_session(&*self.tracker, &*self.dial, session_id).await })
    }

    fn set_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            set_rc_session_model(&*self.tracker, &*self.dial, session_id, model).await
        })
    }

    fn set_permission_mode<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            set_rc_session_permission_mode(&*self.tracker, &*self.dial, session_id, mode).await
        })
    }

    fn end_session<'a>(
        &'a self,
        session_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(
            async move { end_rc_session(&*self.tracker, &*self.dial, session_id, reason).await },
        )
    }

    fn get_usage<'a>(
        &'a self,
        session_id: &'a str,
        skip_behaviors: Option<bool>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            get_rc_session_usage(&*self.tracker, &*self.dial, session_id, skip_behaviors).await
        })
    }

    fn get_context_usage<'a>(
        &'a self,
        session_id: &'a str,
        detail: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            get_rc_session_context_usage(&*self.tracker, &*self.dial, session_id, detail).await
        })
    }

    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        options: RcReadFileOptions,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            read_rc_session_file(
                &*self.tracker,
                &*self.dial,
                session_id,
                path,
                Some(&options),
            )
            .await
        })
    }

    fn file_suggestions<'a>(
        &'a self,
        session_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            suggest_rc_session_files(&*self.tracker, &*self.dial, session_id, query).await
        })
    }

    fn keep_alive<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { send_rc_keep_alive(&*self.tracker, &*self.dial, session_id).await })
    }

    fn mcp_status<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(
            async move { get_rc_session_mcp_status(&*self.tracker, &*self.dial, session_id).await },
        )
    }

    fn mcp_reconnect<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            reconnect_rc_session_mcp_server(&*self.tracker, &*self.dial, session_id, server_name)
                .await
        })
    }

    fn mcp_authenticate<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        redirect_uri: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            authenticate_rc_session_mcp_server(
                &*self.tracker,
                &*self.dial,
                session_id,
                server_name,
                redirect_uri,
            )
            .await
        })
    }

    fn mcp_oauth_callback_url<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        callback_url: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            submit_rc_session_mcp_oauth_callback_url(
                &*self.tracker,
                &*self.dial,
                session_id,
                server_name,
                callback_url,
            )
            .await
        })
    }

    fn teleport<'a>(
        &'a self,
        session_id: &'a str,
        marker: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            teleport_rc_session(&*self.tracker, &*self.dial, session_id, marker).await
        })
    }

    fn archive<'a>(&'a self, session_id: &'a str, force: bool) -> BoxFuture<'a, RcLifecycleResult> {
        Box::pin(
            async move { archive_rc_session(&*self.tracker, &*self.dial, session_id, force).await },
        )
    }

    fn unarchive<'a>(
        &'a self,
        session_id: &'a str,
        force: bool,
    ) -> BoxFuture<'a, RcLifecycleResult> {
        Box::pin(async move {
            unarchive_rc_session(&*self.tracker, &*self.dial, session_id, force).await
        })
    }

    fn rename<'a>(&'a self, session_id: &'a str, title: &'a str) -> BoxFuture<'a, RcTitleResult> {
        Box::pin(async move {
            set_rc_session_title(&*self.tracker, &*self.dial, session_id, title).await
        })
    }

    fn goal_get<'a>(
        &'a self,
        session_id: &'a str,
        options: crate::control_api::RcSessionCommandOptions,
    ) -> Pin<Box<dyn Future<Output = RcCommandResult> + Send + 'a>> {
        Box::pin(async move { self.commands.goal_get(session_id, options.wait_ms).await })
    }

    fn goal_set<'a>(
        &'a self,
        session_id: &'a str,
        condition: &'a str,
        options: crate::control_api::RcSessionCommandOptions,
    ) -> Pin<Box<dyn Future<Output = RcCommandResult> + Send + 'a>> {
        Box::pin(async move {
            self.commands
                .goal_set(session_id, condition, options.wait_ms)
                .await
        })
    }

    fn goal_clear<'a>(
        &'a self,
        session_id: &'a str,
        options: crate::control_api::RcSessionCommandOptions,
    ) -> Pin<Box<dyn Future<Output = RcCommandResult> + Send + 'a>> {
        Box::pin(async move { self.commands.goal_clear(session_id, options.wait_ms).await })
    }

    fn compact<'a>(
        &'a self,
        session_id: &'a str,
        instructions: Option<&'a str>,
        options: crate::control_api::RcSessionCommandOptions,
    ) -> Pin<Box<dyn Future<Output = RcCommandResult> + Send + 'a>> {
        Box::pin(async move {
            self.commands
                .compact(session_id, instructions, options.wait_ms)
                .await
        })
    }

    fn turn<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        options: crate::control_api::RcSessionCommandOptions,
    ) -> Pin<Box<dyn Future<Output = RcCommandResult> + Send + 'a>> {
        Box::pin(async move { self.commands.turn(session_id, text, options.wait_ms).await })
    }

    fn routes_of<'a>(&'a self, session_ids: &'a [String]) -> BoxFuture<'a, HashMap<String, Value>> {
        Box::pin(async move { self.commands.routes_of(session_ids).await })
    }

    fn server_state_of<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            read_rc_server_state(&*self.tracker, &*self.dial, session_id)
                .await
                .to_json()
        })
    }

    fn live_rate_limits(&self, session_id: Option<&str>) -> Vec<Value> {
        self.live_usage.live_of(session_id)
    }

    fn latest_rate_limit(&self) -> Option<Value> {
        self.live_usage.latest_of()
    }

    fn live_tasks(&self) -> Vec<LiveTask> {
        self.tracker.live_tasks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rc_writes::RcSessionLifecycleAction;
    use agent_shim_core::version_discovery::RC_SESSION_COMMAND_VERIFIED_VERSIONS;

    #[test]
    fn goal_parsers_handle_transcript_attachments_and_slash_text() {
        let lines = [
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"attachment","attachment":{"type":"goal_status","met":false,"condition":"tests pass","iterations":2,"lastCheck":"failing"}}"#,
        ];
        assert_eq!(
            active_goal_of_transcript(&lines.join("\n")),
            Some(TranscriptGoal {
                condition: "tests pass".to_owned(),
                iterations: 2,
                last_check: Some("failing".to_owned()),
            })
        );
        let cleared = format!(
            "{}\n{}",
            lines.join("\n"),
            r#"{"type":"attachment","attachment":{"type":"goal_status","met":true}}"#
        );
        assert_eq!(active_goal_of_transcript(&cleared), None);

        assert_eq!(
            parse_rc_goal_output("No goal set. Usage: `/goal <condition>`"),
            Some(None)
        );
        assert_eq!(
            parse_rc_goal_output(
                "Goal active: the file (done.txt)\nexists (3 turns)\nLast check: still missing"
            ),
            Some(Some(TranscriptGoal {
                condition: "the file (done.txt)\nexists".to_owned(),
                iterations: 3,
                last_check: Some("still missing".to_owned()),
            }))
        );
        assert_eq!(parse_rc_goal_output("anything else"), None);
    }

    #[tokio::test]
    async fn self_host_loopback_guard_and_command_correlation() {
        let sid = "cse_00000000-0000-4000-8000-000000000020";
        let fanout = RcEventFanout::new();

        // Non-loopback host ("localhost" / remote host) is refused without dialing.
        let non_loopback = RcSelfHostEventDial::new(
            Arc::new(|| Some(RcDialTarget::new("localhost", 47_592, true))),
            Arc::new(|_| unreachable!("must not build dial for non-loopback host")),
            None,
        );
        let tracker = RcSessionTracker::new(Default::default());
        let obs = tracker
            .observe_exchange(&crate::rc_sessions::ObservedRcExchangeInput {
                method: "POST".to_owned(),
                url: "/v1/code/sessions".to_owned(),
                headers: BTreeMap::from([(
                    "authorization".to_owned(),
                    "Bearer sk-ant-oat-1".to_owned(),
                )]),
                identity: None,
            })
            .unwrap();
        obs.on_response(200, &BTreeMap::new());
        obs.on_body_chunk(json!({"session": {"id": sid}}).to_string().as_bytes());
        obs.on_end();

        let verified = RC_SESSION_COMMAND_VERIFIED_VERSIONS[0].to_owned();
        let bad_cmds = RcSessionCommands::new(RcSessionCommandDeps {
            supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            self_host_version_of: Arc::new(move |_| Some(verified.clone())),
            is_observed: Arc::new(|_| true),
            self_host: Some(Arc::new(RcSelfHostCommandDeps {
                unavailable: Arc::new(|| None),
                fanout: fanout.clone(),
                state: Arc::clone(&tracker) as Arc<dyn RcWriteStatePort>,
                dial: Arc::new(non_loopback),
                default_wait_ms: 200,
            })),
        });
        let err = match bad_cmds.goal_clear(sid, None).await {
            RcCommandResult::Err(e) => e,
            RcCommandResult::Ok(_) => panic!("expected loopback refusal"),
        };
        assert!(err.message.contains("which is not this machine"));

        // Loopback dial succeeds and stamps web_claude_ai while correlating worker reply.
        struct LoopbackMockDial {
            fanout: RcEventFanout,
            sid: String,
            seen_platform: Mutex<Vec<Option<String>>>,
        }
        impl RcEventDial for LoopbackMockDial {
            fn write_events<'a>(
                &'a self,
                _s: &'a str,
                headers: &'a BTreeMap<String, String>,
                body: &'a str,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                Box::pin(async move {
                    self.seen_platform
                        .lock()
                        .unwrap()
                        .push(headers.get("anthropic-client-platform").cloned());
                    let parsed: Value = serde_json::from_str(body).unwrap();
                    let content = parsed["events"][0]["payload"]["message"]["content"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let f = self.fanout.clone();
                    let sid = self.sid.clone();
                    tokio::spawn(async move {
                        if content == "/goal tests pass" {
                            f.publish(&RcStreamEvent {
                                session: sid,
                                envelope: json!({
                                    "event_type": "assistant",
                                    "sequence_num": 41,
                                    "source": "worker",
                                    "payload": {
                                        "type": "assistant",
                                        "message": { "role": "assistant", "content": [{ "type": "text", "text": "Goal set: tests pass" }] },
                                        "local_command_run": { "command": "goal", "args": "tests pass" }
                                    }
                                }),
                            });
                        }
                    });
                    Ok(RcDialAnswer {
                        status: 200,
                        body: r#"{"results":[{"sequence_num":"40"}]}"#.to_owned(),
                    })
                })
            }
            fn write_teleport_events<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _b: &'a str,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn read_session<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn post_session_lifecycle<'a>(
                &'a self,
                _s: &'a str,
                _a: RcSessionLifecycleAction,
                _h: &'a BTreeMap<String, String>,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
            fn put_session_title<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _b: &'a str,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                unreachable!()
            }
        }

        let mock_dial = Arc::new(LoopbackMockDial {
            fanout: fanout.clone(),
            sid: sid.to_owned(),
            seen_platform: Mutex::new(Vec::new()),
        });
        let mock_cb = Arc::clone(&mock_dial);
        let loopback_dial = Arc::new(RcSelfHostEventDial::new(
            Arc::new(|| Some(RcDialTarget::new("127.0.0.1", 47_592, true))),
            Arc::new(move |_| Arc::clone(&mock_cb) as Arc<dyn RcEventDial>),
            None,
        ));
        let verified2 = RC_SESSION_COMMAND_VERIFIED_VERSIONS[0].to_owned();
        let cmds = RcSessionCommands::new(RcSessionCommandDeps {
            supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            self_host_version_of: Arc::new(move |_| Some(verified2.clone())),
            is_observed: Arc::new(|_| true),
            self_host: Some(Arc::new(RcSelfHostCommandDeps {
                unavailable: Arc::new(|| None),
                fanout,
                state: Arc::clone(&tracker) as Arc<dyn RcWriteStatePort>,
                dial: loopback_dial,
                default_wait_ms: 500,
            })),
        });

        let ok = cmds.goal_set(sid, "tests pass", None).await;
        assert_eq!(
            ok,
            RcCommandResult::Ok(json!({
                "session": sid,
                "route": "self-hosted",
                "condition": "tests pass",
                "superseded": Value::Null,
            }))
        );
        assert_eq!(
            *mock_dial.seen_platform.lock().unwrap(),
            vec![Some("web_claude_ai".to_owned())]
        );

        // A session nobody routes is refused without the longer account the reads give.
        let unobserved = RcSessionCommands::new(RcSessionCommandDeps {
            supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
            self_host_version_of: Arc::new(|_| None),
            is_observed: Arc::new(|_| false),
            self_host: Some(Arc::new(RcSelfHostCommandDeps {
                unavailable: Arc::new(|| None),
                fanout: RcEventFanout::new(),
                state: Arc::clone(&tracker) as Arc<dyn RcWriteStatePort>,
                dial: Arc::clone(&mock_dial) as Arc<dyn RcEventDial>,
                default_wait_ms: 1,
            })),
        });
        assert!(matches!(
            unobserved.goal_get("cse_absent", None).await,
            RcCommandResult::Err(e) if e.message == "the front door has not observed Remote Control session cse_absent"
        ));

        // An observed session with the self-hosted mode off, or with its surface unbound, is refused and nothing is written.
        let observed = |self_host| {
            RcSessionCommands::new(RcSessionCommandDeps {
                supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
                launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
                self_host_version_of: Arc::new(|_| None),
                is_observed: Arc::new(|_| true),
                self_host,
            })
        };
        let off = match observed(None).goal_get(sid, None).await {
            RcCommandResult::Err(e) => e.message,
            RcCommandResult::Ok(report) => panic!("routed with the mode off: {report}"),
        };
        assert_eq!(off, unsupported_message(sid));
        assert!(off.starts_with(&format!(
            "no agent-shim launch's in-process control plugin records session {sid}: "
        )));
        let unbound = observed(Some(Arc::new(RcSelfHostCommandDeps {
            unavailable: Arc::new(|| Some(self_host_surface_unbound_reason(Some("47472")))),
            fanout: RcEventFanout::new(),
            state: Arc::clone(&tracker) as Arc<dyn RcWriteStatePort>,
            dial: Arc::clone(&mock_dial) as Arc<dyn RcEventDial>,
            default_wait_ms: 1,
        })));
        assert!(matches!(
            unbound.goal_get(sid, None).await,
            RcCommandResult::Err(e) if e.message == format!(
                "{}, and the door's self-hosted surface cannot take a command: the door's transparent surface on port 47472 is not bound: its listener has not started yet or could not bind the port (the door's log says which)",
                no_plugin_reason(sid)
            )
        ));
        assert_eq!(
            self_host_surface_unbound_reason(None),
            "AGENT_SHIM_TRANSPARENT_SURFACE is not set, so the door has no surface of its own to write to"
        );
        assert_eq!(
            self_host_surface_unbound_reason(Some("x")),
            "AGENT_SHIM_TRANSPARENT_SURFACE is \"x\", which is not a port, so the door has no surface of its own to write to"
        );

        // Clear-keyword refusal + turn leading slash refusal.
        assert!(matches!(
            cmds.goal_set(sid, "Stop", None).await,
            RcCommandResult::Err(e) if e.refusal == Some(crate::control_api::RcRefusalKind::InvalidInput)
        ));
        assert!(matches!(
            cmds.turn(sid, " /goal x", None).await,
            RcCommandResult::Err(e) if e.refusal == Some(crate::control_api::RcRefusalKind::InvalidInput)
        ));
    }
}
