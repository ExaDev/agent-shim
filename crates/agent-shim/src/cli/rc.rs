//! CLI handler for `agent-shim frontdoor rc`: the flag refusals, the door's two client surfaces and the lines each answer prints.

use std::collections::BTreeMap;
use std::sync::Arc;

use agent_shim_core::config_store::format_json_pretty;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::numbers::{js_number_string, json_number};
use agent_shim_door::door_client::{
    DoorClient, DoorSseEvent, FrontDoorClientError, read_front_door_control_material,
};
use agent_shim_door::events::RcStreamEvent;
use agent_shim_door::rc_self_host::{
    RcSelfHostMintDeps, default_random_token, mint_rc_self_host_credential,
};
use agent_shim_door::rc_sessions::{
    RC_PENDING_PER_SESSION_MAX, RC_PENDING_SUMMARY_EXCERPT_CHARS, rc_excerpt, rc_rate_limit_info_of,
};
use agent_shim_door::rc_writes::{RC_CONTEXT_USAGE_DETAILS, RC_PERMISSION_MODES};
use agent_shim_door::state::RealDoorFs;
use agent_shim_net::http_server::random_uuid_v4;
use http::{Method, StatusCode};
use serde_json::{Map, Value, json};
use tokio::runtime::Runtime;

use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};

const RC_READ_FILE_ENCODINGS: [&str; 2] = ["utf-8", "base64"];
const RC_SESSION_COMMAND_MAX_WAIT_MS: u64 = 2_147_483_647;
const PERCENT_SCALE: f64 = 100.0;
const MS_PER_SECOND: f64 = 1000.0;

fn failure(message: impl Into<String>) -> CliError {
    CliError::Failure(message.into())
}

/// A refusal of a client call in the words agent-shim 18's thrown error carries, which leaves out the procedure's error code.
fn client_failure(error: FrontDoorClientError) -> CliError {
    match error {
        FrontDoorClientError::Rpc { message, .. } => failure(message),
        FrontDoorClientError::Transport(_) => failure("fetch failed"),
        other => failure(other.to_string()),
    }
}

/// A stream that broke off after it began, which agent-shim 18's HTTP client calls `terminated`.
fn stream_failure(error: FrontDoorClientError) -> CliError {
    match error {
        FrontDoorClientError::Transport(_) => failure("terminated"),
        other => client_failure(other),
    }
}

/// The serving door's client and the runtime its connections live on.
struct Door {
    client: DoorClient,
    runtime: Runtime,
}

impl Door {
    fn open(ctx: &CliContext<'_>, purpose: &str) -> Result<Self, CliError> {
        let material = read_front_door_control_material(&RealDoorFs, &ctx.paths, purpose)
            .map_err(client_failure)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        Ok(Self {
            client: DoorClient::new(material.port, material.ca, material.token),
            runtime,
        })
    }

    /// The bespoke control client the older verbs speak.
    fn control(ctx: &CliContext<'_>) -> Result<Self, CliError> {
        Self::open(ctx, "its control listener")
    }

    /// The typed API's client.
    fn api(ctx: &CliContext<'_>) -> Result<Self, CliError> {
        Self::open(ctx, "its typed API")
    }

    fn call(&self, procedure: &str, input: Map<String, Value>) -> Result<Value, CliError> {
        self.runtime
            .block_on(self.client.call_rpc(procedure, Some(&Value::Object(input))))
            .map_err(client_failure)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<(StatusCode, String), String> {
        self.runtime
            .block_on(self.client.call_rc_control_text(method, path, body))
            .map_err(|error| error.to_string())
    }
}

/// The error message a control answer carried, else the whole body.
fn control_error_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|parsed| parsed.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| body.to_owned())
}

fn is_text(value: Option<&Value>) -> bool {
    value.is_some_and(Value::is_string)
}

fn is_number(value: Option<&Value>) -> bool {
    value.is_some_and(Value::is_number)
}

fn optional(object: &Map<String, Value>, key: &str, holds: impl Fn(&Value) -> bool) -> bool {
    object.get(key).is_none_or(holds)
}

fn is_session_summary(value: &Value) -> bool {
    is_text(value.get("id"))
        && is_number(value.get("createdAt"))
        && is_number(value.get("lastSeenAt"))
}

/// Whether `object` holds no key outside `known`, which a strict schema refuses.
fn only_keys(object: &Map<String, Value>, known: &[&str]) -> bool {
    object.keys().all(|key| known.contains(&key.as_str()))
}

fn is_question_option(value: &Value) -> bool {
    value.as_object().is_some_and(|option| {
        only_keys(option, &["label", "description"])
            && is_text(option.get("label"))
            && optional(option, "description", Value::is_string)
    })
}

fn is_question(value: &Value) -> bool {
    value.as_object().is_some_and(|question| {
        only_keys(question, &["question", "header", "multiSelect", "options"])
            && is_text(question.get("question"))
            && optional(question, "header", Value::is_string)
            && question.get("multiSelect").is_some_and(Value::is_boolean)
            && question
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|options| options.iter().all(is_question_option))
    })
}

fn is_pending_request(value: &Value) -> bool {
    let known = [
        "sessionId",
        "requestId",
        "type",
        "summary",
        "questions",
        "oversized",
        "unanswerable",
        "observedAt",
    ];
    value.as_object().is_some_and(|pending| {
        only_keys(pending, &known)
            && ["sessionId", "requestId", "type", "summary"]
                .iter()
                .all(|key| is_text(pending.get(*key)))
            && optional(pending, "questions", |questions| {
                questions
                    .as_array()
                    .is_some_and(|questions| questions.iter().all(is_question))
            })
            && optional(pending, "oversized", |flag| flag == &Value::Bool(true))
            && optional(pending, "unanswerable", Value::is_string)
            && is_number(pending.get("observedAt"))
    })
}

