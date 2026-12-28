//! Pure Anthropic Messages -> OpenAI Codex Responses API request translator.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::models::claude_tier_of;
use crate::sanitise::is_js_space;
use crate::sha256::{hex, sha256};

use super::anthropic::{
    AnthropicContentBlock, AnthropicImageSource, AnthropicMessage, AnthropicMessagesRequest,
    AnthropicRole, AnthropicSystem, AnthropicTool, AnthropicToolChoice, AnthropicToolResultBlock,
    AnthropicToolResultContent,
};

/// Accepted reasoning effort values on a Codex provider.
pub const CODEX_EFFORTS: [&str; 4] = ["none", "low", "medium", "high"];
pub const CODEX_DEFAULT_LOGIN: &str = "codex-cli";
pub const CODEX_DEFAULT_MODEL: &str = "gpt-5.6-sol";
pub const CODEX_DEFAULT_EFFORT: &str = "low";

pub const CODEX_DEFAULT_TIER_MODELS: [(&str, &str); 4] = [
    ("fable", "gpt-5.6-sol"),
    ("opus", "gpt-5.6-sol"),
    ("sonnet", "gpt-5.6-terra"),
    ("haiku", "gpt-5.6-luna"),
];

/// Tool name length limit enforced by the OpenAI Responses API.
pub const CODEX_TOOL_NAME_LIMIT: usize = 64;
const TOOL_NAME_HASH_CHARS: usize = 8;

/// Placeholder for non-text content inside `tool_result`.
pub const NON_TEXT_TOOL_RESULT: &str = "[non-text tool result omitted]";

const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const WEB_SEARCH_TOOL_TYPE: &str = "web_search_20250305";

/// Reasoning effort accepted by the Codex backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexEffort {
    None,
    Low,
    Medium,
    High,
}

impl CodexEffort {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Configured Codex login source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexLogin {
    CodexCli,
    ChatgptSignIn,
}

impl CodexLogin {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "codex-cli" => Some(Self::CodexCli),
            "chatgpt-sign-in" => Some(Self::ChatgptSignIn),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodexCli => "codex-cli",
            Self::ChatgptSignIn => "chatgpt-sign-in",
        }
    }
}

/// Per-tier Codex backend model mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexTierModels {
    pub fable: String,
    pub opus: String,
    pub sonnet: String,
    pub haiku: String,
}

impl CodexTierModels {
    #[must_use]
    pub fn for_tier(&self, tier: &str) -> Option<&str> {
        match tier {
            "fable" => Some(&self.fable),
            "opus" => Some(&self.opus),
            "sonnet" => Some(&self.sonnet),
            "haiku" => Some(&self.haiku),
            _ => None,
        }
    }
}

/// Resolved Codex translation configuration with defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCodexConfig {
    pub default_model: String,
    pub models: CodexTierModels,
    pub effort: CodexEffort,
    pub login: CodexLogin,
}

/// Applies shipped defaults to an optional provider `codex` block.
#[must_use]
pub fn resolve_codex_config(config: Option<&Value>) -> ResolvedCodexConfig {
    let obj = config.and_then(Value::as_object);
    let overrides = obj.and_then(|m| m.get("models")).and_then(Value::as_object);
    let tier_or = |tier: &str, default_val: &str| {
        overrides
            .and_then(|o| o.get(tier))
            .and_then(Value::as_str)
            .unwrap_or(default_val)
            .to_owned()
    };
    ResolvedCodexConfig {
        default_model: obj
            .and_then(|m| m.get("defaultModel"))
            .and_then(Value::as_str)
            .unwrap_or(CODEX_DEFAULT_MODEL)
            .to_owned(),
        models: CodexTierModels {
            fable: tier_or("fable", CODEX_DEFAULT_TIER_MODELS[0].1),
            opus: tier_or("opus", CODEX_DEFAULT_TIER_MODELS[1].1),
            sonnet: tier_or("sonnet", CODEX_DEFAULT_TIER_MODELS[2].1),
            haiku: tier_or("haiku", CODEX_DEFAULT_TIER_MODELS[3].1),
        },
        effort: obj
            .and_then(|m| m.get("effort"))
            .and_then(Value::as_str)
            .and_then(CodexEffort::parse)
            .unwrap_or(CodexEffort::Low),
        login: obj
            .and_then(|m| m.get("login"))
            .and_then(Value::as_str)
            .and_then(CodexLogin::parse)
            .unwrap_or(CodexLogin::CodexCli),
    }
}

/// Maps a requested Claude model onto a Codex backend model.
#[must_use]
pub fn map_model(requested: &str, config: &ResolvedCodexConfig) -> String {
    if requested.starts_with("gpt-") {
        return requested.to_owned();
    }
    match claude_tier_of(requested).and_then(|tier| config.models.for_tier(tier)) {
        Some(model) => model.to_owned(),
        None => config.default_model.clone(),
    }
}

