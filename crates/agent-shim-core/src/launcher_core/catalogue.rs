//! Provider model catalogue parsing, filtering, URL derivation, caching digests,
//! safe logged-text quoting, and step timeout bounds.

use std::collections::BTreeSet;
use std::fmt;

use globset::{GlobBuilder, GlobMatcher};
use serde_json::{Map, Value, json};

use crate::canonical_json::canonical_json;
use crate::check_report::display_base_url;
use crate::credentials::CredentialTarget;
use crate::elapsed_window::within;
use crate::path_join::join_path;
use crate::sha256::{hex, sha256};
use crate::unicode_tables::FORMAT;
use crate::width::in_ranges;

/// Blocking step timeouts (in ms) enforced by frontdoor worker threads.
pub const STEP_TIMEOUT_PROCESS_TABLE_MS: u64 = 2_000;
pub const STEP_TIMEOUT_DESKTOP_SESSION_MS: u64 = 2_000;
pub const STEP_TIMEOUT_AUXILIARY_COMMAND_MS: u64 = 10_000;
pub const STEP_TIMEOUT_KEYCHAIN_MS: u64 = 10_000;
pub const STEP_TIMEOUT_MISE_LOOKUP_MS: u64 = 5_000;
pub const STEP_TIMEOUT_CODEX_VERSION_MS: u64 = 5_000;
pub const STEP_TIMEOUT_CREDENTIAL_COMMAND_MS: u64 = 30_000;
pub const STEP_TIMEOUT_CREDENTIAL_INTERACTIVE_MS: u64 = 300_000;

/// Startup allowance for worker/probe threads (10s).
pub const DOOR_WORKER_START_ALLOWANCE_MS: u64 = 10_000;

const MS_PER_SECOND: u64 = 1_000;
const SECONDS_PER_HOUR: u64 = 3_600;
const HOURS_PER_DAY: u64 = 24;
const MS_PER_HOUR: u64 = SECONDS_PER_HOUR * MS_PER_SECOND;
const DEFAULT_CANDIDATE_URLS: u64 = 2;

/// Maximum age before a fetched provider catalogue is considered stale (24h).
pub const CATALOGUE_MAX_AGE_MS: f64 = (HOURS_PER_DAY * MS_PER_HOUR) as f64;
/// Retry interval after a failed catalogue fetch (1h).
pub const CATALOGUE_RETRY_MS: f64 = MS_PER_HOUR as f64;
/// Substring written in error details when a candidate URL redirects.
pub const CATALOGUE_REDIRECT_NOTE: &str = "a redirect, which is not followed";
/// Per-candidate request timeout (10s).
pub const CATALOGUE_REQUEST_TIMEOUT_MS: u64 = 10 * MS_PER_SECOND;
/// Combined fetch timeout across candidate URLs (20s).
pub const CATALOGUE_REFRESH_TIMEOUT_MS: u64 = DEFAULT_CANDIDATE_URLS * CATALOGUE_REQUEST_TIMEOUT_MS;
/// Maximum byte length read from a catalogue response (~10 MiB).
pub const CATALOGUE_BODY_LIMIT_BYTES: usize = 10_000 * 1024;
/// Allowance beyond the fetch timeout for worker startup, credential resolution, and CLI version lookup.
pub const CATALOGUE_WORKER_ALLOWANCE_MS: u64 = DOOR_WORKER_START_ALLOWANCE_MS
    + STEP_TIMEOUT_CREDENTIAL_COMMAND_MS
    + STEP_TIMEOUT_CODEX_VERSION_MS;
/// Total deadline allowed for one catalogue refresh.
pub const CATALOGUE_REFRESH_DEADLINE_MS: u64 =
    CATALOGUE_REFRESH_TIMEOUT_MS + CATALOGUE_WORKER_ALLOWANCE_MS;

/// Maximum model ID length admitted into a catalogue cache or picker.
pub const CATALOGUE_MODEL_ID_MAX_CHARS: usize = 256;
/// The UTF-16 code units of a text [`quoted_for_log`] keeps.
pub const MAX_LOGGED_TEXT_CHARS: usize = 64;

/// Returns `true` when `ch` is a control character, line/paragraph separator, or Unicode Format character.
fn is_unsafe_log_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') || in_ranges(FORMAT, ch as u32)
}

/// Returns `true` when `text` contains control characters, separators, or format characters.
#[must_use]
pub fn holds_unsafe_character(text: &str) -> bool {
    text.chars().any(is_unsafe_log_char)
}

