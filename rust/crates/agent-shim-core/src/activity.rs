//! What a session's transcript says about what the session is doing: the latest tool calls, agents and todo list, and the skills and MCP servers used, folded one record at a time in file order.

use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use crate::json_read::{array, flag, number, optional, required, strict, text as json_text};
use crate::record::{content_blocks, input_of, message_id, record_time_ms, text};
use crate::sanitise::{is_js_space, visible_display_text};
use crate::sha256::{base64url, sha256};

const BYTES_PER_KIBIBYTE: usize = 1024;
/// The most tool calls the state keeps: the line of tools shows what the session has just been doing, so older calls are forgotten as newer ones arrive. It is also the most results kept while they wait for their calls.
pub const MAX_TRACKED_TOOL_CALLS: usize = 20;
/// The most agent calls the state keeps, for the same reason.
pub const MAX_TRACKED_AGENTS: usize = 10;
/// The most items of a todo list the state keeps.
pub const MAX_TRACKED_TODOS: usize = 200;
/// The most characters of any one text the state keeps: all of them are cut to a few dozen columns when drawn.
pub const MAX_STORED_TEXT_CHARS: usize = 200;

const CALL_MEMORY_BYTES: usize = 64 * BYTES_PER_KIBIBYTE;
const CALL_MEMORY_COPIES: usize = 2;
const SKIPPED_MEMORY_BYTES: usize = 4 * BYTES_PER_KIBIBYTE;
const NAME_MEMORY_BYTES: usize = 16 * BYTES_PER_KIBIBYTE;
/// The two quotes and the comma that a string takes in a JSON array, beside the string.
const QUOTES_AND_COMMA_BYTES: usize = 3;
const ARRAY_BRACKET_BYTES: usize = 2;
const ARRAY_COMMA_BYTES: usize = 1;
/// The characters a call's time is kept in, in base 36 and padded to a fixed width so that times compare as text.
const CALL_TIME_CHARS: usize = 9;
const CALL_TIME_RADIX: u32 = 36;
const SESSION_CALLS_BOUND_BITS: f64 = 20.0;
const SESSION_LOSS_TOLERANCE_BITS: f64 = 10.0;
const DIGEST_BITS_PER_CHAR: f64 = 6.0;
/// The largest share of the timed calls remembered after a forgotten call that may be older than it for the call to be in order.
const MAX_OLDER_SHARE: f64 = 0.5;

fn remembered_call_bytes(digest_chars: usize) -> usize {
    digest_chars + CALL_TIME_CHARS + QUOTES_AND_COMMA_BYTES
}

fn calls_remembered(digest_chars: usize) -> usize {
    CALL_MEMORY_BYTES / (CALL_MEMORY_COPIES * remembered_call_bytes(digest_chars))
}

fn calls_skipped_at_most(digest_chars: usize) -> usize {
    SKIPPED_MEMORY_BYTES / (CALL_MEMORY_COPIES * remembered_call_bytes(digest_chars))
}

fn names_counted(digest_chars: usize) -> usize {
    NAME_MEMORY_BYTES / (digest_chars + QUOTES_AND_COMMA_BYTES)
}

/// The shortest digest, in characters, of more than `bits_beyond_entries + log2(entries)` bits, where `entries_at(chars)` is how many entries fit when the digest has `chars` characters: with that many bits a single new digest matches one of the entries kept by chance with a probability below two to the minus `bits_beyond_entries`.
pub fn shortest_digest_chars(
    bits_beyond_entries: f64,
    entries_at: impl Fn(usize) -> usize,
) -> usize {
    let mut chars = 1;
    while DIGEST_BITS_PER_CHAR * chars as f64
        <= bits_beyond_entries + (entries_at(chars) as f64).log2()
    {
        chars += 1;
    }
    chars
}

/// The sizes the memory of calls and names is bounded by, each derived from the bounds above.
struct Limits {
    digest_chars: usize,
    remembered_calls: usize,
    skipped_calls: usize,
    counted_names: usize,
}

fn limits() -> &'static Limits {
    static LIMITS: OnceLock<Limits> = OnceLock::new();
    LIMITS.get_or_init(|| {
        let digest_chars = shortest_digest_chars(
            SESSION_CALLS_BOUND_BITS + SESSION_LOSS_TOLERANCE_BITS,
            |chars| {
                (calls_remembered(chars) + calls_skipped_at_most(chars)).max(names_counted(chars))
            },
        );
        Limits {
            digest_chars,
            remembered_calls: calls_remembered(digest_chars),
            skipped_calls: calls_skipped_at_most(digest_chars),
            counted_names: names_counted(digest_chars),
        }
    })
}

/// How long Claude Code lets a Bash command run when the call names no timeout, and the most it lets one be given.
pub const BASH_DEFAULT_TIMEOUT_MS: f64 = 120_000.0;
pub const BASH_MAX_TIMEOUT_MS: f64 = 600_000.0;
/// The longest an agent can have run without an end and still be taken for running: a day.
pub const MAX_LIVE_AGENT_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// The positive whole number the environment variable `name` holds, else `fallback`.
fn timeout_from_env(
    env: &std::collections::BTreeMap<String, String>,
    name: &str,
    fallback: f64,
) -> f64 {
    let value = env
        .get(name)
        .map(|text| text.trim())
        .and_then(crate::numbers::js_number);
    value
        .filter(|number| number.fract() == 0.0 && *number > 0.0)
        .unwrap_or(fallback)
}

/// The longest a Bash call can have run and still be taken for running: the larger of the default and the maximum timeout, as the statusline's own environment sets them or else the documented defaults.
pub fn bash_live_limit_ms(env: &std::collections::BTreeMap<String, String>) -> f64 {
    timeout_from_env(env, "BASH_DEFAULT_TIMEOUT_MS", BASH_DEFAULT_TIMEOUT_MS).max(timeout_from_env(
        env,
        "BASH_MAX_TIMEOUT_MS",
        BASH_MAX_TIMEOUT_MS,
    ))
}