fn is_session_status(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let fact = |key: &str, holds: fn(&Value) -> bool| {
        optional(object, key, |fact| {
            fact.get("value").is_some_and(holds) && is_number(fact.get("observedAt"))
        })
    };
    is_session_summary(value)
        && object
            .get("pending")
            .and_then(Value::as_array)
            .is_some_and(|pending| pending.iter().all(is_pending_request))
        && fact("workerState", Value::is_string)
        && fact("workerIdleSeconds", Value::is_number)
        && optional(object, "pendingDropped", Value::is_number)
        && ["identity", "model", "name", "cwd"]
            .iter()
            .all(|key| optional(object, key, Value::is_string))
        && optional(object, "pid", Value::is_number)
}

/// Reads one of the control surface's lists: every entry of the answer's `field` has to be what `holds` accepts.
fn read_list(
    door: &Door,
    path: &str,
    what: &str,
    field: &str,
    name: &str,
    holds: fn(&Value) -> bool,
) -> Result<Vec<Value>, CliError> {
    let (status, body) = door.request(Method::GET, path, None).map_err(|error| {
        failure(format!(
            "{what}: could not reach the front door's control listener: {error}"
        ))
    })?;
    if status != StatusCode::OK {
        return Err(failure(format!(
            "{what} failed (HTTP {}): {}",
            status.as_u16(),
            control_error_of(&body)
        )));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|_| failure(format!("{what}: the door's answer was not JSON: {body}")))?;
    parsed
        .get(field)
        .and_then(Value::as_array)
        .filter(|entries| entries.iter().all(holds))
        .cloned()
        .ok_or_else(|| {
            failure(format!(
                "{what}: the door's answer named no {name} list: {body}"
            ))
        })
}

/// `text` as `encodeURIComponent` writes it.
fn encode_uri_component(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn session_query(session: Option<&str>) -> String {
    session.map_or_else(String::new, |id| {
        format!("?session={}", encode_uri_component(id))
    })
}

/// A field as a template literal writes it.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => js_number_string(number.as_f64().unwrap_or(f64::NAN)),
        Some(other) => other.to_string(),
    }
}

fn field(value: &Value, key: &str) -> String {
    text_of(value.get(key))
}

/// A string as `JSON.stringify` writes it.
fn quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// An epoch time in milliseconds as `Date.toISOString` writes it.
fn instant(value: Option<&Value>, scale: f64) -> Result<String, CliError> {
    value
        .and_then(Value::as_f64)
        .and_then(|ms| iso_of(ms * scale))
        .ok_or_else(|| failure("Invalid time value"))
}

/// What `frontdoor rc list` prints of the sessions the door observed.
///
/// # Errors
///
/// Returns an error when a session names a time no date has.
pub fn lines_of_session_list(sessions: &[Value]) -> Result<Vec<String>, CliError> {
    if sessions.is_empty() {
        return Ok(vec!["no Remote Control sessions observed".to_owned()]);
    }
    sessions
        .iter()
        .map(|session| {
            Ok(format!(
                "{}  created {}  last seen {}",
                field(session, "id"),
                instant(session.get("createdAt"), 1.0)?,
                instant(session.get("lastSeenAt"), 1.0)?
            ))
        })
        .collect()
}

fn server_state_words(state: &Value) -> String {
    if state.get("kind").and_then(Value::as_str) == Some("unknown") {
        return format!("unknown ({})", field(state, "reason"));
    }
    [
        ("status", ""),
        ("workerStatus", "worker "),
        ("connectionStatus", "connection "),
    ]
    .iter()
    .filter(|(key, _)| state.get(*key).is_some())
    .map(|(key, prefix)| format!("{prefix}{}", field(state, key)))
    .collect::<Vec<_>>()
    .join(", ")
}

/// What `frontdoor rc pending` prints of the requests waiting on an answer.
///
/// # Errors
///
/// Returns an error when a request names a time no date has.
pub fn lines_of_pending(pending: &[Value]) -> Result<Vec<String>, CliError> {
    if pending.is_empty() {
        return Ok(vec!["no pending control requests observed".to_owned()]);
    }
    let mut lines = Vec::new();
    for request in pending {
        let observed = format!("observed {}", instant(request.get("observedAt"), 1.0)?);
        let session = field(request, "sessionId");
        let id = field(request, "requestId");
        let Some(questions) = request.get("questions").and_then(Value::as_array) else {
            let mark = match request.get("unanswerable").and_then(Value::as_str) {
                Some(reason) => format!(
                    "  [a question the door cannot answer: {reason}; answer it in the session]"
                ),
                None if request.get("oversized") == Some(&Value::Bool(true)) => {
                    "  [oversized: only this summary is held; answer it in the session]".to_owned()
                }
                None => String::new(),
            };
            let summary = field(request, "summary");
            let summary = if summary.is_empty() {
                summary
            } else {
                format!("  {summary}")
            };
            lines.push(format!(
                "{session}  {id}  {}{summary}  {observed}{mark}",
                field(request, "type")
            ));
            continue;
        };
        lines.push(format!("{session}  {id}  question  {observed}"));
        for (number, question) in (1..).zip(questions) {
            let header = question.get("header").map_or_else(String::new, |header| {
                format!("[{}] ", text_of(Some(header)))
            });
            let choose = if question.get("multiSelect") == Some(&Value::Bool(true)) {
                "  (choose one or more)"
            } else {
                "  (choose one)"
            };
            lines.push(format!(
                "  {number}. {header}{}{choose}",
                field(question, "question")
            ));
            let options = question.get("options").and_then(Value::as_array);
            for (option_number, option) in (1..).zip(options.into_iter().flatten()) {
                let description = option
                    .get("description")
                    .map_or_else(String::new, |text| format!(": {}", text_of(Some(text))));
                lines.push(format!(
                    "     {option_number}) {}{description}",
                    field(option, "label")
                ));
            }
        }
    }
    Ok(lines)
}

