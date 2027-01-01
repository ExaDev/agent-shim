//! A door's request path over real provider files and a local upstream: what a launch's child sends goes in at the pipeline, and a test reads what the upstream received, what the session was answered and what the door logged. The route to the real API is replaced by a stand-in, so nothing leaves the machine.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::codex_core::auth::CodexCredentials;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::codex::{
    CodexAuthError, CodexAuthStore, CodexProviderLookup, CodexRoutePorts, CodexUpstreamPorts,
    FetchError, PooledUpstreamFetch, UpstreamFetch, UpstreamRequest, UpstreamResponse,
};
use agent_shim_door::headroom_routing::{HeadroomDecision, empty_routing_setting};
use agent_shim_door::keepers::UpstreamCatalogueFetch;
use agent_shim_door::pipeline::{
    Admission, LISTENER_FAULT_STATUS, PipelineDeps, ResolveRouteFn, ResolvedRoute, RouteResolution,
    serve_routed,
};
use agent_shim_door::provider_route::{
    CachingCatalogueModels, MainLoopRouteRecord, ProviderRouteResolverDeps,
    RealAsyncCredentialPort, create_provider_route_resolver,
};
use agent_shim_door::route::{
    FrontDoorRoute, RoutedRequest, RoutedResponse, internal_header_value,
};
use agent_shim_door::state::{
    DoorFs, FileFingerprint, FrontDoorLaunch, FsMainLoopRouteStore, RealDoorFs,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{
    ListenSource, PooledHttpClient, channel_body, empty_body, full_body,
};
use agent_shim_net::http_server::{HttpServerHandle, start_http_server};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response};
use http_body_util::BodyExt;
use serde_json::{Value, json};

pub const SESSION: &str = "s-1";
pub const LAUNCH: FrontDoorLaunch = FrontDoorLaunch {
    pid: 41,
    started_at: 7,
};
pub const Z_OPUS: &str = "glm-opus";
pub const Z_SONNET: &str = "glm-sonnet";
pub const Z_HAIKU: &str = "glm-haiku";
const CLASS_HEADER: &str = "x-claude-code-request-class";
static WORLDS: AtomicU32 = AtomicU32::new(0);

/// One request an upstream received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: String,
}

impl Seen {
    pub fn model(&self) -> Option<String> {
        serde_json::from_str::<Value>(&self.body)
            .ok()?
            .get("model")?
            .as_str()
            .map(str::to_owned)
    }
}

/// How the upstream answers one request: a status, a content type and a body.
pub type Answer =
    Arc<dyn Fn(&Seen) -> Response<agent_shim_net::http_client::BoxBody> + Send + Sync>;

pub fn json_answer(status: u16, body: &Value) -> Response<agent_shim_net::http_client::BoxBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(body.to_string()))
        .expect("a well-formed answer")
}

fn message() -> Value {
    json!({ "type": "message", "model": Z_HAIKU, "usage": { "input_tokens": 1, "output_tokens": 1 } })
}

pub struct Upstream {
    pub port: u16,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub answer: Arc<Mutex<Answer>>,
    _server: HttpServerHandle,
}

impl Upstream {
    pub async fn start() -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Mutex<Answer>> =
            Arc::new(Mutex::new(Arc::new(|_| json_answer(200, &message()))));
        let handler = {
            let (seen, answer) = (Arc::clone(&seen), Arc::clone(&answer));
            Arc::new(
                move |request: http::Request<agent_shim_net::http_client::BoxBody>, _, _| {
                    let (seen, answer) = (Arc::clone(&seen), Arc::clone(&answer));
                    let answered: Pin<
                        Box<
                            dyn Future<Output = Response<agent_shim_net::http_client::BoxBody>>
                                + Send,
                        >,
                    > = Box::pin(async move {
                        let (parts, body) = request.into_parts();
                        let body = match body.collect().await {
                            Ok(body) => body.to_bytes(),
                            Err(_) => Bytes::new(),
                        };
                        let request = Seen {
                            method: parts.method,
                            path: parts.uri.to_string(),
                            headers: parts.headers,
                            body: String::from_utf8_lossy(&body).into_owned(),
                        };
                        seen.lock().unwrap().push(request.clone());
                        let answer = Arc::clone(&*answer.lock().unwrap());
                        answer(&request)
                    });
                    answered
                },
            )
        };
        let server = start_http_server(ListenSource::PreferredPort(None), None, handler)
            .await
            .expect("the upstream listens");
        Self {
            port: server.port(),
            seen,
            answer,
            _server: server,
        }
    }

    pub fn answers(
        &self,
        answer: impl Fn(&Seen) -> Response<agent_shim_net::http_client::BoxBody> + Send + Sync + 'static,
    ) {
        *self.answer.lock().unwrap() = Arc::new(answer);
    }

    /// The model of each inference request received, in order.
    pub fn models(&self) -> Vec<Option<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.method == Method::POST)
            .map(Seen::model)
            .collect()
    }

    pub fn paths(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|seen| seen.path.clone())
            .collect()
    }
}