const AGENT_TOOLS: [&str; 2] = ["Task", "Agent"];
const TODO_WRITE_TOOL: &str = "TodoWrite";
const TASK_CREATE_TOOL: &str = "TaskCreate";
const TASK_UPDATE_TOOL: &str = "TaskUpdate";
const SKILL_TOOL: &str = "Skill";
const BASH_TOOL: &str = "Bash";
/// The statuses of an agent call's result that say the agent goes on running after the call returns.
const STILL_RUNNING_STATUSES: [&str; 2] = ["async_launched", "teammate_spawned"];

/// A tool call being tracked.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub target: Option<String>,
    pub started_at_ms: Option<f64>,
    pub ended_at_ms: Option<f64>,
    pub failed: bool,
    pub abandoned: bool,
}

/// An agent call being tracked.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentCall {
    pub id: String,
    pub kind: Option<String>,
    pub model: Option<String>,
    pub description: Option<String>,
    pub started_at_ms: Option<f64>,
    pub ended_at_ms: Option<f64>,
    pub background: bool,
    pub abandoned: bool,
    pub announced_at_ms: Option<f64>,
}

/// The outcome of a tool call whose call has not been read yet.
#[derive(Clone, Debug, PartialEq)]
pub struct CallResult {
    pub id: String,
    pub at_ms: Option<f64>,
    pub failed: bool,
    pub resolved_model: Option<String>,
    pub is_async: bool,
    pub task_id: Option<String>,
    pub announced: bool,
}

/// A todo item.
#[derive(Clone, Debug, PartialEq)]
pub struct Todo {
    pub content: String,
    pub status: &'static str,
    pub id: Option<String>,
    pub pending_call_id: Option<String>,
}

/// The facts that are the newest value of something, so the end of the transcript settles them whatever came before.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityLatest {
    pub tools: Vec<ToolCall>,
    pub agents: Vec<AgentCall>,
    pub todos: Vec<Todo>,
    pub todos_replaced: bool,
    pub todos_edited: bool,
    pub unmatched_results: Vec<CallResult>,
    pub remembered_calls: Vec<String>,
    pub skipped_calls: Vec<String>,
    pub forgotten_up_to_ms: Option<f64>,
    pub response_key: Option<String>,
}

/// The distinct names of one kind used, in the order first used: the first few whole, and the digests of the rest, for the count.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NameSet {
    pub names: Vec<String>,
    pub others: Vec<String>,
    pub overflowed: bool,
}

/// Everything the activity facts are folded from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityState {
    pub skills: NameSet,
    pub mcp_servers: NameSet,
    pub latest: ActivityLatest,
}

/// `text` cut to the most characters the state keeps of a text, between characters a person sees. The text is first cut to twice that many UTF-16 code units, which only bounds the work of finding the characters; a pair of code units is never split.
fn stored(text: &str) -> String {
    let mut units = 0;
    let bounded: String = text
        .chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= MAX_STORED_TEXT_CHARS * 2
        })
        .collect();
    crate::graphemes::leading_graphemes(&bounded, MAX_STORED_TEXT_CHARS).concat()
}

/// The field `key` of `input` when it is text with characters, else nothing.
fn string_field<'a>(input: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    input?.get(key)?.as_str().filter(|value| !value.is_empty())
}

/// What a tool call acts on, from its input: a file for the tools that read or change one, the pattern of a search, the skill a `Skill` call runs, and a command, with its white space collapsed.
fn target_of(name: &str, input: Option<&Map<String, Value>>) -> Option<String> {
    match name {
        "Read" | "Write" | "Edit" => string_field(input, "file_path")
            .or_else(|| string_field(input, "path"))
            .map(str::to_owned),
        "Glob" | "Grep" => string_field(input, "pattern").map(str::to_owned),
        SKILL_TOOL => string_field(input, "skill").map(str::to_owned),
        BASH_TOOL => {
            let command = string_field(input, "command")?
                .split(is_js_space)
                .filter(|piece| !piece.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if command.is_empty() {
                None
            } else {
                Some(command)
            }
        }
        _ => None,
    }
}

/// A todo's status as the client may spell it, or `None` for a spelling that is none of them.
fn todo_status_of(status: Option<&Value>) -> Option<&'static str> {
    match status?.as_str()? {
        "pending" | "not_started" => Some("pending"),
        "in_progress" | "running" => Some("in_progress"),
        "completed" | "complete" | "done" => Some("completed"),
        _ => None,
    }
}

/// The list `TodoWrite` wrote, with the identifiers of the list it replaces kept on the items that still have their words: an item written again keeps the name later updates know it by, and two items with the same words each keep their own.
fn replaced_todos(previous: &[Todo], written: &[Value]) -> Vec<Todo> {
    let mut ids_by_content: Vec<(String, Vec<String>)> = Vec::new();
    for item in previous {
        if let Some(id) = &item.id {
            match ids_by_content
                .iter_mut()
                .find(|(content, _)| *content == item.content)
            {
                Some((_, ids)) => ids.push(id.clone()),
                None => ids_by_content.push((item.content.clone(), vec![id.clone()])),
            }
        }
    }
    let start = written.len().saturating_sub(MAX_TRACKED_TODOS);
    written[start..]
        .iter()
        .filter_map(|entry| {
            let content = stored(entry.as_object()?.get("content")?.as_str()?);
            let id = ids_by_content
                .iter_mut()
                .find(|(known, _)| *known == content)
                .and_then(|(_, ids)| {
                    if ids.is_empty() {
                        None
                    } else {
                        Some(ids.remove(0))
                    }
                });
            let status = todo_status_of(entry.get("status")).unwrap_or("pending");
            Some(Todo {
                content,
                status,
                id,
                pending_call_id: None,
            })
        })
        .collect()
}

/// The item a `TaskUpdate` names, by the identifier the client gave its task.
fn todo_index_of(todos: &[Todo], task_id: Option<&Value>) -> Option<usize> {
    let wanted = match task_id? {
        Value::String(text) => text.clone(),
        Value::Number(number) => crate::numbers::js_number_string(number.as_f64()?),
        _ => return None,
    };
    todos
        .iter()
        .position(|item| item.id.as_deref() == Some(wanted.as_str()))
}

