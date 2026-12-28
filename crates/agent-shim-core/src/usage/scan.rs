//! Incremental streaming scanners for Anthropic SSE and JSON response bodies.
//!
//! Content payloads (text deltas, tool input, message content arrays) are skipped
//! without accumulating in memory, leaving only `model`, `usage`, and `error`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::numbers::js_number_string;

use super::rate_limit::ErrorInfo;

/// Token counts extracted from a response's `usage` object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
}

impl TokenUsage {
    /// Whether every token counter field is `None`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
    }

    /// Parses [`TokenUsage`] strictly from a `usage_schema` JSON object (`inputTokens`, ...).
    #[must_use]
    pub fn from_camel_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            input_tokens: obj.get("inputTokens").and_then(json_nonneg_int),
            output_tokens: obj.get("outputTokens").and_then(json_nonneg_int),
            cache_creation_input_tokens: obj
                .get("cacheCreationInputTokens")
                .and_then(json_nonneg_int),
            cache_read_input_tokens: obj.get("cacheReadInputTokens").and_then(json_nonneg_int),
        })
    }

    /// Serializes populated fields to `usage_schema::TOKEN_USAGE` JSON keys.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(n) = self.input_tokens {
            obj.insert("inputTokens".to_owned(), Value::Number(n.into()));
        }
        if let Some(n) = self.output_tokens {
            obj.insert("outputTokens".to_owned(), Value::Number(n.into()));
        }
        if let Some(n) = self.cache_creation_input_tokens {
            obj.insert(
                "cacheCreationInputTokens".to_owned(),
                Value::Number(n.into()),
            );
        }
        if let Some(n) = self.cache_read_input_tokens {
            obj.insert("cacheReadInputTokens".to_owned(), Value::Number(n.into()));
        }
        Value::Object(obj)
    }
}

/// Metadata extracted by [`SseScanner`] or [`JsonScanner`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
    pub error: Option<ErrorInfo>,
}

fn json_nonneg_int(value: &Value) -> Option<u64> {
    let num = value.as_number()?;
    if let Some(u) = num.as_u64() {
        return Some(u);
    }
    let f = num.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        return js_number_string(f).parse::<u64>().ok();
    }
    None
}

fn opt_nonneg_or_null(value: Option<&Value>) -> Option<Option<u64>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(v) => json_nonneg_int(v).map(Some),
    }
}

fn merge_usage(current: Option<TokenUsage>, raw: &Value) -> Option<TokenUsage> {
    let obj = raw.as_object()?;
    let input = opt_nonneg_or_null(obj.get("input_tokens"))?;
    let output = opt_nonneg_or_null(obj.get("output_tokens"))?;
    let cache_create = opt_nonneg_or_null(obj.get("cache_creation_input_tokens"))?;
    let cache_read = opt_nonneg_or_null(obj.get("cache_read_input_tokens"))?;

    let mut merged = current.clone().unwrap_or_default();
    if let Some(v) = input {
        merged.input_tokens = Some(v);
    }
    if let Some(v) = output {
        merged.output_tokens = Some(v);
    }
    if let Some(v) = cache_create {
        merged.cache_creation_input_tokens = Some(v);
    }
    if let Some(v) = cache_read {
        merged.cache_read_input_tokens = Some(v);
    }
    if merged.is_empty() {
        current
    } else {
        Some(merged)
    }
}

