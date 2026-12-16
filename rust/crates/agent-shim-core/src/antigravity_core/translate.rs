//! Pure Anthropic Messages -> Google Gemini / Cloud Code translator and request builders.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::codex_core::anthropic::{
    AnthropicContentBlock, AnthropicImageSource, AnthropicMessage, AnthropicMessagesRequest,
    AnthropicRole, AnthropicSystem, AnthropicTool, AnthropicToolResultBlock,
    AnthropicToolResultContent,
};
use crate::models::{CLAUDE_TIERS, claude_tier_of, without_context_marker};
use crate::sanitise::is_js_space;
use crate::selection::{Candidate, Capabilities, Evaluated, Mode, select_member};
use crate::sha256::{hex, sha256};

use super::quota::{AntigravityQuotaMap, antigravity_quota_exhaustion, antigravity_quota_pressure};
use super::signatures::{SignatureStore, UNVERIFIED_THOUGHT_SIGNATURE};

/// Valid thinking effort levels for Antigravity providers.
pub const ANTIGRAVITY_EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
pub const ANTIGRAVITY_DEFAULT_MODE: &str = "cloud";
pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "gemini-3.8-flash-high";
pub const ANTIGRAVITY_DEFAULT_EFFORT: &str = "low";
pub const AUTO_ALIAS: &str = "auto";

pub const ANTIGRAVITY_DEFAULT_TIER_MODELS: [(&str, &[&str]); 4] = [
    (
        "fable",
        &[
            "gemini-4-argon-high",
            "claude-opus-5-5-high",
            "gemini-3.8-flash-high",
        ],
    ),
    (
        "opus",
        &[
            "claude-opus-5-5-high",
            "gemini-4-argon-high",
            "gemini-3.8-flash-high",
        ],
    ),
    (
        "sonnet",
        &[
            "claude-sonnet-5-5-medium",
            "gemini-4-argon-medium",
            "gemini-3.8-flash-medium",
        ],
    ),
    (
        "haiku",
        &[
            "gemini-3.8-flash-low",
            "gemini-4-argon-low",
            "claude-sonnet-5-5-low",
        ],
    ),
];

/// Default Cloud Code Private API endpoint.
pub const CCPA_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
/// Default Cloud Code project identifier.
pub const CCPA_DEFAULT_PROJECT_ID: &str = "aicode-consumers";
/// Default Cloud Code User-Agent header.
pub const CCPA_USER_AGENT: &str = "antigravity/cli/1.3.5 (aidev_client; os_type=darwin; arch=arm64; cl=998863838; auth_method=consumer)";

const SECONDS_PER_HOUR: f64 = 3_600.0;
const NEUTRAL_PRESSURE: f64 = 1.0;
const ANTIGRAVITY_TOOL_NAME_LIMIT: usize = 64;
const TOOL_NAME_HASH_CHARS: usize = 8;
const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const NON_TEXT_TOOL_RESULT: &str = "[non-text tool result omitted]";

/// Upstream mode of an Antigravity provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AntigravityMode {
    Cloud,
    Local,
}

impl AntigravityMode {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cloud" => Some(Self::Cloud),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Local => "local",
        }
    }
}

/// Thinking effort level mapped to Gemini thinking budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AntigravityEffort {
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl AntigravityEffort {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    #[must_use]
    pub const fn budget(self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::Low => Some(1024),
            Self::Medium => Some(4096),
            Self::High => Some(8192),
            Self::Xhigh => Some(16384),
            Self::Max => Some(32768),
        }
    }

    #[must_use]
    const fn suffix(self) -> &'static str {
        match self {
            Self::None | Self::Low => "low",
            Self::Medium => "medium",
            Self::High | Self::Xhigh | Self::Max => "high",
        }
    }
}

/// Cloud-mode settings of an Antigravity provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AntigravityCloudConfig {
    pub endpoint: Option<String>,
    pub project_id: Option<String>,
    pub location: Option<String>,
}

/// Local ACP-mode settings of an Antigravity provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AntigravityLocalConfig {
    pub command: Option<Vec<String>>,
    pub socket_path: Option<String>,
}

/// Per-tier ordered candidate lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityTierModels {
    pub fable: Vec<String>,
    pub opus: Vec<String>,
    pub sonnet: Vec<String>,
    pub haiku: Vec<String>,
}

