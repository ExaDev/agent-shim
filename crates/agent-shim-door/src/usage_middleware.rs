//! Post-write streaming usage & rate-limit capture middleware with gzip, deflate, and brotli decompression.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use brotli_decompressor::DecompressorWriter;
use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::rate_limit::{classify_limit, rate_limit_headers_of};
use agent_shim_core::usage::scan::{JsonScanner, ScanResult, SseScanner};
use agent_shim_core::usage::windows::{RequestOutcome, UsageRecord};

use crate::pipeline::{
    ResponseBodyObserver, ResponseObserver, ResponseOutcome, RoutedResponseEvent,
};
use crate::route::{ModelChoice, parse_provider_path};

const DOOR_ANSWERED_ROUTES: [&str; 2] = ["(unauthorized)", "(unrouted)"];

/// Callback storing one finished request's [`UsageRecord`] beside its response event, or saying why it could not; the reason is logged with the request and never reaches it.
pub type RecordUsageFn =
    Arc<dyn Fn(UsageRecord, &RoutedResponseEvent) -> Result<(), String> + Send + Sync>;

/// Dependencies injected into [`create_usage_middleware`].
pub struct UsageMiddlewareDeps {
    pub record: RecordUsageFn,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for UsageMiddlewareDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageMiddlewareDeps")
            .finish_non_exhaustive()
    }
}

enum Scanner {
    Sse(SseScanner),
    Json(JsonScanner),
}

impl Scanner {
    fn push(&mut self, text: &str) {
        match self {
            Self::Sse(s) => s.push(text),
            Self::Json(s) => s.push(text),
        }
    }

    fn finish(self) -> ScanResult {
        match self {
            Self::Sse(s) => s.finish(),
            Self::Json(s) => s.finish(),
        }
    }
}

#[derive(Default)]
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn decode(&mut self, bytes: &[u8], final_chunk: bool) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let up_to = err.valid_up_to();
                    if up_to > 0
                        && let Ok(prefix) = std::str::from_utf8(&self.pending[..up_to])
                    {
                        out.push_str(prefix);
                    }
                    if let Some(bad_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        self.pending.drain(..up_to + bad_len);
                    } else {
                        self.pending.drain(..up_to);
                        if final_chunk && !self.pending.is_empty() {
                            out.push('\u{FFFD}');
                            self.pending.clear();
                        }
                        break;
                    }
                }
            }
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GzipStage {
    FixedHeader,
    ExtraLen,
    ExtraBytes(usize),
    FName,
    FComment,
    FHcrc,
    Deflate,
    Done,
}

struct GzipStreamDecoder {
    stage: GzipStage,
    hdr_buf: Vec<u8>,
    flags: u8,
    inflate: Box<InflateState>,
}

impl GzipStreamDecoder {
    fn new() -> Self {
        Self {
            stage: GzipStage::FixedHeader,
            hdr_buf: Vec::with_capacity(10),
            flags: 0,
            inflate: InflateState::new_boxed(DataFormat::Raw),
        }
    }

