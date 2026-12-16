//! Loose Anthropic Messages API request validation shared by Codex and Antigravity translators.

use serde_json::{Map, Value};

/// Text or URL/base64 image source attached inside an Anthropic `image` content block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicImageSource {
    Base64 { media_type: String, data: String },
    Url(String),
}

/// Text element or opaque object inside an Anthropic `tool_result` content array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicToolResultBlock {
    Text(String),
    Other,
}

/// Content carried by a `tool_result` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicToolResultContent {
    Text(String),
    Blocks(Vec<AnthropicToolResultBlock>),
}

/// Known content blocks translated by Codex/Antigravity backends; unknown blocks (`thinking`,
/// `redacted_thinking`, server tool blocks, etc.) validate as `Other` and are skipped downstream.
#[derive(Clone, Debug, PartialEq)]
pub enum AnthropicContentBlock {
    Text(String),
    Image(AnthropicImageSource),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Option<AnthropicToolResultContent>,
    },
    Other,
}

/// Conversation turn role accepted in `MessagesRequest.messages`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnthropicRole {
    User,
    Assistant,
    System,
}

/// One Anthropic conversation turn.
#[derive(Clone, Debug, PartialEq)]
pub struct AnthropicMessage {
    pub role: AnthropicRole,
    pub content: Vec<AnthropicContentBlock>,
}

/// Top-level `system` field on an Anthropic Messages request.
#[derive(Clone, Debug, PartialEq)]
pub enum AnthropicSystem {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

/// One tool declared in `MessagesRequest.tools`.
#[derive(Clone, Debug, PartialEq)]
pub struct AnthropicTool {
    pub name: String,
    pub tool_type: Option<String>,
    pub description: Option<String>,
    pub input_schema: Option<Map<String, Value>>,
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
}

/// Tool choice constraint in `MessagesRequest.tool_choice`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicToolChoice {
    Auto,
    None,
    Any,
    Tool(String),
}

/// Structured output JSON schema configured via `output_config.format`.
#[derive(Clone, Debug, PartialEq)]
pub struct AnthropicOutputFormat {
    pub schema: Map<String, Value>,
}

/// Parsed subset of an Anthropic Messages API request read by translators.
#[derive(Clone, Debug, PartialEq)]
pub struct AnthropicMessagesRequest {
    pub model: Option<String>,
    pub system: Option<AnthropicSystem>,
    pub messages: Vec<AnthropicMessage>,
    pub tools: Option<Vec<AnthropicTool>>,
    pub tool_choice: Option<AnthropicToolChoice>,
    pub stream: Option<bool>,
    pub user_id: Option<String>,
    pub output_effort: Option<String>,
    pub output_format: Option<AnthropicOutputFormat>,
}

fn parse_string_list(value: &Value, field: &str) -> Result<Vec<String>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("{field} entries must be strings"))?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn parse_tool_result_content(value: &Value) -> Result<AnthropicToolResultContent, String> {
    if let Some(text) = value.as_str() {
        return Ok(AnthropicToolResultContent::Text(text.to_owned()));
    }
    let arr = value
        .as_array()
        .ok_or_else(|| "tool_result.content must be a string or array".to_owned())?;
    let mut blocks = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "tool_result content block must be an object".to_owned())?;
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "tool_result content block requires a string type".to_owned())?;
        if kind == "text"
            && let Some(text) = obj.get("text").and_then(Value::as_str)
        {
            blocks.push(AnthropicToolResultBlock::Text(text.to_owned()));
        } else {
            blocks.push(AnthropicToolResultBlock::Other);
        }
    }
    Ok(AnthropicToolResultContent::Blocks(blocks))
}

