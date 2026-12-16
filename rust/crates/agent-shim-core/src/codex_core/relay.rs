//! Codex Responses API SSE event -> Anthropic SSE frame + message aggregator state machine.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::events::{CodexEvent, ResponsesUsage};

const STREAM_ERROR: &str = "codex backend stream error";

/// One Anthropic SSE frame ready to serialize onto the HTTP response stream.
#[derive(Clone, Debug, PartialEq)]
pub struct SseFrame {
    pub event: String,
    pub data: Value,
}

/// Serializes an [`SseFrame`] in standard SSE wire syntax.
#[must_use]
pub fn render_sse_frame(frame: &SseFrame) -> String {
    format!("event: {}\ndata: {}\n\n", frame.event, frame.data)
}

#[derive(Clone, Debug)]
enum AggregatedBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
}

#[derive(Clone, Debug)]
struct SearchRecord {
    id: String,
    urls: Vec<String>,
}

/// Completion outcome returned when `response.completed` arrives.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexCompleted {
    pub message: Value,
    pub usage: Option<ResponsesUsage>,
}

/// Error outcome returned on `response.failed` or `error` events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexRelayFailed {
    pub message: String,
    pub code: Option<String>,
}

/// Result of pushing one [`CodexEvent`] into [`CodexRelay`].
#[derive(Clone, Debug, PartialEq)]
pub struct CodexRelayStep {
    pub frames: Vec<SseFrame>,
    pub completed: Option<CodexCompleted>,
    pub failed: Option<CodexRelayFailed>,
}

fn anthropic_usage(usage: Option<ResponsesUsage>) -> Value {
    let Some(u) = usage else {
        return json!({
            "input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 0,
        });
    };
    let uncached = u
        .input_tokens
        .saturating_sub(u.cached_tokens)
        .saturating_sub(u.cache_write_tokens);
    json!({
        "input_tokens": uncached,
        "cache_creation_input_tokens": u.cache_write_tokens,
        "cache_read_input_tokens": u.cached_tokens,
        "output_tokens": u.output_tokens,
    })
}

fn parse_tool_arguments(raw: &str) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

fn wire_block(block: &AggregatedBlock) -> Value {
    match block {
        AggregatedBlock::Text { .. } => json!({ "type": "text", "text": "" }),
        AggregatedBlock::ToolUse { id, name, .. } => json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": {},
        }),
    }
}

fn final_block(block: &AggregatedBlock) -> Value {
    match block {
        AggregatedBlock::Text { text } => json!({ "type": "text", "text": text }),
        AggregatedBlock::ToolUse { id, name, json } => json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": parse_tool_arguments(json),
        }),
    }
}

/// Pure response relay translating Codex Responses events into Anthropic SSE frames.
#[derive(Clone, Debug)]
pub struct CodexRelay {
    requested_model: String,
    tool_names: BTreeMap<String, String>,
    block_by_output: BTreeMap<usize, usize>,
    blocks: Vec<AggregatedBlock>,
    searches: Vec<SearchRecord>,
    titles: BTreeMap<String, String>,
    message_id: Option<String>,
    saw_tool_use: bool,
}

impl CodexRelay {
    #[must_use]
    pub fn new(requested_model: String, tool_names: BTreeMap<String, String>) -> Self {
        Self {
            requested_model,
            tool_names,
            block_by_output: BTreeMap::new(),
            blocks: Vec::new(),
            searches: Vec::new(),
            titles: BTreeMap::new(),
            message_id: None,
            saw_tool_use: false,
        }
    }

