//! Pure protocol codecs for the Claude Code `--input-format stream-json --output-format stream-json`
//! headless transport used in place of `@anthropic-ai/claude-agent-sdk` (`0.3.319`).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// Version of `@anthropic-ai/claude-agent-sdk` whose wire protocol this module matches.
pub const CLAUDE_AGENT_SDK_VERSION: &str = "0.3.319";
/// Default entrypoint value set on the child process environment when unset or empty.
pub const DEFAULT_ENTRYPOINT: &str = "sdk-ts";
/// Session-state environment flag value set by the Agent SDK transport.
pub const READS_SESSION_STATE_VALUE: &str = "1";

/// Extended thinking configuration translated to Claude CLI `--thinking` / `--max-thinking-tokens` flags.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ThinkingMode {
    /// `--thinking=disabled`.
    Disabled,
    /// `--thinking=adaptive`.
    Adaptive,
    /// `--max-thinking-tokens=<n>` when `budget_tokens` is set; otherwise `--thinking=adaptive`.
    Enabled {
        /// Optional maximum token budget for thinking.
        budget_tokens: Option<u64>,
    },
}

impl ThinkingMode {
    /// Parses thinking configuration from JSON (`{ "type": "disabled" | "adaptive" | "enabled", "budgetTokens"?: u64 }`).
    ///
    /// # Errors
    ///
    /// Returns an error if `value` does not match a known thinking variant.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "thinking must be a JSON object".to_owned())?;
        match obj.get("type").and_then(Value::as_str) {
            Some("disabled") => Ok(Self::Disabled),
            Some("adaptive") => Ok(Self::Adaptive),
            Some("enabled") => Ok(Self::Enabled {
                budget_tokens: obj.get("budgetTokens").and_then(Value::as_u64),
            }),
            other => Err(format!("unknown thinking mode: {other:?}")),
        }
    }
}

/// Headless CLI options mirrored verbatim from `ProcessTransport` in Agent SDK `0.3.319`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CliArgsOptions {
    /// Thinking mode override.
    pub thinking: Option<ThinkingMode>,
    /// Turn limit (`--max-turns=<n>`).
    pub max_turns: Option<u64>,
    /// Model identifier (`--model=<m>`).
    pub model: Option<String>,
    /// Session identifier to resume (`--resume=<id>`).
    pub resume: Option<String>,
    /// Allowed tools (`--allowedTools=<csv>` when non-empty).
    pub allowed_tools: Option<Vec<String>>,
    /// Built-in tools (`--tools=<csv>`, emitting `--tools=` for an empty list).
    pub tools: Option<Vec<String>>,
    /// Serialized `{"mcpServers": ...}` JSON passed via `--mcp-config` only when non-empty.
    pub mcp_config_json: Option<String>,
    /// Setting sources (`--setting-sources=<csv>`, emitting `--setting-sources=` for empty list).
    pub setting_sources: Option<Vec<String>>,
    /// Emit `--strict-mcp-config`.
    pub strict_mcp_config: bool,
    /// Permission mode (`--permission-mode=<mode>`).
    pub permission_mode: Option<String>,
    /// When `Some(false)`, emits `--no-session-persistence`.
    pub persist_session: Option<bool>,
}

fn string_vec_field(obj: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{key} must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(
            item.as_str()
                .ok_or_else(|| format!("{key} items must be strings"))?
                .to_owned(),
        );
    }
    Ok(Some(out))
}