fn parse_error_info(raw: &Value) -> Option<ErrorInfo> {
    let obj = raw.as_object()?;
    let error_type = match obj.get("type") {
        None => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let code = match obj.get("code") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(js_number_string)
            .or_else(|| Some(n.to_string())),
        Some(_) => return None,
    };
    let message = match obj.get("message") {
        None => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    Some(ErrorInfo {
        error_type,
        code,
        message,
    })
}

fn is_metadata_event(name: &str) -> bool {
    matches!(name, "message_start" | "message_delta" | "error")
}

/// Extracts the leading `"type": "<name>"` from a partial JSON event object without full parsing.
fn leading_event_type(partial_json: &str) -> Option<&str> {
    let s = partial_json.trim_start();
    let s = s.strip_prefix('{')?.trim_start();
    let s = s.strip_prefix("\"type\"")?.trim_start();
    let s = s.strip_prefix(':')?.trim_start();
    let s = s.strip_prefix('"')?;
    let end = s.find('"')?;
    Some(&s[..end])
}

/// Incremental SSE scanner matching `src/usage/scan.ts::createSseScanner`.
#[derive(Clone, Debug, Default)]
pub struct SseScanner {
    model: Option<String>,
    usage: Option<TokenUsage>,
    error: Option<ErrorInfo>,
    event_name: Option<String>,
    line: String,
    skipping: bool,
    data: Vec<String>,
}

impl SseScanner {
    /// Creates an empty [`SseScanner`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            model: None,
            usage: None,
            error: None,
            event_name: None,
            line: String::new(),
            skipping: false,
            data: Vec::new(),
        }
    }

    fn dispatch(&mut self) {
        if !self.data.is_empty() {
            let joined = self.data.join("\n");
            if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&joined) {
                let kind = payload.get("type").and_then(Value::as_str);
                if kind == Some("message_start")
                    && let Some(msg) = payload.get("message").and_then(Value::as_object)
                {
                    if let Some(m) = msg.get("model").and_then(Value::as_str) {
                        self.model = Some(m.to_owned());
                    }
                    if let Some(u) = msg.get("usage") {
                        self.usage = merge_usage(self.usage.take(), u);
                    }
                } else if kind == Some("message_delta")
                    && let Some(u) = payload.get("usage")
                {
                    self.usage = merge_usage(self.usage.take(), u);
                } else if kind == Some("error")
                    && let Some(err_val) = payload.get("error")
                    && let Some(parsed) = parse_error_info(err_val)
                {
                    self.error = Some(parsed);
                }
            }
        }
        self.event_name = None;
        self.data.clear();
    }

    fn worth_keeping(&self) -> Option<bool> {
        let Some(rest) = self.line.strip_prefix("data:") else {
            return Some(true);
        };
        if let Some(ref name) = self.event_name {
            return Some(is_metadata_event(name));
        }
        leading_event_type(rest).map(is_metadata_event)
    }

    fn complete_line(&mut self, complete: &str) {
        let text = complete.strip_suffix('\r').unwrap_or(complete);
        if text.is_empty() {
            self.dispatch();
            return;
        }
        if let Some(ev) = text.strip_prefix("event:") {
            self.event_name = Some(ev.trim().to_owned());
            return;
        }
        if let Some(val) = text.strip_prefix("data:") {
            let trimmed = val.strip_prefix(' ').unwrap_or(val);
            self.data.push(trimmed.to_owned());
        }
    }

    /// Feeds the next decoded UTF-8 text chunk into the scanner.
    pub fn push(&mut self, text: &str) {
        let mut start = 0;
        loop {
            match text[start..].find('\n') {
                None => {
                    if !self.skipping {
                        self.line.push_str(&text[start..]);
                        if self.worth_keeping() == Some(false) {
                            self.line.clear();
                            self.skipping = true;
                        }
                    }
                    return;
                }
                Some(rel_nl) => {
                    let nl = start + rel_nl;
                    if !self.skipping {
                        self.line.push_str(&text[start..nl]);
                        if self.worth_keeping() == Some(false) {
                            self.line.clear();
                            self.skipping = true;
                        }
                    }
                    if !self.skipping {
                        let complete = std::mem::take(&mut self.line);
                        self.complete_line(&complete);
                    } else {
                        self.line.clear();
                    }
                    self.skipping = false;
                    start = nl + 1;
                }
            }
        }
    }

    /// Flushes any trailing unfinished line and returns the scanned metadata.
    #[must_use]
    pub fn finish(mut self) -> ScanResult {
        if !self.skipping && !self.line.is_empty() {
            let tail = std::mem::take(&mut self.line);
            self.complete_line(&tail);
        }
        self.dispatch();
        ScanResult {
            model: self.model,
            usage: self.usage,
            error: self.error,
        }
    }
}

/// Incremental JSON response scanner matching `src/usage/scan.ts::createJsonScanner`.
#[derive(Clone, Debug, Default)]
pub struct JsonScanner {
    captured: BTreeMap<String, String>,
    depth: usize,
    in_string: bool,
    escaped: bool,
    reading_key: bool,
    expect_key: bool,
    key: String,
    capturing: Option<String>,
    capture: String,
    in_value: bool,
    current_key: String,
}

impl JsonScanner {
    /// Creates an empty [`JsonScanner`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            captured: BTreeMap::new(),
            depth: 0,
            in_string: false,
            escaped: false,
            reading_key: false,
            expect_key: false,
            key: String::new(),
            capturing: None,
            capture: String::new(),
            in_value: false,
            current_key: String::new(),
        }
    }

    fn end_value(&mut self) {
        if let Some(name) = self.capturing.take() {
            self.captured.insert(name, self.capture.trim().to_owned());
        }
        self.capture.clear();
        self.in_value = false;
    }

    fn step(&mut self, ch: char) {
        if self.capturing.is_some()
            && !(self.depth == 1 && !self.in_string && matches!(ch, ',' | '}'))
        {
            self.capture.push(ch);
        }
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if ch == '\\' {
                self.escaped = true;
            } else if ch == '"' {
                self.in_string = false;
                if self.reading_key {
                    self.reading_key = false;
                    self.current_key = std::mem::take(&mut self.key);
                }
                return;
            }
            if self.reading_key {
                self.key.push(ch);
            }
            return;
        }
        match ch {
            '"' => {
                self.in_string = true;
                if self.depth == 1 && self.expect_key {
                    self.reading_key = true;
                    self.expect_key = false;
                    self.key.clear();
                }
            }
            '{' | '[' => {
                self.depth += 1;
                if self.depth == 1 && ch == '{' {
                    self.expect_key = true;
                }
            }
            '}' | ']' => {
                if self.depth == 1 {
                    self.end_value();
                }
                self.depth = self.depth.saturating_sub(1);
            }
            ':' => {
                if self.depth == 1 && !self.in_value {
                    self.in_value = true;
                    if matches!(self.current_key.as_str(), "model" | "usage" | "error") {
                        self.capturing = Some(self.current_key.clone());
                        self.capture.clear();
                    }
                }
            }
            ',' if self.depth == 1 => {
                self.end_value();
                self.expect_key = true;
            }
            _ => {}
        }
    }

    /// Feeds the next decoded UTF-8 text chunk into the scanner.
    pub fn push(&mut self, text: &str) {
        for ch in text.chars() {
            self.step(ch);
        }
    }

    /// Finishes scanning and returns extracted top-level metadata.
    #[must_use]
    pub fn finish(self) -> ScanResult {
        let model = self
            .captured
            .get("model")
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        let usage = self
            .captured
            .get("usage")
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| merge_usage(None, &v));
        let error = self
            .captured
            .get("error")
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| parse_error_info(&v));
        ScanResult {
            model,
            usage,
            error,
        }
    }
}