    /// Consumes one [`CodexEvent`] and returns Anthropic SSE frames plus optional terminal outcome.
    pub fn push(
        &mut self,
        event: &CodexEvent,
        fallback_id: &mut dyn FnMut() -> String,
    ) -> CodexRelayStep {
        match event {
            CodexEvent::ResponseCreated { response_id } => {
                let id = response_id.clone().unwrap_or_else(fallback_id);
                self.message_id = Some(id.clone());
                CodexRelayStep {
                    frames: vec![SseFrame {
                        event: "message_start".to_owned(),
                        data: json!({
                            "type": "message_start",
                            "message": {
                                "id": id,
                                "type": "message",
                                "role": "assistant",
                                "model": self.requested_model,
                                "content": [],
                                "stop_reason": Value::Null,
                                "stop_sequence": Value::Null,
                                "usage": { "input_tokens": 0, "output_tokens": 0 },
                            },
                        }),
                    }],
                    completed: None,
                    failed: None,
                }
            }
            CodexEvent::OutputItemAdded {
                output_index,
                item_type,
                id,
                call_id,
                name,
            } => {
                let opened = if item_type == "message" {
                    AggregatedBlock::Text {
                        text: String::new(),
                    }
                } else if item_type == "function_call" {
                    self.saw_tool_use = true;
                    let short_name = name.as_deref().unwrap_or("");
                    let resolved_name = self
                        .tool_names
                        .get(short_name)
                        .map_or(short_name, String::as_str)
                        .to_owned();
                    let call_id_val = call_id
                        .clone()
                        .or_else(|| id.clone())
                        .unwrap_or_else(fallback_id);
                    AggregatedBlock::ToolUse {
                        id: call_id_val,
                        name: resolved_name,
                        json: String::new(),
                    }
                } else {
                    return CodexRelayStep {
                        frames: Vec::new(),
                        completed: None,
                        failed: None,
                    };
                };
                let index = self.blocks.len();
                let wire = wire_block(&opened);
                self.blocks.push(opened);
                self.block_by_output.insert(*output_index, index);
                CodexRelayStep {
                    frames: vec![SseFrame {
                        event: "content_block_start".to_owned(),
                        data: json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": wire,
                        }),
                    }],
                    completed: None,
                    failed: None,
                }
            }
            CodexEvent::OutputTextDelta {
                output_index,
                delta,
            } => {
                let Some(&index) = self.block_by_output.get(output_index) else {
                    return CodexRelayStep {
                        frames: Vec::new(),
                        completed: None,
                        failed: None,
                    };
                };
                let Some(AggregatedBlock::Text { text }) = self.blocks.get_mut(index) else {
                    return CodexRelayStep {
                        frames: Vec::new(),
                        completed: None,
                        failed: None,
                    };
                };
                text.push_str(delta);
                CodexRelayStep {
                    frames: vec![SseFrame {
                        event: "content_block_delta".to_owned(),
                        data: json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "text_delta", "text": delta },
                        }),
                    }],
                    completed: None,
                    failed: None,
                }
            }
            CodexEvent::FunctionArgumentsDelta {
                output_index,
                delta,
            } => {
                let Some(&index) = self.block_by_output.get(output_index) else {
                    return CodexRelayStep {
                        frames: Vec::new(),
                        completed: None,
                        failed: None,
                    };
                };
                let Some(AggregatedBlock::ToolUse { json, .. }) = self.blocks.get_mut(index) else {
                    return CodexRelayStep {
                        frames: Vec::new(),
                        completed: None,
                        failed: None,
                    };
                };
                json.push_str(delta);
                CodexRelayStep {
                    frames: vec![SseFrame {
                        event: "content_block_delta".to_owned(),
                        data: json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "input_json_delta", "partial_json": delta },
                        }),
                    }],
                    completed: None,
                    failed: None,
                }
            }
            CodexEvent::OutputItemDone {
                output_index,
                item_type,
                item_id,
                source_urls,
                annotations,
            } => {
                if item_type.as_deref() == Some("web_search_call")
                    && let Some(id) = item_id
                {
                    self.searches.push(SearchRecord {
                        id: id.clone(),
                        urls: source_urls.clone(),
                    });
                }
                for ann in annotations {
                    if let (Some(url), Some(title)) = (&ann.url, &ann.title) {
                        self.titles.insert(url.clone(), title.clone());
                    }
                }
                let frames =
                    self.block_by_output
                        .get(output_index)
                        .map_or_else(Vec::new, |&index| {
                            vec![SseFrame {
                                event: "content_block_stop".to_owned(),
                                data: json!({ "type": "content_block_stop", "index": index }),
                            }]
                        });
                CodexRelayStep {
                    frames,
                    completed: None,
                    failed: None,
                }
            }
            CodexEvent::ResponseCompleted {
                response_id,
                status,
                usage,
            } => {
                let stop_reason = if self.saw_tool_use {
                    "tool_use"
                } else if status.as_deref() == Some("incomplete") {
                    "max_tokens"
                } else {
                    "end_turn"
                };
                let converted = anthropic_usage(*usage);
                let mut content: Vec<Value> = self.blocks.iter().map(final_block).collect();
                for search in &self.searches {
                    let results: Vec<Value> = search
                        .urls
                        .iter()
                        .map(|url| {
                            let title = self.titles.get(url).map_or(url.as_str(), String::as_str);
                            json!({
                                "type": "web_search_result",
                                "url": url,
                                "title": title,
                            })
                        })
                        .collect();
                    content.push(json!({
                        "type": "web_search_tool_result",
                        "tool_use_id": search.id,
                        "content": results,
                    }));
                }

                let mut frames = Vec::new();
                for offset in 0..self.searches.len() {
                    let index = self.blocks.len() + offset;
                    let content_block = content[index].clone();
                    frames.push(SseFrame {
                        event: "content_block_start".to_owned(),
                        data: json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": content_block,
                        }),
                    });
                    frames.push(SseFrame {
                        event: "content_block_stop".to_owned(),
                        data: json!({
                            "type": "content_block_stop",
                            "index": index,
                        }),
                    });
                }
                frames.push(SseFrame {
                    event: "message_delta".to_owned(),
                    data: json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                        "usage": converted,
                    }),
                });
                frames.push(SseFrame {
                    event: "message_stop".to_owned(),
                    data: json!({ "type": "message_stop" }),
                });

                let msg_id = response_id
                    .clone()
                    .or_else(|| self.message_id.clone())
                    .unwrap_or_else(fallback_id);
                let final_content = if content.is_empty() {
                    vec![json!({ "type": "text", "text": "" })]
                } else {
                    content
                };
                let message = json!({
                    "id": msg_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.requested_model,
                    "content": final_content,
                    "stop_reason": stop_reason,
                    "stop_sequence": Value::Null,
                    "usage": converted,
                });

                CodexRelayStep {
                    frames,
                    completed: Some(CodexCompleted {
                        message,
                        usage: *usage,
                    }),
                    failed: None,
                }
            }
            CodexEvent::ResponseFailed { message, code }
            | CodexEvent::StreamError { message, code } => CodexRelayStep {
                frames: Vec::new(),
                completed: None,
                failed: Some(CodexRelayFailed {
                    message: message.clone().unwrap_or_else(|| STREAM_ERROR.to_owned()),
                    code: code.clone(),
                }),
            },
        }
    }
}