/// Picks the reasoning effort for a request (request `low|medium|high` else provider default).
#[must_use]
pub fn map_effort(request: &AnthropicMessagesRequest, config: &ResolvedCodexConfig) -> CodexEffort {
    match request.output_effort.as_deref() {
        Some("low") => CodexEffort::Low,
        Some("medium") => CodexEffort::Medium,
        Some("high") => CodexEffort::High,
        _ => config.effort,
    }
}

fn strip_billing_header(text: &str) -> &str {
    if text.starts_with(BILLING_HEADER_PREFIX)
        && let Some(newline) = text.find('\n')
    {
        return &text[newline + 1..];
    }
    text
}

fn system_to_instructions(system: Option<&AnthropicSystem>) -> String {
    let Some(sys) = system else {
        return String::new();
    };
    let joined = match sys {
        AnthropicSystem::Text(s) => s.clone(),
        AnthropicSystem::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                AnthropicContentBlock::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    strip_billing_header(&joined).to_owned()
}

/// Shortens tool names exceeding `CODEX_TOOL_NAME_LIMIT` to a prefix + SHA-256 hash suffix,
/// recording `shortened -> original` in `names`.
pub fn short_tool_name(name: &str, names: &mut BTreeMap<String, String>) -> String {
    if name.encode_utf16().count() <= CODEX_TOOL_NAME_LIMIT {
        return name.to_owned();
    }
    let digest = hex(&sha256(name.as_bytes()));
    let prefix_len = CODEX_TOOL_NAME_LIMIT - TOOL_NAME_HASH_CHARS - 1;
    let prefix: String = name.chars().take(prefix_len).collect();
    let shortened = format!("{prefix}_{}", &digest[..TOOL_NAME_HASH_CHARS]);
    names.insert(shortened.clone(), name.to_owned());
    shortened
}

/// Wraps a folded mid-conversation system turn in `<system-reminder>` tags.
#[must_use]
pub fn system_reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

fn flatten_tool_result(content: Option<&AnthropicToolResultContent>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        AnthropicToolResultContent::Text(s) => s.clone(),
        AnthropicToolResultContent::Blocks(blocks) => blocks
            .iter()
            .map(|b| match b {
                AnthropicToolResultBlock::Text(t) => t.as_str(),
                AnthropicToolResultBlock::Other => NON_TEXT_TOOL_RESULT,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn messages_to_input(
    messages: &[AnthropicMessage],
    names: &mut BTreeMap<String, String>,
) -> Vec<Value> {
    let mut input: Vec<Value> = Vec::new();
    let mut pending_role: Option<&'static str> = None;
    let mut pending_parts: Vec<Value> = Vec::new();

    let flush = |role: &mut Option<&'static str>, parts: &mut Vec<Value>, out: &mut Vec<Value>| {
        if let Some(r) = role.take()
            && !parts.is_empty()
        {
            out.push(json!({
                "type": "message",
                "role": r,
                "content": std::mem::take(parts),
            }));
        }
        parts.clear();
    };

    for message in messages {
        let role = if message.role == AnthropicRole::Assistant {
            "assistant"
        } else {
            "user"
        };
        let is_system = message.role == AnthropicRole::System;
        for block in &message.content {
            match block {
                AnthropicContentBlock::Text(raw_text) => {
                    let text = if is_system {
                        system_reminder(raw_text)
                    } else {
                        raw_text.clone()
                    };
                    if text.trim_matches(is_js_space).is_empty() {
                        continue;
                    }
                    if pending_role != Some(role) {
                        flush(&mut pending_role, &mut pending_parts, &mut input);
                        pending_role = Some(role);
                    }
                    let part_type = if role == "assistant" {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    pending_parts.push(json!({ "type": part_type, "text": text }));
                }
                AnthropicContentBlock::Image(source) => {
                    if pending_role != Some(role) {
                        flush(&mut pending_role, &mut pending_parts, &mut input);
                        pending_role = Some(role);
                    }
                    let image_url = match source {
                        AnthropicImageSource::Base64 { media_type, data } => {
                            format!("data:{media_type};base64,{data}")
                        }
                        AnthropicImageSource::Url(url) => url.clone(),
                    };
                    pending_parts.push(json!({ "type": "input_image", "image_url": image_url }));
                }
                AnthropicContentBlock::ToolUse {
                    id,
                    name,
                    input: arg,
                } => {
                    flush(&mut pending_role, &mut pending_parts, &mut input);
                    let arguments = if arg.is_null() {
                        "{}".to_owned()
                    } else {
                        arg.to_string()
                    };
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": short_tool_name(name, names),
                        "arguments": arguments,
                    }));
                }
                AnthropicContentBlock::ToolResult {
                    tool_use_id,
                    content,
                } => {
                    flush(&mut pending_role, &mut pending_parts, &mut input);
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": tool_use_id,
                        "output": flatten_tool_result(content.as_ref()),
                    }));
                }
                AnthropicContentBlock::Other => {}
            }
        }
    }
    flush(&mut pending_role, &mut pending_parts, &mut input);
    input
}