impl CliArgsOptions {
    /// Parses CLI argument options from a camelCase JSON object.
    ///
    /// # Errors
    ///
    /// Returns an error if `value` is not an object or contains invalid field types.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "CliArgsOptions must be a JSON object".to_owned())?;
        let thinking = match obj.get("thinking") {
            Some(val) if !val.is_null() => Some(ThinkingMode::from_json(val)?),
            _ => None,
        };
        Ok(Self {
            thinking,
            max_turns: obj.get("maxTurns").and_then(Value::as_u64),
            model: obj.get("model").and_then(Value::as_str).map(str::to_owned),
            resume: obj.get("resume").and_then(Value::as_str).map(str::to_owned),
            allowed_tools: string_vec_field(obj, "allowedTools")?,
            tools: string_vec_field(obj, "tools")?,
            mcp_config_json: obj
                .get("mcpConfigJson")
                .and_then(Value::as_str)
                .map(str::to_owned),
            setting_sources: string_vec_field(obj, "settingSources")?,
            strict_mcp_config: obj
                .get("strictMcpConfig")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            permission_mode: obj
                .get("permissionMode")
                .and_then(Value::as_str)
                .map(str::to_owned),
            persist_session: obj.get("persistSession").and_then(Value::as_bool),
        })
    }
}

fn push_flag_value(args: &mut Vec<String>, flag: &str, value: &str) {
    if value.len() > 1 && value.starts_with('-') {
        args.push(format!("{flag}={value}"));
    } else {
        args.push(flag.to_owned());
        args.push(value.to_owned());
    }
}

/// Builds the exact `claude` CLI argument vector emitted by Agent SDK `0.3.319`.
#[must_use]
pub fn build_cli_args(options: &CliArgsOptions) -> Vec<String> {
    let mut args = vec![
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--verbose".to_owned(),
        "--input-format".to_owned(),
        "stream-json".to_owned(),
    ];

    if let Some(thinking) = &options.thinking {
        match thinking {
            ThinkingMode::Disabled => args.push("--thinking=disabled".to_owned()),
            ThinkingMode::Adaptive => args.push("--thinking=adaptive".to_owned()),
            ThinkingMode::Enabled { budget_tokens } => match budget_tokens {
                Some(tokens) => args.push(format!("--max-thinking-tokens={tokens}")),
                None => args.push("--thinking=adaptive".to_owned()),
            },
        }
    }
    if let Some(max_turns) = options.max_turns
        && max_turns > 0
    {
        args.push(format!("--max-turns={max_turns}"));
    }
    if let Some(model) = options.model.as_deref().filter(|text| !text.is_empty()) {
        args.push(format!("--model={model}"));
    }
    if let Some(resume) = options.resume.as_deref().filter(|text| !text.is_empty()) {
        args.push(format!("--resume={resume}"));
    }
    if let Some(allowed) = &options.allowed_tools
        && !allowed.is_empty()
    {
        args.push(format!("--allowedTools={}", allowed.join(",")));
    }
    if let Some(tools) = &options.tools {
        args.push(format!("--tools={}", tools.join(",")));
    }
    if let Some(mcp_json) = options
        .mcp_config_json
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        push_flag_value(&mut args, "--mcp-config", mcp_json);
    }
    if let Some(sources) = &options.setting_sources {
        args.push(format!("--setting-sources={}", sources.join(",")));
    }
    if options.strict_mcp_config {
        args.push("--strict-mcp-config".to_owned());
    }
    if let Some(mode) = options
        .permission_mode
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        args.push(format!("--permission-mode={mode}"));
    }
    if options.persist_session == Some(false) {
        args.push("--no-session-persistence".to_owned());
    }

    args
}

