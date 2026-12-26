//! Hand-written stdio JSON-RPC 2.0 MCP server matching `src/mcp/server.ts`.

use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use agent_shim_core::config_store::json_pretty;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::tools::McpToolSpec;

/// Latest MCP protocol version advertised by this server.
pub const MCP_LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// Supported MCP protocol versions matching `@modelcontextprotocol/sdk`.
pub const MCP_SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    MCP_LATEST_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// Maximum single incoming JSON-RPC line accepted from stdio (`10 MiB`, matching SDK `STDIO_DEFAULT_MAX_BUFFER_SIZE`).
pub const STDIO_MAX_LINE_BYTES: usize = 10 * 1024 * 1024;

const JSONRPC_VERSION: &str = "2.0";
const ERR_METHOD_NOT_FOUND: i64 = -32_601;
const ERR_INTERNAL: i64 = -32_603;

/// Boxed `Send` future returned by [`McpServerPorts`].
pub type BoxMcpFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Dynamic tool catalog and door procedure bridge injected into the MCP server (`McpServerPorts`).
pub trait McpServerPorts: Send + Sync {
    /// Returns the currently permitted MCP tools from the serving door's live OpenAPI spec.
    fn list_tools(&self) -> BoxMcpFuture<'_, Result<Vec<McpToolSpec>, String>>;
    /// Invokes one typed door RPC procedure by path components (e.g. `["frontdoor", "status"]`).
    fn call_procedure(
        &self,
        procedure: Vec<String>,
        input: Value,
    ) -> BoxMcpFuture<'_, Result<Value, String>>;
}

/// Server name and version advertised in `initialize` (`McpServerIdentity`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerIdentity {
    pub name: String,
    pub version: String,
}

/// Callback telling the connected MCP client that its tool catalog changed.
pub type AnnounceToolsChangedFn = Arc<dyn Fn() + Send + Sync>;

/// Lifecycle hook installed once an MCP session starts, returning an idempotent cleanup closure.
pub type WhileConnectedFn =
    Box<dyn FnOnce(AnnounceToolsChangedFn) -> Box<dyn FnOnce() + Send> + Send>;

/// Connection lifetime options matching `ServeMcpOptions`.
#[derive(Default)]
pub struct ServeMcpOptions {
    pub while_connected: Option<WhileConnectedFn>,
}