fn parse_content_block(value: &Value) -> Result<AnthropicContentBlock, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "content block must be an object".to_owned())?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "content block requires a string type".to_owned())?;

    if kind == "text"
        && let Some(text) = obj.get("text").and_then(Value::as_str)
    {
        return Ok(AnthropicContentBlock::Text(text.to_owned()));
    }

    if kind == "image"
        && let Some(source) = obj.get("source").and_then(Value::as_object)
        && let Some(source_type) = source.get("type").and_then(Value::as_str)
    {
        if source_type == "base64"
            && let (Some(media_type), Some(data)) = (
                source
                    .get("media_type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                source.get("data").and_then(Value::as_str),
            )
        {
            return Ok(AnthropicContentBlock::Image(AnthropicImageSource::Base64 {
                media_type: media_type.to_owned(),
                data: data.to_owned(),
            }));
        }
        if source_type == "url"
            && let Some(url) = source
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            return Ok(AnthropicContentBlock::Image(AnthropicImageSource::Url(
                url.to_owned(),
            )));
        }
    }

    if kind == "tool_use"
        && let (Some(id), Some(name), Some(input)) = (
            obj.get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            obj.get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            obj.get("input"),
        )
    {
        return Ok(AnthropicContentBlock::ToolUse {
            id: id.to_owned(),
            name: name.to_owned(),
            input: input.clone(),
        });
    }

    if kind == "tool_result"
        && let Some(tool_use_id) = obj
            .get("tool_use_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        let content = match obj.get("content") {
            None => None,
            Some(v) => Some(parse_tool_result_content(v)?),
        };
        return Ok(AnthropicContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_owned(),
            content,
        });
    }

    Ok(AnthropicContentBlock::Other)
}

fn parse_system(value: &Value) -> Result<AnthropicSystem, String> {
    if let Some(text) = value.as_str() {
        return Ok(AnthropicSystem::Text(text.to_owned()));
    }
    let arr = value
        .as_array()
        .ok_or_else(|| "system must be a string or array of blocks".to_owned())?;
    let mut blocks = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "system block must be an object".to_owned())?;
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "system block requires a string type".to_owned())?;
        if kind == "text"
            && let Some(text) = obj.get("text").and_then(Value::as_str)
        {
            blocks.push(AnthropicContentBlock::Text(text.to_owned()));
        } else {
            blocks.push(AnthropicContentBlock::Other);
        }
    }
    Ok(AnthropicSystem::Blocks(blocks))
}

fn parse_message(value: &Value) -> Result<AnthropicMessage, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "message must be an object".to_owned())?;
    let role = match obj
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| "message.role must be a string".to_owned())?
    {
        "user" => AnthropicRole::User,
        "assistant" => AnthropicRole::Assistant,
        "system" => AnthropicRole::System,
        other => return Err(format!("unsupported message role \"{other}\"")),
    };
    let content_val = obj
        .get("content")
        .ok_or_else(|| "message.content is required".to_owned())?;
    let content = if let Some(text) = content_val.as_str() {
        vec![AnthropicContentBlock::Text(text.to_owned())]
    } else if let Some(arr) = content_val.as_array() {
        let mut blocks = Vec::with_capacity(arr.len());
        for item in arr {
            blocks.push(parse_content_block(item)?);
        }
        blocks
    } else {
        return Err("message.content must be a string or array".to_owned());
    };
    Ok(AnthropicMessage { role, content })
}

fn parse_tool(value: &Value) -> Result<AnthropicTool, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "tool must be an object".to_owned())?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "tool.name must be a non-empty string".to_owned())?
        .to_owned();
    let tool_type = match obj.get("type") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "tool.type must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let description = match obj.get("description") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "tool.description must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let input_schema = match obj.get("input_schema") {
        None => None,
        Some(v) => Some(
            v.as_object()
                .ok_or_else(|| "tool.input_schema must be an object".to_owned())?
                .clone(),
        ),
    };
    let allowed_domains = obj
        .get("allowed_domains")
        .map(|v| parse_string_list(v, "tool.allowed_domains"))
        .transpose()?;
    let blocked_domains = obj
        .get("blocked_domains")
        .map(|v| parse_string_list(v, "tool.blocked_domains"))
        .transpose()?;
    Ok(AnthropicTool {
        name,
        tool_type,
        description,
        input_schema,
        allowed_domains,
        blocked_domains,
    })
}

