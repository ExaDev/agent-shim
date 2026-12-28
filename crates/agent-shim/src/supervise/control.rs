//! In-process Claude Code control plugin (`agent-shim-control`), file-based IPC
//! (`requests/` and `results/`), unsupervised launch control registry (`launch-control/`),
//! and Remote Control local target lookups matching
//! `src/supervise/sessionControlPlugin.ts`, `src/supervise/sessionControl.ts`,
//! `src/supervise/launchControl.ts`, and `src/frontdoor/doorSessionCommands.ts`.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_shim_claude_print::{AbortHandle, AbortSignal, CompactionResult};
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::version_discovery::{ClaudeCodeVersionGate, claude_code_version_gate};
use agent_shim_door::rc_session_commands::{
    LocalCompactReport, LocalTargetLookup, RcLocalCommandTarget, RcLocalLookupFn,
};
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Map, Value, json};

use crate::launcher::claude::{ControlPluginArgsFn, StageControlPluginHook, StagedControlPlugin};
use crate::launcher::real_ports::RealFarmFs;

use super::COMPACT_TIMEOUT_MS;
use super::ports::{real_is_pid_running, real_running_among_set};
use super::registry::{SupervisedBridgeLookup, supervised_sessions_by_bridge};
use super::transcript::{RealTranscriptReadPort, TranscriptFollower, TranscriptReadPort};

/// Name recorded in `.claude-plugin/plugin.json` and stamped onto transcript plugin-turn origins
/// (`SESSION_CONTROL_PLUGIN_NAME`).
pub const SESSION_CONTROL_PLUGIN_NAME: &str = "agent-shim-control";

/// Poll cadence waiting on plugin result files and transcript updates (`RESULT_POLL_MS`).
pub const RESULT_POLL_MS: u64 = 250;

const STAGED_PREFIX: &str = "agent-shim-control-";
const REQUEST_INSTANT_DIGITS: usize = 16;
#[cfg(unix)]
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const OWNER_ONLY_DIR_MODE: u32 = 0o700;
const RECORD_SUFFIX: &str = ".json";

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Paths inside a staged `agent-shim-control` directory (`sessionControlPluginPaths`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionControlPluginPaths {
    pub directory: String,
    pub ready: String,
    pub session: String,
    pub requests: String,
    pub results: String,
}

/// Computes the standard layout inside a staged plugin directory (`sessionControlPluginPaths`).
#[must_use]
pub fn session_control_plugin_paths(directory: &str) -> SessionControlPluginPaths {
    SessionControlPluginPaths {
        directory: directory.to_owned(),
        ready: join_path(directory, "ready.json"),
        session: join_path(directory, "session.json"),
        requests: join_path(directory, "requests"),
        results: join_path(directory, "results"),
    }
}

/// Live staged `agent-shim-control` plugin directory with idempotent cleanup on [`Self::release`]
/// or [`Drop`].
pub struct SessionControlPlugin {
    pub paths: SessionControlPluginPaths,
    released: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for SessionControlPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionControlPlugin")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl SessionControlPlugin {
    /// Directory containing `.claude-plugin`, `hooks`, `requests`, and `results`.
    #[must_use]
    pub fn directory(&self) -> &str {
        &self.paths.directory
    }

    /// Removes the staged plugin directory recursively (idempotent).
    pub fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&self.paths.directory);
        }
    }
}

impl Drop for SessionControlPlugin {
    fn drop(&mut self) {
        self.release();
    }
}

fn parse_staged_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(STAGED_PREFIX)?;
    let (pid_str, _) = rest.split_once('-')?;
    if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid_str.parse::<u32>().ok().filter(|&p| p > 0)
}