/// What `frontdoor rc status` prints of each session.
///
/// # Errors
///
/// Returns an error when a status names a time no date has.
pub fn lines_of_statuses(statuses: &[Value]) -> Result<Vec<String>, CliError> {
    if statuses.is_empty() {
        return Ok(vec!["no Remote Control sessions observed".to_owned()]);
    }
    let mut lines = Vec::new();
    for status in statuses {
        lines.push(format!(
            "{}  created {}  last seen {}",
            field(status, "id"),
            instant(status.get("createdAt"), 1.0)?,
            instant(status.get("lastSeenAt"), 1.0)?
        ));
        let identification: Vec<String> = [
            ("name", true),
            ("identity", false),
            ("model", false),
            ("pid", false),
            ("cwd", true),
        ]
        .iter()
        .filter_map(|(key, quote)| {
            let value = text_of(Some(status.get(*key)?));
            let value = if *quote { quoted(&value) } else { value };
            Some(format!("{key} {value}"))
        })
        .collect();
        if !identification.is_empty() {
            lines.push(format!("  session: {}", identification.join("  ")));
        }
        let state = status.get("workerState");
        let idle = status.get("workerIdleSeconds");
        let worker = if state.is_none() && idle.is_none() {
            "not observed".to_owned()
        } else {
            let state = match state {
                None => "state unknown".to_owned(),
                Some(state) => format!(
                    "state {} since {}",
                    field(state, "value"),
                    instant(state.get("observedAt"), 1.0)?
                ),
            };
            let idle = match idle {
                None => "idle unknown".to_owned(),
                Some(idle) => format!(
                    "idle {} s as of {}",
                    field(idle, "value"),
                    instant(idle.get("observedAt"), 1.0)?
                ),
            };
            format!("{state}, {idle}")
        };
        lines.push(format!("  worker: {worker}"));
        lines.push(format!(
            "  server: {}",
            server_state_words(status.get("serverState").unwrap_or(&Value::Null))
        ));
        let route = status.get("route").unwrap_or(&Value::Null);
        match route.get("route").filter(|name| !name.is_null()) {
            None => lines.push(format!(
                "  goal, compaction and turn verbs: refused: {}",
                field(route, "refused")
            )),
            Some(name) => {
                lines.push(format!(
                    "  goal, compaction and turn verbs: {} route",
                    text_of(Some(name))
                ));
                let warnings = route.get("warnings").and_then(Value::as_array);
                for warning in warnings.into_iter().flatten() {
                    lines.push(format!("  warning: {}", text_of(Some(warning))));
                }
            }
        }
        let pending = status.get("pending").and_then(Value::as_array);
        match pending.filter(|pending| !pending.is_empty()) {
            None => lines.push("  pending: none".to_owned()),
            Some(pending) => {
                lines.push("  pending:".to_owned());
                for request in pending {
                    let listed = lines_of_pending(std::slice::from_ref(request))?;
                    lines.extend(listed.into_iter().map(|line| format!("    {line}")));
                }
            }
        }
        if let Some(dropped) = status.get("pendingDropped") {
            lines.push(format!(
                "  pending dropped: {} request(s) not listed (the per-session cap, or an id the protocol does not mint)",
                text_of(Some(dropped))
            ));
        }
    }
    Ok(lines)
}

/// One selection per `--choose` or `--other` value, listed by question in question order (`parseRcChoiceFlags`).
///
/// # Errors
///
/// Returns what is wrong with a value that names no question or selection, or the first question left without one.
pub fn parse_choice_flags(choose: &[String], other: &[String]) -> Result<Value, String> {
    // Keyed by the bits of the question's number: every one is positive, so their order is the numbers' order.
    let mut by_question: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let entries = choose
        .iter()
        .map(|value| ("--choose", value))
        .chain(other.iter().map(|value| ("--other", value)));
    for (flag, value) in entries {
        let (question_text, selection) = value.split_once(':').unwrap_or(("", ""));
        let digits =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        let question = question_text.parse::<f64>().unwrap_or(0.0);
        if !digits(question_text) || question < 1.0 || selection.is_empty() {
            let kind = if flag == "--choose" {
                "option label or number"
            } else {
                "text"
            };
            return Err(format!(
                "{flag} {} must be <question number>:<{kind}>, with questions numbered from 1 as `frontdoor rc pending` lists them",
                quoted(value)
            ));
        }
        let selection = if flag == "--other" {
            json!({ "text": selection })
        } else if digits(selection) {
            json_number(selection.parse::<f64>().unwrap_or(f64::INFINITY))
        } else {
            Value::String(selection.to_owned())
        };
        by_question
            .entry(question.to_bits())
            .or_default()
            .push(selection);
    }
    let highest = by_question
        .keys()
        .next_back()
        .copied()
        .map_or(0.0, f64::from_bits);
    let mut choices = Vec::new();
    let mut question = 1.0_f64;
    while question <= highest {
        let Some(selections) = by_question.remove(&question.to_bits()) else {
            return Err(format!(
                "question {} has no --choose or --other, but question {} does: answer every question",
                js_number_string(question),
                js_number_string(highest)
            ));
        };
        choices.push(Value::Array(selections));
        question += 1.0;
    }
    Ok(Value::Array(choices))
}

/// The sequence numbers and request id a control write's answer named.
struct Written {
    sequence_nums: Vec<Value>,
    request: Option<String>,
}