struct ToolUse<'a> {
    id: &'a str,
    name: &'a str,
    input: Option<&'a Map<String, Value>>,
}

/// The todo list after a call to a tool that edits it.
fn fold_todo_call(mut state: ActivityLatest, call: &ToolUse<'_>) -> ActivityLatest {
    let input = call.input;
    if call.name == TODO_WRITE_TOOL {
        if let Some(written) = input
            .and_then(|input| input.get("todos"))
            .and_then(Value::as_array)
        {
            state.todos = replaced_todos(&state.todos, written);
            state.todos_replaced = true;
        }
        return state;
    }
    if call.name == TASK_CREATE_TOOL {
        let content = stored(
            string_field(input, "subject")
                .or_else(|| string_field(input, "description"))
                .unwrap_or(""),
        );
        let status =
            todo_status_of(input.and_then(|input| input.get("status"))).unwrap_or("pending");
        state.todos.push(Todo {
            content,
            status,
            id: None,
            pending_call_id: Some(call.id.to_owned()),
        });
        let excess = state.todos.len().saturating_sub(MAX_TRACKED_TODOS);
        state.todos.drain(..excess);
        state.todos_edited = true;
        return state;
    }
    state.todos_edited = true;
    let Some(index) = todo_index_of(&state.todos, input.and_then(|input| input.get("taskId")))
    else {
        return state;
    };
    if input
        .and_then(|input| input.get("status"))
        .and_then(Value::as_str)
        == Some("deleted")
    {
        state.todos.remove(index);
        return state;
    }
    let subject = string_field(input, "subject");
    let current = &mut state.todos[index];
    current.status =
        todo_status_of(input.and_then(|input| input.get("status"))).unwrap_or(current.status);
    if let Some(subject) = subject {
        current.content = stored(subject);
    }
    state
}

/// The digest of a call id or a name, which is all the state keeps of one it only counts.
fn digest_of(id: &str) -> String {
    base64url(&sha256(id.as_bytes()))
        .chars()
        .take(limits().digest_chars)
        .collect()
}

/// A call's time as it is kept in a memory entry: fixed width so that times compare as text, and nothing for a time that is unknown or does not fit.
fn time_key_of(at_ms: Option<f64>) -> String {
    let Some(at_ms) = at_ms.filter(|at| *at >= 0.0) else {
        return String::new();
    };
    let mut remaining = at_ms as u64;
    let mut digits: Vec<char> = Vec::new();
    while remaining > 0 {
        digits.push(
            char::from_digit(
                (remaining % u64::from(CALL_TIME_RADIX)) as u32,
                CALL_TIME_RADIX,
            )
            .unwrap_or('0'),
        );
        remaining /= u64::from(CALL_TIME_RADIX);
    }
    if digits.is_empty() {
        digits.push('0');
    }
    if digits.len() > CALL_TIME_CHARS {
        return String::new();
    }
    let key: String = digits.iter().rev().collect();
    format!("{key:0>CALL_TIME_CHARS$}")
}

fn time_key_of_entry(entry: &str) -> &str {
    entry.get(limits().digest_chars..).unwrap_or("")
}

/// `parseInt(key, 36)` of a time key: `None` for the empty key.
fn parse_time_key(key: &str) -> Option<f64> {
    if key.is_empty() {
        return None;
    }
    u64::from_str_radix(key, CALL_TIME_RADIX)
        .ok()
        .map(|value| value as f64)
}

/// True when the call `id`, written at `at_ms`, has been read before: it is remembered or skipped, or it is no newer than the newest in-order call forgotten.
fn is_remembered(state: &ActivityLatest, id: &str, at_ms: Option<f64>) -> bool {
    if let (Some(at), Some(floor)) = (at_ms, state.forgotten_up_to_ms)
        && at <= floor
    {
        return true;
    }
    let digest = digest_of(id);
    state
        .remembered_calls
        .iter()
        .any(|entry| entry.starts_with(&digest))
        || state
            .skipped_calls
            .iter()
            .any(|entry| entry.starts_with(&digest))
}

/// The entries that the floor has not passed, which are the ones the floor does not recognise already.
fn beyond_floor(entries: &[String], floor: Option<f64>) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            floor.is_none_or(|floor| {
                parse_time_key(time_key_of_entry(entry)).is_some_and(|time| time > floor)
            })
        })
        .cloned()
        .collect()
}

/// The state remembering the call `id` written at `at_ms`. When the memory is full the oldest call remembered is forgotten, and it has a time to give. If it was in order, that time becomes the one up to which every call is history; if not, its digest and time are kept apart, so that a replay of it is still recognised.
fn remember(mut state: ActivityLatest, id: &str, at_ms: Option<f64>) -> ActivityLatest {
    let limits = limits();
    let mut all = state.remembered_calls.clone();
    all.push(format!("{}{}", digest_of(id), time_key_of(at_ms)));
    let split = all.len().saturating_sub(limits.remembered_calls);
    let forgotten = all.first().filter(|_| split > 0).cloned();
    let kept: Vec<String> = all[split..].to_vec();
    state.remembered_calls = kept.clone();
    let Some(forgotten) = forgotten else {
        return state;
    };
    let forgotten_key = time_key_of_entry(&forgotten).to_owned();
    if forgotten_key.is_empty() {
        return state;
    }
    let kept_times: Vec<&str> = kept
        .iter()
        .map(|entry| time_key_of_entry(entry))
        .filter(|key| !key.is_empty())
        .collect();
    let older = kept_times
        .iter()
        .filter(|key| **key < forgotten_key.as_str())
        .count();
    if older as f64 <= kept_times.len() as f64 * MAX_OLDER_SHARE {
        let time = parse_time_key(&forgotten_key).unwrap_or(f64::NEG_INFINITY);
        let floor = state
            .forgotten_up_to_ms
            .map_or(time, |known| known.max(time));
        state.skipped_calls = beyond_floor(&state.skipped_calls, Some(floor));
        state.forgotten_up_to_ms = Some(floor);
        return state;
    }
    let mut skipped = state.skipped_calls.clone();
    skipped.push(forgotten);
    let mut skipped = beyond_floor(&skipped, state.forgotten_up_to_ms);
    let excess = skipped.len().saturating_sub(limits.skipped_calls);
    skipped.drain(..excess);
    state.skipped_calls = skipped;
    state
}

