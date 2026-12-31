//! Frontdoor self-identity tracking, best-effort log writing, credential redaction, and
//! diagnostic JSONL capture matching `src/frontdoor/{selfIdentity,doorLog,capture}.ts`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_net::tap::{ConnectCapture, PassthroughObserver, StreamDirection, StreamTap};
use http::HeaderMap;
use serde_json::{Map, Value};

/// Maximum single-chunk excerpt written into capture logs (`8 KiB`).
pub const CHUNK_LOG_CAP_BYTES: usize = 8192;
/// Maximum total body bytes recorded per stream direction (`256 KiB`).
pub const STREAM_LOG_CAP_BYTES: usize = 262_144;
/// Environment variable enabling diagnostic CONNECT/passthrough JSONL capture when set to `"1"`.
pub const CAPTURE_ENV: &str = "AGENT_SHIM_FRONTDOOR_CAPTURE";

const CAPTURE_FILE_MODE: bool = true;
const REDACTED: &str = "<redacted>";

/// Clock callback formatting the current timestamp as UTC ISO-8601.
pub type NowIsoFn = Arc<dyn Fn() -> String + Send + Sync>;

// ---------------------------------------------------------------------------
// Self-identity declaration (src/frontdoor/selfIdentity.ts)
// ---------------------------------------------------------------------------

static DECLARED_FRONTDOOR_PID: AtomicU32 = AtomicU32::new(0);

/// Declares that the current OS process is the serving front-door supervisor.
pub fn declare_this_process_the_front_door() {
    DECLARED_FRONTDOOR_PID.store(std::process::id(), Ordering::SeqCst);
}

/// Whether `pid` is this process and this process has declared itself the front door.
#[must_use]
pub fn is_declared_front_door(pid: u32) -> bool {
    let declared = DECLARED_FRONTDOOR_PID.load(Ordering::SeqCst);
    declared != 0 && declared == pid && pid == std::process::id()
}

/// Whether `pid` is a serving front-door supervisor: short-circuits without `ps` when `pid` is
/// the declared current process, otherwise delegates to `identify(pid)`.
#[must_use]
pub fn is_front_door_supervisor_pid(pid: u32, identify: impl FnOnce(u32) -> bool) -> bool {
    is_declared_front_door(pid) || identify(pid)
}

/// Clears the process self-declaration (for unit tests sharing a process).
pub fn reset_front_door_declaration_for_tests() {
    DECLARED_FRONTDOOR_PID.store(0, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Best-effort log appending (src/logFile.ts & src/frontdoor/doorLog.ts)
// ---------------------------------------------------------------------------

fn current_utc_iso() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor());
    iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

/// Appends `text` to `file` inside `dir`, silently ignoring filesystem errors so diagnostic writes
/// never drop a live request or daemon tick. Enforces `0o600` on Unix when `mode_0600` is `true`.
pub fn append_log_text(dir: &Path, file: &Path, text: &str, mode_0600: bool) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        if mode_0600 {
            opts.mode(0o600);
        }
        opts.open(file)
    };
    // Windows has no mode bits to restrict.
    #[cfg(not(unix))]
    let _ = mode_0600;
    #[cfg(not(unix))]
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file);

    if let Ok(mut fh) = opened {
        let _ = fh.write_all(text.as_bytes());
        #[cfg(unix)]
        if mode_0600 {
            let _ = agent_shim_os::fs::chmod_0600(file);
        }
    }
}

/// Appends one UTC-timestamped line to `paths.frontdoor_log_path`.
pub fn append_door_log(paths: &LayoutPaths, line: &str) {
    let ts = current_utc_iso();
    append_log_text(
        Path::new(&paths.logs_dir),
        Path::new(&paths.frontdoor_log_path),
        &format!("{ts} {line}\n"),
        false,
    );
}