impl Written {
    fn numbers(&self) -> String {
        self.sequence_nums
            .iter()
            .map(|number| text_of(Some(number)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Posts one control write; `doing` leads the refusal of a status other than 200.
fn write(
    door: &Door,
    path: &str,
    body: &Map<String, Value>,
    doing: &str,
) -> Result<Written, CliError> {
    let body = Value::Object(body.clone()).to_string();
    let (status, answer) = door
        .request(Method::POST, path, Some(body))
        .map_err(|error| {
            failure(format!(
                "could not reach the front door's control listener: {error}"
            ))
        })?;
    if status != StatusCode::OK {
        return Err(failure(format!(
            "{doing} failed (HTTP {}): {}",
            status.as_u16(),
            control_error_of(&answer)
        )));
    }
    let parsed = serde_json::from_str::<Value>(&answer).ok();
    let sequence_nums = parsed
        .as_ref()
        .and_then(|parsed| parsed.get("sequenceNums")?.as_array())
        .filter(|numbers| numbers.iter().all(Value::is_number))
        .cloned()
        .ok_or_else(|| {
            failure(format!(
                "the door accepted the event but its answer named no sequence numbers: {answer}"
            ))
        })?;
    let request = parsed
        .as_ref()
        .and_then(|parsed| parsed.get("request")?.as_str())
        .filter(|request| !request.is_empty())
        .map(str::to_owned);
    Ok(Written {
        sequence_nums,
        request,
    })
}

fn object(entries: &[(&str, Option<Value>)]) -> Map<String, Value> {
    entries
        .iter()
        .filter_map(|(key, value)| Some(((*key).to_owned(), value.clone()?)))
        .collect()
}

fn text_value(text: &str) -> Option<Value> {
    Some(Value::String(text.to_owned()))
}

fn print_lines(ctx: &mut CliContext<'_>, lines: &[String]) {
    for line in lines {
        ctx.io.out_line(line);
    }
}

fn required<'a>(parsed: &'a Parsed, name: &str) -> &'a str {
    // The parser has already refused a command line that leaves a required option out.
    parsed.str_opt(name).unwrap_or_default()
}

/// The control verbs that post one event and report what the service filed (`reportControlWrite`).
fn control_write(verb: &str, parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let session = required(parsed, "session");
    let mut body = object(&[("session", text_value(session))]);
    let mut extra = Map::new();
    let option = |name: &str| {
        parsed
            .str_opt(name)
            .map(|value| Value::String(value.to_owned()))
    };
    let set = |body: &mut Map<String, Value>, key: &str, value: Option<Value>| {
        if let Some(value) = value {
            body.insert(key.to_owned(), value);
        }
    };
    let (path, what, doing) = match verb {
        "interrupt" => (
            "/interrupt",
            "interrupted".to_owned(),
            format!("interrupting {session}"),
        ),
        "set-model" => {
            let model = required(parsed, "model");
            set(&mut body, "model", text_value(model));
            set(&mut extra, "model", text_value(model));
            (
                "/set-model",
                format!("set model {model}"),
                format!("setting the model on {session}"),
            )
        }
        "set-permission-mode" => {
            let mode = required(parsed, "mode");
            if !RC_PERMISSION_MODES.contains(&mode) {
                return Err(CliError::Usage(format!(
                    "--mode must be one of the SDK's own permission modes ({}), not \"{mode}\"",
                    RC_PERMISSION_MODES.join(", ")
                )));
            }
            set(&mut body, "mode", text_value(mode));
            set(&mut extra, "mode", text_value(mode));
            (
                "/set-permission-mode",
                format!("set permission mode {mode}"),
                format!("setting the permission mode on {session}"),
            )
        }
        "end-session" => {
            set(&mut body, "reason", option("reason"));
            (
                "/end-session",
                "ended".to_owned(),
                format!("ending {session}"),
            )
        }
        "get-usage" => {
            set(
                &mut body,
                "skipBehaviors",
                parsed.flag("skipBehaviors").then_some(Value::Bool(true)),
            );
            (
                "/get-usage",
                "requested usage".to_owned(),
                format!("requesting the usage of {session}"),
            )
        }
        "get-context-usage" => {
            if let Some(detail) = parsed.str_opt("detail")
                && !RC_CONTEXT_USAGE_DETAILS.contains(&detail)
            {
                return Err(CliError::Usage(format!(
                    "--detail must be one of the SDK's own context-usage levels ({}), not \"{detail}\"",
                    RC_CONTEXT_USAGE_DETAILS.join(", ")
                )));
            }
            set(&mut body, "detail", option("detail"));
            (
                "/get-context-usage",
                "requested context usage".to_owned(),
                format!("requesting the context usage of {session}"),
            )
        }
        "read-file" => {
            let file = required(parsed, "path");
            let max_bytes = parsed.str_opt("maxBytes");
            if let Some(bytes) = max_bytes
                && !positive_whole(bytes)
            {
                return Err(CliError::Usage(format!(
                    "--max-bytes must be a positive whole number of bytes, not \"{bytes}\""
                )));
            }
            if let Some(encoding) = parsed.str_opt("encoding")
                && !RC_READ_FILE_ENCODINGS.contains(&encoding)
            {
                return Err(CliError::Usage(format!(
                    "--encoding must be one of the SDK's own read-file encodings ({}), not \"{encoding}\"",
                    RC_READ_FILE_ENCODINGS.join(", ")
                )));
            }
            set(&mut body, "path", text_value(file));
            set(
                &mut body,
                "maxBytes",
                max_bytes.map(|bytes| json_number(bytes.parse().unwrap_or(f64::INFINITY))),
            );
            set(&mut body, "encoding", option("encoding"));
            set(&mut extra, "path", text_value(file));
            (
                "/read-file",
                format!("requested a read of {file}"),
                format!("reading {file} from {session}"),
            )
        }
        "file-suggestions" => {
            let query = required(parsed, "query");
            set(&mut body, "query", text_value(query));
            (
                "/file-suggestions",
                format!("requested file suggestions for \"{query}\""),
                format!("requesting file suggestions from {session}"),
            )
        }
        "keep-alive" => (
            "/keep-alive",
            "sent a keep-alive".to_owned(),
            format!("keeping {session} alive"),
        ),
        "mcp-status" => (
            "/mcp-status",
            "requested MCP status".to_owned(),
            format!("requesting the MCP status of {session}"),
        ),
        "mcp-reconnect" => {
            let server = required(parsed, "server");
            set(&mut body, "serverName", text_value(server));
            (
                "/mcp-reconnect",
                format!("requested a reconnect of MCP server {server}"),
                format!("reconnecting MCP server {server} on {session}"),
            )
        }
        "mcp-authenticate" => {
            let server = required(parsed, "server");
            set(&mut body, "serverName", text_value(server));
            set(
                &mut body,
                "redirectUri",
                text_value(required(parsed, "redirectUri")),
            );
            (
                "/mcp-authenticate",
                format!("requested authentication of MCP server {server}"),
                format!("authenticating MCP server {server} on {session}"),
            )
        }
        "mcp-oauth-callback-url" => {
            let server = required(parsed, "server");
            set(&mut body, "serverName", text_value(server));
            set(
                &mut body,
                "callbackUrl",
                text_value(required(parsed, "callbackUrl")),
            );
            (
                "/mcp-oauth-callback-url",
                format!("handed MCP server {server} its OAuth callback"),
                format!("handing MCP server {server}'s OAuth callback to {session}"),
            )
        }
        _ => {
            let marker = required(parsed, "marker");
            set(&mut body, "marker", text_value(marker));
            set(&mut extra, "marker", text_value(marker));
            (
                "/teleport",
                "teleported a marker into the session".to_owned(),
                format!("teleporting a marker into {session}"),
            )
        }
    };
    let written = write(&Door::control(ctx)?, path, &body, &doing)?;
    if parsed.flag("json") {
        let mut report = object(&[
            ("session", text_value(session)),
            ("request", written.request.as_deref().and_then(text_value)),
            ("sequenceNums", Some(Value::Array(written.sequence_nums))),
        ]);
        report.extend(extra);
        print_json(&mut ctx.io, &Value::Object(report));
        return Ok(());
    }
    let request = written
        .request
        .as_ref()
        .map_or_else(String::new, |request| format!(": request {request}"));
    ctx.io.out_line(&format!(
        "{what} on {session}{request} sequence_num {}",
        written.numbers()
    ));
    Ok(())
}

/// Whether `text` matches `^[1-9][0-9]*$`.
fn positive_whole(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_digit())
        && text.bytes().next().is_some_and(|byte| byte != b'0')
}

fn send(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let session = required(parsed, "session");
    let body = object(&[
        ("session", text_value(session)),
        ("text", text_value(required(parsed, "text"))),
    ]);
    let written = write(
        &Door::control(ctx)?,
        "/inject",
        &body,
        &format!("injecting into {session}"),
    )?;
    if parsed.flag("json") {
        let report = object(&[
            ("session", text_value(session)),
            ("sequenceNums", Some(Value::Array(written.sequence_nums))),
        ]);
        print_json(&mut ctx.io, &Value::Object(report));
    } else {
        ctx.io.out_line(&format!(
            "sent to {session}: sequence_num {}",
            written.numbers()
        ));
    }
    Ok(())
}

fn answer(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let session = required(parsed, "session");
    let request = required(parsed, "request");
    let choose = parsed.str_list("choose").unwrap_or_default();
    let other = parsed.str_list("other").unwrap_or_default();
    let approve = parsed.flag("approve");
    let deny = parsed.flag("deny");
    let choosing = !choose.is_empty() || !other.is_empty();
    if usize::from(approve) + usize::from(deny) + usize::from(choosing) != 1 {
        return Err(CliError::Usage(
            "answer exactly one way: pass --approve, --deny, or the --choose and --other selections of a question".to_owned(),
        ));
    }
    let text = parsed.str_opt("text");
    if !deny && text.is_some() {
        return Err(CliError::Usage(
            "--text is the denial message; an approval carries no text (the protocol's allow result has no message field)".to_owned(),
        ));
    }
    let choices = choosing
        .then(|| parse_choice_flags(choose, other))
        .transpose()
        .map_err(CliError::Usage)?;
    let body = object(&[
        ("session", text_value(session)),
        ("request", text_value(request)),
        ("approve", Some(Value::Bool(!deny))),
        ("text", text.and_then(text_value)),
        ("choices", choices),
    ]);
    let written = write(
        &Door::control(ctx)?,
        "/answer",
        &body,
        &format!("answering control request {request} on {session}"),
    )?;
    if parsed.flag("json") {
        let report = object(&[
            ("session", text_value(session)),
            ("request", text_value(request)),
            ("sequenceNums", Some(Value::Array(written.sequence_nums))),
        ]);
        print_json(&mut ctx.io, &Value::Object(report));
    } else {
        let done = if choosing {
            "answered"
        } else if approve {
            "approved"
        } else {
            "denied"
        };
        ctx.io.out_line(&format!(
            "{done} {request} on {session}: sequence_num {}",
            written.numbers()
        ));
    }
    Ok(())
}

fn list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let sessions = read_list(
        &Door::control(ctx)?,
        "/sessions",
        "listing the door's Remote Control sessions",
        "sessions",
        "sessions",
        is_session_summary,
    )?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &json!({ "sessions": sessions }));
    } else {
        print_lines(ctx, &lines_of_session_list(&sessions)?);
    }
    Ok(())
}

