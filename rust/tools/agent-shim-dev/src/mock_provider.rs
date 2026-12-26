//! A deterministic Anthropic-messages provider for the Remote Control interception rig: no model, no credential of its own, loopback only. The rig's self-hosted proof needs somewhere for inference to land ("a provider of your own", docs/rc-interception-rig.md), and this server also verifies the one property that proof is about: every request must arrive carrying the provider file's own credential (the front door attaches it at the provider route, whatever the CLI presented), so a wrong or missing credential is answered with the 401 a real provider would give and the mismatch is logged.
//!
//! The first turn of a conversation answers with a Bash `tool_use` running [`PROOF_COMMAND`], which makes a real CLI raise a real permission request for an attached Remote Control client to answer; once the tool result comes back it answers with final text naming what the tool printed. Each `RC_MOCK_*` driver walks another flow instead (see [`Drivers`]). Both streaming and non-streaming shapes are answered.
//!
//! Usage: `agent-shim-dev rc-mock-provider [--port 47474] [--token <expected credential>] [--target bearer|apiKey]`; the token defaults to `RC_MOCK_TOKEN` so it never has to appear in a process listing, and `RC_MOCK_DUMP=<file>` additionally appends every request body verbatim as JSON lines (bodies only, never headers, so the credential never reaches the dump).

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;

use agent_shim_core::sha256::{hex, sha256};
use serde_json::{Value, json};

use crate::http1::{self, Request, Response};
use crate::js;

/// The command writes a file, which is what makes the real CLI raise a real permission request: a plain `echo` is classified read-only and auto-approved without one, so the proof would never reach the approval path.
const PROOF_COMMAND: &str =
    "echo APPROVAL-PROOF-OK > /tmp/approval-proof-ok && cat /tmp/approval-proof-ok";
const DEFAULT_PORT: u16 = 47474;
/// The MCP tool the ToolSearch driver asks for, in the fully-qualified name a real CLI uses (server name, then tool name, joined on double underscores).
const RIG_TOOL_NAME: &str = "mcp__rigtools__rig_echo";
/// The MCP tool the MCP OAuth driver asks for: the rig's OAuth-protected HTTP MCP server's only tool, fully qualified the same way.
const RIG_AUTH_TOOL_NAME: &str = "mcp__rigoauth__rig_secret";
/// The prompt the subagent driver hands the subagent, and so a user message of the subagent's own conversation: how a request from that conversation is told apart from the parent's.
const SUBAGENT_PROMPT: &str = "rig-subagent-proof";
/// The command the subagent driver backgrounds: read-only, so it runs without a permission request and the task lifecycle is the only thing the walk raises.
const BACKGROUND_TASK_COMMAND: &str = "echo BACKGROUND-TASK-PROOF";
/// What the plain-text driver answers every request with: one sentence that names the driver, so a transcript or a compaction summary built from it is recognisable as the rig's.
const TEXT_DRIVER_ANSWER: &str = "the rig's plain-text driver answered this turn";

/// The questions the question driver asks, in the AskUserQuestion tool's own input shape (whose schema requires a description on every option): one single-select question with a header and one multi-select question, so a proof exercises both selection kinds.
fn question_input() -> Value {
    json!({"questions": [
        {"question": "Which database should the rig proof use?", "header": "Database", "multiSelect": false, "options": [{"label": "Postgres", "description": "the relational choice"}, {"label": "SQLite", "description": "the embedded choice"}]},
        {"question": "Which rig checks should run?", "header": "Checks", "multiSelect": true, "options": [{"label": "lint", "description": "the style check"}, {"label": "typecheck", "description": "the type check"}, {"label": "test", "description": "the unit suite"}]},
    ]})
}

