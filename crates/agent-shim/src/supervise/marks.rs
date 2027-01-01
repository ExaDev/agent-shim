//! Supervised turn marks, hook settings generation, state recording, and the hidden `__supervise-mark` command.

use std::path::Path;

use agent_shim_core::config_store::json_pretty;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::json_fault::parse_as_javascript;
use agent_shim_core::launcher_core::claude_session::{
    context_tokens_of_transcript, resumed_context_tokens,
};
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::shell_quote::shell_quoted;
use agent_shim_core::system_fault::SystemFault;
use serde_json::{Value, json};

use crate::launcher::real_ports::{RealFarmFs, next_token, now_epoch_ms, sleep_sync_u64};

use super::hook_guard::{HookGuardDeps, announce_hook};
use super::ports::real_is_pid_running;
use super::registry::{
    SessionState, TurnMark, is_uuid_str, read_session_state, write_session_state,
};

const MARK_HOOK_TIMEOUT_SECONDS: u64 = 10;

/// Hidden subcommand run by supervised Claude Code hooks (`SUPERVISE_MARK_COMMAND`).
pub const SUPERVISE_MARK_COMMAND: &str = "__supervise-mark";

/// Command + prefix arguments used by hooks to re-enter this binary (`invocation` in TS).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookInvocation {
    pub command: String,
    pub args: Vec<String>,
}

/// How this binary is invoked again: the path it runs from.
#[must_use]
pub fn current_binary_invocation() -> HookInvocation {
    let command = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "agent-shim".to_owned());
    HookInvocation {
        command,
        args: Vec::new(),
    }
}

/// Parsed hook decision produced by [`mark_from_hook`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHookMark {
    pub conversation_id: String,
    pub transcript_path: String,
    pub prompt_id: Option<String>,
    pub session_start: bool,
    pub mark: TurnMark,
}

/// The kinds Claude Code's hooks report, in the order a refusal lists them.
const HOOK_EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "Stop", "StopFailure"];

const UUID_PATTERN: &str = "/^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/";

/// What Zod calls the kind of a parsed JSON value, or of an absent one.
fn zod_kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn wrong_kind(expected: &str, value: Option<&Value>, path: &[&str]) -> Value {
    json!({
        "expected": expected,
        "code": "invalid_type",
        "path": path,
        "message": format!("Invalid input: expected {expected}, received {}", zod_kind(value)),
    })
}

/// Every refusal of the hook input's shape, in the order and words the schema reports them.
fn hook_input_issues(payload: &Value) -> Vec<Value> {
    let Some(object) = payload.as_object() else {
        return vec![wrong_kind("object", Some(payload), &[])];
    };
    let mut issues = Vec::new();
    let uuid = |key: &str, value: &str| {
        (!is_hook_uuid(value)).then(|| {
            json!({
                "origin": "string",
                "code": "invalid_format",
                "format": "uuid",
                "pattern": UUID_PATTERN,
                "path": [key],
                "message": "Invalid UUID",
            })
        })
    };
    match object.get("session_id").and_then(Value::as_str) {
        Some(id) => issues.extend(uuid("session_id", id)),
        None => issues.push(wrong_kind(
            "string",
            object.get("session_id"),
            &["session_id"],
        )),
    }
    match object.get("transcript_path").and_then(Value::as_str) {
        Some(path) if Path::new(path).is_absolute() => {}
        Some(_) => issues.push(json!({
            "code": "custom",
            "path": ["transcript_path"],
            "message": "Invalid input",
        })),
        None => issues.push(wrong_kind(
            "string",
            object.get("transcript_path"),
            &["transcript_path"],
        )),
    }
    if let Some(prompt) = object.get("prompt_id") {
        match prompt.as_str() {
            Some(id) => issues.extend(uuid("prompt_id", id)),
            None => issues.push(wrong_kind("string", Some(prompt), &["prompt_id"])),
        }
    }
    let event = object.get("hook_event_name").and_then(Value::as_str);
    if !event.is_some_and(|event| HOOK_EVENTS.contains(&event)) {
        let expected = HOOK_EVENTS.map(|event| format!("\"{event}\"")).join("|");
        issues.push(json!({
            "code": "invalid_value",
            "values": HOOK_EVENTS,
            "path": ["hook_event_name"],
            "message": format!("Invalid option: expected one of {expected}"),
        }));
    }
    for key in ["background_tasks", "session_crons"] {
        if let Some(value) = object.get(key).filter(|value| !value.is_array()) {
            issues.push(wrong_kind("array", Some(value), &[key]));
        }
    }
    issues
}