fn remove_abandoned_plugins(parent: &Path, is_running: &dyn Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    #[cfg(unix)]
    let uid = agent_shim_os::current_uid();

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = parse_staged_pid(&name) else {
            continue;
        };
        if is_running(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != uid {
                continue;
            }
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    agent_shim_os::fs::chmod_mode(path, OWNER_ONLY_DIR_MODE)?;
    Ok(())
}

fn write_private_bytes(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(OWNER_ONLY_FILE_MODE);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    #[cfg(unix)]
    agent_shim_os::fs::chmod_mode(path, OWNER_ONLY_FILE_MODE)?;
    Ok(())
}

fn plugin_source(ready: &str, session: &str, requests: &str, results: &str) -> String {
    let requests_js = json!(requests).to_string();
    let results_js = json!(results).to_string();
    let session_js = json!(session).to_string();
    let ready_js = json!(ready).to_string();
    format!(
        r"const REQUESTS = {requests_js};
const RESULTS = {results_js};
function compacted(id, value) {{
  return {{ id, ...(typeof value?.skip === 'string' ? {{ kind: 'unchanged', skip: value.skip }} : {{ kind: 'compacted', tokensBefore: value?.tokensBefore, tokensAfter: value?.tokensAfter }}) }};
}}
async function resultNames($) {{
  return new Set((await $.fs.list(RESULTS)).map((entry) => entry.name));
}}
async function recordSession($, event, next) {{
  const answer = await next(event);
  if (typeof event?.session_id === 'string' && typeof event?.transcript_path === 'string') {{
    const record = JSON.stringify({{ conversationId: event.session_id, transcriptPath: event.transcript_path }});
    $.clock.after(0, async () => {{
      await $.fs.write({session_js}, record);
    }});
  }}
  return answer;
}}
export function register(on) {{
  let running = false;
  on('classic.SessionStart', recordSession);
  on('classic.UserPromptSubmit', recordSession);
  on('classic.Stop', recordSession);
  on('classic.PostCompact', async ($, event, next) => {{
    const answer = await next(event);
    $.clock.after(0, async () => {{
      for (const name of await resultNames($)) {{
        const text = await $.fs.read(RESULTS + '/' + name);
        if (typeof text !== 'string') continue;
        const current = JSON.parse(text);
        if (current.kind === 'running' && current.op === 'compact' && typeof current.id === 'string') {{
          await $.fs.write(RESULTS + '/' + name, JSON.stringify({{ id: current.id, kind: 'compacted' }}));
        }}
      }}
    }});
    return answer;
  }});
  on('session.start', async ($, event, next) => {{
    const answer = await next(event);
    const version = await $.session.version();
    await $.fs.write({ready_js}, JSON.stringify({{ ready: true, version: version.version }}));
    $.clock.every(1000, async () => {{
      if (running) return;
      running = true;
      try {{
        const done = await resultNames($);
        const names = (await $.fs.list(REQUESTS)).map((entry) => entry.name).filter((name) => !name.startsWith('.') && name.endsWith('.json') && !done.has(name)).sort();
        const name = names[0];
        if (name === undefined) return;
        const text = await $.fs.read(REQUESTS + '/' + name);
        if (typeof text !== 'string') return;
        const item = JSON.parse(text);
        if (typeof item.id !== 'string' || name !== item.id + '.json') {{
          await $.fs.write(RESULTS + '/' + name, JSON.stringify({{ id: name.slice(0, -5), error: 'the request is not one this plugin reads' }}));
          return;
        }}
        await $.fs.write(RESULTS + '/' + name, JSON.stringify({{ id: item.id, kind: 'running', op: item.op }}));
        let response;
        try {{
          if (typeof item.expiresAt !== 'number' || await $.clock.now() >= item.expiresAt) throw new Error('the request expired before the session could run it, so it was not run');
          if (typeof item.conversationId !== 'string' || await $.session.id() !== item.conversationId) throw new Error('the conversation changed before the request ran');
          if (item.op === 'compact') {{
            response = compacted(item.id, await $.session.compact(typeof item.instructions === 'string' ? {{ instructions: item.instructions }} : {{}}));
          }} else if (item.op === 'goal' && typeof item.args === 'string' && item.args.trim() !== '') {{
            const ran = await $.command.run({{ command: 'goal', args: item.args }});
            response = {{ id: item.id, kind: 'ran', ...(typeof ran?.text === 'string' ? {{ text: ran.text }} : {{}}) }};
          }} else if (item.op === 'turn' && typeof item.text === 'string' && item.text.trim() !== '') {{
            const submitted = await $.prompt.submit({{ text: item.text, asUser: true }});
            if (typeof submitted?.drop === 'string') throw new Error('a hook dropped the prompt: ' + submitted.drop);
            response = {{ id: item.id, kind: 'submitted', text: submitted?.text, origin: submitted?.origin }};
          }} else {{
            throw new Error('the request names no operation this plugin performs');
          }}
        }} catch (error) {{
          response = {{ id: item.id, error: error instanceof Error ? error.message : String(error) }};
        }}
        await $.fs.write(RESULTS + '/' + name, JSON.stringify(response));
      }} finally {{
        running = false;
      }}
    }});
    return answer;
  }});
}}
"
    )
}

/// Stages a private `agent-shim-control` plugin directory and cleans up abandoned dead-PID
/// directories left behind in `parent` (`stageSessionControlPlugin`).
///
/// # Errors
///
/// Returns an error string if staging directories or files cannot be created.
pub fn stage_session_control_plugin(
    parent: Option<&Path>,
    pid: Option<u32>,
    is_running: Option<&dyn Fn(u32) -> bool>,
) -> Result<SessionControlPlugin, String> {
    let default_parent = std::env::temp_dir();
    let base_parent = parent.unwrap_or(&default_parent);
    let checker = is_running.unwrap_or(&real_is_pid_running);
    remove_abandoned_plugins(base_parent, checker);

    let owner_pid = pid.unwrap_or_else(std::process::id);
    std::fs::create_dir_all(base_parent).map_err(|err| err.to_string())?;

    let mut directory = None;
    for _ in 0..32 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base_parent.join(format!(
            "{STAGED_PREFIX}{owner_pid}-{}-{}",
            seq,
            &random_uuid_v4()[..8]
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                if let Err(err) = agent_shim_os::fs::chmod_mode(&candidate, OWNER_ONLY_DIR_MODE) {
                    let _ = std::fs::remove_dir_all(&candidate);
                    return Err(err.to_string());
                }
                directory = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.to_string()),
        }
    }
    let directory =
        directory.ok_or_else(|| "could not allocate unique staged plugin directory".to_owned())?;
    let dir_str = directory.to_string_lossy().into_owned();
    let paths = session_control_plugin_paths(&dir_str);

    let setup_res = (|| -> Result<(), String> {
        create_private_dir(&directory.join(".claude-plugin")).map_err(|e| e.to_string())?;
        create_private_dir(&directory.join("hooks")).map_err(|e| e.to_string())?;
        create_private_dir(Path::new(&paths.requests)).map_err(|e| e.to_string())?;
        create_private_dir(Path::new(&paths.results)).map_err(|e| e.to_string())?;

        let manifest = json!({
            "name": SESSION_CONTROL_PLUGIN_NAME,
            "version": "2.1.0",
            "description": "Compacts, sets goals and submits a person's turns in sessions agent-shim launched, in process",
        })
        .to_string();
        write_private_bytes(
            &directory.join(".claude-plugin").join("plugin.json"),
            manifest.as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        let hooks_json = json!({ "modules": ["./register.js"] }).to_string();
        write_private_bytes(
            &directory.join("hooks").join("hooks.json"),
            hooks_json.as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        let js = plugin_source(
            &paths.ready,
            &paths.session,
            &paths.requests,
            &paths.results,
        );
        write_private_bytes(&directory.join("hooks").join("register.js"), js.as_bytes())
            .map_err(|e| e.to_string())?;
        Ok(())
    })();

    if let Err(err) = setup_res {
        let _ = std::fs::remove_dir_all(&directory);
        return Err(err);
    }

    Ok(SessionControlPlugin {
        paths,
        released: std::sync::atomic::AtomicBool::new(false),
    })
}

/// Inserts `--plugin-dir <directory>` before `--` (or at the end) without clobbering existing
/// flags (`withSessionControlPlugin`).
#[must_use]
pub fn with_session_control_plugin(args: &[String], directory: &str) -> Vec<String> {
    let end = args.iter().position(|t| t == "--").unwrap_or(args.len());
    let mut result = Vec::with_capacity(args.len() + 2);
    result.extend_from_slice(&args[..end]);
    result.push("--plugin-dir".to_owned());
    result.push(directory.to_owned());
    result.extend_from_slice(&args[end..]);
    result
}

/// Returns `true` once the staged plugin wrote `ready.json` (`sessionControlReady`).
#[must_use]
pub fn session_control_ready(paths: &SessionControlPluginPaths) -> bool {
    Path::new(&paths.ready).exists()
}

/// Reads the Claude Code version recorded in `ready.json`, or `None` (`sessionControlVersion`).
#[must_use]
pub fn session_control_version(paths: &SessionControlPluginPaths) -> Option<String> {
    let raw = std::fs::read_to_string(&paths.ready).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.as_object()?.get("version")?.as_str().map(str::to_owned)
}

/// Conversation and transcript path last recorded by the plugin in `session.json`
/// (`SessionControlConversation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionControlConversation {
    pub conversation_id: String,
    pub transcript_path: String,
}

/// Reads `session.json` recorded by the plugin (`sessionControlConversation`).
#[must_use]
pub fn session_control_conversation(
    paths: &SessionControlPluginPaths,
) -> Option<SessionControlConversation> {
    let raw = std::fs::read_to_string(&paths.session).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let conversation_id = obj
        .get("conversationId")?
        .as_str()
        .filter(|s| !s.is_empty())?
        .to_owned();
    let transcript_path = obj
        .get("transcriptPath")?
        .as_str()
        .filter(|p| Path::new(p).is_absolute())?
        .to_owned();
    Some(SessionControlConversation {
        conversation_id,
        transcript_path,
    })
}

/// Controls timeout and cancellation when issuing one in-process plugin request
/// (`SessionControlRequestOptions`).
pub struct SessionControlRequestOptions<'a> {
    pub abort: AbortSignal,
    pub expires_in_ms: u64,
    pub now_ms: Option<&'a (dyn Fn() -> u64 + Send + Sync)>,
    pub poll_ms: Option<u64>,
}