/// Which walk the provider drives, each set by the `RC_MOCK_*` variable of its name being `1`; the first set, in the order here, is the one that runs.
#[derive(Debug, Default)]
pub struct Drivers {
    /// An AskUserQuestion `tool_use` putting [`question_input`] to the user, then final text echoing the tool result: the pending question and its answer.
    pub question: bool,
    /// A backgrounded Bash command, then a subagent: the walk the agent-tree capture needs.
    pub subagent: bool,
    /// A search for and a call of the OAuth-protected rig MCP tool before and after the handshake: the MCP OAuth control verbs.
    pub mcp_auth: bool,
    /// A ToolSearch `tool_use`, then a `tool_use` for the rig MCP tool: deferred tool loading.
    pub tool_search: bool,
    /// A WebFetch `tool_use` for `web_fetch_url`, then final text naming what came back: the door's served web-fetch endpoint.
    pub web_fetch: bool,
    /// Plain text to every request, so a turn the CLI starts for a slash command ends at once.
    pub text: bool,
    /// A real public page by default, because the CLI rewrites any http URL to https before it reaches the door's proxy, so the rig's loopback stand-ins cannot serve it.
    pub web_fetch_url: String,
}

impl Drivers {
    fn from_env(read: &dyn Fn(&str) -> Option<String>) -> Self {
        let on = |name: &str| read(name).as_deref() == Some("1");
        Self {
            question: on("RC_MOCK_QUESTION"),
            subagent: on("RC_MOCK_SUBAGENT"),
            mcp_auth: on("RC_MOCK_MCPAUTH"),
            tool_search: on("RC_MOCK_TOOLSEARCH"),
            web_fetch: on("RC_MOCK_WEBFETCH"),
            text: on("RC_MOCK_TEXT"),
            web_fetch_url: read("RC_MOCK_WEBFETCH_URL")
                .unwrap_or_else(|| "https://example.com/".to_owned()),
        }
    }
}

/// One content block as this server reads it: identified by its type, everything else carried loosely.
struct Block {
    kind: String,
    text: Option<String>,
    name: Option<String>,
    content: Option<Value>,
}

enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

struct Turn {
    role: String,
    content: Content,
}

/// The slice of an Anthropic Messages request this server decides on.
pub struct MessagesRequest {
    model: String,
    stream: bool,
    messages: Vec<Turn>,
    /// The names of the tools the request offers, which is how the subagent driver picks the name the running CLI version gives its subagent tool.
    tool_names: Vec<String>,
}

pub fn parse_request(value: &Value) -> Option<MessagesRequest> {
    let text =
        |value: &Value, name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    let messages = value
        .get("messages")?
        .as_array()?
        .iter()
        .map(|raw| {
            let role = text(raw, "role").filter(|_| raw.is_object())?;
            let content = match raw.get("content")? {
                Value::String(content) => Content::Text(content.clone()),
                Value::Array(blocks) => Content::Blocks(
                    blocks
                        .iter()
                        .filter(|block| block.is_object())
                        .map(|block| Block {
                            kind: text(block, "type").unwrap_or_default(),
                            text: text(block, "text"),
                            name: text(block, "name"),
                            content: block.get("content").cloned(),
                        })
                        .collect(),
                ),
                _ => return None,
            };
            Some(Turn { role, content })
        })
        .collect::<Option<Vec<_>>>()?;
    let tool_names = value
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| tools.iter().filter_map(|tool| text(tool, "name")).collect())
        .unwrap_or_default();
    Some(MessagesRequest {
        model: text(value, "model").unwrap_or_default(),
        stream: value.get("stream") == Some(&Value::Bool(true)),
        messages,
        tool_names,
    })
}

/// The conversation's last USER message: the CLI appends system messages after a tool result, so the turn's state is read from the newest message the user side of the protocol owns.
fn last_user(body: &MessagesRequest) -> Option<&Turn> {
    body.messages.iter().rev().find(|turn| turn.role == "user")
}

/// Whether this request belongs to a subagent's own conversation: the prompt its parent handed it arrives as its own text block of a user message, behind the harness's reminder block, and never in the parent's conversation, where it appears only inside the parent's `tool_use` input.
fn is_subagent_conversation(body: &MessagesRequest) -> bool {
    body.messages.iter().any(|turn| {
        turn.role == "user"
            && matches!(&turn.content, Content::Blocks(blocks) if blocks.iter().any(|block| block.kind == "text" && block.text.as_deref() == Some(SUBAGENT_PROMPT)))
    })
}