fn map_tools(
    tools: Option<&[AnthropicTool]>,
    names: &mut BTreeMap<String, String>,
) -> Option<Vec<Value>> {
    let tools = tools.filter(|t| !t.is_empty())?;
    let mut mapped = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool.tool_type.as_deref() == Some(WEB_SEARCH_TOOL_TYPE) {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), json!("web_search"));
            if tool.allowed_domains.is_some() || tool.blocked_domains.is_some() {
                let mut filters = Map::new();
                if let Some(ref allowed) = tool.allowed_domains {
                    filters.insert("allowed_domains".to_owned(), json!(allowed));
                }
                if let Some(ref blocked) = tool.blocked_domains {
                    filters.insert("blocked_domains".to_owned(), json!(blocked));
                }
                obj.insert("filters".to_owned(), Value::Object(filters));
            }
            mapped.push(Value::Object(obj));
        } else {
            let params = tool.input_schema.as_ref().map_or_else(
                || json!({ "type": "object", "properties": {} }),
                |s| Value::Object(s.clone()),
            );
            mapped.push(json!({
                "type": "function",
                "name": short_tool_name(&tool.name, names),
                "description": tool.description.as_deref().unwrap_or(""),
                "parameters": params,
                "strict": false,
            }));
        }
    }
    Some(mapped)
}

fn map_tool_choice(
    choice: Option<&AnthropicToolChoice>,
    names: &mut BTreeMap<String, String>,
) -> Option<Value> {
    let choice = choice?;
    Some(match choice {
        AnthropicToolChoice::Auto => json!("auto"),
        AnthropicToolChoice::None => json!("none"),
        AnthropicToolChoice::Any => json!("required"),
        AnthropicToolChoice::Tool(name) => json!({
            "type": "function",
            "name": short_tool_name(name, names),
        }),
    })
}

/// Translated Codex Responses request plus shortened->original tool name map.
#[derive(Clone, Debug, PartialEq)]
pub struct TranslatedCodexRequest {
    pub request: Value,
    pub tool_names: BTreeMap<String, String>,
}

/// Translates an Anthropic Messages request into a Codex Responses request.
#[must_use]
pub fn translate_request(
    body: &AnthropicMessagesRequest,
    config: &ResolvedCodexConfig,
) -> TranslatedCodexRequest {
    let mut names = BTreeMap::new();
    let effort = map_effort(body, config);
    let tools = map_tools(body.tools.as_deref(), &mut names);
    let web_search = body.tools.as_ref().is_some_and(|list| {
        list.iter()
            .any(|t| t.tool_type.as_deref() == Some(WEB_SEARCH_TOOL_TYPE))
    });
    let tool_choice = if web_search
        && matches!(&body.tool_choice, Some(AnthropicToolChoice::Tool(n)) if n == "web_search")
    {
        Some(json!({
            "type": "allowed_tools",
            "mode": "required",
            "tools": [{ "type": "web_search" }],
        }))
    } else {
        map_tool_choice(body.tool_choice.as_ref(), &mut names)
    };

    let mut text_obj = Map::new();
    text_obj.insert("verbosity".to_owned(), json!("medium"));
    if let Some(ref fmt) = body.output_format {
        text_obj.insert(
            "format".to_owned(),
            json!({
                "type": "json_schema",
                "name": "response",
                "schema": Value::Object(fmt.schema.clone()),
                "strict": false,
            }),
        );
    }

    let mut req = Map::new();
    req.insert(
        "model".to_owned(),
        json!(map_model(body.model.as_deref().unwrap_or(""), config)),
    );
    req.insert(
        "instructions".to_owned(),
        json!(system_to_instructions(body.system.as_ref())),
    );
    req.insert(
        "input".to_owned(),
        Value::Array(messages_to_input(&body.messages, &mut names)),
    );
    req.insert("stream".to_owned(), Value::Bool(true));
    req.insert("store".to_owned(), Value::Bool(false));
    req.insert("text".to_owned(), Value::Object(text_obj));

    if effort != CodexEffort::None {
        req.insert(
            "reasoning".to_owned(),
            json!({ "effort": effort.as_str(), "summary": "auto" }),
        );
    }
    if let Some(ref user_id) = body.user_id {
        req.insert("prompt_cache_key".to_owned(), json!(user_id));
    }
    if let Some(mapped_tools) = tools {
        req.insert("tools".to_owned(), Value::Array(mapped_tools));
    }
    if let Some(tc) = tool_choice {
        req.insert("tool_choice".to_owned(), tc);
    }
    if web_search {
        req.insert(
            "include".to_owned(),
            json!(["web_search_call.action.sources"]),
        );
    }

    TranslatedCodexRequest {
        request: Value::Object(req),
        tool_names: names,
    }
}