/// Cuts `text` to `MAX_LOGGED_TEXT_CHARS` and renders JSON escapes plus `\uXXXX` escapes for all unsafe characters; the half of a surrogate pair a cut leaves is written as its escape.
#[must_use]
pub fn quoted_for_log(text: &str) -> String {
    let mut truncated = String::new();
    let mut units = 0_usize;
    let mut half = None;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > MAX_LOGGED_TEXT_CHARS {
            if units - ch.len_utf16() < MAX_LOGGED_TEXT_CHARS {
                half = ch.encode_utf16(&mut [0_u16; 2]).first().copied();
            }
            break;
        }
        truncated.push(ch);
    }
    let json_escaped = serde_json::to_string(&truncated).unwrap_or_else(|_| "\"\"".to_owned());
    // Replace any remaining DEL, C1 controls, line/paragraph separators, and Format chars with \uXXXX.
    let mut out = String::with_capacity(json_escaped.len());
    for ch in json_escaped.chars() {
        if ch != '"' && ch != '\\' && is_unsafe_log_char(ch) {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(ch);
        }
    }
    if let Some(unit) = half {
        out.insert_str(out.len() - 1, &format!("\\u{unit:04x}"));
    }
    out
}

fn normalized_href(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if let Some((base, suffix)) = trimmed.split_once(['?', '#']) {
        let sep = if trimmed.as_bytes()[base.len()] == b'?' {
            '?'
        } else {
            '#'
        };
        format!("{}{sep}{suffix}", display_base_url_preserving_auth(base))
    } else {
        display_base_url_preserving_auth(trimmed)
    }
}

fn display_base_url_preserving_auth(url_no_query: &str) -> String {
    let Some((scheme, rest)) = url_no_query.split_once("://") else {
        return url_no_query.to_owned();
    };
    let scheme_lower = scheme.to_ascii_lowercase();
    let (auth, tail) = match rest.split_once('/') {
        Some((a, t)) => (a, Some(t)),
        None => (rest, None),
    };
    match tail {
        None | Some("") => format!("{scheme_lower}://{auth}/"),
        Some(t) => format!("{scheme_lower}://{auth}/{t}"),
    }
}

/// Replaces literal occurrences of `url` (or its normalized form) in `text` with `display_base_url(url)`.
#[must_use]
pub fn redact_url_in(text: &str, url: &str) -> String {
    let shown = display_base_url(url);
    let norm = normalized_href(url);
    let pass1 = text.replace(url, &shown);
    pass1.replace(&norm, &shown)
}

/// Single model listed by a provider's `/v1/models` catalogue endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueModel {
    pub id: String,
    pub name: Option<String>,
}

impl CatalogueModel {
    /// Serializes to `{ "id": ..., "name"?: ... }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        if let Some(ref name) = self.name {
            obj.insert("name".to_owned(), Value::String(name.clone()));
        }
        Value::Object(obj)
    }
}

/// Cached model catalogue written under `catalogues/<provider>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogueCache {
    pub fetched_at: f64,
    pub url: String,
    pub models: Vec<CatalogueModel>,
    pub credential_fingerprint: Option<String>,
    pub supervisor_pid: Option<u32>,
}

impl CatalogueCache {
    /// Serializes to strict JSON matching `CatalogueCacheSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("fetchedAt".to_owned(), json!(self.fetched_at));
        obj.insert("url".to_owned(), Value::String(self.url.clone()));
        obj.insert(
            "models".to_owned(),
            Value::Array(self.models.iter().map(CatalogueModel::to_json).collect()),
        );
        if let Some(ref fp) = self.credential_fingerprint {
            obj.insert(
                "credentialFingerprint".to_owned(),
                Value::String(fp.clone()),
            );
        }
        if let Some(pid) = self.supervisor_pid {
            obj.insert("supervisorPid".to_owned(), Value::Number(pid.into()));
        }
        Value::Object(obj)
    }
}

/// Digest binding a fetched catalogue to the provider settings under which it was retrieved.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogueDigest {
    pub settings: String,
    pub fetched_at: f64,
}

/// Generation subdirectory `<catalogue_dir>/supervisors/<pid>/<generation>`.
#[must_use]
pub fn catalogue_generation_dir(
    catalogue_dir: &str,
    supervisor_pid: u32,
    generation: &str,
) -> String {
    join_path(
        &join_path(
            &join_path(catalogue_dir, "supervisors"),
            &supervisor_pid.to_string(),
        ),
        generation,
    )
}