/// Every tool name the assistant side has called in `turns`, in order.
fn tool_use_names(turns: &[Turn]) -> Vec<&str> {
    turns
        .iter()
        .filter(|turn| turn.role == "assistant")
        .filter_map(|turn| match &turn.content {
            Content::Blocks(blocks) => Some(blocks),
            Content::Text(_) => None,
        })
        .flatten()
        .filter(|block| block.kind == "tool_use")
        .filter_map(|block| block.name.as_deref())
        .collect()
}

/// The tool names called since the conversation's latest real prompt: a user message that carries no tool result and is not a harness-injected reminder. Unlike the whole-history list it lets one long-lived session run the walk once per prompt.
fn tool_use_names_since_last_prompt(body: &MessagesRequest) -> Vec<&str> {
    let is_prompt = |turn: &Turn| {
        let reminder = |text: &str| text.starts_with("<system-reminder>");
        turn.role == "user"
            && match &turn.content {
                Content::Text(text) => !reminder(text),
                Content::Blocks(blocks) => blocks.iter().all(|block| {
                    block.kind == "text" && !reminder(block.text.as_deref().unwrap_or_default())
                }),
            }
    };
    let after = body
        .messages
        .iter()
        .rposition(is_prompt)
        .map_or(0, |at| at + 1);
    tool_use_names(&body.messages[after..])
}