fn pending(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let door = Door::control(ctx)?;
    let session = parsed.args.first().map(String::as_str);
    let requests = read_list(
        &door,
        &format!("/pending{}", session_query(session)),
        "listing the door's pending Remote Control control requests",
        "pending",
        "pending",
        is_pending_request,
    )?;
    let statuses = read_list(
        &door,
        &format!("/status{}", session_query(session)),
        "reading the door's Remote Control session status",
        "statuses",
        "status",
        is_session_status,
    )?;
    let dropped: Vec<(Value, Value)> = statuses
        .iter()
        .filter_map(|status| {
            Some((
                status.get("id")?.clone(),
                status.get("pendingDropped")?.clone(),
            ))
        })
        .collect();
    if parsed.flag("json") {
        let listed = (!dropped.is_empty()).then(|| {
            Value::Array(
                dropped
                    .iter()
                    .map(|(id, count)| json!({ "sessionId": id, "count": count }))
                    .collect(),
            )
        });
        let report = object(&[
            ("pending", Some(Value::Array(requests))),
            ("dropped", listed),
        ]);
        print_json(&mut ctx.io, &Value::Object(report));
        return Ok(());
    }
    let mut lines = lines_of_pending(&requests)?;
    lines.extend(dropped.iter().map(|(id, count)| {
        format!(
            "{}  {} request(s) not listed: past the per-session cap of {RC_PENDING_PER_SESSION_MAX}, or an id the protocol does not mint; answer them in the session",
            text_of(Some(id)),
            text_of(Some(count))
        )
    }));
    print_lines(ctx, &lines);
    Ok(())
}

fn status(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let input = object(&[("session", parsed.args.first().and_then(|id| text_value(id)))]);
    let answer = Door::api(ctx)?.call("rc/status", input)?;
    let statuses = answer
        .get("statuses")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if parsed.flag("json") {
        print_json(&mut ctx.io, &json!({ "statuses": statuses }));
    } else {
        print_lines(ctx, &lines_of_statuses(&statuses)?);
    }
    Ok(())
}