/// Path to `name`'s catalogue file (`<dir>/<name>.json`).
#[must_use]
pub fn catalogue_cache_path(
    catalogue_dir: &str,
    name: &str,
    supervisor: Option<(u32, &str)>,
) -> String {
    let dir = match supervisor {
        Some((pid, generation)) => catalogue_generation_dir(catalogue_dir, pid, generation),
        None => catalogue_dir.to_owned(),
    };
    join_path(&dir, &format!("{name}.json"))
}

/// Path to `name`'s companion settings digest (`<catalogue_dir>/settings/<name>.json`).
#[must_use]
pub fn catalogue_settings_path(catalogue_dir: &str, name: &str) -> String {
    join_path(
        &join_path(catalogue_dir, "settings"),
        &format!("{name}.json"),
    )
}

/// Path to `name`'s account binding file adjacent to its catalogue.
#[must_use]
pub fn catalogue_binding_path(
    catalogue_dir: &str,
    name: &str,
    supervisor: Option<(u32, &str)>,
) -> String {
    let dir = match supervisor {
        Some((pid, generation)) => catalogue_generation_dir(catalogue_dir, pid, generation),
        None => catalogue_dir.to_owned(),
    };
    join_path(&dir, &format!("{name}.binding.json"))
}

/// Formats a [`CatalogueDigest`] as compact JSON.
#[must_use]
pub fn catalogue_settings_text(settings: &str, fetched_at: f64) -> String {
    json!({ "settings": settings, "fetchedAt": fetched_at }).to_string()
}

/// Parses a `CatalogueDigest` JSON file strictly, returning `None` if absent or invalid.
#[must_use]
pub fn parse_catalogue_settings(text: Option<&str>) -> Option<CatalogueDigest> {
    let raw = text?;
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if obj.len() != 2 {
        return None;
    }
    let settings = obj.get("settings")?.as_str()?.to_owned();
    if settings.is_empty() {
        return None;
    }
    let fetched_at = obj.get("fetchedAt")?.as_f64().filter(|n| n.is_finite())?;
    Some(CatalogueDigest {
        settings,
        fetched_at,
    })
}

/// Parses a cached catalogue JSON file strictly, returning `None` if absent or malformed.
#[must_use]
pub fn parse_catalogue_cache(text: Option<&str>) -> Option<CatalogueCache> {
    let raw = text?;
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "fetchedAt" | "url" | "models" | "credentialFingerprint" | "supervisorPid"
        ) {
            return None;
        }
    }
    let fetched_at = obj.get("fetchedAt")?.as_f64().filter(|n| n.is_finite())?;
    let url = obj.get("url")?.as_str()?.to_owned();
    if url.is_empty() {
        return None;
    }
    let models_arr = obj.get("models")?.as_array()?;
    let mut models = Vec::with_capacity(models_arr.len());
    for item in models_arr {
        let m_obj = item.as_object()?;
        for k in m_obj.keys() {
            if k != "id" && k != "name" {
                return None;
            }
        }
        let id = m_obj.get("id")?.as_str()?.to_owned();
        if id.is_empty() {
            return None;
        }
        let name = match m_obj.get("name") {
            None => None,
            Some(v) => {
                let s = v.as_str()?;
                if s.is_empty() {
                    return None;
                }
                Some(s.to_owned())
            }
        };
        models.push(CatalogueModel { id, name });
    }
    let credential_fingerprint = match obj.get("credentialFingerprint") {
        None => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let supervisor_pid = match obj.get("supervisorPid") {
        None => None,
        Some(v) => {
            let pid = v.as_u64().and_then(|n| u32::try_from(n).ok())?;
            if pid == 0 {
                return None;
            }
            Some(pid)
        }
    };
    Some(CatalogueCache {
        fetched_at,
        url,
        models,
        credential_fingerprint,
        supervisor_pid,
    })
}

/// Returns `true` when `cache` is stale or stamped in the future relative to `now_ms`.
#[must_use]
pub fn is_catalogue_stale(cache: &CatalogueCache, now_ms: f64) -> bool {
    !within(cache.fetched_at, now_ms, CATALOGUE_MAX_AGE_MS)
}