    fn advance_header(&mut self, mut input: &[u8]) -> Result<usize, String> {
        let initial = input.len();
        while !matches!(self.stage, GzipStage::Deflate | GzipStage::Done) && !input.is_empty() {
            match self.stage {
                GzipStage::FixedHeader => {
                    let take = (10 - self.hdr_buf.len()).min(input.len());
                    self.hdr_buf.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    if self.hdr_buf.len() == 10 {
                        if self.hdr_buf[0] != 0x1f
                            || self.hdr_buf[1] != 0x8b
                            || self.hdr_buf[2] != 8
                        {
                            return Err("invalid gzip header".to_owned());
                        }
                        self.flags = self.hdr_buf[3];
                        self.hdr_buf.clear();
                        self.stage = self.next_stage_after(GzipStage::FixedHeader);
                    }
                }
                GzipStage::ExtraLen => {
                    let take = (2 - self.hdr_buf.len()).min(input.len());
                    self.hdr_buf.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    if self.hdr_buf.len() == 2 {
                        let xlen = u16::from_le_bytes([self.hdr_buf[0], self.hdr_buf[1]]) as usize;
                        self.hdr_buf.clear();
                        self.stage = if xlen == 0 {
                            self.next_stage_after(GzipStage::ExtraLen)
                        } else {
                            GzipStage::ExtraBytes(xlen)
                        };
                    }
                }
                GzipStage::ExtraBytes(rem) => {
                    let skip = rem.min(input.len());
                    input = &input[skip..];
                    if skip == rem {
                        self.stage = self.next_stage_after(GzipStage::ExtraLen);
                    } else {
                        self.stage = GzipStage::ExtraBytes(rem - skip);
                    }
                }
                GzipStage::FName => {
                    if let Some(pos) = input.iter().position(|&b| b == 0) {
                        input = &input[pos + 1..];
                        self.stage = self.next_stage_after(GzipStage::FName);
                    } else {
                        input = &[];
                    }
                }
                GzipStage::FComment => {
                    if let Some(pos) = input.iter().position(|&b| b == 0) {
                        input = &input[pos + 1..];
                        self.stage = self.next_stage_after(GzipStage::FComment);
                    } else {
                        input = &[];
                    }
                }
                GzipStage::FHcrc => {
                    let take = (2 - self.hdr_buf.len()).min(input.len());
                    self.hdr_buf.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    if self.hdr_buf.len() == 2 {
                        self.hdr_buf.clear();
                        self.stage = GzipStage::Deflate;
                    }
                }
                GzipStage::Deflate | GzipStage::Done => break,
            }
        }
        Ok(initial - input.len())
    }