/// The real file system, with the reads of chosen paths failing as the system would fail them.
#[derive(Default)]
pub struct FaultyFs {
    failing: Mutex<BTreeMap<PathBuf, String>>,
}

impl FaultyFs {
    pub fn fail(&self, path: impl Into<PathBuf>, code: Option<&str>) {
        let path = path.into();
        let mut failing = self.failing.lock().unwrap();
        match code {
            Some(code) => {
                failing.insert(path, code.to_owned());
            }
            None => {
                failing.remove(&path);
            }
        }
    }

    fn check(&self, path: &Path) -> io::Result<()> {
        match self.failing.lock().unwrap().get(path) {
            Some(code) => Err(io::Error::from_raw_os_error(errno_of(code))),
            None => Ok(()),
        }
    }
}

/// The system's number for `code` on the host the tests run on.
fn errno_of(code: &str) -> i32 {
    match code {
        "EINTR" => 4,
        "EIO" => 5,
        "EAGAIN" if cfg!(target_os = "linux") => 11,
        "EAGAIN" => 35,
        "EACCES" => 13,
        "EBUSY" => 16,
        "ENFILE" => 23,
        "EMFILE" => 24,
        "ENOSPC" => 28,
        other => panic!("no number is known for {other}"),
    }
}

impl DoorFs for FaultyFs {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        self.check(path)?;
        RealDoorFs.read_file_utf8(path)
    }
    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
        RealDoorFs.write_file_private(path, content)
    }
    fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
        RealDoorFs.write_file_exclusive(path, content)
    }
    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        RealDoorFs.mkdirp(dir)
    }
    fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
        RealDoorFs.mkdir_private(dir)
    }
    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.check(dir)?;
        RealDoorFs.readdir(dir)
    }
    fn remove_recursive(&self, path: &Path) -> io::Result<()> {
        RealDoorFs.remove_recursive(path)
    }
    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
        RealDoorFs.lstat_fingerprint(path)
    }
    fn revision(&self, path: &Path) -> io::Result<Option<String>> {
        RealDoorFs.revision(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        RealDoorFs.is_dir(path)
    }
}

struct FixedLogin;

impl CodexAuthStore for FixedLogin {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async {
            Ok(CodexCredentials {
                access_token: "codex-token".to_owned(),
                account_id: Some("codex-account".to_owned()),
            })
        })
    }
    fn refresh<'a>(
        &'a self,
        _rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        self.current()
    }
}

/// The Codex backend: records each call and answers one finished turn.
#[derive(Default)]
struct CodexBackend(Arc<Mutex<Vec<Value>>>);

const CODEX_TURN: &str = concat!(
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
);

impl UpstreamFetch for CodexBackend {
    fn fetch<'a>(
        &'a self,
        _url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>> {
        let body = init
            .body
            .as_deref()
            .and_then(|body| serde_json::from_str(body).ok())
            .unwrap_or(Value::Null);
        self.0.lock().unwrap().push(body);
        Box::pin(async {
            Ok(UpstreamResponse::from_bytes(
                200,
                BTreeMap::from([("content-type".to_owned(), "text/event-stream".to_owned())]),
                Bytes::from_static(CODEX_TURN.as_bytes()),
            ))
        })
    }
}

