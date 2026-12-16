//! Supervised turn marks, hook settings generation, state recording, and the hidden
//! `__supervise-mark` command matching `src/supervise/marks.ts` and `src/supervise/commands.ts`.

use std::io::Read as _;
use std::path::Path;

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::claude_session::{
    context_tokens_of_transcript, resumed_context_tokens,
};
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::shell_quote::shell_quoted;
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

/// Resolves the current binary invocation matching `src/realPorts.ts::selfInvocation([])`.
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

/// Validates and interprets Claude Code's hook payload (`markFromHook`).
///
/// # Errors
///
/// Returns an explanatory error string when `payload` is invalid or mismatches `requested`.
pub fn mark_from_hook(requested: TurnMark, payload: &Value) -> Result<ParsedHookMark, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "hook input must be a JSON object".to_owned())?;
    let session_id = obj
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| is_uuid_str(s))
        .ok_or_else(|| "hook input session_id must be a UUID".to_owned())?;
    let transcript_path = obj
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|p| Path::new(p).is_absolute())
        .ok_or_else(|| "hook input transcript_path must be an absolute path".to_owned())?;
    let prompt_id = match obj.get("prompt_id") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| is_uuid_str(s))
                .ok_or_else(|| "hook input prompt_id must be a UUID".to_owned())?
                .to_owned(),
        ),
    };
    let hook_event_name = obj
        .get("hook_event_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "hook input missing hook_event_name".to_owned())?;
    if !matches!(
        hook_event_name,
        "SessionStart" | "UserPromptSubmit" | "Stop" | "StopFailure"
    ) {
        return Err(format!("unsupported hook_event_name \"{hook_event_name}\""));
    }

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

    let background_tasks_empty = match obj.get("background_tasks") {
        Some(Value::Array(arr)) => arr.is_empty(),
        None => false,
        Some(_) => return Err("hook input background_tasks must be an array".to_owned()),
    };
    let session_crons_empty = match obj.get("session_crons") {
        Some(Value::Array(arr)) => arr.is_empty(),
        None => false,
        Some(_) => return Err("hook input session_crons must be an array".to_owned()),
    };

    let idle = hook_event_name == "Stop"
        && prompt_id.is_some()
        && background_tasks_empty
        && session_crons_empty;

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
pub fn record_unknown(context: &MarkContext<'_>, pool: &str, session_id: &str) {
    let previous = read_session_state(context.fs, context.paths, pool, session_id);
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
    write_session_state(context.fs, context.paths, pool, session_id, &next);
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
        record_unknown(context, pool, session_id);
        return Ok(());
    }
    let previous = read_session_state(context.fs, context.paths, pool, session_id);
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
            .and_then(|tp| context.fs.read_file_utf8(tp));
        if params.transcript_path.is_none() {
            if let Some(config_dir) = context.config_dir {
                let resume_args = ["--resume".to_owned(), conversation_id.to_owned()];
                if let Some(resumed) =
                    resumed_context_tokens(context.fs, config_dir, context.cwd, &resume_args)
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
    write_session_state(context.fs, context.paths, pool, session_id, &next);
    Ok(())
}

/// Runs the hidden `__supervise-mark <pool> <session> <mark>` command (`src/supervise/commands.ts`).
///
/// Always exits `0` on success and `1` (NEVER `2`) on any error so Claude Code hooks do not block
/// user prompts if state marking fails.
#[must_use]
pub fn run_supervise_mark_command(
    paths: &LayoutPaths,
    pool: &str,
    session: &str,
    mark_arg: &str,
) -> i32 {
    let farm_fs = RealFarmFs::new();
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let context = MarkContext {
        fs: &farm_fs,
        paths,
        now: &now_epoch_ms,
        config_dir: config_dir.as_deref(),
        cwd: &cwd,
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
    );

    let mut raw = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut raw) {
        eprintln!("agent-shim: could not record the turn mark: {err}");
        return 1;
    }

    let guard = match announcement.acquire() {
        Ok(g) => g,
        Err(err) => {
            eprintln!("agent-shim: could not record the turn mark: {err}");
            return 1;
        }
    };

    let res = (|| -> Result<bool, String> {
        let requested = TurnMark::parse(mark_arg)
            .ok_or_else(|| format!("\"{mark_arg}\" is not a turn mark: use busy or idle"))?;
        let payload: Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
        let actual = mark_from_hook(requested, &payload)?;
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

    match res {
        Ok(new_turn) => {
            guard.finish(true, new_turn);
            0
        }
        Err(err) => {
            record_unknown(&context, pool, session);
            guard.finish(false, false);
            eprintln!("agent-shim: could not record the turn mark: {err}");
            1
        }
    }
}
