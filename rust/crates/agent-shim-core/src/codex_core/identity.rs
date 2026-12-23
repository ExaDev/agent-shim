//! Codex categories, ambient-credential guard, `CODEX_HOME` resolution, and app-server schemas.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::check_report::parse_env_bool;
use crate::path_join::{join_path, resolve_absolute};

/// Codex release whose `codex app-server generate-json-schema` shapes are validated below.
pub const CODEX_APP_SERVER_GENERATED_AGAINST: &str = "0.160.0";

/// Codex environment authentication variables monitored by [`codex_credential_guard`].
pub const CODEX_AMBIENT_CREDENTIALS: [&str; 5] = [
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_FEDERATION_RULE_ID",
];

/// Codex home entry classification map (`src/codex/categories.ts`).
#[must_use]
pub fn codex_categories() -> Value {
    json!({
        "secret": ["auth.json", "auth.json.*", "*.sqlite*", "*.db*", "identity.json", "cap_sid", "credentials*", "secrets*"],
        "runtime": [".git*", ".DS_Store", "log", "logs", "tmp", "cache", "shell_snapshots", "models_cache.json", "version.json", "packages", "bin", "state", "otel"],
        "history": ["sessions", "archived_sessions", "history.jsonl", "session_index.jsonl", "memories"],
        "knowledge": ["AGENTS.md", "AGENTS.override.md", "skills", "rules", "agents", "prompts"],
        "settings": ["config.toml", "*.config.toml"]
    })
}

/// Outcome of checking ambient Codex credentials in `env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexCredentialGuardResult {
    Ok,
    Refused { variable: String, message: String },
}

/// Resolves the canonical `CODEX_HOME` directory (never inheriting another identity's `CODEX_HOME`).
#[must_use]
pub fn canonical_codex_home(env: &BTreeMap<String, String>, home: &str) -> String {
    match env.get("AGENT_SHIM_CODEX_HOME").filter(|v| !v.is_empty()) {
        Some(configured) => resolve_absolute(configured),
        None => resolve_absolute(&join_path(home, ".codex")),
    }
}

/// Checks for ambient Codex credential variables that would override the selected login.
///
/// # Errors
///
/// Returns an error if `AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL` is set to an invalid boolean literal.
pub fn codex_credential_guard(
    env: &BTreeMap<String, String>,
    allow_ambient_credential: bool,
) -> Result<CodexCredentialGuardResult, String> {
    let found = CODEX_AMBIENT_CREDENTIALS
        .iter()
        .find(|&&key| env.get(key).is_some_and(|v| !v.is_empty()));
    let Some(&variable) = found else {
        return Ok(CodexCredentialGuardResult::Ok);
    };
    // The variable is read only when it decides, so a value it cannot hold does not stop an identity that already allows the credential.
    let allowed = allow_ambient_credential
        || parse_env_bool(
            "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL",
            env.get("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL")
                .map(String::as_str),
        )? == Some(true);
    if allowed {
        return Ok(CodexCredentialGuardResult::Ok);
    }
    Ok(CodexCredentialGuardResult::Refused {
        variable: variable.to_owned(),
        message: format!(
            "Ambient Codex credential variable {variable} overrides the selected login. Unset it or explicitly allow ambient credentials with AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL=1 or identity set <name> --allow-ambient-credential."
        ),
    })
}

/// App-server `initialize` answer subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexInitializeResult {
    pub user_agent: String,
}

/// Login behind a Codex home (`account/read` payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexAccount {
    ApiKey,
    Chatgpt {
        email: Option<String>,
        plan_type: String,
    },
    AmazonBedrock {
        uses_codex_managed_credentials: bool,
    },
}

/// Answer to `codex app-server` `account/read`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexAccountRead {
    pub account: Option<CodexAccount>,
    pub requires_openai_auth: bool,
}

/// Single rate-limit window from `account/rateLimits/read`.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexRateLimitWindow {
    pub used_percent: f64,
    pub resets_at: Option<f64>,
    pub window_duration_mins: Option<f64>,
}

/// One metered quota bucket snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexRateLimitSnapshot {
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub plan_type: Option<String>,
    pub primary: Option<CodexRateLimitWindow>,
    pub secondary: Option<CodexRateLimitWindow>,
    pub rate_limit_reached_type: Option<String>,
    pub spend_control_reached: Option<bool>,
}

/// Banked window reset credit.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexRateLimitResetCredit {
    pub id: String,
    pub granted_at: f64,
    pub expires_at: Option<f64>,
    pub reset_type: String,
    pub status: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Answer to `codex app-server` `account/rateLimits/read`.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexRateLimitsRead {
    pub rate_limits: CodexRateLimitSnapshot,
    pub rate_limits_by_limit_id: Option<BTreeMap<String, CodexRateLimitSnapshot>>,
    pub available_reset_credits: Option<f64>,
    pub credits: Vec<CodexRateLimitResetCredit>,
    pub account_id: Option<String>,
    pub ordinary_usage_allowed: Option<bool>,
}

/// Parses `codex app-server` `initialize` result.
///
/// # Errors
///
/// Returns an error if `userAgent` is missing or not a string.
pub fn parse_codex_initialize_result(value: &Value) -> Result<CodexInitializeResult, String> {
    let user_agent = value
        .get("userAgent")
        .and_then(Value::as_str)
        .ok_or_else(|| "initialize response missing string userAgent".to_owned())?;
    Ok(CodexInitializeResult {
        user_agent: user_agent.to_owned(),
    })
}

fn opt_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("{key} must be a string")),
    }
}

fn opt_number(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a number")),
    }
}