fn current_epoch_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn request_id_of(now_ms: u64) -> String {
    format!("{now_ms:0REQUEST_INSTANT_DIGITS$}-{}", random_uuid_v4())
}

fn remove_orphan_results(paths: &SessionControlPluginPaths) -> Result<(), String> {
    // List results BEFORE requests so a concurrent request+result write is never seen as an orphan.
    let results: Vec<String> = std::fs::read_dir(&paths.results)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let requests: HashSet<String> = std::fs::read_dir(&paths.requests)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for name in results {
        if !requests.contains(&name) {
            let _ = std::fs::remove_file(Path::new(&paths.results).join(&name));
        }
    }
    Ok(())
}

struct RequestFileCleanup {
    request: PathBuf,
    result: PathBuf,
}

impl Drop for RequestFileCleanup {
    fn drop(&mut self) {
        // Remove request BEFORE result to preserve remove_orphan_results invariant.
        let _ = std::fs::remove_file(&self.request);
        let _ = std::fs::remove_file(&self.result);
    }
}

async fn request_in_session(
    paths: &SessionControlPluginPaths,
    mut body: Map<String, Value>,
    mut options: SessionControlRequestOptions<'_>,
) -> Result<Map<String, Value>, String> {
    let now_ms = options.now_ms.map_or_else(current_epoch_ms_u64, |f| f());
    if !session_control_ready(paths) {
        return Err("the in-process control plugin did not load".to_owned());
    }
    if options.abort.is_aborted() {
        return Err("The operation was aborted".to_owned());
    }
    remove_orphan_results(paths)?;

    let id = request_id_of(now_ms);
    let request_path = Path::new(&paths.requests).join(format!("{id}.json"));
    let result_path = Path::new(&paths.results).join(format!("{id}.json"));
    let tmp_path = Path::new(&paths.requests).join(format!(".{id}.json"));

    body.insert("id".to_owned(), Value::String(id.clone()));
    body.insert(
        "expiresAt".to_owned(),
        json!(now_ms.saturating_add(options.expires_in_ms)),
    );
    let serialized = Value::Object(body).to_string();
    write_private_bytes(&tmp_path, serialized.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp_path, &request_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;

    let _cleanup = RequestFileCleanup {
        request: request_path,
        result: result_path.clone(),
    };
    let poll = Duration::from_millis(options.poll_ms.unwrap_or(RESULT_POLL_MS));

    loop {
        if options.abort.is_aborted() {
            return Err("The operation was aborted".to_owned());
        }
        match std::fs::read_to_string(&result_path) {
            Ok(raw) => {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw)
                    && obj.get("id").and_then(Value::as_str) == Some(id.as_str())
                {
                    if let Some(err_msg) = obj.get("error").and_then(Value::as_str) {
                        return Err(err_msg.to_owned());
                    }
                    if obj.get("kind").and_then(Value::as_str) != Some("running") {
                        return Ok(obj);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }

        tokio::select! {
            () = tokio::time::sleep(poll) => {}
            () = options.abort.cancelled() => {
                return Err("The operation was aborted".to_owned());
            }
        }
    }
}

fn non_neg_json_u64(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Some(f as u64);
    }
    None
}

/// Asks the live Claude session to compact in process (`compactInSession`).
///
/// # Errors
///
/// Returns an error if the plugin is not loaded, request fails/expires/aborts, or returns an
/// invalid compaction payload.
pub async fn compact_in_session(
    paths: &SessionControlPluginPaths,
    conversation_id: &str,
    options: SessionControlRequestOptions<'_>,
    instructions: Option<&str>,
) -> Result<CompactionResult, String> {
    let mut body = Map::new();
    body.insert("op".to_owned(), Value::String("compact".to_owned()));
    body.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    if let Some(instr) = instructions {
        body.insert("instructions".to_owned(), Value::String(instr.to_owned()));
    }
    let value = request_in_session(paths, body, options).await?;
    if value.get("kind").and_then(Value::as_str) == Some("unchanged")
        && let Some(skip) = value.get("skip").and_then(Value::as_str)
    {
        return Ok(CompactionResult::Unchanged {
            reason: skip.to_owned(),
        });
    }
    if value.get("kind").and_then(Value::as_str) != Some("compacted") {
        return Err("the control plugin returned an invalid compaction result".to_owned());
    }
    let before_tokens = value.get("tokensBefore").and_then(non_neg_json_u64);
    let after_tokens = value.get("tokensAfter").and_then(non_neg_json_u64);
    Ok(CompactionResult::Compacted {
        before_tokens,
        after_tokens,
    })
}

/// Asks the live Claude session to run `/goal <args>` in process (`runGoalInSession`).
///
/// # Errors
///
/// Returns an error if `args` is blank or the plugin request fails.
pub async fn run_goal_in_session(
    paths: &SessionControlPluginPaths,
    conversation_id: &str,
    args: &str,
    options: SessionControlRequestOptions<'_>,
) -> Result<Option<String>, String> {
    if args.trim().is_empty() {
        return Err(
            "a goal command run in process needs an argument: a bare /goal opens an interactive panel"
                .to_owned(),
        );
    }
    let mut body = Map::new();
    body.insert("op".to_owned(), Value::String("goal".to_owned()));
    body.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    body.insert("args".to_owned(), Value::String(args.to_owned()));
    let value = request_in_session(paths, body, options).await?;
    if value.get("kind").and_then(Value::as_str) != Some("ran") {
        return Err("the control plugin returned an invalid goal result".to_owned());
    }
    Ok(value.get("text").and_then(Value::as_str).map(str::to_owned))
}

/// Result returned when the plugin submits a prompt with `asUser: true` (`SubmittedTurn`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmittedTurn {
    pub text: String,
    pub as_user: bool,
}

/// Asks the live Claude session to submit `text` as the person's own turn (`submitTurnInSession`).
///
/// # Errors
///
/// Returns an error if `text` is blank or the plugin returns an invalid/failed response.
pub async fn submit_turn_in_session(
    paths: &SessionControlPluginPaths,
    conversation_id: &str,
    text: &str,
    options: SessionControlRequestOptions<'_>,
) -> Result<SubmittedTurn, String> {
    if text.trim().is_empty() {
        return Err("a turn submitted in process needs text".to_owned());
    }
    let mut body = Map::new();
    body.insert("op".to_owned(), Value::String("turn".to_owned()));
    body.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    body.insert("text".to_owned(), Value::String(text.to_owned()));
    let value = request_in_session(paths, body, options).await?;
    if value.get("kind").and_then(Value::as_str) != Some("submitted") {
        return Err("the control plugin returned an invalid turn result".to_owned());
    }
    let submitted_text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "the control plugin returned an invalid turn result".to_owned())?
        .to_owned();
    let as_user = value
        .get("origin")
        .and_then(Value::as_object)
        .is_some_and(|origin| {
            origin.get("kind").and_then(Value::as_str) == Some("plugin")
                && origin.get("asUser") == Some(&Value::Bool(true))
        });
    Ok(SubmittedTurn {
        text: submitted_text,
        as_user,
    })
}