fn replace_url_pathname(raw_url: &str, pathname_fn: impl FnOnce(&str) -> String) -> String {
    let (without_hash, hash) = match raw_url.split_once('#') {
        Some((l, r)) => (l, Some(r)),
        None => (raw_url, None),
    };
    let (without_query, query) = match without_hash.split_once('?') {
        Some((l, r)) => (l, Some(r)),
        None => (without_hash, None),
    };
    let replaced_base = if let Some((scheme, rest)) = without_query.split_once("://") {
        let (auth, orig_path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, "/".to_owned()),
        };
        let next_path = pathname_fn(&orig_path);
        let slash_path = if next_path.starts_with('/') {
            next_path
        } else {
            format!("/{next_path}")
        };
        format!("{scheme}://{auth}{slash_path}")
    } else {
        pathname_fn(without_query)
    };
    let mut out = replaced_base;
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(h) = hash {
        out.push('#');
        out.push_str(h);
    }
    out
}

/// Candidate `/v1/models` URLs for an HTTP provider: configured URL alone, or under base URL then host root.
#[must_use]
pub fn catalogue_urls(base_url: &str, configured_url: Option<&str>) -> Vec<String> {
    if let Some(explicit) = configured_url {
        return vec![explicit.to_owned()];
    }
    let under_base = replace_url_pathname(base_url, |orig| {
        format!("{}/v1/models", orig.trim_end_matches('/'))
    });
    let under_host = replace_url_pathname(base_url, |_| "/v1/models".to_owned());
    if under_base == under_host {
        vec![under_base]
    } else {
        vec![under_base, under_host]
    }
}

fn is_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= CATALOGUE_MODEL_ID_MAX_CHARS
        && !holds_unsafe_character(id)
}

fn model_of(entry: &Value) -> Option<CatalogueModel> {
    if let Some(s) = entry.as_str() {
        let trimmed = s.trim();
        return is_model_id(trimmed).then(|| CatalogueModel {
            id: trimmed.to_owned(),
            name: None,
        });
    }
    let obj = entry.as_object()?;
    if let Some(slug) = obj.get("slug").and_then(Value::as_str)
        && obj.contains_key("visibility")
    {
        if obj.get("visibility").and_then(Value::as_str) != Some("list") {
            return None;
        }
        let mut synthetic = Map::new();
        synthetic.insert("id".to_owned(), Value::String(slug.to_owned()));
        if let Some(display_name) = obj.get("display_name") {
            synthetic.insert("display_name".to_owned(), display_name.clone());
        }
        return model_of(&Value::Object(synthetic));
    }
    let raw_id = obj.get("id")?.as_str()?;
    let id = raw_id.trim();
    if !is_model_id(id) {
        return None;
    }
    let label = obj
        .get("display_name")
        .and_then(Value::as_str)
        .or_else(|| obj.get("name").and_then(Value::as_str));
    let name = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(CatalogueModel {
        id: id.to_owned(),
        name,
    })
}

/// Parses `{ "data": [...] }`, `{ "models": [...] }`, or `[...]` catalogue response bodies, deduplicating IDs.
#[must_use]
pub fn parse_catalogue_body(body: &Value) -> Vec<CatalogueModel> {
    let list: &[Value] = if let Some(arr) = body.as_array() {
        arr
    } else if let Some(obj) = body.as_object() {
        obj.get("data")
            .and_then(Value::as_array)
            .or_else(|| obj.get("models").and_then(Value::as_array))
            .map_or(&[], Vec::as_slice)
    } else {
        &[]
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in list {
        if let Some(model) = model_of(entry)
            && seen.insert(model.id.clone())
        {
            out.push(model);
        }
    }
    out
}

fn compile_patterns(patterns: &[String]) -> Vec<GlobMatcher> {
    patterns
        .iter()
        .filter_map(|pat| {
            GlobBuilder::new(pat)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .ok()
                .map(|g| g.compile_matcher())
        })
        .collect()
}

/// Filters `models` against optional `include` and `exclude` globs.
#[must_use]
pub fn filter_catalogue(
    models: &[CatalogueModel],
    include: Option<&[String]>,
    exclude: Option<&[String]>,
) -> Vec<CatalogueModel> {
    let included = include.map(compile_patterns);
    let excluded = exclude.map(compile_patterns);
    models
        .iter()
        .filter(|model| {
            let ok_inc = included
                .as_ref()
                .is_none_or(|matchers| matchers.iter().any(|m| m.is_match(&model.id)));
            let is_exc = excluded
                .as_ref()
                .is_some_and(|matchers| matchers.iter().any(|m| m.is_match(&model.id)));
            ok_inc && !is_exc
        })
        .cloned()
        .collect()
}

/// Auth + `anthropic-version` headers for a catalogue GET request.
#[must_use]
pub fn catalogue_headers(target: CredentialTarget, token: &str) -> Vec<(String, String)> {
    let auth = match target {
        CredentialTarget::ApiKey => ("x-api-key".to_owned(), token.to_owned()),
        CredentialTarget::Bearer | CredentialTarget::OauthToken => {
            ("authorization".to_owned(), format!("Bearer {token}"))
        }
    };
    vec![
        auth,
        ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
    ]
}

/// SHA-256 hex digest binding a catalogue cache to the HTTP provider's `baseUrl`, `catalogue.url`, and `credential`.
#[must_use]
pub fn catalogue_settings_fingerprint(provider: &Value) -> String {
    let base_url = provider.get("baseUrl").cloned().unwrap_or(Value::Null);
    let cat_url = match provider.get("catalogue") {
        None | Some(Value::Null) => Value::Bool(false),
        Some(cat) => cat.get("url").cloned().unwrap_or(Value::Null),
    };
    let credential = provider.get("credential").cloned().unwrap_or(Value::Null);
    let canonical = canonical_json(&Value::Array(vec![base_url, cat_url, credential]));
    hex(&sha256(canonical.as_bytes()))
}

/// Returns `true` when `recorded` digest matches both `cache.fetched_at` and current provider settings.
#[must_use]
pub fn catalogue_matches_settings(
    recorded: Option<&CatalogueDigest>,
    cache_fetched_at: f64,
    provider: &Value,
) -> bool {
    recorded.is_some_and(|rec| {
        rec.fetched_at == cache_fetched_at
            && rec.settings == catalogue_settings_fingerprint(provider)
    })
}

/// Error returned when none of a provider's candidate catalogue URLs returned models.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueFetchError {
    pub message: String,
    pub redirected: bool,
    pub unauthorised: bool,
}