fn rename(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let input = object(&[
        ("session", text_value(required(parsed, "session"))),
        ("title", text_value(required(parsed, "title"))),
    ]);
    let result = Door::api(ctx)?.call("rc/rename", input)?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &result);
    } else {
        ctx.io.out_line(&format!(
            "titled {} {}",
            field(&result, "session"),
            quoted(&field(&result, "title"))
        ));
    }
    Ok(())
}

fn lifecycle(verb: &str, parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let door = Door::api(ctx)?;
    let input = object(&[
        ("session", text_value(required(parsed, "session"))),
        ("force", parsed.flag("force").then_some(Value::Bool(true))),
    ]);
    let change = door.call(&format!("rc/{verb}"), input)?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &change);
        return Ok(());
    }
    let state = |key: &str| server_state_words(change.get(key).unwrap_or(&Value::Null));
    let lines = [
        format!("{verb}d {}", field(&change, "session")),
        format!("  before: {}", state("before")),
        format!("  after: {}", state("after")),
    ];
    print_lines(ctx, &lines);
    Ok(())
}

/// `--wait-ms`, which every goal, compaction and turn verb takes.
fn wait_ms_of(parsed: &Parsed) -> Result<Option<Value>, CliError> {
    let Some(text) = parsed.str_opt("waitMs") else {
        return Ok(None);
    };
    match text.parse::<u64>() {
        Ok(ms) if positive_whole(text) && ms <= RC_SESSION_COMMAND_MAX_WAIT_MS => {
            Ok(Some(json!(ms)))
        }
        _ => Err(CliError::Usage(format!(
            "--wait-ms must be a positive whole number of milliseconds no larger than {RC_SESSION_COMMAND_MAX_WAIT_MS}, not \"{text}\""
        ))),
    }
}

/// Calls a goal, compaction or turn procedure and writes the version gate's warnings to standard error.
fn session_command(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    procedure: &str,
    entries: &[(&str, Option<&str>)],
) -> Result<Value, CliError> {
    let door = Door::api(ctx)?;
    let mut input = object(&[("session", text_value(required(parsed, "session")))]);
    for (key, value) in entries {
        if let Some(value) = value {
            input.insert((*key).to_owned(), Value::String((*value).to_owned()));
        }
    }
    if let Some(wait) = wait_ms_of(parsed)? {
        input.insert("waitMs".to_owned(), wait);
    }
    let answer = door.call(procedure, input)?;
    let warnings = answer.get("warnings").and_then(Value::as_array);
    for warning in warnings.into_iter().flatten() {
        ctx.io
            .err_line(&format!("warning: {}", text_of(Some(warning))));
    }
    Ok(answer)
}

fn is_null(value: &Value, key: &str) -> bool {
    value.get(key) == Some(&Value::Null)
}

fn goal(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(4).copied().unwrap_or_default();
    let (answer, line) = match verb {
        "get" => {
            let answer = session_command(parsed, ctx, "rc/goalGet", &[])?;
            let session = field(&answer, "session");
            let line = match answer.get("goal").filter(|goal| !goal.is_null()) {
                None => format!("no goal set on {session}"),
                Some(goal) => {
                    let iterations = goal.get("iterations").and_then(Value::as_f64);
                    let turns = if iterations == Some(0.0) {
                        "not yet evaluated".to_owned()
                    } else {
                        format!(
                            "evaluated on {} turn{}",
                            field(goal, "iterations"),
                            if iterations == Some(1.0) { "" } else { "s" }
                        )
                    };
                    let check = goal.get("lastCheck").map_or_else(String::new, |check| {
                        format!("\nlast check: {}", text_of(Some(check)))
                    });
                    format!(
                        "goal on {session}: {} ({turns}){check}",
                        field(goal, "condition")
                    )
                }
            };
            (answer, line)
        }
        "set" => {
            let condition = required(parsed, "condition");
            let answer =
                session_command(parsed, ctx, "rc/goalSet", &[("condition", Some(condition))])?;
            let replaced = if is_null(&answer, "superseded") {
                String::new()
            } else {
                format!(" (replacing: {})", field(&answer, "superseded"))
            };
            let line = format!(
                "goal set on {}: {}{replaced}",
                field(&answer, "session"),
                field(&answer, "condition")
            );
            (answer, line)
        }
        _ => {
            let answer = session_command(parsed, ctx, "rc/goalClear", &[])?;
            let session = field(&answer, "session");
            let line = if is_null(&answer, "cleared") {
                format!("no goal was set on {session}")
            } else {
                format!("goal cleared on {session}: {}", field(&answer, "cleared"))
            };
            (answer, line)
        }
    };
    if parsed.flag("json") {
        print_json(&mut ctx.io, &answer);
    } else {
        ctx.io.out_line(&line);
    }
    Ok(())
}

fn compact(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let instructions = parsed.str_opt("instructions");
    let procedure = if instructions.is_some() {
        "rc/compactWithInstructions"
    } else {
        "rc/compact"
    };
    let answer = session_command(parsed, ctx, procedure, &[("instructions", instructions)])?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &answer);
        return Ok(());
    }
    let sizes = if answer.get("preTokens").is_none() || answer.get("postTokens").is_none() {
        "the session recorded no token counts".to_owned()
    } else {
        format!(
            "{} tokens before, {} after",
            field(&answer, "preTokens"),
            field(&answer, "postTokens")
        )
    };
    ctx.io.out_line(&format!(
        "compacted {} ({}, {}): {sizes}",
        field(&answer, "session"),
        field(&answer, "trigger"),
        field(&answer, "route")
    ));
    Ok(())
}

fn turn(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let text = required(parsed, "text");
    let answer = session_command(parsed, ctx, "rc/turn", &[("text", Some(text))])?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &answer);
    } else {
        ctx.io.out_line(&format!(
            "turn recorded on {} as user entry {} ({})",
            field(&answer, "session"),
            field(&answer, "uuid"),
            field(&answer, "route")
        ));
    }
    Ok(())
}

/// A fraction of a window as a whole percentage, rounded as `Math.round` rounds.
fn percent_of(fraction: f64) -> String {
    format!(
        "{}%",
        js_number_string((fraction * PERCENT_SCALE + 0.5).floor())
    )
}

