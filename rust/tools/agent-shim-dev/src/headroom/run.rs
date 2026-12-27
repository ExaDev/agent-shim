//! The effects of the measurement: finding and reading transcripts, running the fake upstream and the scratch daemons, and replaying.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agent_shim::headroom::settings::{settings_args, settings_env};
use agent_shim_core::numbers::to_fixed;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{HttpTarget, PooledHttpClient};
use agent_shim_net::http_server::random_uuid_v4;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::{Value, json};

use super::pure::{
    CACHE_READ_RATIO_DEFAULT, CACHE_READ_RATIO_OPUS, Candidate, ChatMessage, Record, Summary,
    Variant, build_requests, main_chain, parse_transcript, parse_transforms, pick_transcripts,
    placeholder_prefix, preserved_prefix, render_table, render_transforms, segments_of, summarise,
    to_messages, variant_matrix,
};
use crate::http1::{self, Request, Response};
use crate::{free_port, js};

/// How many sessions the default workload replays: enough to cover several kinds of work without making a run last hours.
const DEFAULT_SESSIONS: usize = 6;
/// How many consecutive requests of each session are replayed by default: long enough for prefix behaviour to show across turns.
const DEFAULT_REQUESTS: usize = 25;
/// The smallest transcript considered, in bytes: smaller files rarely hold a conversation long enough to fill the requested window.
const MINIMUM_TRANSCRIPT_BYTES: u64 = 500_000;
/// The largest transcript read, in bytes: bounds parse time and memory, since every line is held while the main chain is walked.
const MAXIMUM_TRANSCRIPT_BYTES: u64 = 80_000_000;
/// The largest replayed request body, in bytes (about 300 thousand tokens): bounds the run time of the slowest transform and stays within the context a request can carry.
const MAXIMUM_BODY_BYTES: usize = 1_200_000;
/// Token sizes of the placeholder system prompt and tool block, in the range Claude Code's own occupy.
const DEFAULT_SYSTEM_TOKENS: usize = 12_000;
const DEFAULT_TOOLS_TOKENS: usize = 10_000;
/// How long a daemon may take to answer its readiness probe: the first start also loads the compression model.
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(180);
const DAEMON_READY_POLL: Duration = Duration::from_millis(500);
/// How long one readiness probe may take: a few polling intervals, since a loaded machine answers slowly.
const READY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long one replayed request may take before the run gives up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg(unix)]
/// How long a daemon gets to exit after SIGTERM before it is killed by pid.
const DAEMON_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How many records the warm-up request's synthetic tool result holds: enough JSON for the compressors to load and run, small enough to be quick.
const WARMUP_RECORDS: usize = 300;
/// The model name replayed requests claim: the one most Claude Code traffic on the measured machine used.
const REPLAY_MODEL: &str = "claude-opus-5-5";
/// Output tokens requested: the fake upstream ignores it, but the field is required.
const REPLAY_MAX_TOKENS: u32 = 64;
/// The route the replay sends straight to the upstream, bypassing headroom, to time the same body with no daemon in the path.
const DIRECT_PATH: &str = "/direct/v1/messages";
/// The read multipliers reported side by side: the documented default and Opus 5.5's.
const READ_RATIOS: [(&str, f64); 2] = [
    ("default", CACHE_READ_RATIO_DEFAULT),
    ("opus", CACHE_READ_RATIO_OPUS),
];

