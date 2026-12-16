//! Hand-written stdio JSON-RPC 2.0 MCP server matching `src/mcp/server.ts`.

use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value, json};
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
const ERR_PARSE: i64 = -32_700;
const ERR_INVALID_REQUEST: i64 = -32_600;
const ERR_METHOD_NOT_FOUND: i64 = -32_601;
const ERR_INVALID_PARAMS: i64 = -32_602;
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

fn jsonrpc_result(id: Value, result: Value) -> String {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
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
        "jsonrpc": JSONRPC_VERSION,
        "method": "notifications/tools/list_changed",
    })
    .to_string()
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
            let text = String::from_utf8(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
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
            let text = String::from_utf8(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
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

async fn handle_request(
    identity: &McpServerIdentity,
    ports: &dyn McpServerPorts,
    id: Value,
    method: &str,
    params: Value,
) -> String {
    match method {
        "initialize" => {
            let requested = params
                .as_object()
                .and_then(|o| o.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = requested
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
        "tools/call" => {
            let Some(params_obj) = params.as_object() else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "tools/call params must be an object",
                );
            };
            let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "tools/call params missing string `name`",
                );
            };
            let args: Map<String, Value> = match params_obj.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(map)) => map.clone(),
                Some(_) => {
                    return jsonrpc_error(
                        id,
                        ERR_INVALID_PARAMS,
                        "tools/call params.arguments must be a JSON object",
                    );
                }
            };

            let tools = match ports.list_tools().await {
                Ok(t) => t,
                Err(err) => return jsonrpc_error(id, ERR_INTERNAL, err),
            };
            let Some(tool) = tools.into_iter().find(|t| t.name == tool_name) else {
                return jsonrpc_result(
                    id,
                    json!({
                        "isError": true,
                        "content": [{
                            "type": "text",
                            "text": format!("no tool named {tool_name} is exposed by this server"),
                        }],
                    }),
                );
            };
            match ports
                .call_procedure(tool.procedure, Value::Object(args))
                .await
            {
                Ok(output) => jsonrpc_result(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": output.to_string(),
                        }],
                    }),
                ),
                Err(err) => jsonrpc_result(
                    id,
                    json!({
                        "isError": true,
                        "content": [{
                            "type": "text",
                            "text": err,
                        }],
                    }),
                ),
            }
        }
        other => jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        ),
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
                match read_res? {
                    None => break,
                    Some(raw_line) => {
                        if raw_line.trim().is_empty() {
                            continue;
                        }
                        let parsed: Value = match serde_json::from_str(&raw_line) {
                            Ok(v) => v,
                            Err(err) => {
                                let _ = out_tx.send(jsonrpc_error(
                                    Value::Null,
                                    ERR_PARSE,
                                    format!("Parse error: {err}"),
                                ));
                                continue;
                            }
                        };
                        let Some(obj) = parsed.as_object() else {
                            let _ = out_tx.send(jsonrpc_error(
                                Value::Null,
                                ERR_INVALID_REQUEST,
                                "Invalid Request: expected JSON object",
                            ));
                            continue;
                        };
                        let id_opt = obj.get("id").cloned();
                        let valid_id = match id_opt {
                            Some(Value::String(_)) | Some(Value::Number(_)) => id_opt,
                            Some(Value::Null) | None => None,
                            Some(_) => {
                                let _ = out_tx.send(jsonrpc_error(
                                    Value::Null,
                                    ERR_INVALID_REQUEST,
                                    "Invalid Request: id must be string or number",
                                ));
                                continue;
                            }
                        };
                        if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
                            if let Some(id) = valid_id {
                                let _ = out_tx.send(jsonrpc_error(
                                    id,
                                    ERR_INVALID_REQUEST,
                                    "Invalid Request: expected jsonrpc \"2.0\"",
                                ));
                            }
                            continue;
                        }
                        let Some(method) = obj.get("method").and_then(Value::as_str) else {
                            if let Some(id) = valid_id {
                                let _ = out_tx.send(jsonrpc_error(
                                    id,
                                    ERR_INVALID_REQUEST,
                                    "Invalid Request: missing string method",
                                ));
                            }
                            continue;
                        };
                        let Some(id) = valid_id else {
                            // Notifications (`notifications/initialized`, `notifications/cancelled`, ...) emit no response.
                            continue;
                        };
                        let method = method.to_owned();
                        let params = obj.get("params").cloned().unwrap_or(Value::Null);
                        let id_shared = Arc::clone(&identity);
                        let ports_shared = Arc::clone(&ports);
                        let tx = out_tx.clone();
                        in_flight.spawn(async move {
                            let reply = handle_request(&id_shared, &*ports_shared, id, &method, params).await;
                            let _ = tx.send(reply);
                        });
                    }
                }
            }
        }
        while in_flight.try_join_next().is_some() {}
    }

    if let Some(stop) = stop_hook.take() {
        stop();
    }
    while in_flight.join_next().await.is_some() {}
    drop(out_tx);
    while let Some(line) = out_rx.recv().await {
        write_line_flushed(&mut writer, &line).await?;
    }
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