/// The UUIDs the schema accepts: a version from 1 to 8 with the RFC's variant, or all zeros or all ones.
fn is_hook_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    is_uuid_str(text)
        && (matches!(bytes.get(14), Some(b'1'..=b'8'))
            && matches!(bytes.get(19), Some(b'8' | b'9' | b'a' | b'b' | b'A' | b'B'))
            || text == "00000000-0000-0000-0000-000000000000"
            || text == "ffffffff-ffff-ffff-ffff-ffffffffffff")
}

/// Validates and interprets Claude Code's hook payload (`markFromHook`).
///
/// # Errors
///
/// Returns the schema's list of refusals as JSON when `payload` is not a hook input, and a sentence when it is one for the other mark.
pub fn mark_from_hook(requested: TurnMark, payload: &Value) -> Result<ParsedHookMark, String> {
    let issues = hook_input_issues(payload);
    if !issues.is_empty() {
        return Err(json_pretty(&Value::Array(issues)));
    }
    let text = |key: &str| payload.get(key).and_then(Value::as_str);
    let session_id = text("session_id").unwrap_or_default();
    let transcript_path = text("transcript_path").unwrap_or_default();
    let prompt_id = text("prompt_id").map(str::to_owned);
    let hook_event_name = text("hook_event_name").unwrap_or_default();

    let starts = matches!(hook_event_name, "SessionStart" | "UserPromptSubmit");
    if (requested == TurnMark::Busy) != starts {
        return Err(format!(
            "unexpected {hook_event_name} hook for a {} mark",
            requested.as_str()
        ));
    }
    if hook_event_name == "UserPromptSubmit" && prompt_id.is_none() {
        return Err("UserPromptSubmit did not identify its prompt".to_owned());
    }

    let empty = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    };
    let idle = hook_event_name == "Stop"
        && prompt_id.is_some()
        && empty("background_tasks")
        && empty("session_crons");

    Ok(ParsedHookMark {
        conversation_id: session_id.to_owned(),
        transcript_path: transcript_path.to_owned(),
        prompt_id,
        session_start: hook_event_name == "SessionStart",
        mark: if idle { TurnMark::Idle } else { TurnMark::Busy },
    })
}

/// Builds the `--settings` JSON configuring Claude Code's turn-tracking hooks (`markHooksSettings`).
#[must_use]
pub fn mark_hooks_settings(
    invocation: &HookInvocation,
    root: &str,
    pool: &str,
    session_id: &str,
) -> String {
    let hook = |mark: TurnMark| -> Value {
        let mut parts: Vec<String> = Vec::with_capacity(invocation.args.len() + 5);
        parts.push(invocation.command.clone());
        parts.extend(invocation.args.iter().cloned());
        parts.push(SUPERVISE_MARK_COMMAND.to_owned());
        parts.push(pool.to_owned());
        parts.push(session_id.to_owned());
        parts.push(mark.as_str().to_owned());
        let quoted_parts: Vec<String> = parts.iter().map(|p| shell_quoted(p)).collect();
        let command = format!(
            "AGENT_SHIM_HOME={} {}",
            shell_quoted(root),
            quoted_parts.join(" ")
        );
        json!([
            {
                "hooks": [
                    {
                        "type": "command",
                        "command": command,
                        "timeout": MARK_HOOK_TIMEOUT_SECONDS,
                    }
                ]
            }
        ])
    };

    json!({
        "hooks": {
            "SessionStart": hook(TurnMark::Busy),
            "UserPromptSubmit": hook(TurnMark::Busy),
            "Stop": hook(TurnMark::Idle),
            "StopFailure": hook(TurnMark::Idle),
        }
    })
    .to_string()
}