struct Options {
    transcripts: Vec<String>,
    projects_dirs: Vec<PathBuf>,
    sessions: usize,
    requests: usize,
    variants: Vec<String>,
    out: Option<PathBuf>,
    /// Reuse the records an earlier run left in `out` for every variant it finished, so an interrupted run continues instead of starting over.
    resume: bool,
    dry_run: bool,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        transcripts: Vec::new(),
        projects_dirs: Vec::new(),
        sessions: DEFAULT_SESSIONS,
        requests: DEFAULT_REQUESTS,
        variants: Vec::new(),
        out: None,
        resume: false,
        dry_run: false,
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        let number = |text: String| {
            text.parse()
                .map_err(|_| format!("{flag} needs a whole number, not {text}"))
        };
        match flag.as_str() {
            "--transcript" => options.transcripts.push(value()?),
            "--projects-dir" => options.projects_dirs.push(value()?.into()),
            "--sessions" => options.sessions = number(value()?)?,
            "--requests" => options.requests = number(value()?)?,
            "--variant" => options.variants.push(value()?),
            "--out" => options.out = Some(value()?.into()),
            "--resume" => options.resume = true,
            "--dry-run" => options.dry_run = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if options.resume && options.out.is_none() {
        return Err("--resume needs --out, the directory holding the records to reuse".to_owned());
    }
    if options.projects_dirs.is_empty() {
        let home = std::env::home_dir().ok_or("there is no home directory")?;
        options
            .projects_dirs
            .push(home.join(".claude").join("projects"));
    }
    Ok(options)
}

/// The names in a directory, sorted; none for one that cannot be read.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn discover(roots: &[PathBuf]) -> Result<Vec<Candidate>, String> {
    let mut candidates = Vec::new();
    for root in roots {
        for project in names(root) {
            let directory = root.join(&project);
            for name in names(&directory) {
                if !name.ends_with(".jsonl") {
                    continue;
                }
                let file = directory.join(name);
                let bytes = std::fs::metadata(&file)
                    .map_err(|error| format!("cannot read {}: {error}", file.display()))?
                    .len();
                if bytes <= MAXIMUM_TRANSCRIPT_BYTES {
                    candidates.push(Candidate {
                        file: file.to_string_lossy().into_owned(),
                        project: project.clone(),
                        bytes,
                    });
                }
            }
        }
    }
    Ok(candidates)
}

struct Session {
    name: String,
    bodies: Vec<Value>,
}

/// The JSON size of a value in bytes, the unit the body cap is stated in.
fn json_bytes(value: &Value) -> usize {
    js::stringify(value).len()
}

/// The longest leading run of messages whose request body, with the fixed prefix, stays within the body cap.
fn within_body_cap(messages: Vec<ChatMessage>, prefix_bytes: usize) -> Vec<ChatMessage> {
    let mut total = prefix_bytes;
    messages
        .into_iter()
        .take_while(|message| {
            total += json_bytes(&message.to_json());
            total <= MAXIMUM_BODY_BYTES
        })
        .collect()
}

/// The user id Claude Code sends for one session.
fn user_id(of: &str, session: &str) -> String {
    format!(
        "user_{}_account__session_{session}",
        hex(&sha256(of.as_bytes()))
    )
}

struct Prefix {
    system: String,
    tools: Vec<Value>,
}

impl Prefix {
    fn to_json(&self) -> Value {
        json!({"system": self.system, "tools": self.tools})
    }

    fn body(&self, messages: Vec<Value>, user_id: &str) -> Value {
        json!({"model": REPLAY_MODEL, "max_tokens": REPLAY_MAX_TOKENS, "stream": false, "system": self.system, "tools": self.tools, "messages": messages, "metadata": {"user_id": user_id}})
    }
}

fn load_session(
    file: &str,
    index: usize,
    requests: usize,
    prefix: &Prefix,
) -> Result<Option<Session>, String> {
    let bytes = std::fs::read(file).map_err(|error| format!("cannot read {file}: {error}"))?;
    let text = String::from_utf8_lossy(&bytes);
    let entries = parse_transcript(text.lines());
    let messages = within_body_cap(
        to_messages(&main_chain(&entries)),
        json_bytes(&prefix.to_json()),
    );
    let built = build_requests(&messages, requests);
    if built.is_empty() {
        return Ok(None);
    }
    let id = random_uuid_v4();
    let user = user_id(&id, &id);
    Ok(Some(Session {
        name: format!("s{}", index + 1),
        bodies: built
            .into_iter()
            .map(|messages| prefix.body(messages.iter().map(ChatMessage::to_json).collect(), &user))
            .collect(),
    }))
}

/// A request unlike any replayed one, sent once per daemon before the replay: the first compression after a start loads the model, which would otherwise be charged to a measured request, and a warm-up identical to a replayed request would be answered from headroom's response cache without compressing anything.
fn warmup_body(prefix: &Prefix) -> Value {
    let records: Value = (0..WARMUP_RECORDS)
        .map(|index| json!({"id": index, "name": format!("warmup-{index}"), "state": "ok", "tags": ["a", "b", "c"]}))
        .collect();
    let messages = vec![
        json!({"role": "user", "content": [{"type": "text", "text": "list the warm-up records"}]}),
        json!({"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_warmup", "name": "PlaceholderTool0", "input": {"input": "list"}}]}),
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_warmup", "content": js::stringify(&records)}]}),
    ];
    prefix.body(messages, &user_id("warmup", &random_uuid_v4()))
}

