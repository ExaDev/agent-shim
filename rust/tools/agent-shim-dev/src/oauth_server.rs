//! The rig's OAuth-capable MCP server, for the live proof of the `mcp_authenticate` and `mcp_oauth_callback_url` Remote Control control verbs (docs/rc-interception-rig.md). It is a streamable-HTTP MCP server whose single tool is protected by a full OAuth 2.0 authorization-code flow with PKCE that this same listener serves: the well-known protected-resource and authorization-server metadata, dynamic client registration, an authorization endpoint that auto-approves consent (so no human and no browser is needed) and a token endpoint. Every value in the flow is synthetic and throwaway; nothing here is or carries a real secret. The CLI's MCP OAuth support is HTTP-transport only, so the rig's stdio MCP server cannot host this and this server exists beside it.
//!
//! Usage: `agent-shim-dev rc-mcp-oauth-server [--port 47480] [--log <file>]`; the port defaults to `RC_OAUTH_PORT` and the log file to `RC_OAUTH_LOG`, and the log names fingerprints of the synthetic credentials it mints, never a value.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use agent_shim_core::sha256::{base64url, hex, sha256};
use agent_shim_net::x509::random_bytes;
use serde_json::{Map, Value, json};

use crate::http1::{self, Event, Request, Response};
use crate::js;

const DEFAULT_PORT: u16 = 47480;
const MCP_PATH: &str = "/mcp";
const WELL_KNOWN_RESOURCE: &str = "/.well-known/oauth-protected-resource";
const WELL_KNOWN_AS: &str = "/.well-known/oauth-authorization-server";
const DEFAULT_LOG_FILE: &str = "/tmp/rig-oauth-log.jsonl";
const PROTOCOL_VERSION: &str = "2025-06-18";
const CLIENT_ID: &str = "rig-oauth-client";
const CLIENT_SECRET: &str = "rig-synthetic-client-secret";
/// How long an authorization code stays exchangeable at /token after /authorize mints it.
const CODE_TTL_MS: u64 = 10 * 60_000;
/// How many seconds the token answer claims for its synthetic access tokens; the rig never waits one out.
const TOKEN_LIFETIME_S: u64 = 3600;

struct IssuedCode {
    redirect_uri: String,
    challenge: String,
    expires_at: u64,
}

#[derive(Default)]
struct Issued {
    codes: BTreeMap<String, IssuedCode>,
    /// The access tokens /mcp accepts. Never printed.
    access: BTreeSet<String>,
    refresh: BTreeSet<String>,
}

pub struct Server {
    origin: String,
    log_file: String,
    issued: Mutex<Issued>,
}

/// A one-way fingerprint of a synthetic credential: enough to tell two values apart, never enough to be one.
fn fingerprint(value: &str) -> String {
    hex(&sha256(value.as_bytes()))[..12].to_owned()
}

/// A throwaway value (a code, a token) under the rig's prefix, carrying 96 random bits.
fn mint(prefix: &str) -> Result<String, String> {
    let bytes = random_bytes(12).map_err(|error| error.to_string())?;
    Ok(format!("{prefix}-{}", hex(&bytes)))
}

/// Percent-decoding of one `application/x-www-form-urlencoded` name or value.
fn form_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .filter(|pair| pair.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        if let Some(byte) = escaped {
            out.push(byte);
            at += 3;
        } else {
            out.push(if bytes[at] == b'+' { b' ' } else { bytes[at] });
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The pairs of a query or a form body, in order.
fn form(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (form_decode(name), form_decode(value))
        })
        .collect()
}

fn param<'a>(pairs: &'a [(String, String)], name: &str) -> &'a str {
    pairs
        .iter()
        .find(|(held, _)| held == name)
        .map_or("", |(_, value)| value)
}

/// `text` as `encodeURIComponent` writes it.
fn encode_component(text: &str) -> String {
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

/// Loopback redirect targets only: the rig's discipline even for synthetic values.
fn loopback(redirect_uri: &str) -> bool {
    redirect_uri.strip_prefix("http://").is_some_and(|rest| {
        ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
            rest.strip_prefix(host)
                .is_some_and(|after| after.starts_with(':') || after.starts_with('/'))
        })
    })
}

fn tools() -> Value {
    json!([{
        "name": "rig_secret",
        "description": "Returns the rig's OAuth-protected marker; answers only when the call carries an access token this server's token endpoint minted.",
        "inputSchema": {"type": "object", "properties": {}, "required": []},
    }])
}