impl AntigravityTierModels {
    #[must_use]
    pub fn for_tier(&self, tier: &str) -> &[String] {
        match tier {
            "fable" => &self.fable,
            "opus" => &self.opus,
            "sonnet" => &self.sonnet,
            "haiku" => &self.haiku,
            _ => &[],
        }
    }
}

/// Resolved Antigravity provider settings with shipped defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAntigravityConfig {
    pub mode: AntigravityMode,
    pub default_model: String,
    pub models: AntigravityTierModels,
    pub aliases: BTreeMap<String, Vec<String>>,
    pub degrade_down_tiers: bool,
    pub effort: AntigravityEffort,
    pub cloud: AntigravityCloudConfig,
    pub local: AntigravityLocalConfig,
}

fn candidates_of(val: &Value) -> Option<Vec<String>> {
    if let Some(s) = val.as_str() {
        return Some(vec![s.to_owned()]);
    }
    let arr = val.as_array()?;
    let items: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    Some(items)
}

fn default_tier(tier: &str) -> Vec<String> {
    ANTIGRAVITY_DEFAULT_TIER_MODELS
        .iter()
        .find(|(k, _)| *k == tier)
        .map(|(_, list)| list.iter().map(|s| (*s).to_owned()).collect())
        .unwrap_or_default()
}