/// The fake upstream: its port, and the body it last received on the headroom route.
#[derive(Clone)]
struct Upstream {
    port: u16,
    last: Arc<Mutex<Option<Value>>>,
}

impl Upstream {
    fn start() -> Result<Self, String> {
        let listener = http1::listen(0).map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let last = Arc::new(Mutex::new(None));
        let held = Arc::clone(&last);
        let handler: http1::Handler = Arc::new(move |request: &Request| {
            if request.target != DIRECT_PATH {
                *held.lock().unwrap_or_else(PoisonError::into_inner) =
                    serde_json::from_slice(&request.body).ok();
            }
            Response::json(
                200,
                &json!({"id": "msg_replay", "type": "message", "role": "assistant", "model": REPLAY_MODEL, "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}}),
            )
        });
        std::thread::spawn(move || http1::serve(&listener, &handler, None));
        Ok(Self { port, last })
    }

    fn last_body(&self) -> Option<Value> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct Client(PooledHttpClient);

impl Client {
    fn new() -> Self {
        // Every target is an IP literal, so no name is ever resolved.
        let lookup = DoorLookup::with_custom_resolver(|_| async { Ok(Vec::new()) });
        Self(PooledHttpClient::new(Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(lookup),
        ))))
    }

    async fn send(
        &self,
        port: u16,
        method: Method,
        path: &str,
        headers: &HeaderMap,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<(StatusCode, HeaderMap), String> {
        let target = HttpTarget::http("127.0.0.1", port);
        let mut headers = headers.clone();
        headers.insert(
            http::header::HOST,
            HeaderValue::from_str(&format!("127.0.0.1:{port}")).map_err(|e| e.to_string())?,
        );
        let sent = self
            .0
            .send_bytes(&target, method, path, headers, Bytes::from(body));
        let (status, headers, _) = tokio::time::timeout(timeout, sent)
            .await
            .map_err(|_| format!("no answer from 127.0.0.1:{port}{path} in time"))?
            .map_err(|error| error.to_string())?;
        Ok((status, headers))
    }
}

fn headers(pairs: &[(&'static str, &str)]) -> Result<HeaderMap, String> {
    pairs
        .iter()
        .map(|&(name, value)| {
            let value = HeaderValue::from_str(value).map_err(|error| error.to_string())?;
            Ok((HeaderName::from_static(name), value))
        })
        .collect()
}

fn replay_headers(upstream_port: u16) -> Result<HeaderMap, String> {
    let base = format!("http://127.0.0.1:{upstream_port}");
    headers(&[
        ("content-type", "application/json"),
        ("x-api-key", "not-a-real-key"),
        ("anthropic-version", "2023-06-01"),
        ("user-agent", "claude-cli/2.1.0 (external, cli)"),
        ("x-headroom-base-url", &base),
        ("x-headroom-project-id", "headroom-measurement"),
    ])
}

/// The environment a scratch daemon gets: only what it needs to run, never this process's credentials, with every egress and persistence path switched off.
fn daemon_env(workspace: &Path, upstream_port: u16, variant: &Variant) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"]
        .iter()
        .filter_map(|&name| Some((name.to_owned(), std::env::var(name).ok()?)))
        .collect();
    let fixed = [
        (
            "HEADROOM_WORKSPACE_DIR",
            workspace.to_string_lossy().into_owned(),
        ),
        ("HEADROOM_STATELESS", "1".to_owned()),
        ("HEADROOM_OFFLINE", "1".to_owned()),
        ("HF_HUB_OFFLINE", "1".to_owned()),
        ("DO_NOT_TRACK", "1".to_owned()),
        ("LITELLM_LOCAL_MODEL_COST_MAP", "True".to_owned()),
        ("HEADROOM_HTTP2", "0".to_owned()),
        (
            "HEADROOM_ALLOWED_BASE_URLS",
            format!("http://127.0.0.1:{upstream_port}"),
        ),
    ];
    env.extend(fixed.map(|(name, value)| (name.to_owned(), value)));
    env.extend(settings_env(&variant.settings));
    env
}

/// A scratch daemon, stopped and its workspace removed when dropped.
struct Daemon {
    child: Child,
    workspace: PathBuf,
    port: u16,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let asked = agent_shim_os::process::send_signal(
                self.child.id(),
                agent_shim_os::process::OsSignal::Term,
            );
            let deadline = Instant::now() + DAEMON_EXIT_TIMEOUT;
            while asked.is_ok()
                && Instant::now() < deadline
                && matches!(self.child.try_wait(), Ok(None))
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            // It ignored the request to stop.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Err(error) = std::fs::remove_dir_all(&self.workspace) {
            eprintln!("cannot remove {}: {error}", self.workspace.display());
        }
    }
}

impl Daemon {
    /// Starts a daemon for `variant`, waits until it is ready and warms it up; answers it with the warm-up's milliseconds.
    async fn start(
        client: &Client,
        variant: &Variant,
        upstream: &Upstream,
        scratch: &Path,
        warmup: &Value,
    ) -> Result<(Self, f64), String> {
        let port = free_port()?;
        let workspace = scratch.join(format!("ws-{port}"));
        std::fs::create_dir_all(&workspace).map_err(|error| error.to_string())?;
        let home = std::env::home_dir().ok_or("there is no home directory")?;
        let binary = home.join(".local/share/uv/tools/headroom-ai/bin/headroom");
        let child = Command::new(&binary)
            .args([
                "proxy",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-rate-limit",
            ])
            .args(settings_args(&variant.settings))
            .env_clear()
            .envs(daemon_env(&workspace, upstream.port, variant))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
        let mut daemon = Self {
            child,
            workspace,
            port,
        };
        daemon.wait_ready(client).await?;
        let started = Instant::now();
        client
            .send(
                port,
                Method::POST,
                "/v1/messages",
                &replay_headers(upstream.port)?,
                js::stringify(warmup).into_bytes(),
                REQUEST_TIMEOUT,
            )
            .await?;
        Ok((daemon, started.elapsed().as_secs_f64() * 1000.0))
    }