/// The latest-state activity before any record has been read, remembering the calls `earlier` has: for folding a later part of the transcript on its own, so that the history it repeats from the part `earlier` was folded from is not read as new.
pub fn replay_memory_of(earlier: &ActivityLatest) -> ActivityLatest {
    ActivityLatest {
        remembered_calls: earlier.remembered_calls.clone(),
        skipped_calls: earlier.skipped_calls.clone(),
        forgotten_up_to_ms: earlier.forgotten_up_to_ms,
        ..ActivityLatest::default()
    }
}

/// The state after a tool call, and the results that were written ahead of it, applied in the order they were read.
fn fold_tool_use(state: ActivityLatest, call: &ToolUse<'_>, at_ms: Option<f64>) -> ActivityLatest {
    let mut added = fold_tracked_call(state, call, at_ms);
    let waiting: Vec<CallResult> = added
        .unmatched_results
        .iter()
        .filter(|result| result.id == call.id)
        .cloned()
        .collect();
    added
        .unmatched_results
        .retain(|result| result.id != call.id);
    waiting.iter().fold(added, |folded, result| {
        apply_result(&folded, result).unwrap_or(folded)
    })
}

fn keep_last<T>(items: &mut Vec<T>, most: usize) {
    let excess = items.len().saturating_sub(most);
    items.drain(..excess);
}

/// The state after a tool call: an agent, an edit to the todo list, or a tool call to track.
fn fold_tracked_call(
    mut state: ActivityLatest,
    call: &ToolUse<'_>,
    at_ms: Option<f64>,
) -> ActivityLatest {
    if AGENT_TOOLS.contains(&call.name) {
        let input = call.input;
        let background = input
            .and_then(|input| input.get("run_in_background"))
            .is_some_and(|flag| flag.as_bool() == Some(true) || flag.as_str() == Some("true"));
        state.agents.push(AgentCall {
            id: call.id.to_owned(),
            kind: string_field(input, "subagent_type").map(stored),
            model: string_field(input, "model").map(stored),
            description: string_field(input, "description").map(stored),
            started_at_ms: at_ms,
            ended_at_ms: None,
            background,
            abandoned: false,
            announced_at_ms: None,
        });
        keep_last(&mut state.agents, MAX_TRACKED_AGENTS);
        return state;
    }
    if matches!(
        call.name,
        TODO_WRITE_TOOL | TASK_CREATE_TOOL | TASK_UPDATE_TOOL
    ) {
        return fold_todo_call(state, call);
    }
    state.tools.push(ToolCall {
        id: call.id.to_owned(),
        name: stored(call.name),
        target: target_of(call.name, call.input).map(|target| stored(&target)),
        started_at_ms: at_ms,
        ended_at_ms: None,
        failed: false,
        abandoned: false,
    });
    keep_last(&mut state.tools, MAX_TRACKED_TOOL_CALLS);
    state
}

/// The state with `result` applied to the tracked call it answers. `None` when no tracked call has the result's id.
fn apply_result(state: &ActivityLatest, result: &CallResult) -> Option<ActivityLatest> {
    let answers_agent = state.agents.iter().any(|agent| agent.id == result.id);
    let unanswerable = if result.announced {
        !answers_agent
    } else {
        !state.tools.iter().any(|tool| tool.id == result.id)
            && !answers_agent
            && !state
                .todos
                .iter()
                .any(|item| item.pending_call_id.as_deref() == Some(result.id.as_str()))
    };
    if unanswerable {
        return None;
    }
    let mut next = state.clone();
    for tool in next.tools.iter_mut().filter(|tool| tool.id == result.id) {
        if let Some(at) = result.at_ms {
            tool.ended_at_ms = Some(at);
        }
        if result.failed {
            tool.failed = true;
        }
    }
    for agent in next.agents.iter_mut().filter(|agent| agent.id == result.id) {
        if result.announced {
            if let Some(at) = result.at_ms {
                if agent.background {
                    agent.ended_at_ms = Some(at);
                } else {
                    agent.announced_at_ms = Some(at);
                }
            }
            continue;
        }
        let background = agent.background || result.is_async;
        if let Some(model) = &result.resolved_model {
            agent.model = Some(stored(model));
        }
        let ended = if background {
            agent.announced_at_ms
        } else {
            result.at_ms
        };
        if background {
            agent.background = true;
        }
        if let Some(ended) = ended {
            agent.ended_at_ms = Some(ended);
        }
    }
    // A task made with an identifier the list already has begins a new list: the client numbers from one again once its list is empty, so the earlier tasks are gone.
    let restarted = state.todos.iter().any(|item| {
        item.pending_call_id.as_deref() == Some(result.id.as_str())
            && !result.failed
            && result.task_id.as_ref().is_some_and(|task| {
                state
                    .todos
                    .iter()
                    .any(|other| other.id.as_ref() == Some(task))
            })
    });
    let kept: Vec<Todo> = if restarted {
        state
            .todos
            .iter()
            .filter(|item| item.pending_call_id.is_some())
            .cloned()
            .collect()
    } else {
        state.todos.clone()
    };
    next.todos = kept
        .into_iter()
        .filter_map(|item| {
            if item.pending_call_id.as_deref() != Some(result.id.as_str()) {
                return Some(item);
            }
            if result.failed {
                return None;
            }
            result.task_id.clone().map(|id| Todo {
                content: item.content,
                status: item.status,
                id: Some(id),
                pending_call_id: None,
            })
        })
        .collect();
    Some(next)
}