fn is_truthy_env(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Applies Agent SDK `0.3.319` environment defaults/scrubbing on top of a caller environment map.
#[must_use]
pub fn apply_child_env_defaults(base: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = base.clone();
    if env
        .get("CLAUDE_CODE_ENTRYPOINT")
        .is_none_or(String::is_empty)
    {
        env.insert(
            "CLAUDE_CODE_ENTRYPOINT".to_owned(),
            DEFAULT_ENTRYPOINT.to_owned(),
        );
    }
    env.entry("CLAUDE_AGENT_SDK_VERSION".to_owned())
        .or_insert_with(|| CLAUDE_AGENT_SDK_VERSION.to_owned());
    env.insert(
        "CLAUDE_CODE_SDK_READS_SESSION_STATE".to_owned(),
        READS_SESSION_STATE_VALUE.to_owned(),
    );
    env.remove("NODE_OPTIONS");
    if env
        .get("DEBUG_CLAUDE_AGENT_SDK")
        .is_some_and(|val| is_truthy_env(val))
    {
        env.insert("DEBUG".to_owned(), "1".to_owned());
    } else {
        env.remove("DEBUG");
    }
    env
}

/// Builds the `initialize` control request payload sent first on stdin.
#[must_use]
pub fn encode_initialize_request(request_id: &str, system_prompt: Option<&str>) -> Value {
    json!({
        "request_id": request_id,
        "type": "control_request",
        "request": {
            "subtype": "initialize",
            "systemPrompt": [system_prompt.unwrap_or("")]
        }
    })
}

/// Builds the `get_usage` control request payload sent on stdin.
#[must_use]
pub fn encode_get_usage_request(request_id: &str, skip_behaviors: bool) -> Value {
    let mut inner = Map::new();
    inner.insert("subtype".to_owned(), Value::String("get_usage".to_owned()));
    if skip_behaviors {
        inner.insert("skip_behaviors".to_owned(), Value::Bool(true));
    }
    let mut root = Map::new();
    root.insert(
        "request_id".to_owned(),
        Value::String(request_id.to_owned()),
    );
    root.insert(
        "type".to_owned(),
        Value::String("control_request".to_owned()),
    );
    root.insert("request".to_owned(), Value::Object(inner));
    Value::Object(root)
}

/// Builds the single-turn `user` message frame written on stdin.
#[must_use]
pub fn encode_user_message(text: &str) -> Value {
    json!({
        "type": "user",
        "session_id": "",
        "message": {
            "role": "user",
            "content": [{
                "type": "text",
                "text": text
            }]
        },
        "parent_tool_use_id": null
    })
}

/// Compaction trigger kind inside `system/compact_boundary`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactTrigger {
    /// User-invoked `/compact`.
    Manual,
    /// Automatic context-limit compaction.
    Auto,
}

impl CompactTrigger {
    /// Wire string representation (`"manual"` or `"auto"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

/// Parsed compaction metadata from a `system` / `compact_boundary` frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactBoundary {
    /// Manual vs automatic trigger.
    pub trigger: CompactTrigger,
    /// Token count before compaction.
    pub pre_tokens: u64,
    /// Token count after compaction, when reported.
    pub post_tokens: Option<u64>,
}

/// Parsed terminal `result` frame from stdout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnResult {
    /// Result subtype (`"success"`, `"error_max_turns"`, etc.).
    pub subtype: String,
    /// Whether Claude reported an execution error inside the turn.
    pub is_error: bool,
    /// Final result text, when present.
    pub result: Option<String>,
    /// Diagnostic errors, when present.
    pub errors: Vec<String>,
}

impl TurnResult {
    /// Parses a `TurnResult` from JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if `subtype` or `is_error` is missing or wrong-typed.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "TurnResult must be an object".to_owned())?;
        let subtype = obj
            .get("subtype")
            .and_then(Value::as_str)
            .ok_or_else(|| "TurnResult missing subtype".to_owned())?
            .to_owned();
        let is_error = obj
            .get("is_error")
            .and_then(Value::as_bool)
            .ok_or_else(|| "TurnResult missing is_error".to_owned())?;
        let result = obj.get("result").and_then(Value::as_str).map(str::to_owned);
        let errors = string_vec_field(obj, "errors")?.unwrap_or_default();
        Ok(Self {
            subtype,
            is_error,
            result,
            errors,
        })
    }

    /// Serializes to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "subtype": self.subtype,
            "is_error": self.is_error,
            "result": self.result,
            "errors": self.errors,
        })
    }
}

/// A parsed line from Claude Code's `--output-format stream-json` stdout stream.
#[derive(Clone, Debug, PartialEq)]
pub enum StdoutFrame {
    /// Successful response to a `control_request`.
    ControlSuccess {
        /// Matching request ID.
        request_id: String,
        /// Payload inside `response.response`.
        response: Option<Value>,
    },
    /// Error response to a `control_request`.
    ControlError {
        /// Matching request ID.
        request_id: String,
        /// Error message.
        error: String,
        /// Optional structured error code.
        error_code: Option<String>,
    },
    /// Compaction completion boundary event.
    CompactBoundary(CompactBoundary),
    /// Terminal turn result frame.
    Result(TurnResult),
    /// Any other stream event (`system/init`, `assistant`, `keep_alive`, etc.).
    Other {
        /// Event `type` field.
        frame_type: String,
    },
}

