//! Gemini / Cloud Code stream chunk -> Anthropic SSE frame + message aggregator state machine.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub use crate::codex_core::relay::{SseFrame, render_sse_frame};

use super::signatures::SignatureStore;

#[derive(Clone, Debug, PartialEq)]
enum RelayBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

/// Result of feeding one Gemini chunk or EOF into [`AntigravityRelay`].
#[derive(Clone, Debug, PartialEq)]
pub struct AntigravityRelayStep {
    pub frames: Vec<SseFrame>,
    pub done: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveBlockType {
    Text,
    ToolUse,
}

fn nonneg_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Some(f as u64);
    }
    None
}

/// Pure response relay converting Gemini `GenerateContentResponseChunk` JSON objects into
/// Anthropic SSE frames and an aggregated final `Message` response.
#[derive(Clone, Debug)]
pub struct AntigravityRelay {
    served_model: String,
    tool_names: BTreeMap<String, String>,
    message_id: String,
    started: bool,
    active_block_type: Option<ActiveBlockType>,
    current_block_index: i64,
    saw_tool_use: bool,
    finished: bool,
    stop_reason: &'static str,
    content: Vec<RelayBlock>,
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

impl AntigravityRelay {
    #[must_use]
    pub fn new(
        served_model: String,
        tool_names: BTreeMap<String, String>,
        message_id: String,
    ) -> Self {
        Self {
            served_model,
            tool_names,
            message_id,
            started: false,
            active_block_type: None,
            current_block_index: -1,
            saw_tool_use: false,
            finished: false,
            stop_reason: "end_turn",
            content: Vec::new(),
            input_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            output_tokens: 0,
        }
    }