/// Dependencies required by [`record_unknown`] and [`record_mark`] (`MarkContext`).
pub struct MarkContext<'a> {
    pub fs: &'a dyn FarmFs,
    pub paths: &'a LayoutPaths,
    pub now: &'a dyn Fn() -> f64,
    pub config_dir: Option<&'a str>,
    pub cwd: &'a str,
}

/// Records `busy` + `unavailable: true` while preserving known fields (`recordUnknown`).
///
/// # Errors
///
/// Returns the fault of a state that cannot be read or written.
pub fn record_unknown(
    context: &MarkContext<'_>,
    pool: &str,
    session_id: &str,
) -> Result<(), SystemFault> {
    let previous = read_session_state(context.fs, context.paths, pool, session_id)?;
    let at = iso_of((context.now)()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
    let next = match previous {
        Some(prev) => SessionState {
            mark: TurnMark::Busy,
            unavailable: true,
            at,
            ..prev
        },
        None => SessionState {
            mark: TurnMark::Busy,
            conversation_id: None,
            transcript_path: None,
            prompt_id: None,
            unavailable: true,
            context_tokens: None,
            compacted: false,
            at,
        },
    };
    write_session_state(context.fs, context.paths, pool, session_id, &next)
}

fn non_neg_f64_to_u64(v: f64) -> Option<u64> {
    if v.is_finite() && v >= 0.0 && v <= (u64::MAX as f64) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(v.trunc() as u64)
    } else {
        None
    }
}

/// Optional parameters controlling [`record_mark`].
#[derive(Clone, Debug, Default)]
pub struct RecordMarkParams<'a> {
    pub conversation_id: Option<&'a str>,
    pub transcript_path: Option<&'a str>,
    pub prompt_id: Option<&'a str>,
    pub ending: bool,
    pub session_start: bool,
}

