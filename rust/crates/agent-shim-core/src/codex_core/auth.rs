//! Pure Codex OAuth auth.json parsing/merging, constants, and catalogue credential fingerprints.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::doctor::checks::parse_siwc_file;
use crate::path_join::join_path;
use crate::sha256::{hex, sha256};

use super::translate::CodexLogin;

/// OAuth token endpoint used by `codex login` refreshes.
pub const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// Public Codex OAuth client identifier.
pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Keep-alive idle ceiling (ms) matching `src/codex/agent.ts`.
pub const CODEX_KEEP_ALIVE_CEILING_MS: u64 = 10_000;

/// Access token and optional ChatGPT account identifier sent on upstream requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexCredentials {
    pub access_token: String,
    pub account_id: Option<String>,
}

/// Token endpoint grant response fields used when updating `auth.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexTokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub account_id: Option<String>,
}

fn check_optional_string(
    obj: &Map<String, Value>,
    key: &str,
    min_len: usize,
) -> Result<(), String> {
    if let Some(v) = obj.get(key) {
        let s = v
            .as_str()
            .ok_or_else(|| format!("{key} must be a string"))?;
        if s.len() < min_len {
            return Err(format!("{key} must not be empty"));
        }
    }
    Ok(())
}

/// Parses `~/.codex/auth.json` loosely, preserving unknown fields while validating known ones.
///
/// # Errors
///
/// Returns a token-free error string if `raw` is not valid JSON or violates the auth shape.
pub fn parse_codex_auth_file(raw: &str, auth_path: &str) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| format!("{auth_path} is not valid JSON: run `codex login` again"))?;
    let Some(obj) = parsed.as_object() else {
        return Err(format!(
            "{auth_path} is not a Codex login file: run `codex login` again"
        ));
    };
    if let Some(tokens_val) = obj.get("tokens")
        && !tokens_val.is_null()
    {
        let Some(tokens) = tokens_val.as_object() else {
            return Err(format!(
                "{auth_path} is not a Codex login file: run `codex login` again"
            ));
        };
        for key in ["access_token", "refresh_token", "id_token", "account_id"] {
            if check_optional_string(tokens, key, 0).is_err() {
                return Err(format!(
                    "{auth_path} is not a Codex login file: run `codex login` again"
                ));
            }
        }
    }
    if check_optional_string(obj, "last_refresh", 0).is_err() {
        return Err(format!(
            "{auth_path} is not a Codex login file: run `codex login` again"
        ));
    }
    Ok(parsed)
}

/// Extracts [`CodexCredentials`] from a parsed `auth.json` value when `access_token` is present.
#[must_use]
pub fn credentials_of_auth(auth: &Value) -> Option<CodexCredentials> {
    let tokens = auth.get("tokens")?.as_object()?;
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(CodexCredentials {
        access_token: access_token.to_owned(),
        account_id,
    })
}

/// Extracts `tokens.refresh_token` from a parsed `auth.json` value when non-empty.
#[must_use]
pub fn refresh_token_of_auth(auth: &Value) -> Option<&str> {
    auth.get("tokens")?
        .as_object()?
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Parses an OAuth refresh grant JSON response from OpenAI's token endpoint.
///
/// # Errors
///
/// Returns an error if the JSON does not include a non-empty `access_token`.
pub fn parse_token_grant(value: &Value) -> Result<CodexTokenGrant, String> {
    let Some(obj) = value.as_object() else {
        return Err("the Codex token endpoint answered without an access token".to_owned());
    };
    let access_token = obj
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "the Codex token endpoint answered without an access token".to_owned())?
        .to_owned();
    let opt = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Ok(CodexTokenGrant {
        access_token,
        refresh_token: opt("refresh_token"),
        id_token: opt("id_token"),
        account_id: opt("account_id"),
    })
}