/// The state after a tool call's result: applied to its call, or kept until the call is read when the result was written first.
fn fold_tool_result(state: ActivityLatest, result: CallResult) -> ActivityLatest {
    if let Some(applied) = apply_result(&state, &result) {
        return applied;
    }
    if is_remembered(&state, &result.id, result.at_ms) {
        return state;
    }
    let mut next = state;
    next.unmatched_results.push(result);
    keep_last(&mut next.unmatched_results, MAX_TRACKED_TOOL_CALLS);
    next
}

/// The identifier of the task a `TaskCreate` result reports making, from its text or, when the record holds that one result, from the task the client stamps on the record.
fn created_task_id(content: Option<&Value>, outcome: Option<&Value>) -> Option<String> {
    let text = match content {
        Some(Value::String(text)) => Some(text.as_str()),
        Some(Value::Array(parts)) => parts.iter().find_map(|part| text(part, "text")),
        _ => None,
    };
    let named = text.and_then(|text| {
        let rest = text.strip_prefix("Task #")?;
        let end = rest
            .find(|ch: char| is_js_space(ch) || ch == ':')
            .unwrap_or(rest.len());
        (end > 0 && rest[end..].starts_with(" created")).then(|| rest[..end].to_owned())
    });
    named.or_else(|| match outcome?.get("task")?.get("id")? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(crate::numbers::js_number_string(number.as_f64()?)),
        _ => None,
    })
}

/// The text between `<tag>` and `</tag>` in `content`, the first time they stand around at least one character other than `<`.
fn tagged<'a>(content: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut from = 0;
    while let Some(found) = content[from..].find(&open) {
        let start = from + found + open.len();
        let inner_len = content[start..].find('<').unwrap_or(content.len() - start);
        if inner_len > 0 && content[start + inner_len..].starts_with(&close) {
            return Some(&content[start..start + inner_len]);
        }
        from += found + 1;
    }
    None
}

/// The calls with no result marked as abandoned, for the agents all but those started in the background.
fn with_unanswered(state: &mut ActivityLatest) {
    for tool in state
        .tools
        .iter_mut()
        .filter(|tool| tool.ended_at_ms.is_none())
    {
        tool.abandoned = true;
    }
    for agent in state
        .agents
        .iter_mut()
        .filter(|agent| agent.ended_at_ms.is_none() && !agent.background)
    {
        agent.abandoned = true;
    }
}

/// The latest-state activity after one more transcript record (a JSON object), read in file order. The records of a subagent are left out of all of it: they belong to a conversation of its own, whose calls and todo list are not the session's.
pub fn fold_activity_latest(state: &ActivityLatest, record: &Value) -> ActivityLatest {
    if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return state.clone();
    }
    let at_ms = record_time_ms(record);
    let mut next = state.clone();
    if text(record, "type") == Some("queue-operation")
        && text(record, "operation") == Some("enqueue")
        && let (Some(content), Some(at)) = (text(record, "content"), at_ms)
        && let Some(tool_use_id) = tagged(content, "tool-use-id")
        && tagged(content, "task-id").is_some()
    {
        next = fold_tool_result(
            next,
            CallResult {
                id: tool_use_id.to_owned(),
                at_ms: Some(at),
                failed: false,
                resolved_model: None,
                is_async: false,
                task_id: None,
                announced: true,
            },
        );
    }
    let response_key = if text(record, "type") == Some("assistant") {
        message_id(record).or_else(|| text(record, "requestId"))
    } else {
        None
    };
    if let Some(key) = response_key
        && next.response_key.as_deref() != Some(key)
    {
        if next.response_key.is_some() {
            with_unanswered(&mut next);
        }
        next.response_key = Some(key.to_owned());
    }
    let Some(content) = content_blocks(record) else {
        return next;
    };
    let result_count = content
        .iter()
        .filter(|block| text(block, "type") == Some("tool_result"))
        .count();
    let kind = text(record, "type");
    for block in content {
        let block_type = text(block, "type");
        if kind == Some("assistant")
            && block_type == Some("tool_use")
            && let (Some(id), Some(name)) = (text(block, "id"), text(block, "name"))
            && !is_remembered(&next, id, at_ms)
        {
            next = fold_tool_use(
                remember(next, id, at_ms),
                &ToolUse {
                    id,
                    name,
                    input: input_of(block),
                },
                at_ms,
            );
        } else if kind == Some("user")
            && block_type == Some("tool_result")
            && let Some(tool_use_id) = text(block, "tool_use_id")
        {
            let outcome = if result_count == 1 {
                record
                    .get("toolUseResult")
                    .filter(|outcome| outcome.is_object())
            } else {
                None
            };
            let is_async = outcome.is_some_and(|outcome| {
                outcome.get("isAsync").and_then(Value::as_bool) == Some(true)
                    || text(outcome, "status")
                        .is_some_and(|status| STILL_RUNNING_STATUSES.contains(&status))
            });
            next = fold_tool_result(
                next,
                CallResult {
                    id: tool_use_id.to_owned(),
                    at_ms,
                    failed: block.get("is_error").and_then(Value::as_bool) == Some(true),
                    resolved_model: outcome
                        .and_then(|outcome| text(outcome, "resolvedModel"))
                        .map(str::to_owned),
                    is_async,
                    task_id: created_task_id(block.get("content"), outcome),
                    announced: false,
                },
            );
        }
    }
    next
}

/// What a name takes in the cache file as an element of a JSON array: its quoted text in UTF-8, escapes included, and the comma.
fn name_bytes(name: &str) -> usize {
    serde_json::to_string(&[name]).map_or(0, |json| json.len()) - ARRAY_BRACKET_BYTES
        + ARRAY_COMMA_BYTES
}