// ---------------------------------------------------------------------------
// Credential redaction (src/frontdoor/capture.ts)
// ---------------------------------------------------------------------------

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn is_secret_header_name(name: &str) -> bool {
    contains_ascii_ci(name, "authorization")
        || contains_ascii_ci(name, "cookie")
        || contains_ascii_ci(name, "token")
        || contains_ascii_ci(name, "secret")
        || contains_ascii_ci(name, "credential")
        || contains_ascii_ci(name, "api-key")
        || contains_ascii_ci(name, "api_key")
}

fn is_secret_json_key(key: &str) -> bool {
    contains_ascii_ci(key, "token")
        || contains_ascii_ci(key, "secret")
        || contains_ascii_ci(key, "password")
        || contains_ascii_ci(key, "credential")
        || contains_ascii_ci(key, "authorization")
        || contains_ascii_ci(key, "api-key")
        || contains_ascii_ci(key, "api_key")
}

const fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

const fn is_bearer_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn redact_sk_ant(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut i = 0usize;
    while i + 7 <= bytes.len() {
        if &bytes[i..i + 7] == b"sk-ant-" {
            let mut end = i + 7;
            while end < bytes.len() && is_ident_char(bytes[end]) {
                end += 1;
            }
            if end - (i + 7) >= 8 {
                out.push_str(&input[copy_from..i]);
                out.push_str(REDACTED);
                copy_from = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_bearer(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut i = 0usize;
    while i + 6 < bytes.len() {
        if input.is_char_boundary(i) && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer") {
            let rest = &input[i + 6..];
            let mut ws_len = 0usize;
            for ch in rest.chars() {
                if ch.is_whitespace() {
                    ws_len += ch.len_utf8();
                } else {
                    break;
                }
            }
            if ws_len > 0 {
                let tok_start = i + 6 + ws_len;
                let mut tok_end = tok_start;
                while tok_end < bytes.len() && is_bearer_token_char(bytes[tok_end]) {
                    tok_end += 1;
                }
                if tok_end - tok_start >= 8 {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("Bearer <redacted>");
                    copy_from = tok_end;
                    i = tok_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_jwt(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if &bytes[i..i + 3] == b"eyJ" {
            let mut p1 = i + 3;
            while p1 < bytes.len() && is_ident_char(bytes[p1]) {
                p1 += 1;
            }
            if p1 - (i + 3) >= 8 && p1 < bytes.len() && bytes[p1] == b'.' {
                let s2 = p1 + 1;
                let mut p2 = s2;
                while p2 < bytes.len() && is_ident_char(bytes[p2]) {
                    p2 += 1;
                }
                if p2 - s2 >= 4 && p2 < bytes.len() && bytes[p2] == b'.' {
                    let s3 = p2 + 1;
                    let mut p3 = s3;
                    while p3 < bytes.len() && is_ident_char(bytes[p3]) {
                        p3 += 1;
                    }
                    if p3 - s3 >= 8 {
                        out.push_str(&input[copy_from..i]);
                        out.push_str(REDACTED);
                        copy_from = p3;
                        i = p3;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out.push_str(&input[copy_from..]);
    out
}

/// Replaces `Authorization`/`Cookie`/`Token`/`Secret`/`Credential`/`Api-Key` header values with
/// `"<redacted>"` while preserving every other header verbatim.
#[must_use]
pub fn redact_headers(headers: &HeaderMap) -> Map<String, Value> {
    let mut out = Map::new();
    for name in headers.keys() {
        let key = name.as_str();
        if is_secret_header_name(key) {
            out.insert(key.to_owned(), Value::String(REDACTED.to_owned()));
            continue;
        }
        let mut vals = Vec::new();
        for raw in headers.get_all(name) {
            vals.push(Value::String(
                String::from_utf8_lossy(raw.as_bytes()).into_owned(),
            ));
        }
        match vals.len() {
            0 => {}
            1 => {
                if let Some(v) = vals.pop() {
                    out.insert(key.to_owned(), v);
                }
            }
            _ => {
                out.insert(key.to_owned(), Value::Array(vals));
            }
        }
    }
    out
}

/// Redacts `sk-ant-*`, `Bearer ...`, and JWT substrings from arbitrary text.
#[must_use]
pub fn redact_text(text: &str) -> String {
    let s = redact_sk_ant(text);
    let s = redact_bearer(&s);
    redact_jwt(&s)
}

fn redact_json_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_text(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_json_value).collect()),
        Value::Object(obj) => {
            let mut out = Map::with_capacity(obj.len());
            for (k, v) in obj {
                let redacted = if is_secret_json_key(&k) {
                    Value::String(REDACTED.to_owned())
                } else {
                    redact_json_value(v)
                };
                out.insert(k, redacted);
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Redacts a captured body chunk structurally when valid JSON, or textually otherwise.
#[must_use]
pub fn redact_body(chunk: &[u8]) -> String {
    let text = String::from_utf8_lossy(chunk);
    if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
        serde_json::to_string(&redact_json_value(parsed)).unwrap_or_else(|_| redact_text(&text))
    } else {
        redact_text(&text)
    }
}

fn encode_base64_standard(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let combined = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((combined >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((combined >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((combined >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(combined & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

// ---------------------------------------------------------------------------
// File-backed JSONL capture (src/frontdoor/capture.ts)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CaptureWriter {
    dir: PathBuf,
    file: PathBuf,
    now_iso: NowIsoFn,
    next_id: Arc<AtomicU64>,
}

impl CaptureWriter {
    fn append(&self, mut record: Map<String, Value>) {
        record.insert("ts".to_owned(), Value::String((self.now_iso)()));
        if let Ok(line) = serde_json::to_string(&Value::Object(record)) {
            append_log_text(
                &self.dir,
                &self.file,
                &format!("{line}\n"),
                CAPTURE_FILE_MODE,
            );
        }
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

struct FileStreamTap {
    id: u64,
    writer: CaptureWriter,
    state: Mutex<StreamTapCounters>,
}

#[derive(Default)]
struct StreamTapCounters {
    stored_c2s: usize,
    stored_s2c: usize,
    seq_c2s: u64,
    seq_s2c: u64,
}

impl StreamTap for FileStreamTap {
    fn on_chunk(&self, direction: StreamDirection, chunk: &[u8]) {
        let (dir_str, seq, excerpt, truncated) = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let (stored, seq, dir_str) = match direction {
                StreamDirection::ClientToServer => {
                    st.seq_c2s += 1;
                    let seq = st.seq_c2s;
                    (&mut st.stored_c2s, seq, "client-to-server")
                }
                StreamDirection::ServerToClient => {
                    st.seq_s2c += 1;
                    let seq = st.seq_s2c;
                    (&mut st.stored_s2c, seq, "server-to-client")
                }
            };
            let budget = STREAM_LOG_CAP_BYTES.saturating_sub(*stored);
            if budget == 0 {
                return;
            }
            let take = chunk.len().min(CHUNK_LOG_CAP_BYTES).min(budget);
            *stored += take;
            (dir_str, seq, &chunk[..take], take < chunk.len())
        };
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("stream-chunk".to_owned()));
        rec.insert("id".to_owned(), Value::from(self.id));
        rec.insert("dir".to_owned(), Value::String(dir_str.to_owned()));
        rec.insert("seq".to_owned(), Value::from(seq));
        rec.insert("bytes".to_owned(), Value::from(chunk.len()));
        rec.insert("stored".to_owned(), Value::from(excerpt.len()));
        rec.insert("truncated".to_owned(), Value::Bool(truncated));
        if let Ok(text) = std::str::from_utf8(excerpt) {
            rec.insert("body".to_owned(), Value::String(redact_text(text)));
        } else {
            rec.insert(
                "b64".to_owned(),
                Value::String(encode_base64_standard(excerpt)),
            );
        }
        self.writer.append(rec);
    }

    fn on_end(&self) {
        let (c2s_capped, s2c_capped) = self.state.lock().map_or((false, false), |st| {
            (
                st.stored_c2s >= STREAM_LOG_CAP_BYTES,
                st.stored_s2c >= STREAM_LOG_CAP_BYTES,
            )
        });
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("stream-end".to_owned()));
        rec.insert("id".to_owned(), Value::from(self.id));
        rec.insert("clientToServerCapped".to_owned(), Value::Bool(c2s_capped));
        rec.insert("serverToClientCapped".to_owned(), Value::Bool(s2c_capped));
        self.writer.append(rec);
    }
}

struct FilePassthroughObserver {
    id: u64,
    writer: CaptureWriter,
    state: Mutex<PassthroughCounters>,
}

#[derive(Default)]
struct PassthroughCounters {
    logged_req: usize,
    logged_res: usize,
    seq_req: u64,
    seq_res: u64,
}

impl FilePassthroughObserver {
    fn record_chunk(&self, is_response: bool, incoming: &[u8]) {
        let (kind, seq, excerpt, truncated) = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let (logged, seq, kind) = if is_response {
                st.seq_res += 1;
                let seq = st.seq_res;
                (&mut st.logged_res, seq, "response-chunk")
            } else {
                st.seq_req += 1;
                let seq = st.seq_req;
                (&mut st.logged_req, seq, "request-chunk")
            };
            let budget = STREAM_LOG_CAP_BYTES.saturating_sub(*logged);
            if budget == 0 {
                return;
            }
            let take = incoming.len().min(CHUNK_LOG_CAP_BYTES).min(budget);
            *logged += take;
            (kind, seq, &incoming[..take], take < incoming.len())
        };
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String(kind.to_owned()));
        rec.insert("id".to_owned(), Value::from(self.id));
        rec.insert("seq".to_owned(), Value::from(seq));
        rec.insert("bytes".to_owned(), Value::from(incoming.len()));
        rec.insert("stored".to_owned(), Value::from(excerpt.len()));
        rec.insert("truncated".to_owned(), Value::Bool(truncated));
        rec.insert("body".to_owned(), Value::String(redact_body(excerpt)));
        self.writer.append(rec);
    }
}

impl PassthroughObserver for FilePassthroughObserver {
    fn on_request_chunk(&self, chunk: &[u8]) {
        self.record_chunk(false, chunk);
    }

    fn on_request_end(&self) {}

    fn on_response(&self, status: u16, headers: &HeaderMap) {
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("response".to_owned()));
        rec.insert("id".to_owned(), Value::from(self.id));
        rec.insert("status".to_owned(), Value::from(status));
        rec.insert("headers".to_owned(), Value::Object(redact_headers(headers)));
        self.writer.append(rec);
    }

    fn on_response_chunk(&self, chunk: &[u8]) {
        self.record_chunk(true, chunk);
    }

    fn on_end(&self) {
        let (req_capped, res_capped) = self.state.lock().map_or((false, false), |st| {
            (
                st.logged_req >= STREAM_LOG_CAP_BYTES,
                st.logged_res >= STREAM_LOG_CAP_BYTES,
            )
        });
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("end".to_owned()));
        rec.insert("id".to_owned(), Value::from(self.id));
        rec.insert("requestBytesCapped".to_owned(), Value::Bool(req_capped));
        rec.insert("responseBytesCapped".to_owned(), Value::Bool(res_capped));
        self.writer.append(rec);
    }
}

struct FileCapture {
    writer: CaptureWriter,
}

impl ConnectCapture for FileCapture {
    fn tap_stream(&self, host: &str) -> Option<Arc<dyn StreamTap>> {
        let id = self.writer.alloc_id();
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("stream".to_owned()));
        rec.insert("id".to_owned(), Value::from(id));
        rec.insert("host".to_owned(), Value::String(host.to_owned()));
        self.writer.append(rec);
        Some(Arc::new(FileStreamTap {
            id,
            writer: self.writer.clone(),
            state: Mutex::new(StreamTapCounters::default()),
        }))
    }

    fn connect(&self, host: &str, port: u16, intercepted: bool) {
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("connect".to_owned()));
        rec.insert("host".to_owned(), Value::String(host.to_owned()));
        rec.insert("port".to_owned(), Value::from(port));
        rec.insert("intercepted".to_owned(), Value::Bool(intercepted));
        self.writer.append(rec);
    }

    fn refused_tunnel(&self, host: &str, port: u16) {
        let mut rec = Map::new();
        rec.insert(
            "kind".to_owned(),
            Value::String("connect-refused".to_owned()),
        );
        rec.insert("host".to_owned(), Value::String(host.to_owned()));
        rec.insert("port".to_owned(), Value::from(port));
        self.writer.append(rec);
    }

    fn observe_passthrough(
        &self,
        method: &str,
        target: &str,
        headers: &HeaderMap,
    ) -> Arc<dyn PassthroughObserver> {
        let id = self.writer.alloc_id();
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("request".to_owned()));
        rec.insert("id".to_owned(), Value::from(id));
        rec.insert("method".to_owned(), Value::String(method.to_owned()));
        rec.insert("url".to_owned(), Value::String(target.to_owned()));
        rec.insert("headers".to_owned(), Value::Object(redact_headers(headers)));
        self.writer.append(rec);
        Arc::new(FilePassthroughObserver {
            id,
            writer: self.writer.clone(),
            state: Mutex::new(PassthroughCounters::default()),
        })
    }

    fn routed_forward(&self, method: &str, target: &str, headers: &HeaderMap) {
        let mut rec = Map::new();
        rec.insert(
            "kind".to_owned(),
            Value::String("routed-forward".to_owned()),
        );
        rec.insert("method".to_owned(), Value::String(method.to_owned()));
        rec.insert("url".to_owned(), Value::String(target.to_owned()));
        rec.insert("headers".to_owned(), Value::Object(redact_headers(headers)));
        self.writer.append(rec);
    }

    fn upgrade(&self, method: &str, target: &str, headers: &HeaderMap) {
        let mut rec = Map::new();
        rec.insert("kind".to_owned(), Value::String("upgrade".to_owned()));
        rec.insert("method".to_owned(), Value::String(method.to_owned()));
        rec.insert("url".to_owned(), Value::String(target.to_owned()));
        rec.insert("headers".to_owned(), Value::Object(redact_headers(headers)));
        self.writer.append(rec);
    }
}

/// Constructs a JSONL file-backed [`ConnectCapture`] appending owner-only `0o600` records to
/// `file` (`createFileCapture`).
#[must_use]
pub fn create_file_capture(file: PathBuf, now_iso: Option<NowIsoFn>) -> Arc<dyn ConnectCapture> {
    let dir = file
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let _ = std::fs::create_dir_all(&dir);
    Arc::new(FileCapture {
        writer: CaptureWriter {
            dir,
            file,
            now_iso: now_iso.unwrap_or_else(|| Arc::new(current_utc_iso)),
            next_id: Arc::new(AtomicU64::new(1)),
        },
    })
}

/// Returns [`create_file_capture`] pointing at `<logs_dir>/frontdoor-capture.jsonl` iff
/// `AGENT_SHIM_FRONTDOOR_CAPTURE == "1"` (`captureFromEnv`).
#[must_use]
pub fn capture_from_env(
    env: &BTreeMap<String, String>,
    logs_dir: &Path,
) -> Option<Arc<dyn ConnectCapture>> {
    if env.get(CAPTURE_ENV).map(String::as_str) != Some("1") {
        return None;
    }
    Some(create_file_capture(
        logs_dir.join("frontdoor-capture.jsonl"),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue};

    use super::*;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "agent-shim-capture-{prefix}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn self_identity_short_circuits_own_pid_and_delegates_others() {
        reset_front_door_declaration_for_tests();
        let own = std::process::id();
        assert!(!is_declared_front_door(own));

        let mut called_for = Vec::new();
        assert!(is_front_door_supervisor_pid(own, |p| {
            called_for.push(p);
            true
        }));
        assert_eq!(called_for, vec![own]);

        declare_this_process_the_front_door();
        assert!(is_declared_front_door(own));
        assert!(!is_declared_front_door(own + 1));

        let mut skipped = true;
        assert!(is_front_door_supervisor_pid(own, |_| {
            skipped = false;
            false
        }));
        assert!(skipped);

        reset_front_door_declaration_for_tests();
    }

    #[test]
    fn redacts_headers_text_patterns_and_json_keys_matching_ts() {
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Bearer secret123"),
        );
        h.insert("cookie", HeaderValue::from_static("sid=xyz"));
        h.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("sk-ant-key"),
        );
        h.insert("content-type", HeaderValue::from_static("application/json"));
        let rh = redact_headers(&h);
        assert_eq!(rh["authorization"], REDACTED);
        assert_eq!(rh["cookie"], REDACTED);
        assert_eq!(rh["x-api-key"], REDACTED);
        assert_eq!(rh["content-type"], "application/json");

        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.signature1234";
        let key = concat!("sk-", "ant-api03-123456789");
        let token = "mytoken12345";
        let txt = format!("key={key} auth=bearer  {token} jwt={jwt} keep=session_id");
        assert_eq!(
            redact_text(&txt),
            "key=<redacted> auth=Bearer <redacted> jwt=<redacted> keep=session_id"
        );

        let json_body = br#"{"session_id":"cse_123","access_token":"raw","nested":{"api_key":"k"},"note":"Bearer secretval123"}"#;
        let redacted_json: Value = serde_json::from_str(&redact_body(json_body)).unwrap();
        assert_eq!(redacted_json["session_id"], "cse_123");
        assert_eq!(redacted_json["access_token"], REDACTED);
        assert_eq!(redacted_json["nested"]["api_key"], REDACTED);
        assert_eq!(redacted_json["note"], "Bearer <redacted>");
    }

    #[test]
    fn file_capture_writes_redacted_jsonl_respects_caps_and_env() {
        let dir = TempDir::new("jsonl");
        let empty_env = BTreeMap::new();
        assert!(capture_from_env(&empty_env, &dir.0).is_none());

        let mut off_env = BTreeMap::new();
        off_env.insert(CAPTURE_ENV.to_owned(), "yes".to_owned());
        assert!(capture_from_env(&off_env, &dir.0).is_none());

        let mut on_env = BTreeMap::new();
        on_env.insert(CAPTURE_ENV.to_owned(), "1".to_owned());
        let cap_env = capture_from_env(&on_env, &dir.0).expect("capture enabled");
        cap_env.connect("api.anthropic.com", 443, true);
        let cap_file = dir.0.join("frontdoor-capture.jsonl");
        assert!(cap_file.exists());

        let custom_file = dir.0.join("custom.jsonl");
        let cap = create_file_capture(
            custom_file.clone(),
            Some(Arc::new(|| "2026-01-01T00:00:00.000Z".to_owned())),
        );
        cap.refused_tunnel("evil.example", 443);

        let tap = cap.tap_stream("platform.claude.com").expect("stream tap");
        tap.on_chunk(
            StreamDirection::ClientToServer,
            b"Authorization: Bearer abcdefghijkl",
        );
        tap.on_chunk(StreamDirection::ServerToClient, &[0xff, 0x00, 0xfe]);
        tap.on_end();

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "authorization",
            HeaderValue::from_static("Bearer topsecret"),
        );
        let obs = cap.observe_passthrough("POST", "/v1/messages", &hdrs);
        let chunk = vec![b'a'; CHUNK_LOG_CAP_BYTES + 100];
        for _ in 0..=(STREAM_LOG_CAP_BYTES / CHUNK_LOG_CAP_BYTES) {
            obs.on_request_chunk(&chunk);
        }
        obs.on_response(200, &hdrs);
        obs.on_response_chunk(br#"{"secret":"abc"}"#);
        obs.on_end();

        let raw = std::fs::read_to_string(&custom_file).unwrap();
        let rows: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(rows.iter().any(|r| r["kind"] == "connect-refused"));
        assert!(rows.iter().any(|r| {
            r["kind"] == "stream-chunk" && r["body"] == "Authorization: Bearer <redacted>"
        }));
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "stream-chunk" && r["b64"] == "/wD+")
        );
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "end" && r["requestBytesCapped"] == true)
        );
        assert!(!raw.contains("topsecret"));
        assert!(!raw.contains("abcdefghijkl"));
    }
}