    fn ensure_started(&mut self, frames: &mut Vec<SseFrame>) {
        if !self.started {
            self.started = true;
            frames.push(SseFrame {
                event: "message_start".to_owned(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": self.message_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.served_model,
                        "content": [],
                        "stop_reason": Value::Null,
                        "stop_sequence": Value::Null,
                        "usage": { "input_tokens": 0, "output_tokens": 0 },
                    },
                }),
            });
        }
    }

    fn close_active_block(&mut self, frames: &mut Vec<SseFrame>) {
        if self.active_block_type.is_some() && self.current_block_index >= 0 {
            frames.push(SseFrame {
                event: "content_block_stop".to_owned(),
                data: json!({
                    "type": "content_block_stop",
                    "index": self.current_block_index,
                }),
            });
            self.active_block_type = None;
        }
    }

    fn usage_json(&self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "cache_creation_input_tokens": self.cache_creation_input_tokens,
            "cache_read_input_tokens": self.cache_read_input_tokens,
            "output_tokens": self.output_tokens,
        })
    }

    /// Consumes one Gemini `GenerateContentResponseChunk` and optionally records thought signatures.
    pub fn push_chunk(
        &mut self,
        chunk: &Value,
        mut signatures: Option<&mut SignatureStore>,
        next_id: &mut dyn FnMut() -> String,
    ) -> AntigravityRelayStep {
        let mut frames = Vec::new();
        self.ensure_started(&mut frames);

        if let Some(meta) = chunk.get("usageMetadata").and_then(Value::as_object) {
            let cached = nonneg_u64(meta.get("cachedContentTokenCount")).unwrap_or(0);
            let prompt_total = nonneg_u64(meta.get("promptTokenCount"))
                .unwrap_or_else(|| self.input_tokens.saturating_add(cached));
            self.input_tokens = prompt_total.saturating_sub(cached);
            self.cache_creation_input_tokens = 0;
            self.cache_read_input_tokens = cached;
            if let Some(out) = nonneg_u64(meta.get("candidatesTokenCount")) {
                self.output_tokens = out;
            }
        }

        let candidate = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_object);

        if let Some(parts) = candidate
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                let Some(part_obj) = part.as_object() else {
                    continue;
                };
                if let Some(text) = part_obj.get("text").and_then(Value::as_str)
                    && (part_obj.get("thoughtSignature").is_none() || !text.is_empty())
                {
                    if self.active_block_type != Some(ActiveBlockType::Text) {
                        self.close_active_block(&mut frames);
                        self.current_block_index += 1;
                        self.active_block_type = Some(ActiveBlockType::Text);
                        self.content.push(RelayBlock::Text {
                            text: String::new(),
                        });
                        frames.push(SseFrame {
                            event: "content_block_start".to_owned(),
                            data: json!({
                                "type": "content_block_start",
                                "index": self.current_block_index,
                                "content_block": { "type": "text", "text": "" },
                            }),
                        });
                    }
                    if let Some(RelayBlock::Text { text: buf }) = self.content.last_mut() {
                        buf.push_str(text);
                    }
                    frames.push(SseFrame {
                        event: "content_block_delta".to_owned(),
                        data: json!({
                            "type": "content_block_delta",
                            "index": self.current_block_index,
                            "delta": { "type": "text_delta", "text": text },
                        }),
                    });
                } else if let Some(call_obj) =
                    part_obj.get("functionCall").and_then(Value::as_object)
                {
                    self.saw_tool_use = true;
                    self.close_active_block(&mut frames);
                    self.current_block_index += 1;
                    self.active_block_type = Some(ActiveBlockType::ToolUse);
                    let call_name = call_obj.get("name").and_then(Value::as_str).unwrap_or("");
                    let original_name = self
                        .tool_names
                        .get(call_name)
                        .map_or(call_name, String::as_str)
                        .to_owned();
                    let call_id = next_id();
                    let args = call_obj.get("args").cloned().unwrap_or_else(|| json!({}));
                    self.content.push(RelayBlock::ToolUse {
                        id: call_id.clone(),
                        name: original_name.clone(),
                        input: args.clone(),
                    });
                    if let Some(sig) = part_obj.get("thoughtSignature").and_then(Value::as_str)
                        && let Some(store) = signatures.as_deref_mut()
                    {
                        store.remember(call_id.clone(), sig);
                    }
                    frames.push(SseFrame {
                        event: "content_block_start".to_owned(),
                        data: json!({
                            "type": "content_block_start",
                            "index": self.current_block_index,
                            "content_block": {
                                "type": "tool_use",
                                "id": call_id,
                                "name": original_name,
                                "input": {},
                            },
                        }),
                    });
                    frames.push(SseFrame {
                        event: "content_block_delta".to_owned(),
                        data: json!({
                            "type": "content_block_delta",
                            "index": self.current_block_index,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": args.to_string(),
                            },
                        }),
                    });
                    self.close_active_block(&mut frames);
                }
            }
        }

        if let Some(finish_reason) = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str)
        {
            self.stop_reason = if self.saw_tool_use {
                "tool_use"
            } else if finish_reason == "MAX_TOKENS" {
                "max_tokens"
            } else {
                "end_turn"
            };
            self.close_active_block(&mut frames);
            let usage = self.usage_json();
            frames.push(SseFrame {
                event: "message_delta".to_owned(),
                data: json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": self.stop_reason, "stop_sequence": Value::Null },
                    "usage": usage,
                }),
            });
            frames.push(SseFrame {
                event: "message_stop".to_owned(),
                data: json!({ "type": "message_stop" }),
            });
            self.finished = true;
        }

        AntigravityRelayStep {
            frames,
            done: self.finished,
        }
    }

    /// Emits closing frames if the upstream stream ended without `finishReason`.
    pub fn finish(&mut self) -> AntigravityRelayStep {
        let mut frames = Vec::new();
        if !self.finished {
            self.ensure_started(&mut frames);
            self.close_active_block(&mut frames);
            self.stop_reason = if self.saw_tool_use {
                "tool_use"
            } else {
                "end_turn"
            };
            let usage = self.usage_json();
            frames.push(SseFrame {
                event: "message_delta".to_owned(),
                data: json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": self.stop_reason, "stop_sequence": Value::Null },
                    "usage": usage,
                }),
            });
            frames.push(SseFrame {
                event: "message_stop".to_owned(),
                data: json!({ "type": "message_stop" }),
            });
            self.finished = true;
        }
        AntigravityRelayStep { frames, done: true }
    }

    /// Returns the aggregated Anthropic `Message` object across all chunks seen so far.
    #[must_use]
    pub fn message(&self) -> Value {
        let blocks: Vec<Value> = self
            .content
            .iter()
            .map(|b| match b {
                RelayBlock::Text { text } => json!({ "type": "text", "text": text }),
                RelayBlock::ToolUse { id, name, input } => json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": input,
                }),
            })
            .collect();
        json!({
            "id": self.message_id,
            "type": "message",
            "role": "assistant",
            "model": self.served_model,
            "content": blocks,
            "stop_reason": self.stop_reason,
            "stop_sequence": Value::Null,
            "usage": self.usage_json(),
        })
    }
}
