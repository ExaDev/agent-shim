//! Claude Code conversation targeting, transcript context sizing, and supervised argv/settings helpers.

use serde_json::{Map, Value};

use crate::path_join::join_path;
use crate::sanitise::is_js_space;
use crate::system_fault::SystemFault;

use super::farm::{FarmFs, FarmNodeKind};

const TERMINATOR: &str = "--";

/// How a supervised launch names its conversation to Claude Code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeConversation {
    Start,
    Resume,
    AsGiven,
}

/// What the launch's arguments say about which conversation they continue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeTarget {
    Id(String),
    Latest,
}

/// Directory name Claude Code stores a working directory's conversations under.
#[must_use]
pub fn project_dir_name_of(cwd: &str) -> String {
    cwd.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

/// Extracts `--resume <id>`, `--resume=<id>`, `-r <id>`, or `--continue`/`-c` from args before `--`.
#[must_use]
pub fn resume_target_of(passthrough: &[String]) -> Option<ResumeTarget> {
    let head = passthrough
        .iter()
        .position(|t| t == TERMINATOR)
        .map_or(passthrough, |end| &passthrough[..end]);
    for (index, token) in head.iter().enumerate() {
        if token == "--continue" || token == "-c" {
            return Some(ResumeTarget::Latest);
        }
        if token == "--resume" || token == "-r" {
            let next = head.get(index + 1)?;
            return (!next.starts_with('-')).then(|| ResumeTarget::Id(next.clone()));
        }
        if let Some(id) = token.strip_prefix("--resume=") {
            return (!id.is_empty()).then(|| ResumeTarget::Id(id.to_owned()));
        }
    }
    None
}

fn usage_count(usage: &Map<String, Value>, key: &str) -> f64 {
    usage
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .unwrap_or(0.0)
}

/// Context size in tokens of the last assistant turn in `text` that reported `usage`.
#[must_use]
pub fn context_tokens_of_transcript(text: &str) -> Option<f64> {
    for line in text.split('\n').rev() {
        if line.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if parsed.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(usage) = parsed
            .get("message")
            .and_then(|m| m.get("usage"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        return Some(
            usage_count(usage, "input_tokens")
                + usage_count(usage, "cache_read_input_tokens")
                + usage_count(usage, "cache_creation_input_tokens"),
        );
    }
    None
}

fn newest_transcript(fs: &dyn FarmFs, project_dir: &str) -> Result<Option<String>, SystemFault> {
    let mut newest: Option<String> = None;
    let mut newest_ms = f64::NEG_INFINITY;
    for name in fs.readdir(project_dir)? {
        if !name.ends_with(".jsonl") {
            continue;
        }
        let candidate = join_path(project_dir, &name);
        if let Some(stat) = fs.lstat(&candidate)?
            && stat.kind == FarmNodeKind::File
            && stat.mtime_ms > newest_ms
        {
            newest_ms = stat.mtime_ms;
            newest = Some(candidate);
        }
    }
    Ok(newest)
}

/// Latest conversation id under `<claude_home>/projects/<encoded(cwd)>`.
///
/// # Errors
///
/// Returns the fault of a path that cannot be read.
pub fn latest_conversation_id(
    fs: &dyn FarmFs,
    claude_home: &str,
    cwd: &str,
) -> Result<Option<String>, SystemFault> {
    let projects = join_path(claude_home, "projects");
    let project_dir = join_path(&projects, &project_dir_name_of(cwd));
    let Some(file) = newest_transcript(fs, &project_dir)? else {
        return Ok(None);
    };
    let base = file.rsplit('/').next().unwrap_or(&file);
    Ok(Some(base.strip_suffix(".jsonl").unwrap_or(base).to_owned()))
}

/// Context size of the conversation targeted by `passthrough` under `claude_home`.
///
/// # Errors
///
/// Returns the fault of a path that cannot be read.
pub fn resumed_context_tokens(
    fs: &dyn FarmFs,
    claude_home: &str,
    cwd: &str,
    passthrough: &[String],
) -> Result<Option<f64>, SystemFault> {
    let Some(target) = resume_target_of(passthrough) else {
        return Ok(None);
    };
    let projects = join_path(claude_home, "projects");
    let project_dir = join_path(&projects, &project_dir_name_of(cwd));
    let file = match target {
        ResumeTarget::Id(id) => join_path(&project_dir, &format!("{id}.jsonl")),
        ResumeTarget::Latest => match newest_transcript(fs, &project_dir)? {
            Some(file) => file,
            None => return Ok(None),
        },
    };
    Ok(fs
        .read_file_utf8(&file)?
        .as_deref()
        .and_then(context_tokens_of_transcript))
}

fn split_terminator(passthrough: &[String]) -> (&[String], &[String]) {
    match passthrough.iter().position(|t| t == TERMINATOR) {
        Some(end) => (&passthrough[..end], &passthrough[end..]),
        None => (passthrough, &[]),
    }
}

/// Rewrites `passthrough` with all caller conversation flags stripped and `--session-id`/`--resume <id>` inserted before `--`.
#[must_use]
pub fn with_conversation(
    passthrough: &[String],
    conversation: ClaudeConversation,
    id: &str,
) -> Vec<String> {
    let (head, tail) = split_terminator(passthrough);
    let mut kept = Vec::new();
    let mut index = 0usize;
    while index < head.len() {
        let token = &head[index];
        if token == "--continue"
            || token == "-c"
            || token.starts_with("--resume=")
            || token.starts_with("--session-id=")
        {
            index += 1;
            continue;
        }
        if matches!(token.as_str(), "--resume" | "-r" | "--session-id") {
            if head
                .get(index + 1)
                .is_some_and(|next| !next.starts_with('-'))
            {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        kept.push(token.clone());
        index += 1;
    }
    kept.push(match conversation {
        ClaudeConversation::Start => "--session-id".to_owned(),
        ClaudeConversation::Resume | ClaudeConversation::AsGiven => "--resume".to_owned(),
    });
    kept.push(id.to_owned());
    kept.extend(tail.iter().cloned());
    kept
}

/// Returns `true` when `passthrough` contains `--settings` or `--settings=...` before `--`.
#[must_use]
pub fn has_settings_argument(passthrough: &[String]) -> bool {
    let (head, _) = split_terminator(passthrough);
    head.iter()
        .any(|token| token == "--settings" || token.starts_with("--settings="))
}

/// Parameters controlling a supervised Claude launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SupervisedLaunch {
    pub session_id: String,
    pub conversation_id: Option<String>,
    pub conversation: Option<ClaudeConversation>,
    pub member: Option<String>,
    pub from: Option<String>,
    pub model: Option<String>,
    pub settings: Option<String>,
    pub settings_file: Option<String>,
}

/// Applies supervision conversation and optional `--model` move override to `passthrough`.
#[must_use]
pub fn with_supervision(passthrough: &[String], supervised: &SupervisedLaunch) -> Vec<String> {
    let conv = supervised
        .conversation
        .unwrap_or(ClaudeConversation::AsGiven);
    if conv == ClaudeConversation::AsGiven {
        return passthrough.to_vec();
    }
    let id = supervised
        .conversation_id
        .as_deref()
        .unwrap_or(&supervised.session_id);
    let conversed = with_conversation(passthrough, conv, id);
    let Some(ref model) = supervised.model else {
        return conversed;
    };
    let (head, tail) = split_terminator(&conversed);
    let mut kept = Vec::new();
    let mut index = 0usize;
    while index < head.len() {
        let token = &head[index];
        if token == "--model" {
            index += 2;
            continue;
        }
        if !token.starts_with("--model=") {
            kept.push(token.clone());
        }
        index += 1;
    }
    kept.push("--model".to_owned());
    kept.push(model.clone());
    kept.extend(tail.iter().cloned());
    kept
}

/// Places `--settings <settings>` before `--`, replacing any prior `--settings` flags, or returns unchanged when `None`.
#[must_use]
pub fn with_launcher_settings(passthrough: &[String], settings: Option<&str>) -> Vec<String> {
    let Some(settings) = settings else {
        return passthrough.to_vec();
    };
    let (head, tail) = split_terminator(passthrough);
    let mut kept = Vec::new();
    let mut index = 0usize;
    while index < head.len() {
        let token = &head[index];
        if token == "--settings" {
            index += 2;
            continue;
        }
        if !token.starts_with("--settings=") {
            kept.push(token.clone());
        }
        index += 1;
    }
    kept.push("--settings".to_owned());
    kept.push(settings.to_owned());
    kept.extend(tail.iter().cloned());
    kept
}

/// Merges caller inline or file `--settings` with launcher hooks without replacing any caller hook.
///
/// # Errors
///
/// Returns a descriptive error string when caller `--settings` is missing, unreadable, invalid JSON, or incompatible.
pub fn combine_caller_settings(
    passthrough: &[String],
    launcher_settings: &str,
    read: &dyn Fn(&str) -> Result<Option<String>, SystemFault>,
) -> Result<String, String> {
    let (head, _) = split_terminator(passthrough);
    let mut argument: Option<String> = None;
    let mut index = 0usize;
    while index < head.len() {
        let token = &head[index];
        if token == "--settings" {
            argument = head.get(index + 1).cloned();
            index += 2;
            continue;
        }
        if let Some(inline) = token.strip_prefix("--settings=") {
            argument = Some(inline.to_owned());
        }
        index += 1;
    }
    let Some(arg) = argument.filter(|a| !a.is_empty()) else {
        return Err("--settings requires a JSON object or settings file".to_owned());
    };
    let contents = if arg.trim_start_matches(is_js_space).starts_with('{') {
        arg
    } else {
        read(&arg)
            .map_err(|fault| fault.to_string())?
            .ok_or_else(|| format!("cannot read settings file {arg}"))?
    };
    let caller: Value = serde_json::from_str(&contents)
        .map_err(|_| "settings must be JSON objects with launcher hooks".to_owned())?;
    let added: Value = serde_json::from_str(launcher_settings)
        .map_err(|_| "settings must be JSON objects with launcher hooks".to_owned())?;
    let Some(caller_obj) = caller.as_object() else {
        return Err("settings must be JSON objects with launcher hooks".to_owned());
    };
    let Some(added_obj) = added.as_object() else {
        return Err("settings must be JSON objects with launcher hooks".to_owned());
    };
    let Some(added_hooks) = added_obj.get("hooks").and_then(Value::as_object) else {
        return Err("settings must be JSON objects with launcher hooks".to_owned());
    };
    let mut hooks = match caller_obj.get("hooks") {
        None => Map::new(),
        Some(v) => v
            .as_object()
            .cloned()
            .ok_or_else(|| "settings hooks must be an object".to_owned())?,
    };
    for (event, added_val) in added_hooks {
        let added_arr = added_val
            .as_array()
            .ok_or_else(|| format!("settings hooks for {event} must be arrays"))?;
        let mut combined = match hooks.get(event) {
            None => Vec::new(),
            Some(existing) => existing
                .as_array()
                .cloned()
                .ok_or_else(|| format!("settings hooks for {event} must be arrays"))?,
        };
        combined.extend(added_arr.iter().cloned());
        hooks.insert(event.clone(), Value::Array(combined));
    }

    let mut merged = caller_obj.clone();
    for (k, v) in added_obj {
        merged.insert(k.clone(), v.clone());
    }
    merged.insert("hooks".to_owned(), Value::Object(hooks));
    serde_json::to_string(&Value::Object(merged)).map_err(|e| e.to_string())
}

/// Merges disjoint `--settings` JSON parts, returning `None` when all parts are `None`.
///
/// # Errors
///
/// Returns an error string when a part is not a JSON object or two parts set the same top-level key.
pub fn merge_settings(parts: &[Option<&str>]) -> Result<Option<String>, String> {
    let mut merged = Map::new();
    let mut any = false;
    for part in parts.iter().flatten() {
        let parsed: Value = serde_json::from_str(part)
            .map_err(|_| "a launch's settings part is not a JSON object".to_owned())?;
        let Some(obj) = parsed.as_object() else {
            return Err("a launch's settings part is not a JSON object".to_owned());
        };
        for (key, value) in obj {
            if merged.contains_key(key) {
                return Err(format!("two launch settings parts both set \"{key}\""));
            }
            merged.insert(key.clone(), value.clone());
        }
        any = true;
    }
    if !any {
        return Ok(None);
    }
    serde_json::to_string(&Value::Object(merged))
        .map(Some)
        .map_err(|e| e.to_string())
}

fn opens_picker(passthrough: &[String]) -> bool {
    let (head, _) = split_terminator(passthrough);
    head.iter().enumerate().any(|(index, token)| {
        (token == "--resume" || token == "-r")
            && head.get(index + 1).is_none_or(|next| next.starts_with('-'))
    })
}

fn is_print_run(passthrough: &[String]) -> bool {
    let (head, _) = split_terminator(passthrough);
    head.iter().any(|token| token == "-p" || token == "--print")
}

fn is_plain_conversation_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// Initial conversation outcome for a supervised launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitialConversationOutcome {
    Supervisable {
        session_id: String,
        conversation: ClaudeConversation,
    },
    Unsupervisable {
        reason: &'static str,
    },
}

/// Determines the conversation id and supervision mode from `passthrough`.
///
/// # Errors
///
/// Returns the fault of `latest_id`, which is asked only for a launch that continues the latest conversation.
pub fn initial_conversation_of(
    passthrough: &[String],
    new_id: &dyn Fn() -> String,
    latest_id: &dyn Fn() -> Result<Option<String>, SystemFault>,
) -> Result<InitialConversationOutcome, SystemFault> {
    if is_print_run(passthrough) {
        return Ok(InitialConversationOutcome::Unsupervisable {
            reason: "a print run ends by itself",
        });
    }
    if let Some(target) = resume_target_of(passthrough) {
        return Ok(match target {
            ResumeTarget::Id(id) => {
                if is_plain_conversation_id(&id) {
                    InitialConversationOutcome::Supervisable {
                        session_id: id,
                        conversation: ClaudeConversation::AsGiven,
                    }
                } else {
                    InitialConversationOutcome::Unsupervisable {
                        reason: "the conversation id is not a plain identifier",
                    }
                }
            }
            ResumeTarget::Latest => match latest_id()? {
                None => InitialConversationOutcome::Unsupervisable {
                    reason: "there is no conversation in this directory to continue",
                },
                Some(latest) => {
                    if is_plain_conversation_id(&latest) {
                        InitialConversationOutcome::Supervisable {
                            session_id: latest,
                            conversation: ClaudeConversation::Resume,
                        }
                    } else {
                        InitialConversationOutcome::Unsupervisable {
                            reason: "the latest conversation's id is not a plain identifier",
                        }
                    }
                }
            },
        });
    }
    if opens_picker(passthrough) {
        return Ok(InitialConversationOutcome::Unsupervisable {
            reason: "the conversation picker names no conversation until one is chosen",
        });
    }
    Ok(InitialConversationOutcome::Supervisable {
        session_id: new_id(),
        conversation: ClaudeConversation::Start,
    })
}