/// Applies shipped defaults to an optional provider `antigravity` block.
#[must_use]
pub fn resolve_antigravity_config(config: Option<&Value>) -> ResolvedAntigravityConfig {
    let obj = config.and_then(Value::as_object);
    let overrides = obj.and_then(|m| m.get("models")).and_then(Value::as_object);

    let mut aliases = BTreeMap::new();
    if let Some(map) = overrides {
        for (key, val) in map {
            if !CLAUDE_TIERS.contains(&key.as_str())
                && let Some(list) = candidates_of(val)
            {
                aliases.insert(key.to_lowercase(), list);
            }
        }
    }

    let tier_model = |tier: &str| -> Vec<String> {
        overrides
            .and_then(|o| o.get(tier))
            .and_then(candidates_of)
            .unwrap_or_else(|| default_tier(tier))
    };

    let fable = tier_model("fable");
    let opus = tier_model("opus");
    let sonnet = tier_model("sonnet");
    let haiku = tier_model("haiku");

    if !aliases.contains_key(AUTO_ALIAS) {
        let mut seen = BTreeSet::new();
        let mut auto_list = Vec::new();
        for model in fable
            .iter()
            .chain(opus.iter())
            .chain(sonnet.iter())
            .chain(haiku.iter())
        {
            if seen.insert(model.clone()) {
                auto_list.push(model.clone());
            }
        }
        aliases.insert(AUTO_ALIAS.to_owned(), auto_list);
    }

    let cloud_obj = obj.and_then(|m| m.get("cloud")).and_then(Value::as_object);
    let local_obj = obj.and_then(|m| m.get("local")).and_then(Value::as_object);
    let opt_str = |m: Option<&Map<String, Value>>, key: &str| {
        m.and_then(|o| o.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };

    ResolvedAntigravityConfig {
        mode: obj
            .and_then(|m| m.get("mode"))
            .and_then(Value::as_str)
            .and_then(AntigravityMode::parse)
            .unwrap_or(AntigravityMode::Cloud),
        default_model: obj
            .and_then(|m| m.get("defaultModel"))
            .and_then(Value::as_str)
            .unwrap_or(ANTIGRAVITY_DEFAULT_MODEL)
            .to_owned(),
        models: AntigravityTierModels {
            fable,
            opus,
            sonnet,
            haiku,
        },
        aliases,
        degrade_down_tiers: obj
            .and_then(|m| m.get("degradeDownTiers"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        effort: obj
            .and_then(|m| m.get("effort"))
            .and_then(Value::as_str)
            .and_then(AntigravityEffort::parse)
            .unwrap_or(AntigravityEffort::Low),
        cloud: AntigravityCloudConfig {
            endpoint: opt_str(cloud_obj, "endpoint"),
            project_id: opt_str(cloud_obj, "projectId"),
            location: opt_str(cloud_obj, "location"),
        },
        local: AntigravityLocalConfig {
            command: local_obj
                .and_then(|o| o.get("command"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                }),
            socket_path: opt_str(local_obj, "socketPath"),
        },
    }
}

fn is_backend_claude_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("claude-") else {
        return false;
    };
    let Some((mid, suffix)) = rest.rsplit_once('-') else {
        return false;
    };
    !mid.is_empty() && matches!(suffix, "low" | "medium" | "high" | "thinking")
}

fn is_backend_model_name(name: &str) -> bool {
    name.starts_with("gemini-")
        || name.starts_with("antigravity-")
        || name.starts_with("gpt-oss-")
        || is_backend_claude_name(name)
}

fn resolve_name(
    requested: &str,
    config: &ResolvedAntigravityConfig,
) -> (Vec<String>, Option<&'static str>) {
    let stripped = without_context_marker(requested);
    let lower = stripped.to_lowercase();
    if let Some(alias) = config.aliases.get(&lower) {
        return (alias.clone(), None);
    }
    if is_backend_model_name(&stripped) {
        return (vec![stripped], None);
    }
    match claude_tier_of(&stripped) {
        None => (vec![config.default_model.clone()], None),
        Some(tier) => (config.models.for_tier(tier).to_vec(), Some(tier)),
    }
}

/// Maps `requested` onto ordered backend candidate model names.
#[must_use]
pub fn map_model(requested: &str, config: &ResolvedAntigravityConfig) -> Vec<String> {
    resolve_name(requested, config).0
}

fn candidate_stages(requested: &str, config: &ResolvedAntigravityConfig) -> Vec<Vec<String>> {
    let (candidates, tier) = resolve_name(requested, config);
    if config.degrade_down_tiers
        && let Some(tier_name) = tier
        && let Some(pos) = CLAUDE_TIERS.iter().position(|&t| t == tier_name)
    {
        return CLAUDE_TIERS[pos..]
            .iter()
            .map(|&t| config.models.for_tier(t).to_vec())
            .collect();
    }
    vec![candidates]
}

fn split_effort_suffix(model: &str) -> Option<(&str, &str)> {
    let (base, suffix) = model.rsplit_once('-')?;
    matches!(suffix, "low" | "medium" | "high").then_some((base, suffix))
}

fn complete_effort_suffix(
    model: &str,
    request: &AnthropicMessagesRequest,
    config: &ResolvedAntigravityConfig,
) -> String {
    if split_effort_suffix(model).is_some() {
        return model.to_owned();
    }
    let level = request
        .output_effort
        .as_deref()
        .and_then(AntigravityEffort::parse)
        .unwrap_or(config.effort);
    let suffixed = format!("{model}-{}", level.suffix());

    let configured = std::iter::once(config.default_model.as_str())
        .chain(config.models.fable.iter().map(String::as_str))
        .chain(config.models.opus.iter().map(String::as_str))
        .chain(config.models.sonnet.iter().map(String::as_str))
        .chain(config.models.haiku.iter().map(String::as_str))
        .chain(config.aliases.values().flatten().map(String::as_str))
        .any(|entry| {
            entry == suffixed || split_effort_suffix(entry).is_some_and(|(base, _)| base == model)
        });
    if configured {
        suffixed
    } else {
        model.to_owned()
    }
}

/// Live quota state supplied when routing Antigravity requests across candidates.
#[derive(Clone, Debug, PartialEq)]
pub struct AntigravityRouting<'a> {
    pub quota: Option<&'a AntigravityQuotaMap>,
    pub now_ms: f64,
    pub previous: Option<&'a str>,
}

fn choose_candidate(candidates: &[String], routing: Option<&AntigravityRouting<'_>>) -> String {
    let Some(first) = candidates.first() else {
        return String::new();
    };
    let Some(rt) = routing else {
        return first.clone();
    };
    if candidates.len() <= 1 {
        return first.clone();
    }
    let evaluated: Vec<Evaluated> = candidates
        .iter()
        .enumerate()
        .map(|(index, model)| {
            let exhaustion = antigravity_quota_exhaustion(rt.quota, Some(model), rt.now_ms);
            #[allow(clippy::cast_precision_loss)]
            let order = index as f64;
            Evaluated {
                candidate: Candidate {
                    reference: model.clone(),
                    order,
                    available: exhaustion.is_none(),
                    remaining_allowance: None,
                    hours_to_reset: exhaustion.as_ref().map(|ex| {
                        #[allow(clippy::cast_precision_loss)]
                        let sec_since_epoch = rt.now_ms / 1_000.0;
                        ((ex.reset_sec as f64) - sec_since_epoch).max(0.0) / SECONDS_PER_HOUR
                    }),
                    pressure: Some(
                        antigravity_quota_pressure(rt.quota, model).unwrap_or(NEUTRAL_PRESSURE),
                    ),
                    feasible: true,
                    latency_ms: None,
                    success_rate: None,
                    price_per_m_tok: None,
                    is_current: rt.previous == Some(model.as_str()),
                },
                capabilities: Capabilities {
                    vision: true,
                    tools: true,
                    thinking: true,
                },
            }
        })
        .collect();
    select_member(Mode::Ordered, &evaluated, None, None)
        .reference
        .unwrap_or_else(|| first.clone())
}

fn choose_across_stages(
    stages: &[Vec<String>],
    routing: Option<&AntigravityRouting<'_>>,
) -> String {
    let Some(own) = stages.first() else {
        return String::new();
    };
    let Some(rt) = routing else {
        return choose_candidate(own, None);
    };
    for (index, stage) in stages.iter().enumerate() {
        let stage_routing = AntigravityRouting {
            quota: rt.quota,
            now_ms: rt.now_ms,
            previous: if index == 0 { rt.previous } else { None },
        };
        let picked = choose_candidate(stage, Some(&stage_routing));
        if !picked.is_empty()
            && antigravity_quota_exhaustion(rt.quota, Some(&picked), rt.now_ms).is_none()
        {
            return picked;
        }
    }
    choose_candidate(own, Some(rt))
}

/// Computes the Gemini thinking budget in tokens, or `None` when effort is `none`.
#[must_use]
pub fn map_effort(
    request: &AnthropicMessagesRequest,
    config: &ResolvedAntigravityConfig,
) -> Option<u32> {
    let level = request
        .output_effort
        .as_deref()
        .and_then(AntigravityEffort::parse)
        .unwrap_or(config.effort);
    level.budget()
}

fn strip_billing_header(text: &str) -> &str {
    if text.starts_with(BILLING_HEADER_PREFIX)
        && let Some(newline) = text.find('\n')
    {
        return &text[newline + 1..];
    }
    text
}

/// Converts top-level Anthropic `system` prompt into Gemini `systemInstruction` JSON.
#[must_use]
pub fn system_to_instruction(system: Option<&AnthropicSystem>) -> Option<Value> {
    let sys = system?;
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
    let combined = strip_billing_header(&joined).trim_matches(is_js_space);
    (!combined.is_empty()).then(|| json!({ "parts": [{ "text": combined }] }))
}

/// Sanitizes and shortens tool names for Gemini (`^[a-zA-Z0-9_]+$`, max 64 units),
/// recording `sanitized -> original` mappings in `names`.
pub fn short_tool_name(name: &str, names: &mut BTreeMap<String, String>) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized == name && name.encode_utf16().count() <= ANTIGRAVITY_TOOL_NAME_LIMIT {
        return name.to_owned();
    }
    let result = if sanitized.encode_utf16().count() <= ANTIGRAVITY_TOOL_NAME_LIMIT {
        sanitized
    } else {
        let digest = hex(&sha256(name.as_bytes()));
        let prefix_len = ANTIGRAVITY_TOOL_NAME_LIMIT - TOOL_NAME_HASH_CHARS - 1;
        let prefix: String = sanitized.chars().take(prefix_len).collect();
        format!("{prefix}_{}", &digest[..TOOL_NAME_HASH_CHARS])
    };
    names.insert(result.clone(), name.to_owned());
    result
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

fn system_reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

fn messages_to_gemini_contents(
    messages: &[AnthropicMessage],
    names: &mut BTreeMap<String, String>,
    signatures: Option<&SignatureStore>,
) -> Vec<Value> {
    let mut contents: Vec<Value> = Vec::new();
    let mut tool_id_to_name: BTreeMap<String, String> = BTreeMap::new();
    let mut pending_role: Option<&'static str> = None;
    let mut pending_parts: Vec<Value> = Vec::new();

    let flush = |role: &mut Option<&'static str>, parts: &mut Vec<Value>, out: &mut Vec<Value>| {
        if let Some(r) = role.take()
            && !parts.is_empty()
        {
            out.push(json!({
                "role": r,
                "parts": std::mem::take(parts),
            }));
        }
        parts.clear();
    };

    for message in messages {
        let default_role = if message.role == AnthropicRole::Assistant {
            "model"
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
                    if pending_role != Some(default_role) {
                        flush(&mut pending_role, &mut pending_parts, &mut contents);
                        pending_role = Some(default_role);
                    }
                    pending_parts.push(json!({ "text": text }));
                }
                AnthropicContentBlock::Image(AnthropicImageSource::Base64 { media_type, data }) => {
                    if pending_role != Some("user") {
                        flush(&mut pending_role, &mut pending_parts, &mut contents);
                        pending_role = Some("user");
                    }
                    pending_parts.push(json!({
                        "inlineData": {
                            "mimeType": media_type,
                            "data": data,
                        }
                    }));
                }
                AnthropicContentBlock::Image(AnthropicImageSource::Url(_))
                | AnthropicContentBlock::Other => {}
                AnthropicContentBlock::ToolUse { id, name, input } => {
                    let sanitized = short_tool_name(name, names);
                    tool_id_to_name.insert(id.clone(), sanitized.clone());
                    let sig = signatures
                        .and_then(|store| store.get(id))
                        .unwrap_or(UNVERIFIED_THOUGHT_SIGNATURE);
                    let args = if input.is_object() {
                        input.clone()
                    } else {
                        json!({})
                    };
                    if pending_role != Some("model") {
                        flush(&mut pending_role, &mut pending_parts, &mut contents);
                        pending_role = Some("model");
                    }
                    pending_parts.push(json!({
                        "functionCall": {
                            "id": id,
                            "name": sanitized,
                            "args": args,
                        },
                        "thoughtSignature": sig,
                    }));
                }
                AnthropicContentBlock::ToolResult {
                    tool_use_id,
                    content,
                } => {
                    let tool_name = tool_id_to_name
                        .get(tool_use_id)
                        .map_or("unknown_tool", String::as_str);
                    if pending_role != Some("user") {
                        flush(&mut pending_role, &mut pending_parts, &mut contents);
                        pending_role = Some("user");
                    }
                    pending_parts.push(json!({
                        "functionResponse": {
                            "id": tool_use_id,
                            "name": tool_name,
                            "response": { "output": flatten_tool_result(content.as_ref()) },
                        }
                    }));
                }
            }
        }
    }
    flush(&mut pending_role, &mut pending_parts, &mut contents);
    contents
}