/// Unsupervised launch-control registration written under `launchControlDir` (`LaunchControl`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchControl {
    pub pid: u32,
    pub directory: String,
}

impl LaunchControl {
    /// Strict parser matching `LaunchControlSchema`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "pid" | "directory"))
        {
            return None;
        }
        let pid = obj
            .get("pid")?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&p| p > 0)?;
        let directory = obj
            .get("directory")?
            .as_str()
            .filter(|s| !s.is_empty())?
            .to_owned();
        Some(Self { pid, directory })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "directory": self.directory,
        })
    }
}

fn read_launch_control_record(
    fs: &dyn FarmFs,
    directory: &str,
    name: &str,
) -> Option<LaunchControl> {
    if !name.ends_with(RECORD_SUFFIX) {
        return None;
    }
    let raw = fs.read_file_utf8(&join_path(directory, name))?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    LaunchControl::from_json(&val)
}

/// Records an unsupervised launch's control plugin directory, reaping dead launcher records first
/// (`registerLaunchControl`).
pub fn register_launch_control(
    fs: Arc<dyn FarmFs + Send + Sync>,
    directory: &str,
    control: &LaunchControl,
    is_running: &dyn Fn(u32) -> bool,
) -> Box<dyn FnOnce() + Send> {
    fs.mkdir_private(directory);
    for name in fs.readdir(directory) {
        if let Some(record) = read_launch_control_record(&*fs, directory, &name)
            && !is_running(record.pid)
        {
            fs.remove_recursive(&join_path(directory, &name));
        }
    }
    let file = join_path(
        directory,
        &format!("{}.{}.json", control.pid, random_uuid_v4()),
    );
    fs.write_file_private(&file, &format!("{}\n", control.to_json()), false);
    Box::new(move || {
        fs.remove_recursive(&file);
    })
}