/// `set` with `name` counted: kept whole while no name has gone to a digest and the names kept whole have room in bytes, else by its digest, and noted as overflowed when the digests are full too.
fn with_name(mut set: NameSet, name: Option<&str>) -> NameSet {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return set;
    };
    if set.names.iter().any(|known| known == name) {
        return set;
    }
    if set.others.is_empty()
        && set.names.iter().map(|kept| name_bytes(kept)).sum::<usize>() + name_bytes(name)
            <= NAME_MEMORY_BYTES
    {
        set.names.push(name.to_owned());
        return set;
    }
    let digest = digest_of(name);
    if set.others.contains(&digest) {
        return set;
    }
    if set.others.len() >= limits().counted_names {
        set.overflowed = true;
        return set;
    }
    set.others.push(digest);
    set
}

/// The server of an MCP tool name, `mcp__<server>__<tool>`: the shortest server name that leaves a tool name after a `__`.
fn mcp_server_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp__")?;
    if rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let mut from = 1;
    while let Some(at) = rest.get(from..).and_then(|tail| tail.find("__")) {
        let end = from + at;
        if rest.len() > end + 2 {
            return Some(&rest[..end]);
        }
        from = end + 1;
    }
    None
}

/// The cumulative activity after one more transcript record, read in file order.
fn fold_activity_cumulative(
    skills: NameSet,
    mcp_servers: NameSet,
    record: &Value,
) -> (NameSet, NameSet) {
    let Some(content) = content_blocks(record) else {
        return (skills, mcp_servers);
    };
    if record.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || text(record, "type") != Some("assistant")
    {
        return (skills, mcp_servers);
    }
    let (mut skills, mut mcp_servers) = (skills, mcp_servers);
    for block in content {
        if text(block, "type") != Some("tool_use") {
            continue;
        }
        let Some(name) = text(block, "name") else {
            continue;
        };
        if name == SKILL_TOOL {
            let skill = string_field(input_of(block), "skill").map(stored);
            skills = with_name(skills, skill.as_deref());
        }
        let server = mcp_server_of(name).map(stored);
        mcp_servers = with_name(mcp_servers, server.as_deref());
    }
    (skills, mcp_servers)
}

/// `state` after one more transcript record, read in file order.
pub fn fold_activity(state: &ActivityState, record: &Value) -> ActivityState {
    let (skills, mcp_servers) =
        fold_activity_cumulative(state.skills.clone(), state.mcp_servers.clone(), record);
    ActivityState {
        skills,
        mcp_servers,
        latest: fold_activity_latest(&state.latest, record),
    }
}

/// A tool call as the line of tools draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallFact {
    pub name: String,
    pub target: Option<String>,
    pub status: &'static str,
}

/// An agent as the row of agents draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentFact {
    pub kind: Option<String>,
    pub model: Option<String>,
    pub description: Option<String>,
    pub status: &'static str,
    pub started_at_ms: Option<f64>,
    pub ended_at_ms: Option<f64>,
}

/// The names of one kind used in a session, and how many there are: `exact` is false when the state had no room to count them all.
#[derive(Clone, Debug, PartialEq)]
pub struct NamesFact {
    pub names: Vec<String>,
    pub total: usize,
    pub exact: bool,
}

/// What the session's transcript says about what the session is doing.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityFacts {
    pub tools: Vec<ToolCallFact>,
    pub skills: NamesFact,
    pub mcp_servers: NamesFact,
    pub agents: Vec<AgentFact>,
    pub todos: Vec<(Option<String>, &'static str)>,
}

/// Whether a call started at `started_at_ms` and not yet ended can still be running at `now_ms`, given the longest such a call can run.
fn is_live(started_at_ms: Option<f64>, now_ms: f64, max_ms: f64) -> bool {
    started_at_ms.is_none_or(|started| now_ms - started <= max_ms)
}

fn visible_names(set: &NameSet) -> NamesFact {
    let mut names: Vec<String> = Vec::new();
    for name in set
        .names
        .iter()
        .map(|name| visible_display_text(name))
        .filter(|name| !name.is_empty())
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    NamesFact {
        total: names.len() + set.others.len(),
        names,
        exact: !set.overflowed,
    }
}

fn non_empty(text: Option<&String>) -> Option<String> {
    text.map(|text| visible_display_text(text))
        .filter(|text| !text.is_empty())
}

/// The facts a state holds at `now_ms`. `newer`, when given, is the latest-state activity folded from the end of the transcript alone while the cumulative facts are still being caught up: the calls the state has read are then not joined to it.
pub fn activity_facts_of(
    state: &ActivityState,
    now_ms: f64,
    bash_ms: f64,
    newer: Option<&ActivityLatest>,
) -> ActivityFacts {
    let latest = newer.map_or_else(
        || state.latest.clone(),
        |newer| ActivityLatest {
            tools: newer.tools.clone(),
            agents: newer.agents.clone(),
            todos: if newer.todos_replaced {
                newer.todos.clone()
            } else {
                Vec::new()
            },
            ..ActivityLatest::default()
        },
    );
    ActivityFacts {
        tools: latest
            .tools
            .iter()
            .filter_map(|tool| {
                let name = visible_display_text(&tool.name);
                let resolved = tool.ended_at_ms.is_some();
                if name.is_empty()
                    || (!resolved
                        && (tool.abandoned
                            || (tool.name == BASH_TOOL
                                && !is_live(tool.started_at_ms, now_ms, bash_ms))))
                {
                    return None;
                }
                let status = if !resolved {
                    "running"
                } else if tool.failed {
                    "error"
                } else {
                    "completed"
                };
                Some(ToolCallFact {
                    name,
                    target: non_empty(tool.target.as_ref()),
                    status,
                })
            })
            .collect(),
        skills: visible_names(&state.skills),
        mcp_servers: visible_names(&state.mcp_servers),
        agents: latest
            .agents
            .iter()
            .filter_map(|agent| {
                let ended = agent.ended_at_ms.is_some();
                if !ended
                    && (agent.abandoned || !is_live(agent.started_at_ms, now_ms, MAX_LIVE_AGENT_MS))
                {
                    return None;
                }
                Some(AgentFact {
                    kind: non_empty(agent.kind.as_ref()),
                    model: non_empty(agent.model.as_ref()),
                    description: non_empty(agent.description.as_ref()),
                    status: if ended { "completed" } else { "running" },
                    started_at_ms: agent.started_at_ms,
                    ended_at_ms: agent.ended_at_ms,
                })
            })
            .collect(),
        todos: latest
            .todos
            .iter()
            .filter(|todo| todo.pending_call_id.is_none())
            .map(|todo| (non_empty(Some(&todo.content)), todo.status))
            .collect(),
    }
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value);
    }
}