impl StdoutFrame {
    /// Serializes this parsed frame into its tagged JSON shape.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::ControlSuccess {
                request_id,
                response,
            } => json!({
                "kind": "controlSuccess",
                "request_id": request_id,
                "response": response,
            }),
            Self::ControlError {
                request_id,
                error,
                error_code,
            } => json!({
                "kind": "controlError",
                "request_id": request_id,
                "error": error,
                "error_code": error_code,
            }),
            Self::CompactBoundary(boundary) => json!({
                "kind": "compactBoundary",
                "trigger": boundary.trigger.as_str(),
                "pre_tokens": boundary.pre_tokens,
                "post_tokens": boundary.post_tokens,
            }),
            Self::Result(turn) => json!({
                "kind": "result",
                "subtype": turn.subtype,
                "is_error": turn.is_error,
                "result": turn.result,
                "errors": turn.errors,
            }),
            Self::Other { frame_type } => json!({
                "kind": "other",
                "frame_type": frame_type,
            }),
        }
    }
}

/// Parses one JSONL line emitted on stdout by Claude Code under `stream-json`.
///
/// # Errors
///
/// Returns an error if a non-blank line is not valid JSON or violates the expected frame shape.
pub fn parse_stdout_line(line: &str) -> Result<Option<StdoutFrame>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|err| format!("invalid stream-json line: {err}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "stream-json line must be a JSON object".to_owned())?;
    let frame_type = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "stream-json frame missing string type".to_owned())?;

    match frame_type {
        "control_response" => {
            let resp = obj
                .get("response")
                .and_then(Value::as_object)
                .ok_or_else(|| "control_response missing response object".to_owned())?;
            let subtype = resp
                .get("subtype")
                .and_then(Value::as_str)
                .ok_or_else(|| "control_response missing subtype".to_owned())?;
            let request_id = resp
                .get("request_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "control_response missing request_id".to_owned())?
                .to_owned();
            match subtype {
                "success" => Ok(Some(StdoutFrame::ControlSuccess {
                    request_id,
                    response: resp.get("response").cloned(),
                })),
                "error" => {
                    let error = resp
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown control error")
                        .to_owned();
                    let error_code = resp
                        .get("error_code")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    Ok(Some(StdoutFrame::ControlError {
                        request_id,
                        error,
                        error_code,
                    }))
                }
                other => Err(format!("unknown control_response subtype: {other}")),
            }
        }
        "system" => {
            if obj.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                let meta = obj
                    .get("compact_metadata")
                    .and_then(Value::as_object)
                    .ok_or_else(|| "compact_boundary missing compact_metadata".to_owned())?;
                let trigger = match meta.get("trigger").and_then(Value::as_str) {
                    Some("manual") => CompactTrigger::Manual,
                    Some("auto") => CompactTrigger::Auto,
                    other => {
                        return Err(format!("invalid compact trigger: {other:?}"));
                    }
                };
                let pre_tokens = meta
                    .get("pre_tokens")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "compact_metadata missing pre_tokens".to_owned())?;
                let post_tokens = meta.get("post_tokens").and_then(Value::as_u64);
                Ok(Some(StdoutFrame::CompactBoundary(CompactBoundary {
                    trigger,
                    pre_tokens,
                    post_tokens,
                })))
            } else {
                Ok(Some(StdoutFrame::Other {
                    frame_type: frame_type.to_owned(),
                }))
            }
        }
        "result" => Ok(Some(StdoutFrame::Result(TurnResult::from_json(
            &Value::Object(obj.clone()),
        )?))),
        _ => Ok(Some(StdoutFrame::Other {
            frame_type: frame_type.to_owned(),
        })),
    }
}