    async fn wait_ready(&mut self, client: &Client) -> Result<(), String> {
        let deadline = Instant::now() + DAEMON_READY_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().map_err(|error| error.to_string())? {
                return Err(format!(
                    "the scratch headroom exited ({status}) before it was ready"
                ));
            }
            let probe = client
                .send(
                    self.port,
                    Method::GET,
                    "/readyz",
                    &HeaderMap::new(),
                    Vec::new(),
                    READY_PROBE_TIMEOUT,
                )
                .await;
            // A probe that fails is a daemon not listening yet.
            if probe.is_ok_and(|(status, _)| status.is_success()) {
                return Ok(());
            }
            tokio::time::sleep(DAEMON_READY_POLL).await;
        }
        Err("the scratch headroom did not become ready in time".to_owned())
    }
}

fn header_number(headers: &HeaderMap, name: &str) -> f64 {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(agent_shim_core::numbers::js_number)
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

/// Replays every session's requests in order through one daemon and records what headroom reported and what the upstream received.
async fn replay(
    client: &Client,
    daemon: &Daemon,
    upstream: &Upstream,
    sessions: &[Session],
) -> Result<Vec<Record>, String> {
    let mut records = Vec::new();
    let replayed = replay_headers(upstream.port)?;
    let direct = headers(&[("content-type", "application/json")])?;
    for session in sessions {
        let mut previous: Option<Vec<String>> = None;
        let mut previous_original: Option<Vec<String>> = None;
        for (index, body) in session.bodies.iter().enumerate() {
            let payload = js::stringify(body).into_bytes();
            let direct_started = Instant::now();
            client
                .send(
                    upstream.port,
                    Method::POST,
                    DIRECT_PATH,
                    &direct,
                    payload.clone(),
                    REQUEST_TIMEOUT,
                )
                .await?;
            let direct_ms = direct_started.elapsed().as_secs_f64() * 1000.0;
            let through_started = Instant::now();
            let (status, answered) = client
                .send(
                    daemon.port,
                    Method::POST,
                    "/v1/messages",
                    &replayed,
                    payload,
                    REQUEST_TIMEOUT,
                )
                .await?;
            let through_ms = through_started.elapsed().as_secs_f64() * 1000.0;
            let segments = upstream
                .last_body()
                .map(|body| segments_of(&body))
                .unwrap_or_default();
            let (preserved, total) = preserved_prefix(previous.as_deref(), &segments);
            previous = Some(segments);
            let original = segments_of(body);
            let (baseline_preserved, baseline_total) =
                preserved_prefix(previous_original.as_deref(), &original);
            previous_original = Some(original);
            records.push(Record {
                session: session.name.clone(),
                index: index as f64,
                status: f64::from(status.as_u16()),
                tokens_before: header_number(&answered, "x-headroom-tokens-before"),
                tokens_after: header_number(&answered, "x-headroom-tokens-after"),
                transforms: parse_transforms(
                    answered
                        .get("x-headroom-transforms")
                        .and_then(|v| v.to_str().ok()),
                ),
                preserved_bytes: preserved as f64,
                total_bytes: total as f64,
                baseline_preserved_bytes: baseline_preserved as f64,
                baseline_total_bytes: baseline_total as f64,
                through_ms,
                direct_ms,
            });
        }
    }
    Ok(records)
}

fn slug(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Where a variant's usable records are written and, on `--resume`, read back.
fn records_path(out: &Path, variant: &Variant) -> PathBuf {
    out.join(format!("records-{}.json", slug(&variant.name)))
}

/// The records an earlier run saved for the variant, or `None` when it has none, so the variant still has to run. A file that does not hold records is an error, never silently re-measured.
fn saved_records(out: &Path, variant: &Variant) -> Result<Option<Vec<Record>>, String> {
    let file = records_path(out, variant);
    if !file.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&file).map_err(|error| error.to_string())?;
    let parsed: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", file.display()))?;
    parsed
        .as_array()
        .and_then(|records| records.iter().map(Record::from_json).collect())
        .map(Some)
        .ok_or_else(|| format!("{} does not hold measurement records", file.display()))
}

fn write_json(file: &Path, value: &Value) -> Result<(), String> {
    std::fs::write(file, format!("{}\n", js::stringify_pretty(value)))
        .map_err(|error| format!("cannot write {}: {error}", file.display()))
}

/// What the run does once the workload is known: every selected variant measured, or resumed.
async fn measure(
    options: &Options,
    selected: &[Variant],
    sessions: &[Session],
    prefix: &Prefix,
    scratch: &Path,
) -> Result<(Vec<(Summary, Option<f64>)>, Vec<Record>), String> {
    let upstream = Upstream::start()?;
    let client = Client::new();
    let warmup = warmup_body(prefix);
    let mut summaries = Vec::new();
    let mut reference: Vec<Record> = Vec::new();
    for variant in selected {
        let saved = match &options.out {
            Some(out) if options.resume => saved_records(out, variant)?,
            _ => None,
        };
        if let Some(saved) = saved {
            println!("variant: {} (resumed from saved records)", variant.name);
            summaries.push((summarise(&variant.name, &saved, &READ_RATIOS), None));
            if reference.is_empty() {
                reference = saved;
            }
            continue;
        }
        println!("variant: {}", variant.name);
        let (daemon, warmup_ms) =
            Daemon::start(&client, variant, &upstream, scratch, &warmup).await?;
        let records = replay(&client, &daemon, &upstream, sessions).await?;
        let (usable, failed): (Vec<Record>, Vec<Record>) = records
            .into_iter()
            .partition(|r| r.status == 200.0 && r.tokens_before > 0.0);
        let note = if failed.is_empty() {
            String::new()
        } else {
            let mut statuses: Vec<String> = failed.iter().map(|r| to_fixed(r.status, 0)).collect();
            statuses.sort();
            statuses.dedup();
            format!(" ({} failed, status {})", failed.len(), statuses.join(", "))
        };
        println!(
            "  warm-up {} ms, {} usable of {} requests{note}",
            to_fixed(warmup_ms, 0),
            usable.len(),
            usable.len() + failed.len()
        );
        summaries.push((
            summarise(&variant.name, &usable, &READ_RATIOS),
            Some(warmup_ms),
        ));
        if let Some(out) = &options.out {
            std::fs::create_dir_all(out).map_err(|error| error.to_string())?;
            write_json(
                &records_path(out, variant),
                &usable.iter().map(Record::to_json).collect(),
            )?;
        }
        if reference.is_empty() {
            reference = usable;
        }
    }
    Ok((summaries, reference))
}

fn execute(args: &[String]) -> Result<(), String> {
    let options = parse_args(args)?;
    let (system, tools) = placeholder_prefix(DEFAULT_SYSTEM_TOKENS, DEFAULT_TOOLS_TOKENS);
    let prefix = Prefix { system, tools };
    let files = if options.transcripts.is_empty() {
        let candidates = discover(&options.projects_dirs)?;
        pick_transcripts(&candidates, options.sessions, MINIMUM_TRANSCRIPT_BYTES)
            .into_iter()
            .map(|candidate| candidate.file.clone())
            .collect()
    } else {
        options.transcripts.clone()
    };
    let mut sessions = Vec::new();
    for (index, file) in files.iter().enumerate() {
        sessions.extend(load_session(file, index, options.requests, &prefix)?);
    }
    let requests: usize = sessions.iter().map(|session| session.bodies.len()).sum();
    println!("workload: {} sessions, {requests} requests", sessions.len());
    for session in &sessions {
        let sizes: Vec<usize> = session.bodies.iter().map(json_bytes).collect();
        println!(
            "  {}: {} requests, body {} to {} bytes",
            session.name,
            session.bodies.len(),
            sizes.iter().min().copied().unwrap_or_default(),
            sizes.iter().max().copied().unwrap_or_default()
        );
    }
    if options.dry_run || sessions.is_empty() {
        return Ok(());
    }
    let variants = variant_matrix();
    let quoted = |names: &mut dyn Iterator<Item = &String>| {
        names
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unknown: Vec<&String> = options
        .variants
        .iter()
        .filter(|name| !variants.iter().any(|variant| &variant.name == *name))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "unknown variant {}; known: {}",
            quoted(&mut unknown.into_iter()),
            quoted(&mut variants.iter().map(|variant| &variant.name))
        ));
    }
    let selected: Vec<Variant> = variants
        .into_iter()
        .filter(|variant| options.variants.is_empty() || options.variants.contains(&variant.name))
        .collect();
    let scratch = std::env::temp_dir().join(format!("headroom-measure-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
    let measured = crate::runtime().and_then(|runtime| {
        runtime.block_on(measure(&options, &selected, &sessions, &prefix, &scratch))
    });
    let removed = std::fs::remove_dir_all(&scratch);
    let (summaries, reference) = measured?;
    removed.map_err(|error| format!("cannot remove {}: {error}", scratch.display()))?;
    let unmodified: Vec<Record> = reference
        .into_iter()
        .map(|record| Record {
            tokens_after: record.tokens_before,
            preserved_bytes: record.baseline_preserved_bytes,
            total_bytes: record.baseline_total_bytes,
            through_ms: record.direct_ms,
            ..record
        })
        .collect();
    let warmups: Vec<(String, Option<f64>)> = summaries
        .iter()
        .map(|(s, warmup)| (s.name.clone(), *warmup))
        .collect();
    let all: Vec<Summary> = std::iter::once(summarise(
        "unmodified (no headroom)",
        &unmodified,
        &READ_RATIOS,
    ))
    .chain(summaries.into_iter().map(|(summary, _)| summary))
    .collect();
    println!("\n{}\n", render_table(&all));
    for (name, warmup) in warmups {
        let warmup = warmup.map_or_else(
            || "not measured (resumed)".to_owned(),
            |ms| format!("{} ms", to_fixed(ms, 0)),
        );
        println!("warm-up (first request after start): {name}: {warmup}");
    }
    if let Some(first) = all.get(1) {
        println!(
            "\ntransforms, {}:\n{}",
            first.name,
            render_transforms(first)
        );
    }
    if let Some(out) = &options.out {
        write_json(
            &out.join("summary.json"),
            &all.iter().map(Summary::to_json).collect(),
        )?;
    }
    Ok(())
}

pub fn run(args: &[String]) -> ExitCode {
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(fault) => {
            eprintln!("headroom-measure: {fault}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_read_and_a_resume_without_a_directory_is_refused() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        let options = parse_args(&words(
            "--projects-dir /p --sessions 2 --variant token --out /o --resume",
        ))
        .unwrap();
        assert_eq!(
            (options.sessions, options.requests, options.resume),
            (2, DEFAULT_REQUESTS, true)
        );
        assert_eq!(
            parse_args(&words("--resume")).err().unwrap(),
            "--resume needs --out, the directory holding the records to reuse"
        );
        assert_eq!(
            parse_args(&words("--requests")).err().unwrap(),
            "--requests needs a value"
        );
        assert_eq!(
            parse_args(&words("--nope")).err().unwrap(),
            "unknown argument --nope"
        );
        assert_eq!(
            slug("token, read maturation (beta)"),
            "token-read-maturation-beta"
        );
    }
}