// The members of each message are written in the order the SDK writes them.
fn jsonrpc_result(id: Value, result: Value) -> String {
    json!({
        "result": result,
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
    })
    .to_string()
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> String {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
    .to_string()
}

fn list_changed_notification() -> String {
    json!({
        "method": "notifications/tools/list_changed",
        "jsonrpc": JSONRPC_VERSION,
    })
    .to_string()
}

/// A message that asks for a reply.
struct Request {
    id: Value,
    method: String,
    params: Option<Value>,
}

/// The request `line` holds. Anything else, a notification, a response or what is not a JSON-RPC message at all, gets no reply: the SDK's transport drops what its message schemas refuse.
fn request_of(line: &str) -> Option<Request> {
    let Value::Object(mut message) = serde_json::from_str(line).ok()? else {
        return None;
    };
    let known = ["jsonrpc", "id", "method", "params"];
    if !message.keys().all(|key| known.contains(&key.as_str()))
        || message.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
    {
        return None;
    }
    let id = message.remove("id").filter(|id| match id {
        Value::String(_) => true,
        Value::Number(number) => number.as_f64().is_some_and(|number| number.fract() == 0.0),
        _ => false,
    })?;
    let method = message.get("method")?.as_str()?.to_owned();
    let params = message.remove("params");
    if params.as_ref().is_some_and(|params| !params.is_object()) {
        return None;
    }
    Some(Request { id, method, params })
}

/// The refusals of a request's parameters, in the words and order the SDK's request schemas report them.
#[derive(Default)]
struct Issues(Vec<Value>);

impl Issues {
    /// Notes `value` at `path` unless it is of the kind `holds` accepts.
    fn expect(
        &mut self,
        path: &[&str],
        kind: &str,
        value: Option<&Value>,
        holds: fn(&Value) -> bool,
    ) {
        if value.is_some_and(holds) {
            return;
        }
        let received = match value {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
        };
        self.0.push(json!({
            "expected": kind,
            "code": "invalid_type",
            "path": path,
            "message": format!("Invalid input: expected {kind}, received {received}"),
        }));
    }
}

/// Every refusal of the parameters `method` takes.
fn param_issues(method: &str, params: Option<&Value>) -> Vec<Value> {
    let mut issues = Issues::default();
    let required = matches!(method, "initialize" | "tools/call");
    if required {
        issues.expect(&["params"], "object", params, Value::is_object);
    }
    let Some(params) = params else {
        return issues.0;
    };
    let member = |name: &str| params.get(name);
    match method {
        "initialize" => {
            issues.expect(
                &["params", "protocolVersion"],
                "string",
                member("protocolVersion"),
                Value::is_string,
            );
            issues.expect(
                &["params", "capabilities"],
                "object",
                member("capabilities"),
                Value::is_object,
            );
            let client = member("clientInfo");
            issues.expect(
                &["params", "clientInfo"],
                "object",
                client,
                Value::is_object,
            );
            if let Some(client) = client.filter(|client| client.is_object()) {
                for name in ["name", "version"] {
                    issues.expect(
                        &["params", "clientInfo", name],
                        "string",
                        client.get(name),
                        Value::is_string,
                    );
                }
            }
        }
        "tools/list" => {
            if let Some(cursor) = member("cursor") {
                issues.expect(
                    &["params", "cursor"],
                    "string",
                    Some(cursor),
                    Value::is_string,
                );
            }
        }
        "tools/call" => {
            issues.expect(
                &["params", "name"],
                "string",
                member("name"),
                Value::is_string,
            );
            if let Some(arguments) = member("arguments") {
                issues.expect(
                    &["params", "arguments"],
                    "record",
                    Some(arguments),
                    Value::is_object,
                );
            }
        }
        _ => {}
    }
    issues.0
}

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            // Read as Node reads it: a byte that is not UTF-8 is replaced, not refused.
            let text = String::from_utf8_lossy(&buf);
            return Ok(Some(text.trim_end_matches('\r').to_owned()));
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(nl_pos) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("JSON-RPC line exceeded maximum size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..nl_pos]);
            reader.consume(nl_pos + 1);
            // Read as Node reads it: a byte that is not UTF-8 is replaced, not refused.
            let text = String::from_utf8_lossy(&buf);
            return Ok(Some(text.trim_end_matches('\r').to_owned()));
        }
        if buf.len().saturating_add(available.len()) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("JSON-RPC line exceeded maximum size of {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

/// Whether answering `request` reads the door: every other request is answered from what the server already holds.
fn waits_on_door(request: &Request) -> bool {
    matches!(request.method.as_str(), "tools/list" | "tools/call")
        && param_issues(&request.method, request.params.as_ref()).is_empty()
}

/// Where a request's reply stands among those of the lines that arrived together: the SDK answers an unknown method as it reads it, then a refusal of parameters, which its promise chain reaches sooner than a result, then a result, and a tool call, whose chain is the longest, last.
fn reply_turn(request: &Request) -> u8 {
    if !matches!(
        request.method.as_str(),
        "initialize" | "ping" | "tools/list" | "tools/call"
    ) {
        0
    } else if !param_issues(&request.method, request.params.as_ref()).is_empty() {
        1
    } else if request.method == "tools/call" {
        3
    } else {
        2
    }
}

async fn handle_request(
    identity: &McpServerIdentity,
    ports: &dyn McpServerPorts,
    request: Request,
) -> String {
    let Request { id, method, params } = request;
    if !matches!(
        method.as_str(),
        "initialize" | "ping" | "tools/list" | "tools/call"
    ) {
        return jsonrpc_error(id, ERR_METHOD_NOT_FOUND, "Method not found");
    }
    let issues = param_issues(&method, params.as_ref());
    if !issues.is_empty() {
        return jsonrpc_error(id, ERR_INTERNAL, json_pretty(&Value::Array(issues)));
    }
    let param = |name: &str| params.as_ref().and_then(|params| params.get(name));
    match method.as_str() {
        "initialize" => {
            let negotiated = param("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(MCP_LATEST_PROTOCOL_VERSION);
            jsonrpc_result(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": true,
                        },
                    },
                    "serverInfo": {
                        "name": identity.name,
                        "version": identity.version,
                    },
                }),
            )
        }
        "ping" => jsonrpc_result(id, json!({})),
        "tools/list" => match ports.list_tools().await {
            Ok(tools) => {
                let items: Vec<Value> = tools
                    .into_iter()
                    .map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": tool.input_schema,
                            "annotations": {
                                "readOnlyHint": tool.read_only,
                                "openWorldHint": false,
                            },
                        })
                    })
                    .collect();
                jsonrpc_result(id, json!({ "tools": items }))
            }
            Err(err) => jsonrpc_error(id, ERR_INTERNAL, err),
        },
        _ => {
            let tool_name = param("name").and_then(Value::as_str).unwrap_or_default();
            let args = param("arguments").cloned().unwrap_or_else(|| json!({}));
            let tools = match ports.list_tools().await {
                Ok(t) => t,
                Err(err) => return jsonrpc_error(id, ERR_INTERNAL, err),
            };
            let failed = |text: String| {
                // The members in the order the SDK's result schema writes them.
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true,
                })
            };
            let Some(tool) = tools.into_iter().find(|t| t.name == tool_name) else {
                let text = format!("no tool named {tool_name} is exposed by this server");
                return jsonrpc_result(id, failed(text));
            };
            match ports.call_procedure(tool.procedure, args).await {
                Ok(output) => jsonrpc_result(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": output.to_string(),
                        }],
                    }),
                ),
                Err(err) => jsonrpc_result(id, failed(err)),
            }
        }
    }
}