fn put_flag(map: &mut Map<String, Value>, key: &str, on: bool) {
    if on {
        map.insert(key.to_owned(), json!(true));
    }
}

impl NameSet {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("names".to_owned(), json!(self.names));
        map.insert("others".to_owned(), json!(self.others));
        put_flag(&mut map, "overflowed", self.overflowed);
        Value::Object(map)
    }
}

impl ActivityLatest {
    /// The state as the cache and the corpus write it.
    pub fn to_json(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|tool| {
                let mut map = Map::new();
                map.insert("id".to_owned(), json!(tool.id));
                map.insert("name".to_owned(), json!(tool.name));
                put(
                    &mut map,
                    "target",
                    tool.target.as_ref().map(|target| json!(target)),
                );
                put(
                    &mut map,
                    "startedAtMs",
                    tool.started_at_ms.map(|at| json!(at)),
                );
                put(&mut map, "endedAtMs", tool.ended_at_ms.map(|at| json!(at)));
                put_flag(&mut map, "failed", tool.failed);
                put_flag(&mut map, "abandoned", tool.abandoned);
                Value::Object(map)
            })
            .collect();
        let agents: Vec<Value> = self
            .agents
            .iter()
            .map(|agent| {
                let mut map = Map::new();
                map.insert("id".to_owned(), json!(agent.id));
                put(
                    &mut map,
                    "type",
                    agent.kind.as_ref().map(|kind| json!(kind)),
                );
                put(
                    &mut map,
                    "model",
                    agent.model.as_ref().map(|model| json!(model)),
                );
                put(
                    &mut map,
                    "description",
                    agent
                        .description
                        .as_ref()
                        .map(|description| json!(description)),
                );
                put(
                    &mut map,
                    "startedAtMs",
                    agent.started_at_ms.map(|at| json!(at)),
                );
                put(&mut map, "endedAtMs", agent.ended_at_ms.map(|at| json!(at)));
                put_flag(&mut map, "background", agent.background);
                put_flag(&mut map, "abandoned", agent.abandoned);
                put(
                    &mut map,
                    "announcedAtMs",
                    agent.announced_at_ms.map(|at| json!(at)),
                );
                Value::Object(map)
            })
            .collect();
        let todos: Vec<Value> = self
            .todos
            .iter()
            .map(|todo| {
                let mut map = Map::new();
                map.insert("content".to_owned(), json!(todo.content));
                map.insert("status".to_owned(), json!(todo.status));
                put(&mut map, "id", todo.id.as_ref().map(|id| json!(id)));
                put(
                    &mut map,
                    "pendingCallId",
                    todo.pending_call_id.as_ref().map(|id| json!(id)),
                );
                Value::Object(map)
            })
            .collect();
        let unmatched: Vec<Value> = self
            .unmatched_results
            .iter()
            .map(|result| {
                let mut map = Map::new();
                map.insert("id".to_owned(), json!(result.id));
                put(&mut map, "atMs", result.at_ms.map(|at| json!(at)));
                put_flag(&mut map, "failed", result.failed);
                put(
                    &mut map,
                    "resolvedModel",
                    result.resolved_model.as_ref().map(|model| json!(model)),
                );
                put_flag(&mut map, "async", result.is_async);
                put(
                    &mut map,
                    "taskId",
                    result.task_id.as_ref().map(|id| json!(id)),
                );
                put_flag(&mut map, "announced", result.announced);
                Value::Object(map)
            })
            .collect();
        let mut map = Map::new();
        map.insert("tools".to_owned(), json!(tools));
        map.insert("agents".to_owned(), json!(agents));
        map.insert("todos".to_owned(), json!(todos));
        put_flag(&mut map, "todosReplaced", self.todos_replaced);
        put_flag(&mut map, "todosEdited", self.todos_edited);
        map.insert("unmatchedResults".to_owned(), json!(unmatched));
        map.insert("rememberedCalls".to_owned(), json!(self.remembered_calls));
        map.insert("skippedCalls".to_owned(), json!(self.skipped_calls));
        put(
            &mut map,
            "forgottenUpToMs",
            self.forgotten_up_to_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "responseKey",
            self.response_key.as_ref().map(|key| json!(key)),
        );
        Value::Object(map)
    }
}

impl ActivityState {
    /// The state as the cache and the corpus write it.
    pub fn to_json(&self) -> Value {
        json!({ "cumulative": { "skills": self.skills.to_json(), "mcpServers": self.mcp_servers.to_json() }, "latest": self.latest.to_json() })
    }
}

impl ActivityFacts {
    /// The facts as the corpus writes them.
    pub fn to_json(&self) -> Value {
        let names = |fact: &NamesFact| json!({ "names": fact.names, "total": fact.total, "exact": fact.exact });
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|tool| {
                let mut map = Map::new();
                map.insert("name".to_owned(), json!(tool.name));
                put(
                    &mut map,
                    "target",
                    tool.target.as_ref().map(|target| json!(target)),
                );
                map.insert("status".to_owned(), json!(tool.status));
                Value::Object(map)
            })
            .collect();
        let agents: Vec<Value> = self
            .agents
            .iter()
            .map(|agent| {
                let mut map = Map::new();
                put(
                    &mut map,
                    "type",
                    agent.kind.as_ref().map(|kind| json!(kind)),
                );
                put(
                    &mut map,
                    "model",
                    agent.model.as_ref().map(|model| json!(model)),
                );
                put(
                    &mut map,
                    "description",
                    agent
                        .description
                        .as_ref()
                        .map(|description| json!(description)),
                );
                map.insert("status".to_owned(), json!(agent.status));
                put(
                    &mut map,
                    "startedAtMs",
                    agent.started_at_ms.map(|at| json!(at)),
                );
                put(&mut map, "endedAtMs", agent.ended_at_ms.map(|at| json!(at)));
                Value::Object(map)
            })
            .collect();
        let todos: Vec<Value> = self
            .todos
            .iter()
            .map(|(content, status)| {
                let mut map = Map::new();
                put(
                    &mut map,
                    "content",
                    content.as_ref().map(|content| json!(content)),
                );
                map.insert("status".to_owned(), json!(status));
                Value::Object(map)
            })
            .collect();
        json!({ "tools": tools, "skills": names(&self.skills), "mcpServers": names(&self.mcp_servers), "agents": agents, "todos": todos })
    }
}

