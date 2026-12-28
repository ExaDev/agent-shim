//! Incremental byte-stream SSE JSON parser and Codex Responses event models.

use serde_json::Value;

/// Pure incremental server-sent-events `data:` JSON parser tolerant of chunk boundaries inside
/// multi-byte UTF-8 sequences, CRLF line endings, multi-line `data:` payloads, and missing trailing newlines.
#[derive(Clone, Debug, Default)]
pub struct SseJsonParser {
    pending_utf8: Vec<u8>,
    buffer: String,
    data: String,
}

impl SseJsonParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn decode_bytes(&mut self, chunk: &[u8]) {
        self.pending_utf8.extend_from_slice(chunk);
        loop {
            match std::str::from_utf8(&self.pending_utf8) {
                Ok(valid) => {
                    self.buffer.push_str(valid);
                    self.pending_utf8.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&self.pending_utf8[..valid_up_to])
                    {
                        self.buffer.push_str(valid);
                    }
                    match err.error_len() {
                        None => {
                            if valid_up_to > 0 {
                                self.pending_utf8.drain(..valid_up_to);
                            }
                            break;
                        }
                        Some(invalid_len) => {
                            self.buffer.push('\u{FFFD}');
                            self.pending_utf8.drain(..valid_up_to + invalid_len);
                        }
                    }
                }
            }
        }
    }

    /// Feeds raw bytes from the HTTP body and returns every complete JSON payload observed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        self.decode_bytes(chunk);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.find('\n') {
            let line = self.buffer[..newline]
                .strip_suffix('\r')
                .unwrap_or(&self.buffer[..newline]);
            if line.is_empty() {
                if !self.data.is_empty() {
                    if let Ok(val) = serde_json::from_str::<Value>(&self.data) {
                        events.push(val);
                    }
                    self.data.clear();
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                self.data.push_str(rest.trim_start());
            }
            self.buffer.drain(..=newline);
        }
        events
    }

    /// Flushes any unterminated UTF-8 tail and trailing `data:` line at EOF.
    pub fn finish(&mut self) -> Vec<Value> {
        if !self.pending_utf8.is_empty() {
            let lossy = String::from_utf8_lossy(&self.pending_utf8).into_owned();
            self.buffer.push_str(&lossy);
            self.pending_utf8.clear();
        }
        let mut events = self.push(&[]);
        let tail = self.buffer.strip_suffix('\r').unwrap_or(&self.buffer);
        if let Some(rest) = tail.strip_prefix("data:") {
            self.data.push_str(rest.trim_start());
        }
        self.buffer.clear();
        if !self.data.is_empty() {
            if let Ok(val) = serde_json::from_str::<Value>(&self.data) {
                events.push(val);
            }
            self.data.clear();
        }
        events
    }
}

/// Token counts reported inside `response.completed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResponsesUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Extracted web search source annotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputAnnotation {
    pub url: Option<String>,
    pub title: Option<String>,
}

/// Subset of Codex Responses API SSE events acted on by [`crate::codex_core::relay::CodexRelay`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexEvent {
    ResponseCreated {
        response_id: Option<String>,
    },
    OutputItemAdded {
        output_index: usize,
        item_type: String,
        id: Option<String>,
        call_id: Option<String>,
        name: Option<String>,
    },
    OutputTextDelta {
        output_index: usize,
        delta: String,
    },
    FunctionArgumentsDelta {
        output_index: usize,
        delta: String,
    },
    OutputItemDone {
        output_index: usize,
        item_type: Option<String>,
        item_id: Option<String>,
        source_urls: Vec<String>,
        annotations: Vec<OutputAnnotation>,
    },
    ResponseCompleted {
        response_id: Option<String>,
        status: Option<String>,
        usage: Option<ResponsesUsage>,
    },
    ResponseFailed {
        message: Option<String>,
        code: Option<String>,
    },
    StreamError {
        message: Option<String>,
        code: Option<String>,
    },
}

fn nonneg_u64(v: Option<&Value>) -> Option<u64> {
    let val = v?;
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Some(f as u64);
    }
    None
}

fn nonneg_usize(v: Option<&Value>) -> Option<usize> {
    let n = nonneg_u64(v)?;
    usize::try_from(n).ok()
}