/// Merges a refreshed OAuth grant into the latest `auth.json` object, preserving all other fields.
#[must_use]
pub fn merge_refreshed_tokens(latest: &Value, grant: &CodexTokenGrant, now_iso: &str) -> Value {
    let mut root = latest.as_object().cloned().unwrap_or_default();
    let mut tokens = root
        .get("tokens")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    tokens.insert(
        "access_token".to_owned(),
        Value::String(grant.access_token.clone()),
    );
    if let Some(ref rt) = grant.refresh_token {
        tokens.insert("refresh_token".to_owned(), Value::String(rt.clone()));
    }
    if let Some(ref idt) = grant.id_token {
        tokens.insert("id_token".to_owned(), Value::String(idt.clone()));
    }
    if let Some(ref acct) = grant.account_id {
        tokens.insert("account_id".to_owned(), Value::String(acct.clone()));
    }
    root.insert("tokens".to_owned(), Value::Object(tokens));
    root.insert("last_refresh".to_owned(), Value::String(now_iso.to_owned()));
    Value::Object(root)
}

/// Non-secret catalogue binding stored beside cached Codex model catalogues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueBinding {
    pub fingerprint: String,
    pub source: String,
    pub revision: String,
}

/// Parses a non-secret catalogue binding JSON file, returning `None` if absent or malformed.
#[must_use]
pub fn parse_catalogue_binding(raw: Option<&str>) -> Option<CatalogueBinding> {
    let parsed: Value = serde_json::from_str(raw?).ok()?;
    let obj = parsed.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    let fingerprint = obj
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let source = obj
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let revision = obj
        .get("revision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    Some(CatalogueBinding {
        fingerprint,
        source,
        revision,
    })
}

/// SHA-256 hex digest of `[cli, token, accountId]` matching JS `JSON.stringify([cli, token, accountId])`.
#[must_use]
pub fn catalogue_credential_fingerprint(
    cli: bool,
    token: &str,
    account_id: Option<&str>,
) -> String {
    let payload = json!([cli, token, account_id]);
    hex(&sha256(payload.to_string().as_bytes()))
}

/// Computes the catalogue binding fingerprint for a `~/.codex/auth.json` file.
///
/// # Errors
///
/// Returns `"invalid Codex login file"` when `raw` is present but not valid JSON.
pub fn cli_catalogue_fingerprint(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "invalid Codex login file".to_owned())?;
    let Some(tokens) = value.get("tokens").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(access_token) = tokens.get("access_token").and_then(Value::as_str) else {
        return Ok(None);
    };
    let account_id = tokens.get("account_id").and_then(Value::as_str);
    Ok(Some(catalogue_credential_fingerprint(
        true,
        access_token,
        account_id,
    )))
}

/// Callback reading an optional UTF-8 file tolerantly, propagating structured read faults.
pub type TolerantReadFn<'a> = &'a dyn Fn(&str) -> Result<Option<String>, String>;

/// Computes the fingerprint of the Codex provider's active login using a tolerant reader.
///
/// # Errors
///
/// Propagates file read faults or invalid Codex login / SIWC files.
pub fn saved_catalogue_fingerprint(
    login: CodexLogin,
    chatgpt_sign_in_file: &str,
    env: &BTreeMap<String, String>,
    home: &str,
    read: TolerantReadFn<'_>,
) -> Result<Option<String>, String> {
    if login == CodexLogin::ChatgptSignIn {
        let Some(raw) = read(chatgpt_sign_in_file)? else {
            return Ok(None);
        };
        let siwc = parse_siwc_file(&raw, chatgpt_sign_in_file)?;
        return Ok(siwc
            .grant
            .map(|g| catalogue_credential_fingerprint(false, &g.access_token, None)));
    }
    let codex_home = match env.get("CODEX_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => dir.clone(),
        None => join_path(home, ".codex"),
    };
    let auth_path = join_path(&codex_home, "auth.json");
    cli_catalogue_fingerprint(read(&auth_path)?.as_deref())
}