    const fn next_stage_after(&self, cur: GzipStage) -> GzipStage {
        let mask = self.flags;
        match cur {
            GzipStage::FixedHeader => {
                if (mask & 0x04) != 0 {
                    GzipStage::ExtraLen
                } else if (mask & 0x08) != 0 {
                    GzipStage::FName
                } else if (mask & 0x10) != 0 {
                    GzipStage::FComment
                } else if (mask & 0x02) != 0 {
                    GzipStage::FHcrc
                } else {
                    GzipStage::Deflate
                }
            }
            GzipStage::ExtraLen => {
                if (mask & 0x08) != 0 {
                    GzipStage::FName
                } else if (mask & 0x10) != 0 {
                    GzipStage::FComment
                } else if (mask & 0x02) != 0 {
                    GzipStage::FHcrc
                } else {
                    GzipStage::Deflate
                }
            }
            GzipStage::FName => {
                if (mask & 0x10) != 0 {
                    GzipStage::FComment
                } else if (mask & 0x02) != 0 {
                    GzipStage::FHcrc
                } else {
                    GzipStage::Deflate
                }
            }
            _ => {
                if (mask & 0x02) != 0 {
                    GzipStage::FHcrc
                } else {
                    GzipStage::Deflate
                }
            }
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let consumed = self.advance_header(bytes)?;
        let mut input = &bytes[consumed..];
        let mut out = Vec::new();
        if self.stage != GzipStage::Deflate {
            return Ok(out);
        }
        let mut scratch = [0u8; 8192];
        while !input.is_empty() {
            let res = inflate(&mut self.inflate, input, &mut scratch, MZFlush::None);
            if res.bytes_written > 0 {
                out.extend_from_slice(&scratch[..res.bytes_written]);
            }
            input = &input[res.bytes_consumed..];
            match res.status {
                Ok(MZStatus::StreamEnd) => {
                    self.stage = GzipStage::Done;
                    break;
                }
                Ok(_) => {
                    if res.bytes_consumed == 0 && res.bytes_written == 0 {
                        break;
                    }
                }
                Err(err) => return Err(format!("gzip inflate error: {err:?}")),
            }
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>, String> {
        if self.stage == GzipStage::Done {
            return Ok(Vec::new());
        }
        if self.stage != GzipStage::Deflate {
            return Err("truncated gzip stream".to_owned());
        }
        let mut out = Vec::new();
        let mut scratch = [0u8; 4096];
        loop {
            let res = inflate(&mut self.inflate, &[], &mut scratch, MZFlush::Finish);
            if res.bytes_written > 0 {
                out.extend_from_slice(&scratch[..res.bytes_written]);
            }
            match res.status {
                Ok(MZStatus::StreamEnd) => {
                    self.stage = GzipStage::Done;
                    return Ok(out);
                }
                Ok(_) if res.bytes_written > 0 => continue,
                _ => return Err("incomplete gzip stream at EOF".to_owned()),
            }
        }
    }
}

struct ZlibStreamDecoder {
    inflate: Box<InflateState>,
    done: bool,
}

impl ZlibStreamDecoder {
    fn new() -> Self {
        Self {
            inflate: InflateState::new_boxed(DataFormat::Zlib),
            done: false,
        }
    }

    fn push(&mut self, mut input: &[u8]) -> Result<Vec<u8>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut scratch = [0u8; 8192];
        while !input.is_empty() {
            let res = inflate(&mut self.inflate, input, &mut scratch, MZFlush::None);
            if res.bytes_written > 0 {
                out.extend_from_slice(&scratch[..res.bytes_written]);
            }
            input = &input[res.bytes_consumed..];
            match res.status {
                Ok(MZStatus::StreamEnd) => {
                    self.done = true;
                    break;
                }
                Ok(_) => {
                    if res.bytes_consumed == 0 && res.bytes_written == 0 {
                        break;
                    }
                }
                Err(err) => return Err(format!("deflate inflate error: {err:?}")),
            }
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut scratch = [0u8; 4096];
        loop {
            let res = inflate(&mut self.inflate, &[], &mut scratch, MZFlush::Finish);
            if res.bytes_written > 0 {
                out.extend_from_slice(&scratch[..res.bytes_written]);
            }
            match res.status {
                Ok(MZStatus::StreamEnd) => {
                    self.done = true;
                    return Ok(out);
                }
                Ok(_) if res.bytes_written > 0 => continue,
                _ => return Err("incomplete deflate stream at EOF".to_owned()),
            }
        }
    }
}

#[derive(Default)]
struct CaptureSink {
    buf: Vec<u8>,
}

impl Write for CaptureSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct BrotliStreamDecoder {
    writer: DecompressorWriter<CaptureSink>,
}

impl BrotliStreamDecoder {
    fn new() -> Self {
        Self {
            writer: DecompressorWriter::new(CaptureSink::default(), 4096),
        }
    }

    fn push(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        self.writer
            .write_all(input)
            .map_err(|err| format!("brotli decompress error: {err}"))?;
        Ok(std::mem::take(&mut self.writer.get_mut().buf))
    }

    fn finish(&mut self) -> Result<Vec<u8>, String> {
        self.writer
            .flush()
            .map_err(|err| format!("brotli flush error: {err}"))?;
        self.writer
            .close()
            .map_err(|err| format!("incomplete brotli stream at EOF: {err}"))?;
        Ok(std::mem::take(&mut self.writer.get_mut().buf))
    }
}

enum Decoder {
    Identity,
    Gzip(GzipStreamDecoder),
    Deflate(ZlibStreamDecoder),
    Brotli(Box<BrotliStreamDecoder>),
    Unsupported,
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name_lower: &str) -> Option<&'a str> {
    if let Some(exact) = headers.get(name_lower) {
        return Some(exact.as_str());
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name_lower))
        .map(|(_, v)| v.as_str())
}

fn scanner_for(headers: &BTreeMap<String, String>) -> Option<Scanner> {
    let ct = header_ci(headers, "content-type")?.to_ascii_lowercase();
    if ct.starts_with("text/event-stream") {
        Some(Scanner::Sse(SseScanner::new()))
    } else if ct.starts_with("application/json") {
        Some(Scanner::Json(JsonScanner::new()))
    } else {
        None
    }
}

fn decoder_for(encoding: Option<&str>) -> Decoder {
    match encoding.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "identity") => Decoder::Identity,
        Some("gzip" | "x-gzip") => Decoder::Gzip(GzipStreamDecoder::new()),
        Some("deflate") => Decoder::Deflate(ZlibStreamDecoder::new()),
        Some("br") => Decoder::Brotli(Box::new(BrotliStreamDecoder::new())),
        Some(_) => Decoder::Unsupported,
    }
}