/// The sizes the memory of calls and names is bounded by, as the corpus records them.
pub fn limits_json() -> Value {
    let limits = limits();
    json!({ "callDigestChars": limits.digest_chars, "maxRememberedCalls": limits.remembered_calls, "maxSkippedCalls": limits.skipped_calls, "maxCountedNames": limits.counted_names })
}

fn read_tool_call(value: &Value) -> Option<ToolCall> {
    let map = strict(
        value,
        &[
            "id",
            "name",
            "target",
            "startedAtMs",
            "endedAtMs",
            "failed",
            "abandoned",
        ],
    )?;
    Some(ToolCall {
        id: required(map, "id", json_text)?,
        name: required(map, "name", json_text)?,
        target: optional(map, "target", json_text)?,
        started_at_ms: optional(map, "startedAtMs", number)?,
        ended_at_ms: optional(map, "endedAtMs", number)?,
        failed: flag(map, "failed")?,
        abandoned: flag(map, "abandoned")?,
    })
}

fn read_agent_call(value: &Value) -> Option<AgentCall> {
    let map = strict(
        value,
        &[
            "id",
            "type",
            "model",
            "description",
            "startedAtMs",
            "endedAtMs",
            "background",
            "abandoned",
            "announcedAtMs",
        ],
    )?;
    Some(AgentCall {
        id: required(map, "id", json_text)?,
        kind: optional(map, "type", json_text)?,
        model: optional(map, "model", json_text)?,
        description: optional(map, "description", json_text)?,
        started_at_ms: optional(map, "startedAtMs", number)?,
        ended_at_ms: optional(map, "endedAtMs", number)?,
        background: flag(map, "background")?,
        abandoned: flag(map, "abandoned")?,
        announced_at_ms: optional(map, "announcedAtMs", number)?,
    })
}

fn read_call_result(value: &Value) -> Option<CallResult> {
    let map = strict(
        value,
        &[
            "id",
            "atMs",
            "failed",
            "resolvedModel",
            "async",
            "taskId",
            "announced",
        ],
    )?;
    Some(CallResult {
        id: required(map, "id", json_text)?,
        at_ms: optional(map, "atMs", number)?,
        failed: flag(map, "failed")?,
        resolved_model: optional(map, "resolvedModel", json_text)?,
        is_async: flag(map, "async")?,
        task_id: optional(map, "taskId", json_text)?,
        announced: flag(map, "announced")?,
    })
}

fn read_todo(value: &Value) -> Option<Todo> {
    let map = strict(value, &["content", "status", "id", "pendingCallId"])?;
    let status = match required(map, "status", json_text)?.as_str() {
        "pending" => "pending",
        "in_progress" => "in_progress",
        "completed" => "completed",
        _ => return None,
    };
    Some(Todo {
        content: required(map, "content", json_text)?,
        status,
        id: optional(map, "id", json_text)?,
        pending_call_id: optional(map, "pendingCallId", json_text)?,
    })
}

fn read_name_set(value: &Value) -> Option<NameSet> {
    let map = strict(value, &["names", "others", "overflowed"])?;
    Some(NameSet {
        names: required(map, "names", |names| array(names, json_text))?,
        others: required(map, "others", |others| array(others, json_text))?,
        overflowed: flag(map, "overflowed")?,
    })
}

impl ActivityLatest {
    /// The state a cache file holds, or `None` when the value is not what `to_json` writes.
    pub fn from_json(value: &Value) -> Option<Self> {
        let map = strict(
            value,
            &[
                "tools",
                "agents",
                "todos",
                "todosReplaced",
                "todosEdited",
                "unmatchedResults",
                "rememberedCalls",
                "skippedCalls",
                "forgottenUpToMs",
                "responseKey",
            ],
        )?;
        Some(Self {
            tools: required(map, "tools", |tools| array(tools, read_tool_call))?,
            agents: required(map, "agents", |agents| array(agents, read_agent_call))?,
            todos: required(map, "todos", |todos| array(todos, read_todo))?,
            todos_replaced: flag(map, "todosReplaced")?,
            todos_edited: flag(map, "todosEdited")?,
            unmatched_results: required(map, "unmatchedResults", |results| {
                array(results, read_call_result)
            })?,
            remembered_calls: required(map, "rememberedCalls", |calls| array(calls, json_text))?,
            skipped_calls: required(map, "skippedCalls", |calls| array(calls, json_text))?,
            forgotten_up_to_ms: optional(map, "forgottenUpToMs", number)?,
            response_key: optional(map, "responseKey", json_text)?,
        })
    }
}

impl ActivityState {
    /// The state a cache file holds, or `None` when the value is not what `to_json` writes.
    pub fn from_json(value: &Value) -> Option<Self> {
        let map = strict(value, &["cumulative", "latest"])?;
        let cumulative = strict(map.get("cumulative")?, &["skills", "mcpServers"])?;
        Some(Self {
            skills: read_name_set(cumulative.get("skills")?)?,
            mcp_servers: read_name_set(cumulative.get("mcpServers")?)?,
            latest: ActivityLatest::from_json(map.get("latest")?)?,
        })
    }
}