/// Records that a supervised session's turn began or ended (`recordMark`).
///
/// # Errors
///
/// Returns an error when ending idle and neither `transcript_path` nor `config_dir` is set.
pub fn record_mark(
    context: &MarkContext<'_>,
    pool: &str,
    session_id: &str,
    mark: TurnMark,
    params: &RecordMarkParams<'_>,
) -> Result<(), String> {
    let conversation_id = params.conversation_id.unwrap_or(session_id);
    if params.ending && params.prompt_id.is_none() {
        record_unknown(context, pool, session_id).map_err(|fault| fault.to_string())?;
        return Ok(());
    }
    let previous = read_session_state(context.fs, context.paths, pool, session_id)
        .map_err(|fault| fault.to_string())?;
    if (mark == TurnMark::Idle || params.ending)
        && let Some(pid) = params.prompt_id
    {
        let prev_conv = previous
            .as_ref()
            .and_then(|s| s.conversation_id.as_deref())
            .unwrap_or(session_id);
        let prev_prompt = previous.as_ref().and_then(|s| s.prompt_id.as_deref());
        if prev_conv != conversation_id || prev_prompt != Some(pid) {
            return Ok(());
        }
    }

    let same_conversation = previous
        .as_ref()
        .and_then(|s| s.conversation_id.as_deref())
        .unwrap_or(session_id)
        == conversation_id;
    let current_prompt = params.prompt_id.map(str::to_owned).or_else(|| {
        (params.session_start && same_conversation)
            .then(|| previous.as_ref().and_then(|s| s.prompt_id.clone()))
            .flatten()
    });
    let mut context_tokens = if same_conversation {
        previous.as_ref().and_then(|s| s.context_tokens)
    } else {
        None
    };

    if mark == TurnMark::Idle {
        if params.transcript_path.is_none() && context.config_dir.is_none() {
            return Err(
                "CLAUDE_CONFIG_DIR is not set, so the session's transcript cannot be found"
                    .to_owned(),
            );
        }
        let transcript = params
            .transcript_path
            .map(|tp| context.fs.read_file_utf8(tp))
            .transpose()
            .map_err(|fault| fault.to_string())?
            .flatten();
        if params.transcript_path.is_none() {
            if let Some(config_dir) = context.config_dir {
                let resume_args = ["--resume".to_owned(), conversation_id.to_owned()];
                if let Some(resumed) =
                    resumed_context_tokens(context.fs, config_dir, context.cwd, &resume_args)
                        .map_err(|fault| fault.to_string())?
                        .and_then(non_neg_f64_to_u64)
                {
                    context_tokens = Some(resumed);
                }
            }
        } else if let Some(text) = transcript
            && let Some(tokens) = context_tokens_of_transcript(&text).and_then(non_neg_f64_to_u64)
        {
            context_tokens = Some(tokens);
        }
    }

    let next = SessionState {
        mark,
        conversation_id: (conversation_id != session_id).then(|| conversation_id.to_owned()),
        transcript_path: params.transcript_path.map(str::to_owned),
        prompt_id: current_prompt,
        unavailable: false,
        context_tokens,
        compacted: same_conversation && previous.as_ref().is_some_and(|p| p.compacted),
        at: iso_of((context.now)()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
    };
    write_session_state(context.fs, context.paths, pool, session_id, &next)
        .map_err(|fault| fault.to_string())
}

/// Runs the hidden `__supervise-mark <pool> <session> <mark>` command, reading the hook input from `input`.
///
/// # Errors
///
/// Returns why the turn mark could not be recorded. The caller exits 1 and never 2, which would block the prompt the hook ran for.
pub fn run_supervise_mark_command(
    paths: &LayoutPaths,
    config_dir: Option<&str>,
    cwd: &str,
    pool: &str,
    session: &str,
    mark_arg: &str,
    input: &mut dyn std::io::Read,
) -> Result<(), String> {
    let farm_fs = RealFarmFs::new();
    let context = MarkContext {
        fs: &farm_fs,
        paths,
        now: &now_epoch_ms,
        config_dir,
        cwd,
    };

    let pid = std::process::id();
    let token = next_token();
    let announcement = announce_hook(
        HookGuardDeps {
            fs: &farm_fs,
            paths,
            pid,
            token: &token,
            now: &now_epoch_ms,
            is_running: &real_is_pid_running,
            sleep: &sleep_sync_u64,
            max_attempts: None,
        },
        pool,
        session,
    )
    .map_err(|fault| fault.to_string())?;

    let mut bytes = Vec::new();
    input
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    // Read as Node reads it: a byte that is not UTF-8 is replaced, not refused.
    let raw = String::from_utf8_lossy(&bytes);
    let guard = announcement.acquire().map_err(|error| error.to_string())?;

    let res = (|| -> Result<bool, String> {
        let requested = TurnMark::parse(mark_arg)
            .ok_or_else(|| format!("\"{mark_arg}\" is not a turn mark: use busy or idle"))?;
        let actual = mark_from_hook(requested, &parse_as_javascript(&raw)?)?;
        record_mark(
            &context,
            pool,
            session,
            actual.mark,
            &RecordMarkParams {
                conversation_id: Some(&actual.conversation_id),
                transcript_path: Some(&actual.transcript_path),
                prompt_id: actual.prompt_id.as_deref(),
                ending: requested == TurnMark::Idle,
                session_start: actual.session_start,
            },
        )?;
        Ok(requested == TurnMark::Busy)
    })();

    let (finished, error) = match res {
        Ok(new_turn) => match guard.finish(true, new_turn) {
            Ok(()) => return Ok(()),
            Err(error) => (Ok(()), error.to_string()),
        },
        Err(error) => {
            let unknown = record_unknown(&context, pool, session);
            let finished = guard
                .finish(false, false)
                .map_err(|error| error.to_string());
            (
                finished.and(unknown.map_err(|fault| fault.to_string())),
                error,
            )
        }
    };
    // What was being recorded when the hook failed matters less than that its failure could not be recorded either.
    Err(finished.err().unwrap_or(error))
}