/// Unsupervised launch candidate inspected by [`launch_control_plugin_gate`].
pub struct LaunchControlCandidate<'a> {
    pub args: &'a [String],
    pub version: Option<&'a str>,
    pub starts_session: bool,
    pub supervised: bool,
}

/// Returns `Some(gate)` when an unsupervised launch should load `agent-shim-control`, or `None`
/// (`launchControlPluginGate`).
#[must_use]
pub fn launch_control_plugin_gate(
    candidate: &LaunchControlCandidate<'_>,
) -> Option<ClaudeCodeVersionGate> {
    let end = candidate
        .args
        .iter()
        .position(|t| t == "--")
        .unwrap_or(candidate.args.len());
    let options = &candidate.args[..end];
    if candidate.supervised || !candidate.starts_session || options.iter().any(|t| t == "--bare") {
        return None;
    }
    let gate = claude_code_version_gate(candidate.version);
    match gate {
        ClaudeCodeVersionGate::Refused => None,
        other => Some(other),
    }
}

/// Stages the control plugin for an eligible launch, warning (never failing) on patch versions or
/// staging failures (`stageControlPluginFor`).
pub fn stage_control_plugin_for(
    candidate: &LaunchControlCandidate<'_>,
    stage: &dyn Fn() -> Result<StagedControlPlugin, String>,
    warn: &dyn Fn(&str),
) -> Option<StagedControlPlugin> {
    let gate = launch_control_plugin_gate(candidate)?;
    match stage() {
        Ok(staged) => {
            if let ClaudeCodeVersionGate::UnverifiedPatch { warning } = gate {
                warn(&format!("agent-shim: {warning}"));
            }
            Some(staged)
        }
        Err(err) => {
            warn(&format!(
                "agent-shim: the in-process control plugin could not be staged, so this session starts without it and the front door cannot reach it for goal, compaction and turn control: {err}"
            ));
            None
        }
    }
}

/// Stages `agent-shim-control` and registers it in `paths.launch_control_dir`
/// (`stageLaunchControl`).
///
/// # Errors
///
/// Returns an error string if staging fails.
pub fn stage_launch_control(
    fs: Arc<dyn FarmFs + Send + Sync>,
    paths: &LayoutPaths,
    pid: u32,
    is_running: &dyn Fn(u32) -> bool,
    parent: Option<&Path>,
) -> Result<StagedControlPlugin, String> {
    let plugin = stage_session_control_plugin(parent, Some(pid), Some(is_running))?;
    let control = LaunchControl {
        pid,
        directory: plugin.directory().to_owned(),
    };
    let unregister = register_launch_control(fs, &paths.launch_control_dir, &control, is_running);
    let dir_for_args = plugin.directory().to_owned();
    let args_for: ControlPluginArgsFn =
        Box::new(move |args| with_session_control_plugin(args, &dir_for_args));
    let release = Box::new(move || {
        unregister();
        plugin.release();
    });
    Ok(StagedControlPlugin { args_for, release })
}