/// One rate-limit window parsed from `SDKControlGetUsageResponse`.
#[derive(Clone, Debug, PartialEq)]
pub struct GetUsageWindow {
    /// Utilization ratio or percentage reported by Claude Code.
    pub utilization: Option<f64>,
    /// RFC 3339 reset timestamp, when reported.
    pub resets_at: Option<String>,
}

impl GetUsageWindow {
    /// Serializes to camelCase JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "utilization": self.utilization,
            "resetsAt": self.resets_at,
        })
    }
}

/// Extra usage status parsed from `SDKControlGetUsageResponse`.
#[derive(Clone, Debug, PartialEq)]
pub struct GetUsageExtra {
    /// Whether extra usage is enabled.
    pub is_enabled: bool,
    /// Monthly spend cap in minor/major units, when configured.
    pub monthly_limit: Option<f64>,
    /// Credits used so far.
    pub used_credits: Option<f64>,
    /// Extra usage utilization.
    pub utilization: Option<f64>,
    /// Currency code, when present.
    pub currency: Option<String>,
}

impl GetUsageExtra {
    /// Serializes to camelCase JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "isEnabled": self.is_enabled,
            "monthlyLimit": self.monthly_limit,
            "usedCredits": self.used_credits,
            "utilization": self.utilization,
            "currency": self.currency,
        })
    }
}

/// Normalized `get_usage` response extracted from `control_response.response`.
#[derive(Clone, Debug, PartialEq)]
pub struct GetUsageSummary {
    /// 5-hour rolling window, when present.
    pub five_hour: Option<GetUsageWindow>,
    /// 7-day rolling window, when present.
    pub seven_day: Option<GetUsageWindow>,
    /// Extra usage summary, when present.
    pub extra_usage: Option<GetUsageExtra>,
    /// Subscription tier reported alongside usage, when present.
    pub subscription_type: Option<String>,
}

impl GetUsageSummary {
    /// Serializes to camelCase JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "fiveHour": self.five_hour.as_ref().map(GetUsageWindow::to_json),
            "sevenDay": self.seven_day.as_ref().map(GetUsageWindow::to_json),
            "extraUsage": self.extra_usage.as_ref().map(GetUsageExtra::to_json),
            "subscriptionType": self.subscription_type,
        })
    }
}