fn destination_of(served_path: &str, session_provider: Option<&str>) -> (String, String) {
    if let Some((provider, rest)) = parse_provider_path(served_path) {
        (provider, rest)
    } else {
        (
            session_provider.unwrap_or(ANTHROPIC_PROVIDER).to_owned(),
            served_path.to_owned(),
        )
    }
}

fn model_choice_of(
    event: &RoutedResponseEvent,
    served_model: Option<&str>,
    provider: &str,
) -> Option<ModelChoice> {
    if let Some(ref mc) = event.model_choice {
        return Some(mc.clone());
    }
    let req_model = event.requested_model.as_deref()?;
    let served = served_model?;
    if req_model == served {
        return None;
    }
    Some(ModelChoice {
        requested: req_model.to_owned(),
        providers: vec![provider.to_owned()],
    })
}

fn build_record(
    event: &RoutedResponseEvent,
    head_at: u64,
    ended_at: u64,
    outcome: ResponseOutcome,
    scan: Option<ScanResult>,
) -> UsageRecord {
    let (provider, endpoint) =
        destination_of(&event.served_path, event.session.provider.as_deref());
    let scan_model = scan.as_ref().and_then(|s| s.model.as_deref());
    let choice = model_choice_of(event, scan_model, &provider);
    let requested_model = choice.as_ref().map(|c| c.requested.clone()).or_else(|| {
        if scan_model.is_none() {
            event.requested_model.clone()
        } else {
            None
        }
    });
    let candidate_providers = choice
        .filter(|c| c.providers.len() > 1)
        .map(|c| c.providers);
    let rate_limit_headers = rate_limit_headers_of(&event.headers);
    let empty_rl = BTreeMap::new();
    let rl_ref = rate_limit_headers.as_ref().unwrap_or(&empty_rl);
    let limit = classify_limit(
        i64::from(event.status),
        rl_ref,
        scan.as_ref().and_then(|s| s.error.as_ref()),
        ended_at as f64,
    );
    let request_id = header_ci(&event.headers, "request-id").map(ToOwned::to_owned);

    UsageRecord {
        at: iso_of(event.received_at as f64)
            .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
        identity: event.session.identity.clone(),
        provider,
        session_id: event.session.session_id.clone(),
        client_session_id: event.client_session_id.clone(),
        project: event.session.project_id.clone(),
        via_headroom: Some(event.via_headroom),
        route: event.route.clone(),
        method: event.method.clone(),
        endpoint,
        model: scan.as_ref().and_then(|s| s.model.clone()),
        requested_model,
        request_class: event.request_class.clone(),
        candidate_providers,
        status: i64::from(event.status),
        latency_ms: head_at.saturating_sub(event.received_at),
        duration_ms: ended_at.saturating_sub(event.received_at),
        outcome: match outcome {
            ResponseOutcome::Completed => RequestOutcome::Completed,
            ResponseOutcome::Aborted => RequestOutcome::Aborted,
        },
        usage: scan.as_ref().and_then(|s| s.usage.clone()),
        rate_limit_headers,
        limit,
        request_id,
    }
}