/// Production [`StageControlPluginHook`] wired into `launcher::claude::run_claude`.
#[must_use]
pub fn real_stage_control_plugin_hook(paths: &LayoutPaths) -> StageControlPluginHook {
    let paths_owned = paths.clone();
    Arc::new(move |args, version, starts_session, supervised, warn| {
        let candidate = LaunchControlCandidate {
            args,
            version,
            starts_session,
            supervised,
        };
        let p = paths_owned.clone();
        stage_control_plugin_for(
            &candidate,
            &|| {
                stage_launch_control(
                    Arc::new(RealFarmFs::new()),
                    &p,
                    std::process::id(),
                    &real_is_pid_running,
                    None,
                )
            },
            warn,
        )
    })
}

/// Matched unsupervised launch with its plugin control pointer and transcript session info.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchedBridgeSession {
    pub control: LaunchControl,
    pub conversation: SessionControlConversation,
}

/// Result of resolving which unsupervised launch owns a Remote Control `cse_` session
/// (`LaunchedBridgeLookup`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchedBridgeLookup {
    Found(LaunchedBridgeSession),
    None,
    Ambiguous(Vec<String>),
}

/// Indexes every live unsupervised launch by the Remote Control `cse_` id its transcript's latest `bridge-session` row names, with one scan of the records, one liveness check and one read per transcript (`launchedSessionsByBridge`). Two live launches that name one id are [`LaunchedBridgeLookup::Ambiguous`]. Records whose launcher has gone are removed.
///
/// # Errors
///
/// Propagates transcript reading errors other than a missing file.
pub async fn launched_sessions_by_bridge<Fs, F, Fut>(
    fs: &Fs,
    paths: &LayoutPaths,
    running_among: &mut F,
    follower: &TranscriptFollower,
) -> std::io::Result<HashMap<String, LaunchedBridgeLookup>>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    let directory = &paths.launch_control_dir;
    let mut listed = Vec::new();
    for name in fs.readdir(directory) {
        if let Some(control) = read_launch_control_record(fs, directory, &name) {
            listed.push((join_path(directory, &name), control));
        }
    }
    if listed.is_empty() {
        return Ok(HashMap::new());
    }
    let pids: Vec<u32> = listed.iter().map(|(_, c)| c.pid).collect();
    let running = running_among(pids).await;
    let mut claims: HashMap<String, Vec<LaunchedBridgeSession>> = HashMap::new();
    for (file, control) in listed {
        if !running.contains(&control.pid) {
            fs.remove_recursive(&file);
            continue;
        }
        let plugin_paths = session_control_plugin_paths(&control.directory);
        let Some(conversation) = session_control_conversation(&plugin_paths) else {
            continue;
        };
        let Some(bridge) = follower
            .facts_of(&conversation.transcript_path)
            .await?
            .and_then(|facts| facts.bridge_session_id)
        else {
            continue;
        };
        claims
            .entry(bridge)
            .or_default()
            .push(LaunchedBridgeSession {
                control,
                conversation,
            });
    }
    Ok(claims
        .into_iter()
        .map(|(bridge, mut held)| {
            let lookup = match held.pop() {
                Some(only) if held.is_empty() => LaunchedBridgeLookup::Found(only),
                last => {
                    let mut ids: Vec<String> = held
                        .into_iter()
                        .chain(last)
                        .map(|claim| claim.conversation.conversation_id)
                        .collect();
                    ids.sort();
                    LaunchedBridgeLookup::Ambiguous(ids)
                }
            };
            (bridge, lookup)
        })
        .collect())
}

/// Resolves which live unsupervised launch owns `bridge_session_id` (`launchedSessionOfBridge`).
///
/// # Errors
///
/// As [`launched_sessions_by_bridge`].
pub async fn launched_session_of_bridge<Fs, F, Fut>(
    fs: &Fs,
    paths: &LayoutPaths,
    bridge_session_id: &str,
    running_among: &mut F,
    follower: &TranscriptFollower,
) -> std::io::Result<LaunchedBridgeLookup>
where
    Fs: FarmFs + Sync,
    F: FnMut(Vec<u32>) -> Fut,
    Fut: std::future::Future<Output = HashSet<u32>>,
{
    Ok(
        launched_sessions_by_bridge(fs, paths, running_among, follower)
            .await?
            .remove(bridge_session_id)
            .unwrap_or(LaunchedBridgeLookup::None),
    )
}

// ===========================================================================
// Frontdoor RC local command target & lookup resolvers (doorSessionCommands.ts)
// ===========================================================================

struct LocalControlTarget {
    rc_session_id: String,
    conversation_id: String,
    transcript_path: Option<String>,
    version: Option<String>,
    plugin: SessionControlPluginPaths,
    follower: Arc<TranscriptFollower>,
    read_port: Arc<dyn TranscriptReadPort>,
}

struct AbortTimerGuard(tokio::task::JoinHandle<()>);