fn parse_usage_window(value: Option<&Value>) -> Option<GetUsageWindow> {
    let obj = value?.as_object()?;
    Some(GetUsageWindow {
        utilization: obj.get("utilization").and_then(Value::as_f64),
        resets_at: obj
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Extracts `get_usage` rate limits from `control_response.response.response`.
/// Returns `Ok(None)` when `rate_limits_available` is false or `rate_limits` is null/absent.
///
/// # Errors
///
/// Returns an error if `payload` is not an object or lacks `rate_limits_available`.
pub fn extract_get_usage(payload: &Value) -> Result<Option<GetUsageSummary>, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "get_usage response must be a JSON object".to_owned())?;
    let available = obj
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .ok_or_else(|| "get_usage response missing rate_limits_available".to_owned())?;
    let subscription_type = obj
        .get("subscription_type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if !available {
        return Ok(None);
    }
    let Some(limits) = obj.get("rate_limits").and_then(Value::as_object) else {
        return Ok(None);
    };
    let extra_usage = limits
        .get("extra_usage")
        .and_then(Value::as_object)
        .map(|extra| GetUsageExtra {
            is_enabled: extra
                .get("is_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            monthly_limit: extra.get("monthly_limit").and_then(Value::as_f64),
            used_credits: extra.get("used_credits").and_then(Value::as_f64),
            utilization: extra.get("utilization").and_then(Value::as_f64),
            currency: extra
                .get("currency")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    Ok(Some(GetUsageSummary {
        five_hour: parse_usage_window(limits.get("five_hour")),
        seven_day: parse_usage_window(limits.get("seven_day")),
        extra_usage,
        subscription_type,
    }))
}

/// Evaluates a `TurnResult` using the exact error rules in `src/usage/sdkResult.ts`.
///
/// # Errors
///
/// Returns an error when `subtype != "success"` or `is_error == true`.
pub fn evaluate_sdk_result(result: &TurnResult) -> Result<String, String> {
    if result.subtype != "success" {
        return Err(format!("the run ended as {}", result.subtype));
    }
    if result.is_error {
        let detail = result
            .result
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| result.errors.join("; "));
        return Err(format!("the run ended on an error: {detail}"));
    }
    Ok(result.result.clone().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_probe_and_window_and_compact_cli_args() {
        let probe = build_cli_args(&CliArgsOptions {
            tools: Some(vec![]),
            setting_sources: Some(vec![]),
            strict_mcp_config: true,
            permission_mode: Some("dontAsk".to_owned()),
            persist_session: Some(false),
            ..CliArgsOptions::default()
        });
        assert_eq!(
            probe,
            [
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--tools=",
                "--setting-sources=",
                "--strict-mcp-config",
                "--permission-mode=dontAsk",
                "--no-session-persistence",
            ]
        );

        let compact = build_cli_args(&CliArgsOptions {
            thinking: Some(ThinkingMode::Disabled),
            max_turns: Some(1),
            model: Some("haiku".to_owned()),
            resume: Some("sess_1".to_owned()),
            tools: Some(vec![]),
            setting_sources: Some(vec![]),
            strict_mcp_config: true,
            permission_mode: Some("dontAsk".to_owned()),
            persist_session: Some(true),
            ..CliArgsOptions::default()
        });
        assert_eq!(
            compact,
            [
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--thinking=disabled",
                "--max-turns=1",
                "--model=haiku",
                "--resume=sess_1",
                "--tools=",
                "--setting-sources=",
                "--strict-mcp-config",
                "--permission-mode=dontAsk",
            ]
        );
    }

    #[test]
    fn applies_child_env_defaults_and_strips_node_options() {
        let base = BTreeMap::from([
            (
                "NODE_OPTIONS".to_owned(),
                "--max-old-space-size=4096".to_owned(),
            ),
            ("DEBUG".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "/usr/bin".to_owned()),
        ]);
        let env = apply_child_env_defaults(&base);
        assert!(!env.contains_key("NODE_OPTIONS"));
        assert!(!env.contains_key("DEBUG"));
        assert_eq!(
            env.get("CLAUDE_CODE_ENTRYPOINT").map(String::as_str),
            Some("sdk-ts")
        );
        assert_eq!(
            env.get("CLAUDE_AGENT_SDK_VERSION").map(String::as_str),
            Some("0.3.319")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_SDK_READS_SESSION_STATE")
                .map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn parses_control_compact_and_result_frames() {
        let usage_line = r#"{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":0.12,"resets_at":"2026-12-16T15:00:00Z"},"seven_day":{"utilization":0.34,"resets_at":"2026-12-20T00:00:00Z"}},"subscription_type":"max"}}}"#;
        let frame = parse_stdout_line(usage_line)
            .expect("valid line")
            .expect("some frame");
        let StdoutFrame::ControlSuccess {
            request_id,
            response,
        } = frame
        else {
            panic!("expected ControlSuccess");
        };
        assert_eq!(request_id, "req_1");
        let summary = extract_get_usage(&response.expect("payload"))
            .expect("valid usage")
            .expect("available");
        assert_eq!(summary.subscription_type.as_deref(), Some("max"));
        assert_eq!(summary.five_hour.expect("5h").utilization, Some(0.12));

        let compact_line = r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":42000,"post_tokens":11000}}"#;
        let compact = parse_stdout_line(compact_line).expect("ok").expect("frame");
        assert_eq!(
            compact,
            StdoutFrame::CompactBoundary(CompactBoundary {
                trigger: CompactTrigger::Manual,
                pre_tokens: 42000,
                post_tokens: Some(11000),
            })
        );

        let err_turn = TurnResult {
            subtype: "success".to_owned(),
            is_error: true,
            result: Some("rate limited".to_owned()),
            errors: vec![],
        };
        assert_eq!(
            evaluate_sdk_result(&err_turn),
            Err("the run ended on an error: rate limited".to_owned())
        );
    }
}