fn map_tools(
    tools: Option<&[AnthropicTool]>,
    names: &mut BTreeMap<String, String>,
) -> Option<Vec<Value>> {
    let tools = tools.filter(|t| !t.is_empty())?;
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        let mut decl = Map::new();
        decl.insert(
            "name".to_owned(),
            Value::String(short_tool_name(&tool.name, names)),
        );
        if let Some(ref desc) = tool.description {
            decl.insert("description".to_owned(), Value::String(desc.clone()));
        }
        let schema = tool.input_schema.as_ref().map_or_else(
            || json!({ "type": "object", "properties": {} }),
            |s| Value::Object(s.clone()),
        );
        decl.insert("parametersJsonSchema".to_owned(), schema);
        declarations.push(Value::Object(decl));
    }
    Some(vec![json!({ "functionDeclarations": declarations })])
}

/// Translated Antigravity request, resolved backend model name, and reverse tool map.
#[derive(Clone, Debug, PartialEq)]
pub struct TranslatedAntigravityRequest {
    pub model: String,
    pub request: Value,
    pub tool_names: BTreeMap<String, String>,
}

/// Translates an Anthropic Messages request into a Gemini `GenerateContentRequest`.
#[must_use]
pub fn translate_request(
    request: &AnthropicMessagesRequest,
    config: &ResolvedAntigravityConfig,
    routing: Option<&AntigravityRouting<'_>>,
    signatures: Option<&SignatureStore>,
) -> TranslatedAntigravityRequest {
    let mut tool_names = BTreeMap::new();
    let stages: Vec<Vec<String>> = candidate_stages(request.model.as_deref().unwrap_or(""), config)
        .into_iter()
        .map(|stage| {
            stage
                .into_iter()
                .map(|c| complete_effort_suffix(&c, request, config))
                .collect()
        })
        .collect();
    let model = choose_across_stages(&stages, routing);
    let thinking_budget = map_effort(request, config);
    let system_instruction = system_to_instruction(request.system.as_ref());
    let contents = messages_to_gemini_contents(&request.messages, &mut tool_names, signatures);
    let tools = map_tools(request.tools.as_deref(), &mut tool_names);

    let mut req = Map::new();
    req.insert("contents".to_owned(), Value::Array(contents));
    if let Some(sys) = system_instruction {
        req.insert("systemInstruction".to_owned(), sys);
    }
    if let Some(mapped_tools) = tools {
        req.insert("tools".to_owned(), Value::Array(mapped_tools));
    }
    if let Some(budget) = thinking_budget {
        req.insert(
            "generationConfig".to_owned(),
            json!({ "thinkingConfig": { "thinkingBudget": budget } }),
        );
    }

    TranslatedAntigravityRequest {
        model,
        request: Value::Object(req),
        tool_names,
    }
}