impl Drop for AbortTimerGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn bounded_abort(wait_ms: u64) -> (AbortSignal, AbortTimerGuard) {
    let (handle, signal) = AbortHandle::new();
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        handle.abort();
    });
    (signal, AbortTimerGuard(timer))
}

impl RcLocalCommandTarget for LocalControlTarget {
    fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    fn read_transcript<'a>(
        &'a self,
    ) -> agent_shim_door::rc_writes::BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let Some(ref path) = self.transcript_path else {
                return Err(format!(
                    "session {}'s transcript path is unknown",
                    self.rc_session_id
                ));
            };
            let size = self
                .read_port
                .size_of(path)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("transcript {path} does not exist"))?;
            let bytes = self
                .read_port
                .read_range(path, 0, size)
                .await
                .map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
    }

    fn run_goal<'a>(
        &'a self,
        args: &'a str,
        wait_ms: Option<u64>,
    ) -> agent_shim_door::rc_writes::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let wait = wait_ms.unwrap_or(COMPACT_TIMEOUT_MS);
            let target_condition = (args != "clear").then_some(args);
            let (abort, _timer) = bounded_abort(wait);
            let now = current_epoch_ms_u64;
            run_goal_in_session(
                &self.plugin,
                &self.conversation_id,
                args,
                SessionControlRequestOptions {
                    abort,
                    expires_in_ms: wait,
                    now_ms: Some(&now),
                    poll_ms: None,
                },
            )
            .await?;

            // Wait for transcript goal_status settlement so immediate readback reflects the update.
            let Some(ref tp) = self.transcript_path else {
                return Ok(());
            };
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait.min(5_000));
            loop {
                if let Ok(Some(facts)) = self.follower.facts_of(tp).await {
                    let settled = match target_condition {
                        Some(cond) => facts.goal.as_ref().is_some_and(|g| g.condition == cond),
                        None => facts.goal.is_none(),
                    };
                    if settled {
                        return Ok(());
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(RESULT_POLL_MS)).await;
            }
        })
    }

    fn compact<'a>(
        &'a self,
        instructions: Option<&'a str>,
        wait_ms: Option<u64>,
    ) -> agent_shim_door::rc_writes::BoxFuture<'a, Result<LocalCompactReport, String>> {
        Box::pin(async move {
            let wait = wait_ms.unwrap_or(COMPACT_TIMEOUT_MS);
            let (abort, _timer) = bounded_abort(wait);
            let res = compact_in_session(
                &self.plugin,
                &self.conversation_id,
                SessionControlRequestOptions {
                    abort,
                    expires_in_ms: wait,
                    now_ms: None,
                    poll_ms: None,
                },
                instructions,
            )
            .await?;
            match res {
                CompactionResult::Unchanged { reason } => Err(format!(
                    "session {} was not compacted: {reason}",
                    self.rc_session_id
                )),
                CompactionResult::Compacted {
                    before_tokens,
                    after_tokens,
                } =>
                {
                    #[allow(clippy::cast_precision_loss)]
                    Ok(LocalCompactReport {
                        trigger: "plugin".to_owned(),
                        pre_tokens: before_tokens.map(|n| n as f64),
                        post_tokens: after_tokens.map(|n| n as f64),
                    })
                }
            }
        })
    }

    fn submit_turn<'a>(
        &'a self,
        text: &'a str,
        wait_ms: Option<u64>,
    ) -> agent_shim_door::rc_writes::BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let Some(ref tp) = self.transcript_path else {
                return Err(format!(
                    "session {}'s transcript path is unknown",
                    self.rc_session_id
                ));
            };
            let wait = wait_ms.unwrap_or(COMPACT_TIMEOUT_MS);
            let before = self
                .follower
                .facts_of(tp)
                .await
                .map_err(|e| e.to_string())?
                .map(|f| f.plugin_turns)
                .unwrap_or_default();

            let (abort, _timer) = bounded_abort(wait);
            let submitted = submit_turn_in_session(
                &self.plugin,
                &self.conversation_id,
                text,
                SessionControlRequestOptions {
                    abort,
                    expires_in_ms: wait,
                    now_ms: None,
                    poll_ms: None,
                },
            )
            .await?;
            if !submitted.as_user {
                return Err(format!(
                    "session {}'s control plugin submitted the turn, but Claude Code did not stamp it as the person's words, so the model may read it framed as the plugin's",
                    self.rc_session_id
                ));
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
            loop {
                let after = self
                    .follower
                    .facts_of(tp)
                    .await
                    .map_err(|e| e.to_string())?
                    .map(|f| f.plugin_turns)
                    .unwrap_or_default();
                if after.count > before.count
                    && let Some(last) = after.last
                {
                    if last.text == text {
                        return Ok(last.uuid);
                    }
                    return Err(format!(
                        "session {}'s transcript records a turn the control plugin submitted, but its text is not the text sent",
                        self.rc_session_id
                    ));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!(
                        "session {} accepted the turn but its transcript did not record it within {wait} ms; it is queued behind the running turn, so read the transcript before sending it again",
                        self.rc_session_id
                    ));
                }
                tokio::time::sleep(Duration::from_millis(RESULT_POLL_MS)).await;
            }
        })
    }
}