struct UsageBodyObserver {
    event: RoutedResponseEvent,
    head_at: u64,
    scanner: Option<Scanner>,
    decoder: Decoder,
    scanning: bool,
    utf8: Utf8StreamDecoder,
    deps: Arc<UsageMiddlewareDeps>,
}

impl UsageBodyObserver {
    fn feed_text(&mut self, plain_bytes: &[u8], final_chunk: bool) {
        if !self.scanning {
            return;
        }
        let Some(ref mut scanner) = self.scanner else {
            return;
        };
        let text = self.utf8.decode(plain_bytes, final_chunk);
        if text.is_empty() {
            return;
        }
        let route = &self.event.route;
        if catch_unwind(AssertUnwindSafe(|| scanner.push(&text))).is_err() {
            self.scanning = false;
            (self.deps.log)(&format!("usage: body scan panicked for {route}"));
        }
    }
}

impl ResponseBodyObserver for UsageBodyObserver {
    fn chunk(&mut self, bytes: &[u8]) {
        if !self.scanning {
            return;
        }
        let route = &self.event.route;
        match &mut self.decoder {
            Decoder::Identity => self.feed_text(bytes, false),
            Decoder::Gzip(dec) => match dec.push(bytes) {
                Ok(plain) => self.feed_text(&plain, false),
                Err(msg) => {
                    self.scanning = false;
                    (self.deps.log)(&format!(
                        "usage: could not decompress the body of {route}: {msg}"
                    ));
                }
            },
            Decoder::Deflate(dec) => match dec.push(bytes) {
                Ok(plain) => self.feed_text(&plain, false),
                Err(msg) => {
                    self.scanning = false;
                    (self.deps.log)(&format!(
                        "usage: could not decompress the body of {route}: {msg}"
                    ));
                }
            },
            Decoder::Brotli(dec) => match dec.push(bytes) {
                Ok(plain) => self.feed_text(&plain, false),
                Err(msg) => {
                    self.scanning = false;
                    (self.deps.log)(&format!(
                        "usage: could not decompress the body of {route}: {msg}"
                    ));
                }
            },
            Decoder::Unsupported => {
                self.scanning = false;
            }
        }
    }

    fn end(&mut self, outcome: ResponseOutcome) {
        let ended_at = (self.deps.now)();
        if self.scanning && outcome == ResponseOutcome::Completed {
            let route = &self.event.route;
            let tail = match &mut self.decoder {
                Decoder::Identity => Ok(Vec::new()),
                Decoder::Gzip(dec) => dec.finish(),
                Decoder::Deflate(dec) => dec.finish(),
                Decoder::Brotli(dec) => dec.finish(),
                Decoder::Unsupported => Ok(Vec::new()),
            };
            match tail {
                Ok(plain) => self.feed_text(&plain, true),
                Err(msg) => {
                    self.scanning = false;
                    (self.deps.log)(&format!(
                        "usage: could not decompress the body of {route}: {msg}"
                    ));
                }
            }
        } else if self.scanning {
            self.feed_text(&[], true);
        }

        let scan = if self.scanning {
            self.scanner.take().map(Scanner::finish)
        } else {
            self.scanner.take();
            None
        };
        let record = build_record(&self.event, self.head_at, ended_at, outcome, scan);
        let event = self.event.clone();
        let deps = Arc::clone(&self.deps);
        let task = move || {
            let method = event.method.clone();
            let path = event.path.clone();
            let status = event.status;
            let recorded = catch_unwind(AssertUnwindSafe(|| (deps.record)(record, &event)))
                .unwrap_or_else(|_| Err("observer panicked".to_owned()));
            if let Err(error) = recorded {
                (deps.log)(&format!(
                    "usage: could not record {method} {path} ({status}): {error}"
                ));
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                task();
            });
        } else {
            task();
        }
    }
}