fn tool_result_text(content: &Content) -> String {
    let Content::Blocks(blocks) = content else {
        return String::new();
    };
    blocks
        .iter()
        .filter(|block| block.kind == "tool_result")
        .map(|block| match &block.content {
            Some(Value::String(text)) => text.clone(),
            Some(other) => js::stringify(other),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

/// Whether the conversation's last turn carries a tool result, which is the follow-up half of the proof: the `tool_use` was answered and the final text is due.
fn saw_tool_result(body: &MessagesRequest) -> bool {
    last_user(body).is_some_and(|turn| {
        matches!(&turn.content, Content::Blocks(blocks) if blocks.iter().any(|block| block.kind == "tool_result"))
    })
}

fn usage() -> Value {
    json!({"input_tokens": 1, "output_tokens": 1})
}

fn answer(model: &str, content: Value, stop_reason: &str) -> Value {
    json!({
        "id": format!("msg_mock_{}", js::now_ms()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage(),
    })
}

fn final_text(model: &str, text: String) -> Value {
    answer(model, json!([{"type": "text", "text": text}]), "end_turn")
}

fn call(model: &str, said: &str, tool: &str, input: Value) -> Value {
    answer(
        model,
        json!([
            {"type": "text", "text": said},
            {"type": "tool_use", "id": format!("toolu_mock_{}", js::now_ms()), "name": tool, "input": input},
        ]),
        "tool_use",
    )
}

/// The provider's answer to one request.
pub fn message_for(drivers: &Drivers, body: &MessagesRequest) -> Value {
    let model = body.model.as_str();
    let last = last_user(body);
    let result = last
        .map(|turn| tool_result_text(&turn.content))
        .unwrap_or_default();
    let search = |said: &str, tool: &str| {
        call(
            model,
            said,
            "ToolSearch",
            json!({"query": format!("select:{tool}"), "max_results": 5}),
        )
    };
    if drivers.question {
        // The result's text names each question and the answer the attached client chose (or the denial when the question was dismissed), so the pane and the log both show what the session continued with.
        return if saw_tool_result(body) {
            final_text(model, format!("the question came back with: {result}"))
        } else {
            call(
                model,
                "asking the rig questions now",
                "AskUserQuestion",
                question_input(),
            )
        };
    }
    if drivers.subagent {
        // The subagent's own conversation reaches this server as a separate request, answered with plain text so the subagent ends in one turn.
        if is_subagent_conversation(body) {
            return final_text(model, "the subagent proof ran".to_owned());
        }
        let tool = body
            .tool_names
            .iter()
            .find(|name| *name == "Agent" || *name == "Task")
            .map_or("Agent", String::as_str);
        let called = tool_use_names_since_last_prompt(body);
        return if called.contains(&tool) {
            final_text(model, format!("the subagent answered: {result}"))
        } else if called.contains(&"Bash") {
            call(
                model,
                "the background task is running, spawning the subagent",
                tool,
                json!({"description": "rig subagent proof", "prompt": SUBAGENT_PROMPT, "subagent_type": "general-purpose"}),
            )
        } else {
            call(
                model,
                "starting a background task first",
                "Bash",
                json!({"command": BACKGROUND_TASK_COMMAND, "run_in_background": true}),
            )
        };
    }
    if drivers.mcp_auth {
        // Shaped around deferred tool loading (a direct call by name never loads a deferred tool, so each call is preceded by the ToolSearch that makes the CLI connect and load it): the first call is refused for want of the handshake, the second runs with the token an attached Remote Control client obtained through the door's writes.
        let called = tool_use_names(&body.messages);
        let auth_calls = called
            .iter()
            .filter(|&&name| name == RIG_AUTH_TOOL_NAME)
            .count();
        let searches = called.iter().filter(|&&name| name == "ToolSearch").count();
        return match (auth_calls, searches) {
            (2.., _) => final_text(model, format!("the protected rig tool answered: {result}")),
            (0, 0) => search(
                "searching for the OAuth-protected rig tool first",
                RIG_AUTH_TOOL_NAME,
            ),
            (0, 1) => call(
                model,
                "calling it before any handshake, so the refusal is on the wire",
                RIG_AUTH_TOOL_NAME,
                json!({}),
            ),
            (1, 2) => call(
                model,
                "the handshake is done through the Remote Control writes, calling it again with the token",
                RIG_AUTH_TOOL_NAME,
                json!({}),
            ),
            _ => search(
                "searching again now that the handshake should be complete",
                RIG_AUTH_TOOL_NAME,
            ),
        };
    }
    if drivers.tool_search {
        let called = tool_use_names(&body.messages);
        return if called.contains(&RIG_TOOL_NAME) {
            final_text(model, format!("the rig tool ran and printed: {result}"))
        } else if called.contains(&"ToolSearch") {
            call(
                model,
                "the search brought the schema back, calling it now",
                RIG_TOOL_NAME,
                json!({"text": "toolref-pass"}),
            )
        } else {
            search("searching for the rig tool first", RIG_TOOL_NAME)
        };
    }
    if drivers.web_fetch {
        // The CLI's fetch pipeline summarises the fetched page with a small-model head before the tool result is due, a one-shot conversation whose user message is the page itself; answering it with plain text is what makes the tool result readable in the pane.
        let page = last.and_then(|turn| match &turn.content {
            Content::Text(text) => Some(text.clone()),
            Content::Blocks(blocks) => blocks.iter().all(|block| block.kind == "text").then(|| {
                blocks
                    .iter()
                    .map(|block| block.text.as_deref().unwrap_or_default())
                    .collect()
            }),
        });
        if let Some(page) = page.filter(|_| model.starts_with("claude-haiku")) {
            return final_text(
                model,
                format!("the fetched page opens with: {}", js::prefix(&page, 120)),
            );
        }
        return if saw_tool_result(body) {
            final_text(model, format!("the fetch came back with: {result}"))
        } else {
            call(
                model,
                "fetching the page through the door's web proxy now",
                "WebFetch",
                json!({"url": drivers.web_fetch_url, "prompt": "Describe what this page says."}),
            )
        };
    }
    if drivers.text {
        return final_text(model, TEXT_DRIVER_ANSWER.to_owned());
    }
    if saw_tool_result(body) {
        final_text(model, format!("the proof step ran and printed: {result}"))
    } else {
        call(
            model,
            "running the proof step now",
            "Bash",
            json!({"command": PROOF_COMMAND}),
        )
    }
}

/// The answer as the server-sent events a streaming request gets.
pub fn event_stream(message: &Value) -> String {
    let mut out = String::new();
    let mut send = |event: &str, data: Value| {
        out.push_str(&format!(
            "event: {event}\ndata: {}\n\n",
            js::stringify(&data)
        ));
    };
    send(
        "message_start",
        json!({"type": "message_start", "message": {"id": message["id"], "type": "message", "role": "assistant", "model": message["model"], "content": [], "stop_reason": null, "usage": usage()}}),
    );
    let blocks = message["content"].as_array().cloned().unwrap_or_default();
    for (index, block) in blocks.iter().enumerate() {
        let tool = block["type"] == "tool_use";
        let start = if tool {
            json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}})
        } else {
            json!({"type": "text", "text": ""})
        };
        send(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": start}),
        );
        let delta = if tool {
            json!({"type": "input_json_delta", "partial_json": js::stringify(&block["input"])})
        } else {
            json!({"type": "text_delta", "text": block["text"]})
        };
        send(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        );
        send(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        );
    }
    send(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": message["stop_reason"], "stop_sequence": null}, "usage": {"output_tokens": 1}}),
    );
    send("message_stop", json!({"type": "message_stop"}));
    out
}

/// What one provider process was started with.
pub struct Provider {
    pub expected: String,
    /// Whether the credential is expected in `x-api-key` rather than as a bearer.
    pub api_key: bool,
    pub dump: Option<String>,
    pub drivers: Drivers,
}

fn error(status: u16, kind: &str, message: &str) -> Response {
    Response::json(
        status,
        &json!({"type": "error", "error": {"type": kind, "message": message}}),
    )
}

impl Provider {
    /// Appends one request body to the dump as a JSON line. The body is stored verbatim (never headers), and the file is disposable rig evidence, never committed.
    fn dump(&self, request: &Request, body: &str) {
        let Some(file) = &self.dump else {
            return;
        };
        let line = js::stringify(
            &json!({"ts": js::now_iso(), "method": request.method, "url": request.target, "body": body}),
        );
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut file| writeln!(file, "{line}"));
        if let Err(fault) = appended {
            eprintln!("rc-mock-provider: cannot append to {file}: {fault}");
        }
    }

    /// Answers one request, logging what arrived.
    pub fn answer(&self, request: &Request) -> Response {
        let presented = if self.api_key {
            request.header("x-api-key").unwrap_or_default()
        } else {
            let header = request.header("authorization").unwrap_or_default();
            header.strip_prefix("Bearer ").unwrap_or(header)
        };
        let ok = presented == self.expected && !presented.is_empty();
        // A one-way fingerprint, so the log names which credential arrived without ever printing one.
        let fingerprint = &hex(&sha256(presented.as_bytes()))[..12];
        println!(
            "{} {} {} auth={} fingerprint={fingerprint}",
            js::now_iso(),
            request.method,
            request.target,
            if ok { "ok" } else { "unexpected" }
        );
        if !ok {
            return error(
                401,
                "authentication_error",
                "the mock provider demands its own configured credential; the front door attaches it at the provider route",
            );
        }
        let raw = String::from_utf8_lossy(&request.body);
        self.dump(request, &raw);
        // The CLI sends its query string along (?beta=true), so the path is matched on its own.
        let post = request.method == "POST";
        if post && request.path() == "/v1/messages/count_tokens" {
            // A rough estimate of four characters a token is all compaction heuristics need.
            return Response::json(200, &json!({"input_tokens": js::length(&raw).div_ceil(4)}));
        }
        if !post || request.path() != "/v1/messages" {
            return Response::empty(404);
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return error(400, "invalid_request_error", "request body is not JSON");
        };
        let Some(body) = parse_request(&parsed) else {
            return error(
                400,
                "invalid_request_error",
                "request body is not an Anthropic Messages request",
            );
        };
        let message = message_for(&self.drivers, &body);
        let shape = last_user(&body).map_or_else(
            || "none".to_owned(),
            |turn| {
                let kinds = match &turn.content {
                    Content::Text(_) => "text".to_owned(),
                    Content::Blocks(blocks) => blocks
                        .iter()
                        .map(|b| b.kind.as_str())
                        .collect::<Vec<_>>()
                        .join("+"),
                };
                format!("{}:{kinds}", turn.role)
            },
        );
        println!(
            "answering model={} stream={} stop={} turn={} last={shape}",
            body.model,
            body.stream,
            message["stop_reason"].as_str().unwrap_or_default(),
            if saw_tool_result(&body) {
                "follow-up"
            } else {
                "tool-use"
            }
        );
        if body.stream {
            Response {
                status: 200,
                headers: vec![
                    ("content-type", "text/event-stream".to_owned()),
                    ("cache-control", "no-cache".to_owned()),
                ],
                body: event_stream(&message).into_bytes(),
            }
        } else {
            Response::json(200, &message)
        }
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok();
    let port = match crate::argument(args, "port")
        .map(str::to_owned)
        .or_else(|| env("RC_MOCK_PORT"))
    {
        Some(port) => match port.parse() {
            Ok(port) => port,
            Err(_) => {
                eprintln!("rc-mock-provider: {port} is not a port");
                return ExitCode::from(2);
            }
        },
        None => DEFAULT_PORT,
    };
    let target = crate::argument(args, "target")
        .unwrap_or("bearer")
        .to_owned();
    let provider = Arc::new(Provider {
        expected: crate::argument(args, "token")
            .map(str::to_owned)
            .or_else(|| env("RC_MOCK_TOKEN"))
            .unwrap_or_default(),
        api_key: target == "apiKey",
        dump: env("RC_MOCK_DUMP").filter(|file| !file.is_empty()),
        drivers: Drivers::from_env(&env),
    });
    let listener = match http1::listen(port) {
        Ok(listener) => listener,
        Err(fault) => {
            eprintln!("rc-mock-provider: cannot listen on 127.0.0.1:{port}: {fault}");
            return ExitCode::from(1);
        }
    };
    println!("mock provider listening on 127.0.0.1:{port} (target {target})");
    let handler: http1::Handler = Arc::new(move |request| provider.answer(request));
    http1::serve(&listener, &handler, None);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turns(drivers: &Drivers, messages: Value) -> Value {
        let body = json!({"model": "m", "messages": messages, "tools": [{"name": "Task"}]});
        message_for(drivers, &parse_request(&body).unwrap())
    }

    fn used(answer: &Value) -> Option<&str> {
        answer["content"]
            .as_array()?
            .iter()
            .find_map(|block| block["name"].as_str())
    }

    fn said(answer: &Value) -> &str {
        answer["content"][0]["text"].as_str().unwrap_or_default()
    }

    fn assistant(tool: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "tool_use", "name": tool}]})
    }

    fn result(text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "tool_result", "content": text}]})
    }

    fn prompt() -> Value {
        json!({"role": "user", "content": "go"})
    }

    #[test]
    fn the_default_walk_asks_for_the_proof_command_then_names_what_it_printed() {
        let drivers = Drivers::default();
        let first = turns(&drivers, json!([prompt()]));
        assert_eq!(used(&first), Some("Bash"));
        assert_eq!(first["stop_reason"], "tool_use");
        let second = turns(
            &drivers,
            json!([prompt(), assistant("Bash"), result("OK"), {"role": "system", "content": "later"}]),
        );
        assert_eq!(said(&second), "the proof step ran and printed: OK");
        assert_eq!(second["stop_reason"], "end_turn");
    }

    #[test]
    fn the_subagent_walk_backgrounds_a_task_then_spawns_the_offered_subagent_tool() {
        let drivers = Drivers {
            subagent: true,
            ..Drivers::default()
        };
        assert_eq!(used(&turns(&drivers, json!([prompt()]))), Some("Bash"));
        assert_eq!(
            used(&turns(
                &drivers,
                json!([prompt(), assistant("Bash"), result("x")])
            )),
            Some("Task")
        );
        assert_eq!(
            said(&turns(
                &drivers,
                json!([
                    prompt(),
                    assistant("Bash"),
                    result("x"),
                    assistant("Task"),
                    result("done")
                ])
            )),
            "the subagent answered: done"
        );
        let inner =
            json!([{"role": "user", "content": [{"type": "text", "text": SUBAGENT_PROMPT}]}]);
        assert_eq!(said(&turns(&drivers, inner)), "the subagent proof ran");
        // A new prompt starts the walk again.
        assert_eq!(
            used(&turns(
                &drivers,
                json!([prompt(), assistant("Task"), result("done"), prompt()])
            )),
            Some("Bash")
        );
    }

    #[test]
    fn the_oauth_walk_searches_and_calls_twice_before_answering() {
        let drivers = Drivers {
            mcp_auth: true,
            ..Drivers::default()
        };
        let mut messages = vec![prompt()];
        for expected in [
            "ToolSearch",
            RIG_AUTH_TOOL_NAME,
            "ToolSearch",
            RIG_AUTH_TOOL_NAME,
        ] {
            assert_eq!(
                used(&turns(&drivers, Value::from(messages.clone()))),
                Some(expected)
            );
            messages.extend([assistant(expected), result("r")]);
        }
        assert_eq!(
            said(&turns(&drivers, Value::from(messages))),
            "the protected rig tool answered: r"
        );
    }

    #[test]
    fn the_tool_search_question_and_text_walks_answer_in_their_order() {
        let search = Drivers {
            tool_search: true,
            ..Drivers::default()
        };
        assert_eq!(used(&turns(&search, json!([prompt()]))), Some("ToolSearch"));
        assert_eq!(
            used(&turns(
                &search,
                json!([prompt(), assistant("ToolSearch"), result("x")])
            )),
            Some(RIG_TOOL_NAME)
        );
        let question = Drivers {
            question: true,
            ..Drivers::default()
        };
        assert_eq!(
            used(&turns(&question, json!([prompt()]))),
            Some("AskUserQuestion")
        );
        let text = Drivers {
            text: true,
            ..Drivers::default()
        };
        assert_eq!(said(&turns(&text, json!([prompt()]))), TEXT_DRIVER_ANSWER);
    }

    #[test]
    fn a_web_fetch_walk_echoes_the_summarised_pages_opening() {
        let drivers = Drivers {
            web_fetch: true,
            web_fetch_url: "https://example.test/".to_owned(),
            ..Drivers::default()
        };
        assert_eq!(used(&turns(&drivers, json!([prompt()]))), Some("WebFetch"));
        let head = json!({"model": "claude-haiku-x", "messages": [{"role": "user", "content": "p".repeat(200)}]});
        let answer = message_for(&drivers, &parse_request(&head).unwrap());
        assert_eq!(
            said(&answer),
            format!("the fetched page opens with: {}", "p".repeat(120))
        );
    }

    #[test]
    fn a_request_without_the_credential_is_refused_and_a_streaming_one_gets_events() {
        let provider = Provider {
            expected: "made-up".to_owned(),
            api_key: false,
            dump: None,
            drivers: Drivers::default(),
        };
        let request = |authorization: &str, path: &str, body: &str| Request {
            method: "POST".to_owned(),
            target: path.to_owned(),
            headers: vec![("authorization".to_owned(), authorization.to_owned())],
            body: body.as_bytes().to_vec(),
        };
        assert_eq!(
            provider
                .answer(&request("Bearer other", "/v1/messages", "{}"))
                .status,
            401
        );
        assert_eq!(
            provider
                .answer(&request("Bearer made-up", "/v1/other", "{}"))
                .status,
            404
        );
        assert_eq!(
            provider
                .answer(&request("Bearer made-up", "/v1/messages", "nope"))
                .status,
            400
        );
        let count = provider.answer(&request(
            "Bearer made-up",
            "/v1/messages/count_tokens",
            "123456789",
        ));
        assert_eq!(count.body, br#"{"input_tokens":3}"#);
        let streamed = provider.answer(&request(
            "Bearer made-up",
            "/v1/messages?beta=true",
            r#"{"stream":true,"messages":[]}"#,
        ));
        let body = String::from_utf8(streamed.body).unwrap();
        assert!(
            body.starts_with("event: message_start\ndata: {\"type\":\"message_start\""),
            "{body}"
        );
        assert!(
            body.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
            "{body}"
        );
    }
}