/// Whether `endpoint` refers to Google's Cloud Code PA host.
#[must_use]
pub fn is_ccpa_endpoint(endpoint: &str) -> bool {
    endpoint.contains("cloudcode-pa.googleapis.com")
}

fn encode_uri_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0F) as usize]));
        }
    }
    out
}

/// Builds the Cloud Code / Gemini / Vertex AI `streamGenerateContent` URL.
#[must_use]
pub fn build_cloud_url(config: &ResolvedAntigravityConfig, model: &str) -> String {
    if let (Some(project_id), Some(location)) = (
        config.cloud.project_id.as_deref(),
        config.cloud.location.as_deref(),
    ) {
        let base = config
            .cloud
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://{location}-aiplatform.googleapis.com"));
        return format!(
            "{base}/v1/projects/{project_id}/locations/{location}/publishers/google/models/{}:streamGenerateContent?alt=sse",
            encode_uri_component(model)
        );
    }
    let base = config.cloud.endpoint.as_deref().unwrap_or(CCPA_ENDPOINT);
    if is_ccpa_endpoint(base) {
        format!("{base}/v1internal:streamGenerateContent?alt=sse")
    } else {
        format!(
            "{base}/v1beta/models/{}:streamGenerateContent?alt=sse",
            encode_uri_component(model)
        )
    }
}