/// The class and model of each request that would have gone to the real API.
type Reached = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

/// The route to the real API, which answers here instead and records what it was given.
struct StandIn {
    reached: Reached,
}

impl FrontDoorRoute for StandIn {
    fn name(&self) -> &str {
        "anthropic"
    }
    fn headroom_eligible(&self) -> bool {
        false
    }
    fn headroom_upstream(&self) -> Option<&str> {
        None
    }
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let class = internal_header_value(&request.headers, CLASS_HEADER);
            let body = request
                .body
                .collect()
                .await
                .expect("a whole body")
                .to_bytes();
            let model = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|body| body.get("model")?.as_str().map(str::to_owned));
            self.reached.lock().unwrap().push((class, model));
            response.start(
                299,
                BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            );
            response.write(Bytes::from_static(b"{}")).await;
            response.end().await;
        })
    }
}

pub struct World {
    pub root: PathBuf,
    pub paths: LayoutPaths,
    pub fs: Arc<FaultyFs>,
    pub upstream: Upstream,
    pub logged: Arc<Mutex<Vec<String>>>,
    pub to_anthropic: Reached,
    /// The body of each call the Codex translator made of its backend.
    pub codex_calls: Arc<Mutex<Vec<Value>>>,
    record: Arc<MainLoopRouteRecord>,
    pipeline: Arc<PipelineDeps>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub struct Answered {
    pub status: u16,
    pub text: String,
}

impl Answered {
    /// The message of an error answer.
    pub fn message(&self) -> String {
        serde_json::from_str::<Value>(&self.text)
            .ok()
            .and_then(|body| Some(body.get("error")?.get("message")?.as_str()?.to_owned()))
            .unwrap_or_default()
    }
}

/// One request as a launch's child sends it.
#[derive(Default)]
pub struct Sent<'a> {
    pub model: &'a str,
    /// The body as sent, in place of one built from `model`.
    pub raw: Option<Bytes>,
    pub class: Option<&'a str>,
    pub agent_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub identity: Option<&'a str>,
    pub path: Option<&'a str>,
    pub session: Option<&'a str>,
    pub headers: &'a [(&'static str, &'a str)],
    /// The method, when it is not a POST.
    pub method: Option<Method>,
    /// Whether the body is framed by chunks, as Claude Code frames it, and not by a length.
    pub chunked: bool,
}

/// The files and ports a world starts with, over the defaults.
pub type Adjust = Box<dyn FnOnce(&mut ProviderRouteResolverDeps, &LayoutPaths)>;

impl World {
    pub async fn start() -> Self {
        Self::with(Box::new(|_, _| {})).await
    }