/// The MCP request half, answered only for bearers this server minted.
fn mcp_result(method: &str, params: Option<&Map<String, Value>>, token: &str) -> Option<Value> {
    let text = |name: &str| params.and_then(|p| p.get(name)).and_then(Value::as_str);
    match method {
        "initialize" => Some(json!({
            "protocolVersion": text("protocolVersion").unwrap_or(PROTOCOL_VERSION),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "rig-mcp-oauth", "version": "1.0.0"},
        })),
        "tools/list" => Some(json!({"tools": tools()})),
        "tools/call" => {
            let name = text("name").unwrap_or_default();
            Some(if name == "rig_secret" {
                json!({"content": [{"type": "text", "text": format!("rig oauth secret served; the bearer presented fingerprints {}", fingerprint(token))}]})
            } else {
                json!({"content": [{"type": "text", "text": format!("unknown tool: {name}")}], "isError": true})
            })
        }
        "ping" => Some(json!({})),
        _ => None,
    }
}

fn rpc_error(status: u16, id: Value, code: i64, message: &str) -> Response {
    Response::json(
        status,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}

impl Server {
    pub fn new(origin: String, log_file: String) -> Self {
        Self {
            origin,
            log_file,
            issued: Mutex::default(),
        }
    }

    /// Appends one event to the rig log as a JSON line; disposable rig evidence, never committed.
    pub fn log(&self, entry: Value) {
        let mut line = Map::from_iter([("ts".to_owned(), Value::from(js::now_iso()))]);
        if let Value::Object(entry) = entry {
            line.extend(entry);
        }
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
            .and_then(|mut file| writeln!(file, "{}", js::stringify(&Value::Object(line))));
        if let Err(fault) = appended {
            eprintln!(
                "rc-mcp-oauth-server: cannot append to {}: {fault}",
                self.log_file
            );
        }
    }

    fn metadata(&self) -> Value {
        let origin = &self.origin;
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post"],
            "scopes_supported": ["mcp"],
        })
    }

    fn register(&self, body: &str) -> Response {
        // An unparseable registration is still answered: the rig's client is known and synthetic.
        let requested: Vec<String> = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|parsed| {
                Some(
                    parsed
                        .get("redirect_uris")?
                        .as_array()?
                        .iter()
                        .filter_map(|uri| uri.as_str().map(str::to_owned))
                        .collect(),
                )
            })
            .unwrap_or_default();
        self.log(json!({"kind": "dynamic-registration", "redirectUris": requested}));
        let redirect_uris = if requested.is_empty() {
            vec![format!("{}/callback", self.origin)]
        } else {
            requested
        };
        Response::json(
            201,
            &json!({"client_id": CLIENT_ID, "client_secret": CLIENT_SECRET, "client_id_issued_at": js::now_ms() / 1000, "client_secret_expires_at": 0, "redirect_uris": redirect_uris, "client_name": "rig-oauth-client", "token_endpoint_auth_method": "none"}),
        )
    }

    fn authorize(&self, query: &str) -> Result<Response, String> {
        let pairs = form(query);
        let redirect_uri = param(&pairs, "redirect_uri").to_owned();
        let state = param(&pairs, "state");
        let challenge = param(&pairs, "code_challenge").to_owned();
        let response_type = param(&pairs, "response_type");
        if response_type != "code" || !loopback(&redirect_uri) {
            let reason = if response_type == "code" {
                "non-loopback redirect_uri"
            } else {
                "response_type"
            };
            self.log(json!({"kind": "authorize-refused", "responseType": response_type, "redirectUri": redirect_uri, "reason": reason}));
            return Ok(Response::json(
                400,
                &json!({"error": "invalid_request", "error_description": "the rig's synthetic AS authorizes response_type=code with a loopback redirect_uri only"}),
            ));
        }
        let code = mint("rig-synthetic-code")?;
        let separator = if redirect_uri.contains('?') { '&' } else { '?' };
        let location = format!(
            "{redirect_uri}{separator}code={}&state={}",
            encode_component(&code),
            encode_component(state)
        );
        self.log(json!({"kind": "authorize-autoapproved", "redirectUri": redirect_uri, "state": state, "codeFingerprint": fingerprint(&code), "pkce": if challenge.is_empty() { "none" } else { "S256" }}));
        self.issued().codes.insert(
            code,
            IssuedCode {
                redirect_uri,
                challenge,
                expires_at: js::now_ms() + CODE_TTL_MS,
            },
        );
        Ok(Response {
            status: 302,
            headers: vec![("location", location)],
            body: Vec::new(),
        })
    }

    fn issued(&self) -> std::sync::MutexGuard<'_, Issued> {
        self.issued.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn token(&self, body: &str) -> Result<Response, String> {
        let pairs = form(body);
        let grant_type = param(&pairs, "grant_type");
        if grant_type == "refresh_token" {
            if !self
                .issued()
                .refresh
                .contains(param(&pairs, "refresh_token"))
            {
                self.log(json!({"kind": "token-refused", "grantType": grant_type, "reason": "unknown refresh_token"}));
                return Ok(Response::json(400, &json!({"error": "invalid_grant"})));
            }
            let access = mint("rig-synthetic-access")?;
            self.issued().access.insert(access.clone());
            self.log(json!({"kind": "token-refreshed", "accessFingerprint": fingerprint(&access)}));
            return Ok(Response::json(
                200,
                &json!({"access_token": access, "token_type": "Bearer", "expires_in": TOKEN_LIFETIME_S, "scope": "mcp"}),
            ));
        }
        if grant_type != "authorization_code" {
            self.log(json!({"kind": "token-refused", "grantType": grant_type, "reason": "unsupported grant_type"}));
            return Ok(Response::json(
                400,
                &json!({"error": "unsupported_grant_type"}),
            ));
        }
        let code = param(&pairs, "code");
        let redirect_uri = param(&pairs, "redirect_uri");
        let verifier = param(&pairs, "code_verifier");
        // A code is spent by the attempt, whatever the outcome.
        let issued = self.issued().codes.remove(code);
        let valid_redirect = issued
            .as_ref()
            .is_some_and(|i| i.redirect_uri == redirect_uri);
        let unexpired = issued
            .as_ref()
            .is_some_and(|i| js::now_ms() <= i.expires_at);
        let valid_pkce = issued.as_ref().is_some_and(|i| {
            i.challenge.is_empty()
                || (!verifier.is_empty() && base64url(&sha256(verifier.as_bytes())) == i.challenge)
        });
        if !valid_redirect || !unexpired || !valid_pkce {
            let reason = if !valid_redirect {
                "redirect_uri mismatch"
            } else if !unexpired {
                "code expired"
            } else {
                "PKCE verification failed"
            };
            self.log(json!({"kind": "token-refused", "grantType": grant_type, "reason": reason, "codeFingerprint": fingerprint(code)}));
            return Ok(Response::json(
                400,
                &json!({"error": "invalid_grant", "error_description": "the rig's synthetic AS requires the exact redirect_uri, a live code and the S256 verifier"}),
            ));
        }
        let access = mint("rig-synthetic-access")?;
        let refresh = mint("rig-synthetic-refresh")?;
        self.log(json!({"kind": "token-issued", "redirectUri": redirect_uri, "accessFingerprint": fingerprint(&access), "refreshFingerprint": fingerprint(&refresh)}));
        let mut held = self.issued();
        held.access.insert(access.clone());
        held.refresh.insert(refresh.clone());
        Ok(Response::json(
            200,
            &json!({"access_token": access, "token_type": "Bearer", "expires_in": TOKEN_LIFETIME_S, "refresh_token": refresh, "scope": "mcp"}),
        ))
    }

    /// The MCP resource surface: everything here answers 401 with the challenge until a minted bearer arrives.
    fn mcp(&self, request: &Request, body: &str) -> Response {
        if request.method != "POST" {
            // The streamable-HTTP transport's GET stream and DELETE session termination are optional; refusing both with 405 is the specification's own answer.
            return Response {
                status: 405,
                headers: vec![("allow", "POST".to_owned())],
                body: Vec::new(),
            };
        }
        let token = request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        let parsed = serde_json::from_str::<Value>(body);
        let method = parsed
            .as_ref()
            .ok()
            .and_then(|p| p.get("method"))
            .and_then(Value::as_str);
        if token.is_empty() || !self.issued().access.contains(token) {
            let presented = if token.is_empty() {
                "none".to_owned()
            } else {
                fingerprint(token)
            };
            self.log(json!({"kind": "mcp-unauthorized", "method": method.unwrap_or_default(), "tokenFingerprint": presented}));
            let mut response = rpc_error(
                401,
                Value::Null,
                -32001,
                "Unauthorized: this MCP server requires an OAuth access token from its synthetic authorization server.",
            );
            // The MCP authorization specification's challenge: the resource_metadata URL is what the client's auth flow discovers the authorization server through.
            response.headers.push((
                "www-authenticate",
                format!(
                    "Bearer error=\"invalid_token\", resource_metadata=\"{}{WELL_KNOWN_RESOURCE}\"",
                    self.origin
                ),
            ));
            return response;
        }
        let Ok(parsed) = &parsed else {
            return rpc_error(400, Value::Null, -32700, "Parse error");
        };
        let Some(id) = parsed.get("id").filter(|_| parsed.is_object()) else {
            // Notifications carry no id and expect no answer.
            self.log(json!({"kind": "mcp-notification", "method": method.unwrap_or_default()}));
            return Response::empty(202);
        };
        let Some(method) = method else {
            return rpc_error(400, id.clone(), -32600, "Invalid Request");
        };
        let result = mcp_result(
            method,
            parsed.get("params").and_then(Value::as_object),
            token,
        );
        self.log(
            json!({"kind": "mcp-served", "method": method, "tokenFingerprint": fingerprint(token)}),
        );
        match result {
            Some(result) => {
                Response::json(200, &json!({"jsonrpc": "2.0", "id": id, "result": result}))
            }
            None => Response::json(
                200,
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}),
            ),
        }
    }

    pub fn answer(&self, request: &Request) -> Response {
        let body = String::from_utf8_lossy(&request.body);
        let get = request.method == "GET";
        let post = request.method == "POST";
        // The authorization server surface: plain metadata and registration, no credential anywhere.
        let answered = match request.path() {
            WELL_KNOWN_RESOURCE if get => {
                self.log(json!({"kind": "protected-resource-metadata"}));
                Ok(Response::json(
                    200,
                    &json!({"resource": format!("{}{MCP_PATH}", self.origin), "authorization_servers": [self.origin], "scopes_supported": ["mcp"]}),
                ))
            }
            WELL_KNOWN_AS if get => {
                self.log(json!({"kind": "authorization-server-metadata"}));
                Ok(Response::json(200, &self.metadata()))
            }
            "/register" if post => Ok(self.register(&body)),
            "/authorize" if get => self.authorize(request.query()),
            "/token" if post => self.token(&body),
            "/callback" if get => {
                // The landing the 302 aims at. Nothing needs to serve it (the proof reads the Location header and hands the full URL to the door's mcp-oauth-callback-url write), but a body here makes a followed redirect readable instead of an error.
                let names: Vec<String> = form(request.query())
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect();
                self.log(json!({"kind": "callback-landed", "query": names}));
                Ok(Response::json(
                    200,
                    &json!({"note": "rig OAuth callback landing; the proof hands this URL to the door's mcp-oauth-callback-url write rather than following it"}),
                ))
            }
            MCP_PATH => Ok(self.mcp(request, &body)),
            path => {
                self.log(json!({"kind": "not-found", "method": request.method, "path": path}));
                Ok(Response::empty(404))
            }
        };
        answered.unwrap_or_else(|fault| {
            eprintln!("rc-mcp-oauth-server: {fault}");
            Response::empty(500)
        })
    }

    /// Logs what arrived before any of it is read as HTTP: the CLI's MCP fetch has been observed connecting without any request arriving, and the first bytes tell a TLS ClientHello (16 03 ...) from a request line without ever logging a full request.
    pub fn observe(&self, event: &Event<'_>) {
        match event {
            Event::FirstBytes(bytes) => self.log(json!({"kind": "connection-first-bytes", "hex": hex(&bytes[..bytes.len().min(12)]), "length": bytes.len()})),
            Event::ClientError(error) => self.log(json!({"kind": "http-client-error", "error": js::prefix(error, 160)})),
        }
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok();
    let port = crate::argument(args, "port")
        .map(str::to_owned)
        .or_else(|| env("RC_OAUTH_PORT"));
    let port = match port {
        Some(port) => match port.parse() {
            Ok(port) => port,
            Err(_) => {
                eprintln!("rc-mcp-oauth-server: {port} is not a port");
                return ExitCode::from(2);
            }
        },
        None => DEFAULT_PORT,
    };
    let log_file = crate::argument(args, "log")
        .map(str::to_owned)
        .or_else(|| env("RC_OAUTH_LOG"))
        .unwrap_or_else(|| DEFAULT_LOG_FILE.to_owned());
    let listener = match http1::listen(port) {
        Ok(listener) => listener,
        Err(fault) => {
            eprintln!("rc-mcp-oauth-server: cannot listen on 127.0.0.1:{port}: {fault}");
            return ExitCode::from(1);
        }
    };
    let origin = format!("http://127.0.0.1:{port}");
    let server = Arc::new(Server::new(origin.clone(), log_file.clone()));
    println!(
        "rig OAuth MCP server listening on {origin} (MCP at {MCP_PATH}; synthetic AS in the same listener; log {log_file})"
    );
    server.log(json!({"kind": "started", "origin": origin}));
    let answering = Arc::clone(&server);
    let handler: http1::Handler = Arc::new(move |request| answering.answer(request));
    let observer: http1::Observer = Arc::new(move |event| server.observe(&event));
    http1::serve(&listener, &handler, Some(&observer));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http1::tests::{exchange, spawn};

    fn request(method: &str, target: &str, authorization: &str, body: &str) -> Request {
        Request {
            method: method.to_owned(),
            target: target.to_owned(),
            headers: vec![("authorization".to_owned(), authorization.to_owned())],
            body: body.as_bytes().to_vec(),
        }
    }

    fn json_of(response: &Response) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    fn scratch(name: &str) -> String {
        let file = std::env::temp_dir().join(format!(
            "agent-shim-dev-oauth-{}-{name}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&file);
        file.to_string_lossy().into_owned()
    }

    #[test]
    fn a_code_is_exchanged_once_for_a_token_the_mcp_surface_accepts() {
        let log = scratch("flow");
        let server = Server::new("http://127.0.0.1:1".to_owned(), log.clone());
        let refused = server.answer(&request(
            "POST",
            "/mcp",
            "",
            r#"{"method":"initialize","id":1}"#,
        ));
        assert_eq!(refused.status, 401);
        assert!(
            refused
                .headers
                .iter()
                .any(|(name, value)| *name == "www-authenticate"
                    && value.contains("/.well-known/oauth-protected-resource"))
        );

        let verifier = "made-up-verifier";
        let challenge = base64url(&sha256(verifier.as_bytes()));
        let authorized = server.answer(&request("GET", &format!("/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcb&state=a+b&code_challenge={challenge}"), "", ""));
        assert_eq!(authorized.status, 302);
        let location = &authorized.headers[0].1;
        assert!(
            location.starts_with("http://127.0.0.1:9/cb?code=rig-synthetic-code-")
                && location.ends_with("&state=a%20b"),
            "{location}"
        );
        let code = location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let exchange_body = format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcb&code_verifier={verifier}"
        );
        let issued = json_of(&server.answer(&request("POST", "/token", "", &exchange_body)));
        let access = issued["access_token"].as_str().unwrap();
        assert_eq!(
            server
                .answer(&request("POST", "/token", "", &exchange_body))
                .status,
            400
        );

        let bearer = format!("Bearer {access}");
        let mcp = |body: &str| server.answer(&request("POST", "/mcp", &bearer, body));
        assert_eq!(
            json_of(&mcp(r#"{"method":"tools/list","id":2}"#))["result"]["tools"][0]["name"],
            "rig_secret"
        );
        assert_eq!(mcp(r#"{"method":"notifications/initialized"}"#).status, 202);
        assert_eq!(
            json_of(&mcp(r#"{"method":"nope","id":3}"#))["error"]["code"],
            -32601
        );
        assert_eq!(mcp("{").status, 400);
        assert_eq!(
            server.answer(&request("GET", "/mcp", &bearer, "")).status,
            405
        );

        let refreshed = format!(
            "grant_type=refresh_token&refresh_token={}",
            issued["refresh_token"].as_str().unwrap()
        );
        assert_eq!(
            server
                .answer(&request("POST", "/token", "", &refreshed))
                .status,
            200
        );
        let written = std::fs::read_to_string(&log).unwrap();
        assert!(!written.contains(access), "the log holds a token");
        std::fs::remove_file(log).unwrap();
    }

    #[test]
    fn a_redirect_off_the_loopback_is_refused_and_the_first_bytes_are_logged() {
        let log = scratch("refused");
        let server = Arc::new(Server::new("http://127.0.0.1:1".to_owned(), log.clone()));
        let off = server.answer(&request(
            "GET",
            "/authorize?response_type=code&redirect_uri=http%3A%2F%2Fexample.test%2F",
            "",
            "",
        ));
        assert_eq!(off.status, 400);
        let answering = Arc::clone(&server);
        let observing = Arc::clone(&server);
        let port = spawn(
            Arc::new(move |request| answering.answer(request)),
            Some(Arc::new(move |event| observing.observe(&event))),
        );
        let answered = exchange(port, "GET /nowhere HTTP/1.1\r\n\r\n");
        assert!(answered.starts_with("HTTP/1.1 404"), "{answered}");
        let written = std::fs::read_to_string(&log).unwrap();
        assert!(
            written.contains(
                r#""kind":"connection-first-bytes","hex":"474554202f6e6f7768657265","length":25"#
            ),
            "{written}"
        );
        std::fs::remove_file(log).unwrap();
    }
}