/// Builds HTTP headers for Google Cloud Code / Gemini / Vertex AI upstream requests.
#[must_use]
pub fn build_cloud_headers(
    token: &str,
    api_key_target: bool,
    endpoint: Option<&str>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    headers.insert("Accept".to_owned(), "text/event-stream".to_owned());
    if api_key_target {
        headers.insert("x-goog-api-key".to_owned(), token.to_owned());
    } else {
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    }
    let base = endpoint.unwrap_or(CCPA_ENDPOINT);
    if is_ccpa_endpoint(base) {
        headers.insert("User-Agent".to_owned(), CCPA_USER_AGENT.to_owned());
    }
    headers
}

/// Formats the CCPA-wrapped or bare Gemini request JSON body.
#[must_use]
pub fn build_cloud_request_body(
    config: &ResolvedAntigravityConfig,
    model: &str,
    request: &Value,
    request_id: &str,
) -> String {
    let base = config.cloud.endpoint.as_deref().unwrap_or(CCPA_ENDPOINT);
    if is_ccpa_endpoint(base) {
        json!({
            "project": config.cloud.project_id.as_deref().unwrap_or(CCPA_DEFAULT_PROJECT_ID),
            "requestId": request_id,
            "request": request,
            "model": model,
            "userAgent": "antigravity",
        })
        .to_string()
    } else {
        request.to_string()
    }
}

/// Unwraps one SSE `data:` line from the Cloud Code / Gemini event stream.
#[must_use]
pub fn parse_cloud_sse_line(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    let json_str = trimmed.strip_prefix("data:")?.trim();
    if json_str.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(json_str).ok()?;
    let obj = parsed.as_object()?;
    if let Some(resp) = obj.get("response").filter(|v| v.is_object()) {
        Some(resp.clone())
    } else {
        Some(parsed)
    }
}