/// Shared host-side resolver backing `FrontDoorRuntimeHooks::supervised_rc_lookup`
/// (`src/frontdoor/doorSessionCommands.ts`).
#[must_use]
pub fn door_supervised_rc_lookup(paths: LayoutPaths) -> RcLocalLookupFn {
    let read_port: Arc<dyn TranscriptReadPort> = Arc::new(RealTranscriptReadPort);
    let follower = Arc::new(TranscriptFollower::new(Arc::clone(&read_port)));
    door_supervised_rc_lookup_with(paths, follower, read_port)
}

/// Testable helper accepting injected [`TranscriptFollower`] and [`TranscriptReadPort`].
#[must_use]
pub fn door_supervised_rc_lookup_with(
    paths: LayoutPaths,
    follower: Arc<TranscriptFollower>,
    read_port: Arc<dyn TranscriptReadPort>,
) -> RcLocalLookupFn {
    Arc::new(move |session_ids: Vec<String>| {
        let paths = paths.clone();
        let follower = Arc::clone(&follower);
        let read_port = Arc::clone(&read_port);
        Box::pin(async move {
            let fs = RealFarmFs::new();
            let mut running_fn = |pids: Vec<u32>| async move { real_running_among_set(&pids) };
            let Ok(mut by_bridge) =
                supervised_sessions_by_bridge(&fs, &paths, &mut running_fn, &follower).await
            else {
                return HashMap::new();
            };
            session_ids
                .into_iter()
                .filter_map(|sid| {
                    let lookup = match by_bridge.remove(&sid)? {
                        SupervisedBridgeLookup::Ambiguous(ids) => LocalTargetLookup::Refused(format!(
                            "more than one live supervised launch records Remote Control session {sid} as its current bridge session ({}), as a resumed or forked conversation can, so the door does not guess which one to act on",
                            ids.join(", ")
                        )),
                        SupervisedBridgeLookup::None => return None,
                        SupervisedBridgeLookup::Found(found) => {
                            let plugin = session_control_plugin_paths(&found.control?.directory);
                            let conversation_id = found
                                .state
                                .as_ref()
                                .and_then(|s| s.conversation_id.clone())
                                .unwrap_or(found.session.session_id);
                            LocalTargetLookup::Found(Arc::new(LocalControlTarget {
                                rc_session_id: sid.clone(),
                                conversation_id,
                                transcript_path: found.state.and_then(|s| s.transcript_path),
                                version: session_control_version(&plugin),
                                plugin,
                                follower: Arc::clone(&follower),
                                read_port: Arc::clone(&read_port),
                            }))
                        }
                    };
                    Some((sid, lookup))
                })
                .collect()
        })
    })
}

/// Shared host-side resolver backing `FrontDoorRuntimeHooks::launched_rc_lookup`
/// (`src/frontdoor/doorSessionCommands.ts`).
#[must_use]
pub fn door_launched_rc_lookup(paths: LayoutPaths) -> RcLocalLookupFn {
    let read_port: Arc<dyn TranscriptReadPort> = Arc::new(RealTranscriptReadPort);
    let follower = Arc::new(TranscriptFollower::new(Arc::clone(&read_port)));
    door_launched_rc_lookup_with(paths, follower, read_port)
}

/// Testable helper accepting injected [`TranscriptFollower`] and [`TranscriptReadPort`].
#[must_use]
pub fn door_launched_rc_lookup_with(
    paths: LayoutPaths,
    follower: Arc<TranscriptFollower>,
    read_port: Arc<dyn TranscriptReadPort>,
) -> RcLocalLookupFn {
    Arc::new(move |session_ids: Vec<String>| {
        let paths = paths.clone();
        let follower = Arc::clone(&follower);
        let read_port = Arc::clone(&read_port);
        Box::pin(async move {
            let fs = RealFarmFs::new();
            let mut running_fn = |pids: Vec<u32>| async move { real_running_among_set(&pids) };
            let Ok(mut by_bridge) =
                launched_sessions_by_bridge(&fs, &paths, &mut running_fn, &follower).await
            else {
                return HashMap::new();
            };
            session_ids
                .into_iter()
                .filter_map(|sid| {
                    let lookup = match by_bridge.remove(&sid)? {
                        LaunchedBridgeLookup::Ambiguous(ids) => LocalTargetLookup::Refused(format!(
                            "more than one live launch's control plugin records Remote Control session {sid} as its current bridge session (conversations {}), as a resumed or forked conversation can, so the door does not guess which one to act on",
                            ids.join(", ")
                        )),
                        LaunchedBridgeLookup::None => return None,
                        LaunchedBridgeLookup::Found(found) => {
                            let plugin = session_control_plugin_paths(&found.control.directory);
                            LocalTargetLookup::Found(Arc::new(LocalControlTarget {
                                rc_session_id: sid.clone(),
                                conversation_id: found.conversation.conversation_id,
                                transcript_path: Some(found.conversation.transcript_path),
                                version: session_control_version(&plugin),
                                plugin,
                                follower: Arc::clone(&follower),
                                read_port: Arc::clone(&read_port),
                            }))
                        }
                    };
                    Some((sid, lookup))
                })
                .collect()
        })
    })
}