async fn write_line_flushed<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

/// Runs the line-delimited JSON-RPC 2.0 MCP server over arbitrary async `reader` and `writer`
/// streams until `reader` hits EOF, stopping any `while_connected` hook cleanly on exit
/// (`createMcpServer` + `serveMcp`).
///
/// # Errors
///
/// Returns an `io::Error` if reading, framing (`>10 MiB` line), or writing fails.
pub async fn serve_mcp_io<R, W>(
    identity: McpServerIdentity,
    ports: Arc<dyn McpServerPorts>,
    reader: R,
    mut writer: W,
    options: ServeMcpOptions,
) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let mut buf_reader = BufReader::new(reader);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    let mut stop_hook = options.while_connected.map(|hook| {
        let weak_tx = out_tx.downgrade();
        hook(Arc::new(move || {
            if let Some(tx) = weak_tx.upgrade() {
                let _ = tx.send(list_changed_notification());
            }
        }))
    });

    let identity = Arc::new(identity);
    let mut in_flight: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            Some(line) = out_rx.recv() => {
                write_line_flushed(&mut writer, &line).await?;
            }
            read_res = read_line_bounded(&mut buf_reader, STDIO_MAX_LINE_BYTES) => {
                let Some(mut line) = read_res? else {
                    break;
                };
                // Lines already read are answered as one group.
                let mut requests = Vec::new();
                loop {
                    requests.extend(request_of(&line));
                    if !buf_reader.buffer().contains(&b'\n') {
                        break;
                    }
                    let Some(next) = read_line_bounded(&mut buf_reader, STDIO_MAX_LINE_BYTES).await? else {
                        break;
                    };
                    line = next;
                }
                requests.sort_by_key(reply_turn);
                for request in requests {
                    let call = request.method == "tools/call" && waits_on_door(&request);
                    let identity = Arc::clone(&identity);
                    let ports = Arc::clone(&ports);
                    let mut reply = Box::pin(async move {
                        handle_request(&identity, &*ports, request).await
                    });
                    // A reply that needs nothing from outside is queued here, so it is there before the end of input can be seen: every one but a tool call's, and a listing that fails before it reaches the door.
                    if !call
                        && let Poll::Ready(line) = std::future::poll_fn(|context| {
                            Poll::Ready(reply.as_mut().poll(context))
                        })
                        .await
                    {
                        let _ = out_tx.send(line);
                        continue;
                    }
                    let tx = out_tx.clone();
                    in_flight.spawn(async move {
                        let _ = tx.send(reply.await);
                    });
                }
            }
        }
        while in_flight.try_join_next().is_some() {}
    }

    if let Some(stop) = stop_hook.take() {
        stop();
    }
    // The end of input closes the connection: what is already answered goes out, and a call still waiting on the door runs to its end with its reply dropped.
    while let Ok(line) = out_rx.try_recv() {
        write_line_flushed(&mut writer, &line).await?;
    }
    drop(out_rx);
    writer.shutdown().await?;
    while in_flight.join_next().await.is_some() {}
    Ok(())
}

/// Runs the MCP server over real process stdin and stdout (`StdioServerTransport` + `serveMcp`).
///
/// # Errors
///
/// Returns an `io::Error` if the stdio pump or JSON-RPC loop fails.
pub async fn serve_mcp_stdio(
    identity: McpServerIdentity,
    ports: Arc<dyn McpServerPorts>,
    options: ServeMcpOptions,
) -> io::Result<()> {
    let (in_client_w, in_server_r) = tokio::io::duplex(64 * 1024);
    let (out_server_w, out_client_r) = tokio::io::duplex(64 * 1024);
    let rt_in = tokio::runtime::Handle::current();
    let rt_out = rt_in.clone();

    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut w = in_client_w;
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if rt_in.block_on(w.write_all(&buf[..n])).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = rt_in.block_on(w.shutdown());
    });

    let stdout_task = tokio::task::spawn_blocking(move || {
        let mut r = out_client_r;
        let mut stdout = std::io::stdout().lock();
        let mut buf = [0u8; 8192];
        loop {
            match rt_out.block_on(tokio::io::AsyncReadExt::read(&mut r, &mut buf)) {
                Ok(0) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let res = serve_mcp_io(identity, ports, in_server_r, out_server_w, options).await;
    let _ = stdout_task.await;
    res
}