fn parse_tool_choice(value: &Value) -> Result<AnthropicToolChoice, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "tool_choice must be an object".to_owned())?;
    match obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "tool_choice.type must be a string".to_owned())?
    {
        "auto" => Ok(AnthropicToolChoice::Auto),
        "none" => Ok(AnthropicToolChoice::None),
        "any" => Ok(AnthropicToolChoice::Any),
        "tool" => {
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "tool_choice.name must be a non-empty string".to_owned())?;
            Ok(AnthropicToolChoice::Tool(name.to_owned()))
        }
        other => Err(format!("unsupported tool_choice.type \"{other}\"")),
    }
}

/// Validates and parses an Anthropic `/v1/messages` request loosely on unknown fields.
///
/// # Errors
///
/// Returns an error string when required fields or typed translator inputs are malformed.
pub fn parse_messages_request(value: &Value) -> Result<AnthropicMessagesRequest, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "messages request body must be a JSON object".to_owned())?;
    let model = match obj.get("model") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "model must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let system = obj.get("system").map(parse_system).transpose()?;
    let messages_arr = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "messages must be an array".to_owned())?;
    let mut messages = Vec::with_capacity(messages_arr.len());
    for item in messages_arr {
        messages.push(parse_message(item)?);
    }
    let tools = match obj.get("tools") {
        None => None,
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| "tools must be an array".to_owned())?;
            let mut parsed = Vec::with_capacity(arr.len());
            for item in arr {
                parsed.push(parse_tool(item)?);
            }
            Some(parsed)
        }
    };
    let tool_choice = obj.get("tool_choice").map(parse_tool_choice).transpose()?;
    let stream = match obj.get("stream") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "stream must be a boolean".to_owned())?,
        ),
    };
    let user_id = match obj.get("metadata") {
        None => None,
        Some(v) => {
            let meta = v
                .as_object()
                .ok_or_else(|| "metadata must be an object".to_owned())?;
            match meta.get("user_id") {
                None => None,
                Some(u) => Some(
                    u.as_str()
                        .ok_or_else(|| "metadata.user_id must be a string".to_owned())?
                        .to_owned(),
                ),
            }
        }
    };
    let (output_effort, output_format) = match obj.get("output_config") {
        None => (None, None),
        Some(v) => {
            let cfg = v
                .as_object()
                .ok_or_else(|| "output_config must be an object".to_owned())?;
            let effort = match cfg.get("effort") {
                None => None,
                Some(e) => Some(
                    e.as_str()
                        .ok_or_else(|| "output_config.effort must be a string".to_owned())?
                        .to_owned(),
                ),
            };
            let format = match cfg.get("format") {
                None => None,
                Some(f) => {
                    let fobj = f
                        .as_object()
                        .ok_or_else(|| "output_config.format must be an object".to_owned())?;
                    if fobj.get("type").and_then(Value::as_str) != Some("json_schema") {
                        return Err("output_config.format.type must be \"json_schema\"".to_owned());
                    }
                    let schema = fobj
                        .get("schema")
                        .and_then(Value::as_object)
                        .ok_or_else(|| "output_config.format.schema must be an object".to_owned())?
                        .clone();
                    Some(AnthropicOutputFormat { schema })
                }
            };
            (effort, format)
        }
    };

    Ok(AnthropicMessagesRequest {
        model,
        system,
        messages,
        tools,
        tool_choice,
        stream,
        user_id,
        output_effort,
        output_format,
    })
}

/// Validates a `/v1/messages/count_tokens` body (any plain JSON object matches).
#[must_use]
pub fn is_count_tokens_request(value: &Value) -> bool {
    value.is_object()
}