fn parse_window(value: &Value) -> Result<CodexRateLimitWindow, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "rate-limit window must be an object".to_owned())?;
    let used_percent = obj
        .get("usedPercent")
        .and_then(Value::as_f64)
        .ok_or_else(|| "rate-limit window missing numeric usedPercent".to_owned())?;
    Ok(CodexRateLimitWindow {
        used_percent,
        resets_at: opt_number(obj, "resetsAt")?,
        window_duration_mins: opt_number(obj, "windowDurationMins")?,
    })
}

fn parse_snapshot(value: &Value) -> Result<CodexRateLimitSnapshot, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "rateLimits snapshot must be an object".to_owned())?;
    let primary = match obj.get("primary") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_window(v)?),
    };
    let secondary = match obj.get("secondary") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_window(v)?),
    };
    let spend_control_reached = match obj.get("spendControlReached") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "spendControlReached must be boolean".to_owned())?,
        ),
    };
    Ok(CodexRateLimitSnapshot {
        limit_id: opt_string(obj, "limitId")?,
        limit_name: opt_string(obj, "limitName")?,
        plan_type: opt_string(obj, "planType")?,
        primary,
        secondary,
        rate_limit_reached_type: opt_string(obj, "rateLimitReachedType")?,
        spend_control_reached,
    })
}

/// Parses `codex app-server` `account/read` result.
///
/// # Errors
///
/// Returns an error if required fields do not match the app-server schema.
pub fn parse_codex_account_read(value: &Value) -> Result<CodexAccountRead, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "account/read response must be an object".to_owned())?;
    let requires_openai_auth = obj
        .get("requiresOpenaiAuth")
        .and_then(Value::as_bool)
        .ok_or_else(|| "account/read missing boolean requiresOpenaiAuth".to_owned())?;
    let account = match obj
        .get("account")
        .ok_or_else(|| "account/read missing account field".to_owned())?
    {
        Value::Null => None,
        val => {
            let acct = val
                .as_object()
                .ok_or_else(|| "account/read.account must be an object or null".to_owned())?;
            let kind = acct
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "account.type must be a string".to_owned())?;
            Some(match kind {
                "apiKey" => CodexAccount::ApiKey,
                "chatgpt" => {
                    let email = opt_string(acct, "email")?;
                    let plan_type = acct
                        .get("planType")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "chatgpt account missing string planType".to_owned())?
                        .to_owned();
                    CodexAccount::Chatgpt { email, plan_type }
                }
                "amazonBedrock" => {
                    let managed = match acct.get("usesCodexManagedCredentials") {
                        None => false,
                        Some(v) => v.as_bool().ok_or_else(|| {
                            "usesCodexManagedCredentials must be boolean".to_owned()
                        })?,
                    };
                    CodexAccount::AmazonBedrock {
                        uses_codex_managed_credentials: managed,
                    }
                }
                other => return Err(format!("unsupported account type \"{other}\"")),
            })
        }
    };
    Ok(CodexAccountRead {
        account,
        requires_openai_auth,
    })
}

/// Parses `codex app-server` `account/rateLimits/read` result.
///
/// # Errors
///
/// Returns an error if required fields do not match the app-server schema.
pub fn parse_codex_rate_limits_read(value: &Value) -> Result<CodexRateLimitsRead, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "account/rateLimits/read response must be an object".to_owned())?;
    let rate_limits = parse_snapshot(
        obj.get("rateLimits")
            .ok_or_else(|| "missing rateLimits snapshot".to_owned())?,
    )?;
    let rate_limits_by_limit_id = match obj.get("rateLimitsByLimitId") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let map = v
                .as_object()
                .ok_or_else(|| "rateLimitsByLimitId must be an object".to_owned())?;
            let mut out = BTreeMap::new();
            for (k, snap) in map {
                out.insert(k.clone(), parse_snapshot(snap)?);
            }
            Some(out)
        }
    };
    let mut available_reset_credits = None;
    let mut credits = Vec::new();
    if let Some(rc_val) = obj.get("rateLimitResetCredits")
        && !rc_val.is_null()
    {
        let rc = rc_val
            .as_object()
            .ok_or_else(|| "rateLimitResetCredits must be an object".to_owned())?;
        available_reset_credits = Some(
            rc.get("availableCount")
                .and_then(Value::as_f64)
                .ok_or_else(|| "rateLimitResetCredits missing availableCount".to_owned())?,
        );
        if let Some(arr) = rc.get("credits").and_then(Value::as_array) {
            for item in arr {
                let cobj = item
                    .as_object()
                    .ok_or_else(|| "credit entry must be an object".to_owned())?;
                credits.push(CodexRateLimitResetCredit {
                    id: cobj
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "credit.id missing".to_owned())?
                        .to_owned(),
                    granted_at: cobj
                        .get("grantedAt")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| "credit.grantedAt missing".to_owned())?,
                    expires_at: opt_number(cobj, "expiresAt")?,
                    reset_type: cobj
                        .get("resetType")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "credit.resetType missing".to_owned())?
                        .to_owned(),
                    status: cobj
                        .get("status")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "credit.status missing".to_owned())?
                        .to_owned(),
                    title: opt_string(cobj, "title")?,
                    description: opt_string(cobj, "description")?,
                });
            }
        }
    }
    let ordinary_usage_allowed = match obj.get("ordinaryUsageAllowed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "ordinaryUsageAllowed must be boolean".to_owned())?,
        ),
    };
    Ok(CodexRateLimitsRead {
        rate_limits,
        rate_limits_by_limit_id,
        available_reset_credits,
        credits,
        account_id: opt_string(obj, "accountId")?,
        ordinary_usage_allowed,
    })
}