impl fmt::Display for CatalogueFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CatalogueFetchError {}

/// Outcome from attempting one candidate URL in a catalogue fetch.
#[derive(Clone, Debug)]
pub enum CandidateFetchAttempt {
    Response {
        status: u16,
        body: Value,
        located: Option<bool>,
    },
    Error(String),
}

/// Evaluates candidate fetch attempts in order and returns the first non-empty catalogue or structured failure.
///
/// # Errors
///
/// Returns [`CatalogueFetchError`] summarizing each URL's redacted outcome when no candidate succeeds.
pub fn evaluate_catalogue_responses(
    attempts: &[(&str, CandidateFetchAttempt)],
    now_ms: f64,
) -> Result<CatalogueCache, CatalogueFetchError> {
    let mut outcomes = Vec::with_capacity(attempts.len());
    let mut redirected = false;
    let mut failed_candidates = 0usize;
    let mut refused_candidates = 0usize;

    for (url, attempt) in attempts {
        match attempt {
            CandidateFetchAttempt::Response {
                status,
                body,
                located,
            } => {
                let succeeded = *status >= 200 && *status < 300;
                let models = if succeeded {
                    parse_catalogue_body(body)
                } else {
                    Vec::new()
                };
                if !models.is_empty() {
                    return Ok(CatalogueCache {
                        fetched_at: now_ms,
                        url: display_base_url(url),
                        models,
                        credential_fingerprint: None,
                        supervisor_pid: None,
                    });
                }
                let is_redirect = matches!(*status, 301 | 302 | 303 | 307 | 308);
                redirected |= is_redirect;
                failed_candidates += 1;
                if matches!(*status, 401 | 403) {
                    refused_candidates += 1;
                }
                let refused = if is_redirect {
                    let hint = if *located == Some(false) {
                        " (with no Location)"
                    } else {
                        ": set the provider's base URL (or its catalogue.url) to the address it redirects to"
                    };
                    format!("status {status}, {CATALOGUE_REDIRECT_NOTE}{hint}")
                } else {
                    format!("status {status}")
                };
                outcomes.push(format!(
                    "{}: {}",
                    display_base_url(url),
                    if succeeded {
                        "no models listed"
                    } else {
                        &refused
                    }
                ));
            }
            CandidateFetchAttempt::Error(err) => {
                failed_candidates += 1;
                outcomes.push(format!(
                    "{}: {}",
                    display_base_url(url),
                    redact_url_in(err, url)
                ));
            }
        }
    }

    Err(CatalogueFetchError {
        message: format!("no catalogue from {}", outcomes.join("; ")),
        redirected,
        unauthorised: failed_candidates > 0 && refused_candidates == failed_candidates,
    })
}