/// The quota summary `frontdoor rc watch` prints beside a `rate_limit_event`.
///
/// # Errors
///
/// Returns an error when a window resets at a time no date has.
pub fn rate_limit_words(info: &Value) -> Result<String, CliError> {
    let mut parts = vec![field(info, "status")];
    if info.get("rateLimitType").is_some() {
        parts.push(field(info, "rateLimitType"));
    }
    if let Some(used) = info.get("utilization").and_then(Value::as_f64) {
        parts.push(percent_of(used));
    }
    if info.get("resetsAt").is_some() {
        parts.push(format!(
            "resets {}",
            instant(info.get("resetsAt"), MS_PER_SECOND)?
        ));
    }
    let mut windows = Vec::new();
    for name in ["five_hour", "seven_day", "seven_day_overage_included"] {
        let Some(window) = info
            .get("unifiedWindows")
            .and_then(|windows| windows.get(name))
        else {
            continue;
        };
        let mut bits = vec![name.to_owned()];
        if let Some(used) = window.get("utilization").and_then(Value::as_f64) {
            bits.push(percent_of(used));
        }
        if window.get("resetsAt").is_some() {
            bits.push(format!(
                "resets {}",
                instant(window.get("resetsAt"), MS_PER_SECOND)?
            ));
        }
        windows.push(bits.join(" "));
    }
    if !windows.is_empty() {
        parts.push(format!("windows {}", windows.join(", ")));
    }
    if info.get("isUsingOverage") == Some(&Value::Bool(true)) {
        parts.push("overage in use".to_owned());
    } else if info.get("overageStatus").is_some() {
        parts.push(format!("overage {}", field(info, "overageStatus")));
    }
    Ok(parts.join(" "))
}

/// One line of `frontdoor rc watch`.
///
/// # Errors
///
/// Returns an error when a quota window resets at a time no date has.
pub fn stream_line(event: &Value) -> Result<String, CliError> {
    let session = field(event, "session");
    let envelope = event.get("envelope").cloned().unwrap_or(Value::Null);
    let stream_event = RcStreamEvent {
        session: session.clone(),
        envelope,
    };
    let envelope = &stream_event.envelope;
    let sketch = match rc_rate_limit_info_of(&stream_event) {
        Some(info) => format!("  {}", rate_limit_words(&info)?),
        None => envelope.get("payload").map_or_else(String::new, |payload| {
            format!(
                "  {}",
                rc_excerpt(&payload.to_string(), RC_PENDING_SUMMARY_EXCERPT_CHARS)
            )
        }),
    };
    Ok(format!(
        "{session}  {}  sequence_num {}  source {}{sketch}",
        field(envelope, "event_type"),
        field(envelope, "sequence_num"),
        field(envelope, "source")
    ))
}

/// The next event of a stream the door has not yet ended.
async fn next_of(
    stream: &mut agent_shim_door::door_client::DoorSseStream,
) -> Result<Option<Value>, Box<FrontDoorClientError>> {
    let event: Option<DoorSseEvent> = stream.next_event().await.map_err(Box::new)?;
    Ok(event
        .filter(|event| event.event.as_deref() != Some("close"))
        .map(|event| match event.data.get("json") {
            Some(data) => data.clone(),
            None => event.data,
        }))
}