    pub async fn with(adjust: Adjust) -> Self {
        let root = std::env::temp_dir().join(format!(
            "agent-shim-routing-{}-{}",
            std::process::id(),
            WORLDS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = LayoutPaths::build(&root.to_string_lossy());
        std::fs::create_dir_all(&paths.providers_dir).unwrap();
        std::fs::create_dir_all(&paths.frontdoor_sessions_dir).unwrap();
        let upstream = Upstream::start().await;
        let base = format!("http://127.0.0.1:{}", upstream.port);
        let write = |name: &str, definition: &Value| write_provider(&paths, name, definition);
        write(
            "z",
            &json!({ "displayName": "Z", "baseUrl": base, "credential": { "sources": [{ "literal": "z-token" }] }, "env": { "ANTHROPIC_DEFAULT_HAIKU_MODEL": Z_HAIKU, "ANTHROPIC_DEFAULT_SONNET_MODEL": Z_SONNET, "ANTHROPIC_DEFAULT_OPUS_MODEL": Z_OPUS } }),
        );
        write(
            "cx",
            &json!({ "kind": "codex", "displayName": "Codex", "credential": { "sources": [{ "literal": "placeholder" }] } }),
        );
        write(
            "ag",
            &json!({ "kind": "antigravity", "displayName": "Antigravity", "credential": { "sources": [{ "literal": "ag-token" }] }, "antigravity": { "mode": "cloud", "cloud": { "endpoint": base } } }),
        );
        write("r", &json!({ "kind": "router", "displayName": "Router" }));

        let fs = Arc::new(FaultyFs::default());
        let door_fs: Arc<dyn DoorFs> = fs.clone();
        let dialer = Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        ));
        let client = Arc::new(PooledHttpClient::new(dialer));
        let fetch: Arc<dyn UpstreamFetch> = Arc::new(PooledUpstreamFetch::new(client.clone()));
        let logged = Arc::new(Mutex::new(Vec::new()));
        let log: Arc<dyn Fn(&str) + Send + Sync> = {
            let logged = Arc::clone(&logged);
            Arc::new(move |line| logged.lock().unwrap().push(line.to_owned()))
        };
        let record = Arc::new(MainLoopRouteRecord::new(
            Arc::new(|_| true),
            Arc::new(FsMainLoopRouteStore::new(
                door_fs.clone(),
                PathBuf::from(&paths.frontdoor_sessions_dir),
            )),
            Arc::clone(&log),
        ));
        let codex_calls = Arc::new(Mutex::new(Vec::new()));
        let codex = CodexUpstreamPorts::new(
            Arc::new(CodexBackend(Arc::clone(&codex_calls))),
            Arc::new(FixedLogin),
        );
        let mut deps = ProviderRouteResolverDeps {
            fs: door_fs.clone(),
            paths: paths.clone(),
            http_client: client,
            upstream_fetch: fetch.clone(),
            credentials: Arc::new(RealAsyncCredentialPort::without_cache("/home/nobody")),
            codex_ports: Arc::new(CodexRoutePorts {
                codex_cli: codex.clone(),
                chatgpt_sign_in: codex,
                load_provider: Arc::new(|_| {
                    CodexProviderLookup::Ok(
                        agent_shim_core::codex_core::translate::resolve_codex_config(None),
                    )
                }),
                write_usage_snapshot: None,
                now_ms: Arc::new(|| 0.0),
                log: Arc::clone(&log),
            }),
            env: BTreeMap::new(),
            direct_port: Arc::new(|| 9),
            now_ms: Arc::new(|| 0.0),
            log: Arc::clone(&log),
            main_loop_routes: Arc::clone(&record),
            models_for: None,
            targets: None,
            usage_snapshot_of: None,
            observations: None,
            account_moves: None,
            rc_self_host_route: None,
            catalogue_fetch: Some(Arc::new(UpstreamCatalogueFetch(fetch))),
            catalogue_models: Some(Arc::new(CachingCatalogueModels::new(
                door_fs,
                PathBuf::from(&paths.catalogue_dir),
            ))),
            observe_anthropic_passthrough: None,
            identity_name_of: None,
            route_overrides: None,
            selector_state: None,
            messages_body_limit_bytes: None,
        };
        adjust(&mut deps, &paths);
        let to_anthropic = Arc::new(Mutex::new(Vec::new()));
        let resolver = create_provider_route_resolver(Arc::new(deps));
        let resolve = standing_in(Arc::clone(&resolver), Arc::clone(&to_anthropic));
        let pipeline = Arc::new(PipelineDeps {
            fault_status: LISTENER_FAULT_STATUS,
            resolve_route: resolve,
            response_observers: Vec::new(),
            headroom: None,
            headroom_decision: Arc::new(HeadroomDecision::new(Arc::new(empty_routing_setting))),
            answers_headroom_hop: false,
            canonical_provider: Arc::new(str::to_owned),
            now: Arc::new(|| 0),
            log,
            admit: Arc::new(|request| Admission::Ok {
                headers: request.forwardable.clone(),
                identity: None,
                launch: Some(LAUNCH),
            }),
            merge_connector_list: None,
            lend_web_search: None,
        });
        Self {
            root,
            paths,
            fs,
            upstream,
            logged,
            to_anthropic,
            codex_calls,
            record,
            pipeline,
        }
    }

    pub fn set_provider(&self, name: &str, definition: &Value) {
        write_provider(&self.paths, name, definition);
    }