fn parse_usage(value: &Value) -> Option<ResponsesUsage> {
    let obj = value.as_object()?;
    let details = obj.get("input_tokens_details").and_then(Value::as_object);
    Some(ResponsesUsage {
        input_tokens: nonneg_u64(obj.get("input_tokens")).unwrap_or(0),
        output_tokens: nonneg_u64(obj.get("output_tokens")).unwrap_or(0),
        cached_tokens: details
            .and_then(|d| nonneg_u64(d.get("cached_tokens")))
            .unwrap_or(0),
        cache_write_tokens: details
            .and_then(|d| nonneg_u64(d.get("cache_write_tokens")))
            .unwrap_or(0),
    })
}

/// Parses one raw JSON SSE event into a known [`CodexEvent`], ignoring unknown event types.
#[must_use]
pub fn parse_codex_event(raw: &Value) -> Option<CodexEvent> {
    let obj = raw.as_object()?;
    let kind = obj.get("type")?.as_str()?;
    match kind {
        "response.created" => Some(CodexEvent::ResponseCreated {
            response_id: obj
                .get("response")
                .and_then(|r| r.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "response.output_item.added" => {
            let output_index = nonneg_usize(obj.get("output_index"))?;
            let item = obj.get("item")?.as_object()?;
            let item_type = item.get("type")?.as_str()?.to_owned();
            Some(CodexEvent::OutputItemAdded {
                output_index,
                item_type,
                id: item.get("id").and_then(Value::as_str).map(str::to_owned),
                call_id: item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                name: item.get("name").and_then(Value::as_str).map(str::to_owned),
            })
        }
        "response.output_text.delta" => Some(CodexEvent::OutputTextDelta {
            output_index: nonneg_usize(obj.get("output_index"))?,
            delta: obj.get("delta")?.as_str()?.to_owned(),
        }),
        "response.function_call_arguments.delta" => Some(CodexEvent::FunctionArgumentsDelta {
            output_index: nonneg_usize(obj.get("output_index"))?,
            delta: obj.get("delta")?.as_str()?.to_owned(),
        }),
        "response.output_item.done" => {
            let output_index = nonneg_usize(obj.get("output_index"))?;
            let item = obj.get("item").and_then(Value::as_object);
            let item_type = item
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let item_id = item
                .and_then(|i| i.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let source_urls = item
                .and_then(|i| i.get("action"))
                .and_then(|a| a.get("sources"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|s| s.get("url").and_then(Value::as_str).map(str::to_owned))
                .collect();
            let mut annotations = Vec::new();
            if let Some(parts) = item
                .and_then(|i| i.get("content"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(ann_arr) = part.get("annotations").and_then(Value::as_array) {
                        for ann in ann_arr {
                            annotations.push(OutputAnnotation {
                                url: ann.get("url").and_then(Value::as_str).map(str::to_owned),
                                title: ann.get("title").and_then(Value::as_str).map(str::to_owned),
                            });
                        }
                    }
                }
            }
            Some(CodexEvent::OutputItemDone {
                output_index,
                item_type,
                item_id,
                source_urls,
                annotations,
            })
        }
        "response.completed" => {
            let resp = obj.get("response").and_then(Value::as_object);
            Some(CodexEvent::ResponseCompleted {
                response_id: resp
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                status: resp
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                usage: resp.and_then(|r| r.get("usage")).and_then(parse_usage),
            })
        }
        "response.failed" => {
            let err = obj
                .get("response")
                .and_then(|r| r.get("error"))
                .and_then(Value::as_object);
            Some(CodexEvent::ResponseFailed {
                message: err
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                code: err
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        }
        "error" => {
            let nested = obj.get("error").and_then(Value::as_object);
            let message = nested
                .and_then(|e| e.get("message"))
                .or_else(|| obj.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let code = nested
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(CodexEvent::StreamError { message, code })
        }
        _ => None,
    }
}

/// Quota reset details extracted from a Codex error response body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexErrorDetail {
    pub message: Option<String>,
    pub resets_at: Option<f64>,
    pub resets_in_seconds: Option<f64>,
}

/// Parses `{ "error": { "message"?, "resets_at"?, "resets_in_seconds"? } }`.
#[must_use]
pub fn parse_codex_error_envelope(value: &Value) -> Option<CodexErrorDetail> {
    let err = value.get("error")?.as_object()?;
    Some(CodexErrorDetail {
        message: err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned),
        resets_at: err.get("resets_at").and_then(Value::as_f64),
        resets_in_seconds: err.get("resets_in_seconds").and_then(Value::as_f64),
    })
}