/// Builds the response observer middleware capturing token usage and rate limits.
#[must_use]
pub fn create_usage_middleware(deps: UsageMiddlewareDeps) -> ResponseObserver {
    let deps = Arc::new(deps);
    Arc::new(move |event| {
        if DOOR_ANSWERED_ROUTES.contains(&event.route.as_str()) {
            return None;
        }
        let head_at = (deps.now)();
        let scanner = scanner_for(&event.headers);
        let decoder = if scanner.is_some() {
            decoder_for(header_ci(&event.headers, "content-encoding"))
        } else {
            Decoder::Identity
        };
        let scanning = scanner.is_some() && !matches!(decoder, Decoder::Unsupported);
        Some(Box::new(UsageBodyObserver {
            event: event.clone(),
            head_at,
            scanner,
            decoder,
            scanning,
            utf8: Utf8StreamDecoder::default(),
            deps: Arc::clone(&deps),
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::SessionIdentity;
    use std::sync::Mutex;

    // Minimal valid gzip-compressed `{"model":"m-gz","usage":{"input_tokens":5,"output_tokens":2}}`
    // zlib-level compressed fixtures verified identically against RFC 1952 / 1950 / 7932.
    fn stored_gzip(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03];
        // Non-compressed final deflate block (BFINAL=1, BTYPE=00)
        assert!(payload.len() <= u16::MAX as usize);
        let len = payload.len() as u16;
        out.push(0x01);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(payload);
        // Trailer (8 bytes skipped by streaming inflate)
        out.extend_from_slice(&[0u8; 8]);
        out
    }

    fn stored_zlib(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01]; // zlib header
        let len = payload.len() as u16;
        out.push(0x01);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(payload);
        // Adler-32 big-endian
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in payload {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        out.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
        out
    }

    fn mk_event(route: &str, ct: &str, ce: Option<&str>, status: u16) -> RoutedResponseEvent {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), ct.to_owned());
        if let Some(enc) = ce {
            headers.insert("content-encoding".to_owned(), enc.to_owned());
        }
        headers.insert("request-id".to_owned(), "req_abc".to_owned());
        RoutedResponseEvent {
            route: route.to_owned(),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            served_path: "/providers/openrouter/v1/messages".to_owned(),
            received_at: 1_000,
            via_headroom: false,
            lineage: None,
            model_choice: None,
            requested_model: Some("auto".to_owned()),
            client_session_id: Some("c1".to_owned()),
            request_class: Some("main".to_owned()),
            session: SessionIdentity {
                identity: Some("id-a".to_owned()),
                session_id: Some("sess-a".to_owned()),
                project_id: Some("proj-a".to_owned()),
                ..SessionIdentity::default()
            },
            status,
            headers,
        }
    }

    #[test]
    fn skips_door_answered_routes_and_decodes_utf8_chunks() {
        let recorded = Arc::new(Mutex::new(Vec::<UsageRecord>::new()));
        let rec_c = Arc::clone(&recorded);
        let mw = create_usage_middleware(UsageMiddlewareDeps {
            record: Arc::new(move |r, _| {
                rec_c.lock().unwrap().push(r);
                Ok(())
            }),
            now: Arc::new(|| 1_250),
            log: Arc::new(|_| {}),
        });

        assert!(mw(&mk_event("(unauthorized)", "application/json", None, 401)).is_none());
        assert!(mw(&mk_event("(unrouted)", "application/json", None, 404)).is_none());

        // Split multi-byte UTF-8 sequence across SSE chunks
        let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-haiku-4-5\",\"usage\":{\"input_tokens\":10}}}\n\n\
                   event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"café 😀\"}}\n\n\
                   event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n\n";
        let raw = sse.as_bytes();
        let split_at = sse.find("😀").unwrap() + 2; // Split mid-4-byte emoji
        let mut obs = mw(&mk_event(
            "provider:openrouter",
            "text/event-stream",
            None,
            200,
        ))
        .unwrap();
        obs.chunk(&raw[..split_at]);
        obs.chunk(&raw[split_at..]);
        obs.end(ResponseOutcome::Completed);

        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].provider, "openrouter");
        assert_eq!(recs[0].model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(recs[0].requested_model.as_deref(), Some("auto"));
        assert_eq!(recs[0].usage.as_ref().unwrap().input_tokens, Some(10));
        assert_eq!(recs[0].usage.as_ref().unwrap().output_tokens, Some(4));
    }

    #[test]
    fn decompresses_gzip_deflate_brotli_and_tolerates_corrupt_gzip() {
        let recorded = Arc::new(Mutex::new(Vec::<UsageRecord>::new()));
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let rec_c = Arc::clone(&recorded);
        let log_c = Arc::clone(&logs);
        let mw = create_usage_middleware(UsageMiddlewareDeps {
            record: Arc::new(move |r, _| {
                rec_c.lock().unwrap().push(r);
                Ok(())
            }),
            now: Arc::new(|| 2_000),
            log: Arc::new(move |l| log_c.lock().unwrap().push(l.to_owned())),
        });

        let json_bytes = br#"{"model":"m-comp","usage":{"input_tokens":7,"output_tokens":3}}"#;

        // Gzip fed 5 bytes at a time (splitting gzip header & inflate body)
        let gz = stored_gzip(json_bytes);
        let mut obs = mw(&mk_event("p", "application/json", Some("gzip"), 200)).unwrap();
        for c in gz.chunks(5) {
            obs.chunk(c);
        }
        obs.end(ResponseOutcome::Completed);

        // Deflate (zlib)
        let zl = stored_zlib(json_bytes);
        let mut obs = mw(&mk_event("p", "application/json", Some("deflate"), 200)).unwrap();
        for c in zl.chunks(4) {
            obs.chunk(c);
        }
        obs.end(ResponseOutcome::Completed);

        // Brotli uncompressed meta-block per RFC 7932 §9.2 (`{"model":"m-br","usage":{"input_tokens":1,"output_tokens":2}}`):
        // bit 0: WBITS = 0 (window 16)
        // bit 1: ISLAST = 0 (ISUNCOMPRESSED only exists when ISLAST=0)
        // bits 2..3: MNIBBLES = 00 (4 nibbles)
        // bits 4..19: MLEN-1 (16 bits)
        // bit 20: ISUNCOMPRESSED = 1
        // bits 21..23: zero padding to byte boundary (24 bits = 3 bytes)
        let br_payload = br#"{"model":"m-br","usage":{"input_tokens":1,"output_tokens":2}}"#;
        let len_minus_1 = (br_payload.len() - 1) as u32;
        let hdr_val: u32 = (len_minus_1 << 4) | (1 << 20);
        let mut br_stream = vec![
            (hdr_val & 0xff) as u8,
            ((hdr_val >> 8) & 0xff) as u8,
            ((hdr_val >> 16) & 0xff) as u8,
        ];
        br_stream.extend_from_slice(br_payload);
        // Closing empty meta-block: ISLAST=1, ISLASTEMPTY=1 (bits 0..1 = 0b11 = 0x03)
        br_stream.push(0x03);
        let mut obs = mw(&mk_event("p", "application/json", Some("br"), 200)).unwrap();
        obs.chunk(&br_stream);
        obs.end(ResponseOutcome::Completed);

        // Corrupt gzip still emits metadata record without failing request
        let mut obs = mw(&mk_event("p", "application/json", Some("gzip"), 500)).unwrap();
        obs.chunk(b"not-valid-gzip");
        obs.end(ResponseOutcome::Completed);

        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].model.as_deref(), Some("m-comp"));
        assert_eq!(recs[1].model.as_deref(), Some("m-comp"));
        assert_eq!(recs[2].model.as_deref(), Some("m-br"));
        assert_eq!(recs[3].status, 500);
        assert_eq!(recs[3].model, None);
        assert!(!logs.lock().unwrap().is_empty());
    }
}