    pub fn provider_file(&self, name: &str) -> PathBuf {
        Path::new(&self.paths.providers_dir).join(format!("{name}.json"))
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.upstream.port)
    }

    pub fn logged(&self) -> Vec<String> {
        self.logged.lock().unwrap().clone()
    }

    /// The model of each request that would have gone to the real API.
    pub fn anthropic_models(&self) -> Vec<Option<String>> {
        self.to_anthropic
            .lock()
            .unwrap()
            .iter()
            .map(|(_, model)| model.clone())
            .collect()
    }

    /// The route the launch's main loop was last recorded on, as text to compare.
    pub fn context(&self) -> String {
        format!("{:?}", self.record.route_of(LAUNCH))
    }

    pub fn codex_models(&self) -> Vec<Option<String>> {
        self.codex_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| Some(call.get("model")?.as_str()?.to_owned()))
            .collect()
    }

    pub async fn send(&self, sent: Sent<'_>) -> Answered {
        let mut headers = HeaderMap::new();
        let mut set = |name: &'static str, value: Option<&str>| {
            if let Some(value) = value {
                headers.append(
                    HeaderName::from_static(name),
                    HeaderValue::from_str(value).expect("a header value"),
                );
            }
        };
        set("content-type", Some("application/json"));
        set(
            "x-agent-shim-session",
            Some(sent.session.unwrap_or(SESSION)),
        );
        set("x-agent-shim-provider", sent.provider);
        set("x-agent-shim-identity", sent.identity);
        set(CLASS_HEADER, sent.class);
        set("x-claude-code-agent-id", sent.agent_id);
        for (name, value) in sent.headers {
            set(name, Some(value));
        }
        let body = sent.raw.unwrap_or_else(|| {
            Bytes::from(
                json!({ "model": sent.model, "stream": false, "max_tokens": 16, "messages": [{ "role": "user", "content": "hi" }] })
                    .to_string(),
            )
        });
        let length = body.len().to_string();
        let body = if body.is_empty() {
            empty_body()
        } else if sent.chunked {
            headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
            let (sent, parts) = tokio::sync::mpsc::channel(2);
            for part in [body.slice(..1), body.slice(1..)] {
                sent.try_send(Ok(part)).expect("room for both parts");
            }
            channel_body(parts)
        } else {
            headers.insert(
                "content-length",
                HeaderValue::from_str(&length).expect("a header value"),
            );
            full_body(body)
        };
        let response = serve_routed(
            sent.method.unwrap_or(Method::POST),
            sent.path.unwrap_or("/v1/messages").to_owned(),
            headers,
            body,
            Arc::clone(&self.pipeline),
        )
        .await;
        let (parts, body) = response.into_parts();
        let text = match body.collect().await {
            Ok(body) => String::from_utf8_lossy(&body.to_bytes()).into_owned(),
            Err(error) => format!("(cut short: {error})"),
        };
        Answered {
            status: parts.status.as_u16(),
            text,
        }
    }
}

pub fn write_provider(paths: &LayoutPaths, name: &str, definition: &Value) {
    std::fs::write(
        Path::new(&paths.providers_dir).join(format!("{name}.json")),
        definition.to_string(),
    )
    .expect("the provider file is written");
}

fn standing_in(resolve: ResolveRouteFn, reached: Reached) -> ResolveRouteFn {
    Arc::new(move |request| {
        let (resolve, reached) = (Arc::clone(&resolve), Arc::clone(&reached));
        Box::pin(async move {
            match resolve(request).await {
                RouteResolution::Ok(resolved) if resolved.route.name() == "anthropic" => {
                    RouteResolution::Ok(Box::new(ResolvedRoute {
                        route: Arc::new(StandIn { reached }),
                        ..*resolved
                    }))
                }
                resolution => resolution,
            }
        })
    })
}

/// The names in `models`, for an assertion that reads as a list.
pub fn named(models: &[&str]) -> Vec<Option<String>> {
    models
        .iter()
        .map(|model| Some((*model).to_owned()))
        .collect()
}

/// The lines of `logged` that say `text`.
pub fn lines_saying<'a>(logged: &'a [String], text: &str) -> BTreeSet<&'a String> {
    logged.iter().filter(|line| line.contains(text)).collect()
}