fn watch(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let door = Door::api(ctx)?;
    let input = Value::Object(object(&[(
        "session",
        parsed.args.first().and_then(|id| text_value(id)),
    )]));
    let json_lines = parsed.flag("json");
    door.runtime.block_on(async {
        let follow = async {
            let mut stream = door
                .client
                .subscribe_rpc_sse("rc/subscribe", Some(&input), None)
                .await
                .map_err(client_failure)?;
            while let Some(event) = next_of(&mut stream)
                .await
                .map_err(|error| stream_failure(*error))?
            {
                if json_lines {
                    ctx.io.out_line(&event.to_string());
                } else {
                    ctx.io.out_line(&stream_line(&event)?);
                }
            }
            Ok::<(), CliError>(())
        };
        // Ctrl-C leaves the watch, which is the ordinary way out.
        tokio::select! {
            result = follow => result,
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    })
}

/// One line of `frontdoor rc events`.
///
/// # Errors
///
/// Returns an error when the event names a time no date has.
pub fn session_event_line(event: &Value) -> Result<String, CliError> {
    let kind = field(event, "kind");
    let detail = match kind.as_str() {
        "session-ended" => field(event, "reason"),
        "worker-state" => match event.get("previous") {
            None => field(event, "state"),
            Some(previous) => format!("{} -> {}", text_of(Some(previous)), field(event, "state")),
        },
        "pending-born" => {
            let summary = field(event, "summary");
            let summary = if summary.is_empty() {
                summary
            } else {
                format!(" {summary}")
            };
            format!(
                "{} {}{summary}",
                field(event, "requestId"),
                field(event, "type")
            )
        }
        "pending-retired" => format!("{} {}", field(event, "requestId"), field(event, "reason")),
        _ => String::new(),
    };
    let detail = if detail.is_empty() {
        detail
    } else {
        format!("  {detail}")
    };
    Ok(format!(
        "{}  {}  {}  {kind}{detail}",
        field(event, "cursor"),
        instant(event.get("at"), 1.0)?,
        field(event, "session")
    ))
}

fn resume_hint(last: Option<&str>) -> String {
    last.map_or_else(
        || {
            "no event was printed; follow afresh, or resume after the head `frontdoor rc events` names".to_owned()
        },
        |cursor| format!("resume with --since {cursor}"),
    )
}

/// The refusal of a cursor the door no longer holds, naming the one to resume after.
fn expired(error: &FrontDoorClientError) -> Option<String> {
    let FrontDoorClientError::Rpc {
        code,
        message,
        data,
        ..
    } = error
    else {
        return None;
    };
    let head = data.as_ref()?.get("head")?.as_str()?;
    (code == "GONE").then(|| format!("{message} (resume with --since {head})"))
}

fn events(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let session = parsed.args.first().map(String::as_str);
    if parsed.flag("all") && session.is_some() {
        return Err(CliError::Usage(
            "name one session or pass --all, not both".to_owned(),
        ));
    }
    let door = Door::api(ctx)?;
    let since = parsed.str_opt("since");
    let input = Value::Object(object(&[
        ("session", session.and_then(text_value)),
        ("since", since.and_then(text_value)),
    ]));
    let json_lines = parsed.flag("json");
    let mut last = since.map(str::to_owned);
    door.runtime.block_on(async {
        let follow = async {
            let mut stream = door
                .client
                .subscribe_rpc_sse("rcSessions/events", Some(&input), None)
                .await
                .map_err(|error| expired(&error).map_or_else(|| client_failure(error), failure))?;
            loop {
                let event = match next_of(&mut stream).await {
                    Ok(Some(event)) => event,
                    Ok(None) => return Ok::<(), CliError>(()),
                    Err(error) => {
                        return Err(match expired(&error) {
                            Some(message) => failure(message),
                            None => failure(format!(
                                "{}; {}",
                                stream_failure(*error),
                                resume_hint(last.as_deref())
                            )),
                        });
                    }
                };
                if json_lines {
                    ctx.io.out_line(&event.to_string());
                } else {
                    ctx.io.out_line(&session_event_line(&event)?);
                }
                last = Some(field(&event, "cursor"));
            }
        };
        let left = tokio::select! {
            result = follow => {
                result?;
                false
            }
            _ = tokio::signal::ctrl_c() => true,
        };
        let outcome = if left {
            "left the event stream"
        } else {
            "the event stream ended"
        };
        ctx.io.err_line(&format!(
            "agent-shim: {outcome}; {}",
            resume_hint(last.as_deref())
        ));
        Ok(())
    })
}

fn mint(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let identity = parsed.args.first().cloned().unwrap_or_default();
    let now_ms = Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    });
    let result = mint_rc_self_host_credential(&RcSelfHostMintDeps {
        fs: Arc::new(RealDoorFs),
        identities_dir: ctx.paths.identities_dir.clone(),
        frontdoor_dir: ctx.paths.frontdoor_dir.clone(),
        identity,
        new_uuid: Arc::new(random_uuid_v4),
        random_token: Arc::new(default_random_token),
        force: parsed.flag("force"),
        now_ms,
    })
    .map_err(failure)?;
    if parsed.flag("json") {
        let report = json!({
            "identity": result.identity,
            "organizationUuid": result.organization_uuid,
            "credentialsFile": result.credentials_file,
            "claudeJsonFile": result.claude_json_file,
            "recordFile": result.record_file,
            "replaced": result.replaced,
        });
        ctx.io.out_raw(format_json_pretty(&report).as_bytes());
        return Ok(());
    }
    let replaced = if result.replaced {
        " (replacing this door's previous mint)"
    } else {
        ""
    };
    let lines = [
        format!(
            "identity:       {} (organisation {})",
            result.identity, result.organization_uuid
        ),
        format!("credential:     {}{replaced}", result.credentials_file),
        format!(
            "account block:  {} (oauthAccount and the feature-cache seed merged in)",
            result.claude_json_file
        ),
        format!(
            "door record:    {} (the copy the door's served surface authenticates against)",
            result.record_file
        ),
        "next:           start the door with AGENT_SHIM_FRONTDOOR_RC_SELF_HOST=1 and its transparent surface pointed at the interception port, then launch this identity and switch Remote Control on; no claude.ai login is involved".to_owned(),
    ];
    print_lines(ctx, &lines);
    Ok(())
}

/// Runs an `agent-shim frontdoor rc` verb.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a flag the verb refuses and [`CliError::Failure`] when the door is not serving or refuses the call.
pub fn handle_rc(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    match parsed.path.get(3).copied().unwrap_or_default() {
        "list" => list(parsed, ctx),
        "status" => status(parsed, ctx),
        "pending" => pending(parsed, ctx),
        "send" => send(parsed, ctx),
        "answer" => answer(parsed, ctx),
        "rename" => rename(parsed, ctx),
        verb @ ("archive" | "unarchive") => lifecycle(verb, parsed, ctx),
        "goal" => goal(parsed, ctx),
        "compact" => compact(parsed, ctx),
        "turn" => turn(parsed, ctx),
        "watch" => watch(parsed, ctx),
        "events" => events(parsed, ctx),
        "selfhost" => mint(parsed, ctx),
        verb => control_write(verb, parsed, ctx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn choices_are_listed_by_question_with_numbers_read_as_numbers() {
        let choices = parse_choice_flags(
            &words(&["2:lint", "1:SQLite", "2:003"]),
            &words(&["2:a: b"]),
        );
        assert_eq!(
            choices.map(|choices| choices.to_string()),
            Ok(r#"[["SQLite"],["lint",3,{"text":"a: b"}]]"#.to_owned())
        );
    }

    #[test]
    fn a_choice_that_names_no_question_or_leaves_one_out_is_refused() {
        for value in ["a", "0:a", "1.5:a", "1:", ":x"] {
            let refused = parse_choice_flags(&words(&[value]), &[]);
            assert!(
                refused.is_err_and(|message| message.starts_with("--choose ")),
                "{value}"
            );
        }
        assert_eq!(
            parse_choice_flags(&words(&["3:a", "1:b"]), &[]),
            Err(
                "question 2 has no --choose or --other, but question 3 does: answer every question"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_session_is_queried_as_encode_uri_component_writes_it() {
        assert_eq!(
            session_query(Some("a b&c=é!")),
            "?session=a%20b%26c%3D%C3%A9!"
        );
        assert_eq!(session_query(None), "");
    }

    #[test]
    fn a_watched_event_shows_its_payload_in_the_order_it_was_sent() {
        let event = serde_json::from_str(
            r#"{"session":"cse_1","envelope":{"event_type":"control_request","sequence_num":12,"source":"worker","payload":{"type":"control_request","request_id":"req_1"}}}"#,
        )
        .ok();
        assert_eq!(
            event.map(|event: Value| stream_line(&event).map_err(|error| error.to_string())),
            Some(Ok(
                r#"cse_1  control_request  sequence_num 12  source worker  {"type":"control_request","request_id":"req_1"}"#
                    .to_owned()
            ))
        );
    }
}
