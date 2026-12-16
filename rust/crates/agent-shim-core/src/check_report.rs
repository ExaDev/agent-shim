//! Pure `agent-shim check` diagnostics, shared guard/sign-in/reachability helpers,
//! and anti-inheritance environment tracking.
//!
//! Ported from `src/checkReport.ts`, `src/cli/{bool,envBool}.ts`, `src/headroom/headers.ts`,
//! `src/launcher/{injected,guard}.ts`, `src/codex/identity.ts`, `src/usage/signIn.ts`,
//! `src/baseUrlDisplay.ts`, and `src/providerReachability.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Map, Value, json};

use crate::config_parse::UrlParser;
use crate::credentials::cache::{
    CachedCredentialState, CredentialCacheConfig, CredentialCachePort, CredentialCacheStore,
    describe_cached_credential, format_cached_credential_state, parse_credential_source,
};
use crate::credentials::{
    CredentialBlock, CredentialSummary, CredentialTarget, format_credential_summary,
    summarise_credential,
};
use crate::identity_rename::engine::claude_code_keychain_service;
use crate::iso_time::iso_of;
use crate::path_join::join_path;
use crate::resolve::decide::{Decision, EntryFacts, Via};
use crate::resolve::flatten::{Flattened, flatten_layers};
use crate::resolve::pipeline::{ResolveDecisionsInput, ResolvedState, resolve_decisions};
use crate::resolve::projects::{EncodingAmbiguity, detect_encoding_ambiguity};
use crate::resolve::walk::{CascadeInput, assemble_cascade};
use crate::resolve::walk_policy::descend_policy;
use crate::sha256::{hex, sha256};
use crate::stores::identities::identity_cache_key;
use crate::stores::route_overrides::{ApplyingOverride, OverrideScopeIds, applying_overrides};
use crate::usage::pick::{Candidate, CandidateClass, PoolRanking, ScoreWindow};
use crate::usage::windows::PlanClass;
use crate::version_discovery::{PinnedClaudeVersion, resolve_claude_version};

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}

/// Callback probing reachability of a single `(url, timeout_ms)`.
pub type BaseUrlProbe<'a> = &'a dyn Fn(&str, u64) -> ListenerVerdict;

/// Callback batch-probing reachability across multiple `(url, timeout_ms)` pairs.
pub type BatchUrlProbe<'a> = &'a dyn Fn(&[(&str, u64)]) -> Vec<ListenerVerdict>;

/// Default TCP initial SYN retransmission timeout (RFC 6298 section 2.1).
pub const TCP_INITIAL_RETRANSMISSION_TIMEOUT_MS: u64 = 1_000;
/// Lost SYNs/SYN-ACKs tolerated before marking a provider host unreachable.
pub const CONNECT_SYN_RETRANSMISSIONS_TOLERATED: u32 = 2;
/// Default connect bound (`1_000 * (2^3 - 1) = 7_000 ms`).
pub const DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS: u64 = TCP_INITIAL_RETRANSMISSION_TIMEOUT_MS
    * ((1u64 << (CONNECT_SYN_RETRANSMISSIONS_TOLERATED + 1)) - 1);

/// Environment variable recording launcher-injected variables for anti-inheritance across nested launches.
pub const INJECTED_ENV: &str = "AGENT_SHIM_INJECTED";
/// Environment variable carrying newline-separated custom request headers for Claude Code.
pub const CUSTOM_HEADERS_ENV: &str = "ANTHROPIC_CUSTOM_HEADERS";
const HEADER_KEY_PREFIX: &str = "ANTHROPIC_CUSTOM_HEADERS:";
const CREDENTIALS_FILE: &str = ".credentials.json";
const HISTORY_PROJECTS_KEY_PREFIX: &str = "history/projects/";

/// Environment variables that authenticate Claude Code ahead of any isolated identity credential.
pub const AMBIENT_CREDENTIAL_VARS: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// Environment variables that authenticate Codex ahead of any isolated identity login.
pub const CODEX_AMBIENT_CREDENTIALS: [&str; 5] = [
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_FEDERATION_RULE_ID",
];

// ---------------------------------------------------------------------------
// Boolean flag/env vocabulary
// ---------------------------------------------------------------------------

/// Parses agent-shim's shared boolean vocabulary (`"true"`, `"1"`, `"false"`, `"0"`).
#[must_use]
pub fn parse_bool_word(input: &str) -> Option<bool> {
    match input {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parses an environment variable boolean (`None` or empty string -> `Ok(None)`).
///
/// # Errors
///
/// Returns an error message when `value` is non-empty and outside `true|false|1|0`.
pub fn parse_env_bool(variable: &str, value: Option<&str>) -> Result<Option<bool>, String> {
    let Some(raw) = value.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    parse_bool_word(raw)
        .map(Some)
        .ok_or_else(|| format!("{variable} must be one of true, false, 1 or 0, got \"{raw}\"."))
}

// ---------------------------------------------------------------------------
// Custom headers & anti-inheritance injection marker
// ---------------------------------------------------------------------------

/// Single `Name: Value` header entry inside `ANTHROPIC_CUSTOM_HEADERS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomHeaderEntry {
    pub name: String,
    pub value: String,
}

fn parse_custom_header_line(line: &str) -> Option<CustomHeaderEntry> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let colon = trimmed.find(':')?;
    if colon == 0 {
        return None;
    }
    Some(CustomHeaderEntry {
        name: trimmed[..colon].trim().to_owned(),
        value: trimmed[colon + 1..].trim().to_owned(),
    })
}

/// Parses all valid `Name: Value` lines from `ANTHROPIC_CUSTOM_HEADERS`.
#[must_use]
pub fn parse_anthropic_custom_headers(block: &str) -> Vec<CustomHeaderEntry> {
    block
        .split('\n')
        .filter_map(parse_custom_header_line)
        .collect()
}

/// Merges existing `ANTHROPIC_CUSTOM_HEADERS` blocks with `additions`, replacing values in first-seen order.
#[must_use]
pub fn merge_anthropic_custom_headers(
    existing: &[Option<&str>],
    additions: &[CustomHeaderEntry],
) -> String {
    let mut order: Vec<String> = Vec::new();
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    let mut put = |name: &str, val: &str| {
        if !values.contains_key(name) {
            order.push(name.to_owned());
        }
        values.insert(name.to_owned(), val.to_owned());
    };
    for block in existing.iter().flatten() {
        for line in block.split('\n') {
            if let Some(entry) = parse_custom_header_line(line) {
                put(&entry.name, &entry.value);
            }
        }
    }
    for entry in additions {
        put(&entry.name, &entry.value);
    }
    order
        .into_iter()
        .filter_map(|name| values.get(&name).map(|val| format!("{name}: {val}")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Removes matching header lines from `block` while leaving unmatched, blank, and malformed lines verbatim.
#[must_use]
pub fn without_anthropic_custom_headers(
    block: &str,
    remove: &dyn Fn(&CustomHeaderEntry) -> bool,
) -> String {
    let lines: Vec<&str> = block.split('\n').collect();
    let mut kept = Vec::with_capacity(lines.len());
    for line in &lines {
        if let Some(entry) = parse_custom_header_line(line)
            && remove(&entry)
        {
            continue;
        }
        kept.push(*line);
    }
    if kept.len() == lines.len() {
        block.to_owned()
    } else {
        kept.join("\n")
    }
}

fn bypass_list_key(list: &str) -> String {
    format!("{list},appended")
}

fn recorded_digests(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let Some(raw) = env.get(INJECTED_ENV).filter(|s| !s.is_empty()) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let Some(s) = v.as_str() else {
            return BTreeMap::new();
        };
        out.insert(k, s.to_owned());
    }
    out
}

/// Builder tracking environment mutations made by a launcher so nested launches do not inherit them.
pub struct InjectionRecorder {
    pub env: BTreeMap<String, String>,
    digests: BTreeMap<String, String>,
}

impl InjectionRecorder {
    /// Initializes a recorder from `base`, carrying over any existing `AGENT_SHIM_INJECTED` digests.
    #[must_use]
    pub fn start(base: &BTreeMap<String, String>) -> Self {
        let digests = recorded_digests(base);
        Self {
            env: base.clone(),
            digests,
        }
    }

    /// Sets `name` to `value` and records its SHA-256 digest.
    pub fn set(&mut self, name: &str, value: &str) {
        self.env.insert(name.to_owned(), value.to_owned());
        self.digests
            .insert(name.to_owned(), sha256_hex(value.as_bytes()));
    }

    /// Removes `name` and any recorded digest for it.
    pub fn unset(&mut self, name: &str) {
        self.env.remove(name);
        self.digests.remove(name);
    }

    /// Records named entries currently inside `ANTHROPIC_CUSTOM_HEADERS`.
    pub fn record_headers(&mut self, names: &[&str]) {
        let Some(block) = self.env.get(CUSTOM_HEADERS_ENV) else {
            return;
        };
        for entry in parse_anthropic_custom_headers(block) {
            if names.contains(&entry.name.as_str()) {
                self.digests.insert(
                    format!("{HEADER_KEY_PREFIX}{}", entry.name.to_ascii_lowercase()),
                    sha256_hex(entry.value.as_bytes()),
                );
            }
        }
    }

    /// Records bypass hosts appended to `NO_PROXY` or `no_proxy`.
    pub fn record_bypass_hosts(&mut self, list: &str, hosts: &[&str]) {
        let key = bypass_list_key(list);
        let mut combined: Vec<String> = Vec::new();
        let existing: Vec<String> = self
            .digests
            .get(&key)
            .map(|v| {
                v.split(',')
                    .map(str::to_owned)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        for item in existing {
            if !combined.contains(&item) {
                combined.push(item);
            }
        }
        for host in hosts {
            let trimmed = host.trim().to_ascii_lowercase();
            if !trimmed.is_empty() && !combined.contains(&trimmed) {
                combined.push(trimmed);
            }
        }
        if !combined.is_empty() {
            self.digests.insert(key, combined.join(","));
        }
    }

    /// Writes `AGENT_SHIM_INJECTED` into `self.env` when any digests were recorded.
    pub fn finish(&mut self) {
        if !self.digests.is_empty() {
            let obj: Map<String, Value> = self
                .digests
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            self.env
                .insert(INJECTED_ENV.to_owned(), Value::Object(obj).to_string());
        }
    }
}

fn without_recorded_hosts(list: &str, value: &str, digests: &BTreeMap<String, String>) -> String {
    let recorded: BTreeSet<String> = digests
        .get(&bypass_list_key(list))
        .map(|s| {
            s.split(',')
                .map(|item| item.trim().to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let entries: Vec<&str> = value.split(',').collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| !recorded.contains(&entry.trim().to_ascii_lowercase()))
        .collect();
    if kept.len() == entries.len() {
        value.to_owned()
    } else {
        kept.join(",")
    }
}

/// Returns `env` stripped of everything a parent agent-shim launcher recorded in `AGENT_SHIM_INJECTED`.
#[must_use]
pub fn without_injected(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let digests = recorded_digests(env);
    let mut out = BTreeMap::new();
    for (name, value) in env {
        if name == INJECTED_ENV {
            continue;
        }
        if name == CUSTOM_HEADERS_ENV {
            let remaining = without_anthropic_custom_headers(value, &|entry| {
                digests
                    .get(&format!(
                        "{HEADER_KEY_PREFIX}{}",
                        entry.name.to_ascii_lowercase()
                    ))
                    .is_some_and(|d| *d == sha256_hex(entry.value.as_bytes()))
            });
            if remaining != *value && remaining.trim().is_empty() {
                continue;
            }
            out.insert(name.clone(), remaining);
            continue;
        }
        if name == "NO_PROXY" || name == "no_proxy" {
            let remaining = without_recorded_hosts(name, value, &digests);
            if remaining != *value && remaining.split(',').all(|e| e.trim().is_empty()) {
                continue;
            }
            out.insert(name.clone(), remaining);
            continue;
        }
        if digests
            .get(name)
            .is_some_and(|d| *d == sha256_hex(value.as_bytes()))
        {
            continue;
        }
        out.insert(name.clone(), value.clone());
    }
    out
}

/// Environment inspected by the ambient-credential guard (`env` as-is when keeping the escape hatch,
/// otherwise [`without_injected(env)`]).
#[must_use]
pub fn launch_environment(
    env: &BTreeMap<String, String>,
    config_dir_escape_hatch: bool,
) -> BTreeMap<String, String> {
    if config_dir_escape_hatch {
        env.clone()
    } else {
        without_injected(env)
    }
}

// ---------------------------------------------------------------------------
// Ambient credential guards (Claude & Codex)
// ---------------------------------------------------------------------------

/// Self-injected credential matched by value against ambient env variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InjectedCredential {
    pub variable: String,
    pub token: String,
}

/// First ambient Claude credential variable detected, if any.
#[must_use]
pub fn detect_ambient_credential(
    env: &BTreeMap<String, String>,
    injected: Option<&InjectedCredential>,
) -> Option<&'static str> {
    for variable in AMBIENT_CREDENTIAL_VARS {
        let Some(value) = env.get(variable).filter(|v| !v.is_empty()) else {
            continue;
        };
        if injected.is_some_and(|inj| inj.variable == variable && inj.token == *value) {
            continue;
        }
        return Some(variable);
    }
    None
}

/// Formats the standard ambient-credential refusal message without leaking the variable value.
#[must_use]
pub fn format_ambient_credential_guard_message(
    variable: &str,
    identity_name: Option<&str>,
) -> String {
    let identity_set_cmd = identity_name.map_or_else(
        || "agent-shim identity set <name> --allow-ambient-credential".to_owned(),
        |name| format!("agent-shim identity set {name} --allow-ambient-credential"),
    );
    [
        format!("error: {variable} is set in the environment. This identity's isolated"),
        "credential would be bypassed — every identity authenticates as this same key".to_owned(),
        "while it's set. Unset it, or if this is deliberate, opt in per-launch with".to_owned(),
        "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL=1, or persistently for this identity with".to_owned(),
        format!("`{identity_set_cmd}`."),
    ]
    .join("\n")
}

/// Result of evaluating either the Claude or Codex ambient-credential guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmbientCredentialGuardResult {
    Ok,
    Blocked { variable: String, message: String },
}

impl AmbientCredentialGuardResult {
    /// Whether launch / check may proceed without ambient credential interference.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    /// Serializes to `{ "ok": true }` or `{ "ok": false, "variable", "message" }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Ok => json!({ "ok": true }),
            Self::Blocked { variable, message } => {
                json!({ "ok": false, "variable": variable, "message": message })
            }
        }
    }
}

/// Evaluates the Claude ambient-credential guard against parent `env`.
#[must_use]
pub fn evaluate_ambient_credential_guard(
    env: &BTreeMap<String, String>,
    allow_ambient_credential: bool,
    allow_ambient_credential_override: bool,
    identity_name: Option<&str>,
    provider_selected: bool,
    injected: Option<&InjectedCredential>,
) -> AmbientCredentialGuardResult {
    let Some(variable) = detect_ambient_credential(env, injected) else {
        return AmbientCredentialGuardResult::Ok;
    };
    if allow_ambient_credential_override || allow_ambient_credential || provider_selected {
        return AmbientCredentialGuardResult::Ok;
    }
    AmbientCredentialGuardResult::Blocked {
        variable: variable.to_owned(),
        message: format_ambient_credential_guard_message(variable, identity_name),
    }
}

/// Doctor ambient-credential finding (`pass` or `warn`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmbientCredentialFinding {
    pub severity_warn: bool,
    pub message: String,
}

/// Computes `doctor`'s ambient-credential finding over `env`.
#[must_use]
pub fn ambient_credential_finding(env: &BTreeMap<String, String>) -> AmbientCredentialFinding {
    let stripped = launch_environment(env, false);
    if let Some(variable) = detect_ambient_credential(&stripped, None) {
        return AmbientCredentialFinding {
            severity_warn: true,
            message: format_ambient_credential_guard_message(variable, None),
        };
    }
    let has_config_dir = env.get("CLAUDE_CONFIG_DIR").is_some_and(|s| !s.is_empty());
    if has_config_dir && let Some(variable) = detect_ambient_credential(env, None) {
        return AmbientCredentialFinding {
            severity_warn: true,
            message: format!(
                "{variable} was set in this session by the launcher that started it. A launch that names an identity drops it, but a launch naming none keeps the session's CLAUDE_CONFIG_DIR and environment and is refused. Name an identity, as in `claude @<name>`."
            ),
        };
    }
    AmbientCredentialFinding {
        severity_warn: false,
        message: "No ambient-credential environment variable is set.".to_owned(),
    }
}

/// Evaluates Codex's ambient-credential variables (`OPENAI_API_KEY`, etc.).
///
/// # Errors
///
/// Returns an error string if `AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL` has an invalid boolean word.
pub fn codex_credential_guard(
    env: &BTreeMap<String, String>,
    allow_ambient_credential: bool,
) -> Result<AmbientCredentialGuardResult, String> {
    let detected = CODEX_AMBIENT_CREDENTIALS
        .iter()
        .copied()
        .find(|key| env.get(*key).is_some_and(|v| !v.is_empty()));
    let override_flag = parse_env_bool(
        "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL",
        env.get("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL")
            .map(String::as_str),
    )? == Some(true);
    match detected {
        None => Ok(AmbientCredentialGuardResult::Ok),
        Some(_) if allow_ambient_credential || override_flag => {
            Ok(AmbientCredentialGuardResult::Ok)
        }
        Some(variable) => Ok(AmbientCredentialGuardResult::Blocked {
            variable: variable.to_owned(),
            message: format!(
                "Ambient Codex credential variable {variable} overrides the selected login. Unset it or explicitly allow ambient credentials with AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL=1 or identity set <name> --allow-ambient-credential."
            ),
        }),
    }
}

// ---------------------------------------------------------------------------
// Sign-in & macOS Keychain probes (pure over CommandRunPort)
// ---------------------------------------------------------------------------

/// Result of running a subprocess command cleanly via an injected runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRunResult {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Pure command-runner abstraction injected by callers (avoids spawning inside `agent-shim-core`).
pub trait CommandRunPort {
    fn run(&self, program: &str, args: &[&str]) -> CommandRunResult;
}

/// Result of checking whether a macOS Keychain login item exists for `farm_root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainLookupResult {
    pub found: bool,
    pub service_name: String,
    pub note: String,
}

impl KeychainLookupResult {
    /// Serializes to `{ checked: true, found, serviceName, note }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "checked": true,
            "found": self.found,
            "serviceName": self.service_name,
            "note": self.note,
        })
    }
}

/// Checks `security find-generic-password -s <service>` without requesting the secret payload.
#[must_use]
pub fn lookup_keychain_service(run: &dyn CommandRunPort, farm_root: &str) -> KeychainLookupResult {
    let service_name = claude_code_keychain_service(farm_root);
    let res = run.run("security", &["find-generic-password", "-s", &service_name]);
    if res.status != Some(0) {
        let code_text = res
            .status
            .map_or_else(|| "with no status".to_owned(), |s| s.to_string());
        return KeychainLookupResult {
            found: false,
            note: format!(
                "No Keychain entry found for service \"{service_name}\" (security exited {code_text})."
            ),
            service_name,
        };
    }
    KeychainLookupResult {
        found: true,
        note: format!("Keychain service name for this identity: \"{service_name}\"."),
        service_name,
    }
}

/// Returns `true` when the macOS Keychain holds an item for `config_dir`.
#[must_use]
pub fn keychain_has_item(run: &dyn CommandRunPort, config_dir: &str) -> bool {
    let service = claude_code_keychain_service(config_dir);
    run.run("security", &["find-generic-password", "-s", &service])
        .status
        == Some(0)
}

/// Path to `<farm_root>/.credentials.json`.
#[must_use]
pub fn credentials_file_path(farm_root: &str) -> String {
    join_path(farm_root, CREDENTIALS_FILE)
}

/// Identity authentication mechanism status (`signed-in`, `signed-out`, `token`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInState {
    SignedIn,
    SignedOut,
    Token,
}

/// Identity sign-in evaluation result with explanatory clause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInAnswer {
    pub state: SignInState,
    pub detail: String,
}

/// Pre-gathered sign-in facts for pure [`decide_sign_in`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInFacts<'a> {
    pub has_credential_block: bool,
    pub provider: Option<&'a str>,
    pub keychain_item: Option<bool>,
    pub credentials_file: bool,
    pub is_darwin: bool,
}

/// Decides how an identity authenticates from pre-gathered Keychain / credentials-file facts.
#[must_use]
pub fn decide_sign_in(facts: &SignInFacts<'_>) -> SignInAnswer {
    if facts.has_credential_block {
        return SignInAnswer {
            state: SignInState::Token,
            detail: "supplies its own credential through a credential block, so a stored login is not what a launch uses".to_owned(),
        };
    }
    if facts.provider.is_some() {
        return SignInAnswer {
            state: SignInState::Token,
            detail: "runs provider sessions with the provider's credential, so a stored login is not what a launch uses".to_owned(),
        };
    }
    if facts.keychain_item == Some(true) {
        return SignInAnswer {
            state: SignInState::SignedIn,
            detail: "a login is stored in the macOS Keychain".to_owned(),
        };
    }
    if facts.credentials_file {
        return SignInAnswer {
            state: SignInState::SignedIn,
            detail: format!("a login is stored in {CREDENTIALS_FILE}"),
        };
    }
    SignInAnswer {
        state: SignInState::SignedOut,
        detail: if facts.is_darwin {
            format!("no Keychain item and no {CREDENTIALS_FILE}")
        } else {
            format!("no {CREDENTIALS_FILE}")
        },
    }
}

// ---------------------------------------------------------------------------
// Base URL redaction & reachability verdicts
// ---------------------------------------------------------------------------

fn strip_default_port(scheme_lower: &str, authority: &str) -> String {
    let default_port = match scheme_lower {
        "http" | "ws" => Some(":80"),
        "https" | "wss" => Some(":443"),
        _ => None,
    };
    if let Some(def) = default_port
        && authority.ends_with(def)
    {
        return authority[..authority.len() - def.len()].to_owned();
    }
    authority.to_owned()
}

/// Renders a provider base URL without userinfo, query parameters, or fragment, matching `src/baseUrlDisplay.ts`.
#[must_use]
pub fn display_base_url(base_url: &str) -> String {
    let before_query = base_url.split(['?', '#']).next().unwrap_or(base_url);
    let Some((scheme, rest)) = before_query.split_once("://") else {
        return before_query.to_owned();
    };
    let scheme_lower = scheme.to_ascii_lowercase();
    let (authority, path) = match rest.split_once('/') {
        Some((auth, tail)) => (auth, Some(tail)),
        None => (rest, None),
    };
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    let clean_host = strip_default_port(&scheme_lower, host_port);
    match path {
        None => format!("{scheme_lower}://{clean_host}"),
        Some("") if !before_query.ends_with('/') => format!("{scheme_lower}://{clean_host}"),
        Some(tail) => format!("{scheme_lower}://{clean_host}/{tail}"),
    }
}

/// Default provider connect timeout or provider override.
#[must_use]
pub fn provider_connect_timeout_ms(provider: &Value) -> u64 {
    provider
        .get("connectTimeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS)
}

/// Shared error sentence for unreachable provider URLs (with credentials stripped).
#[must_use]
pub fn could_not_connect_message(subject: &str, base_url: &str, reason: &str) -> String {
    let shown = display_base_url(base_url);
    let trimmed = reason.trim();
    let detail = if trimmed.is_empty() {
        "the connection failed with no reason given"
    } else {
        trimmed
    };
    format!("{subject} could not connect to {shown}: {detail}")
}

/// Pure network probe verdict returned by an injected reachability probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenerVerdict {
    Ok,
    Err(String),
}

/// Outcome of probing a provider's base URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderReachability {
    Ok,
    Failed(String),
}

/// Probes one HTTP provider's `baseUrl` via injected `probe`.
#[must_use]
pub fn probe_provider_reachability(
    name: &str,
    base_url: &str,
    connect_timeout_ms: u64,
    probe: &dyn Fn(&str, u64) -> ListenerVerdict,
) -> ProviderReachability {
    match probe(base_url, connect_timeout_ms) {
        ListenerVerdict::Ok => ProviderReachability::Ok,
        ListenerVerdict::Err(reason) => ProviderReachability::Failed(could_not_connect_message(
            &format!("provider {name}"),
            base_url,
            &reason,
        )),
    }
}

/// Probes several `(name, baseUrl, timeoutMs)` HTTP providers in one batch call.
#[must_use]
pub fn probe_provider_reachabilities(
    targets: &[(&str, &str, u64)],
    batch_probe: BatchUrlProbe<'_>,
) -> BTreeMap<String, String> {
    let raw_targets: Vec<(&str, u64)> = targets.iter().map(|(_, url, ms)| (*url, *ms)).collect();
    let verdicts = batch_probe(&raw_targets);
    let mut lines = BTreeMap::new();
    for ((name, url, _), verdict) in targets.iter().zip(verdicts) {
        if let ListenerVerdict::Err(reason) = verdict {
            lines.insert(
                (*name).to_owned(),
                could_not_connect_message(&format!("provider {name}"), url, &reason),
            );
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// Check report helpers & CheckReport runtime shape
// ---------------------------------------------------------------------------

fn project_fragment_of(raw_key: &str) -> Option<&str> {
    raw_key.strip_prefix(HISTORY_PROJECTS_KEY_PREFIX)
}

fn existing_project_names(facts: &EntryFacts) -> Vec<String> {
    let mut names = BTreeSet::new();
    for (rel, _) in &facts.entries {
        if let Some(rest) = rel.strip_prefix("projects/") {
            let head = rest.split('/').next().unwrap_or("");
            if !head.is_empty() {
                names.insert(head.to_owned());
            }
        }
    }
    names.into_iter().collect()
}

/// Flags every `history/projects/` pattern in `flattened` whose encoding could collide with other paths.
#[must_use]
pub fn flag_ambiguous_encodings(
    flattened: &Flattened,
    facts: &EntryFacts,
) -> Vec<EncodingAmbiguity> {
    let fragments: Vec<String> = flattened
        .rules
        .iter()
        .filter_map(|(_, rule)| project_fragment_of(&rule.raw_key).map(str::to_owned))
        .collect();
    if fragments.is_empty() {
        return Vec::new();
    }
    let existing = existing_project_names(facts);
    detect_encoding_ambiguity(&fragments, &facts.home, Some(&existing))
}

/// Formats one entry's resolved decision as a single explanatory line for `agent-shim check`.
#[must_use]
pub fn format_decision(decision: &Decision, flattened: &Flattened) -> String {
    let status = if decision.shared { "shared" } else { "hidden" };
    let cat = decision.category.unwrap_or("?");
    let reason = match decision.via {
        Via::SecretFloor => "secret (never shared, cannot be overridden by any layer)".to_owned(),
        Via::Unclassified => "unclassified entry (no category recognises it)".to_owned(),
        Via::EntryRule => match decision.rule.and_then(|idx| flattened.rules.get(idx)) {
            None => "an entries rule".to_owned(),
            Some((_, rule)) => {
                format!(
                    "entries rule \"{}\" from layer {}",
                    rule.raw_key, rule.layer
                )
            }
        },
        Via::CategoryOverride => format!("category \"{cat}\" overridden by a layer"),
        Via::CategoryDefault => format!("category \"{cat}\" shipped default"),
    };
    let eliminated_note = if decision.eliminated.is_empty() {
        String::new()
    } else {
        format!(
            " [{} more specific rule(s) eliminated by a failing when-condition]",
            decision.eliminated.len()
        )
    };
    format!(
        "{}: {status} — {reason}{eliminated_note}",
        decision.rel_path
    )
}

/// Settings secret exposure report (names and counts only, never underlying values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsExposureReport {
    pub file: String,
    pub env_key_names: Vec<String>,
    pub hook_event_names: Vec<String>,
    pub hook_command_count: u64,
}

impl SettingsExposureReport {
    /// Serializes to `CheckSettingsExposureSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "file": self.file,
            "envKeyNames": self.env_key_names,
            "hookEventNames": self.hook_event_names,
            "hookCommandCount": self.hook_command_count,
        })
    }
}

fn hook_command_count_of(group: &Value) -> u64 {
    group
        .as_object()
        .and_then(|obj| obj.get("hooks"))
        .and_then(Value::as_array)
        .map_or(0, |arr| u64::try_from(arr.len()).unwrap_or(u64::MAX))
}

/// Inspects `settings.json` / `settings.local.json` for env keys and hook commands (never values).
#[must_use]
pub fn inspect_settings_exposure(
    settings_shared: bool,
    files: &BTreeMap<String, String>,
) -> Vec<SettingsExposureReport> {
    if !settings_shared {
        return Vec::new();
    }
    let mut reports = Vec::new();
    for (file, raw) in files {
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let env_key_names: Vec<String> = match root.get("env") {
            None => Vec::new(),
            Some(Value::Object(map)) => map.keys().cloned().collect(),
            Some(_) => continue,
        };
        let (hook_event_names, hook_command_count) = match root.get("hooks") {
            None => (Vec::new(), 0),
            Some(Value::Object(hooks_map)) => {
                let mut valid = true;
                let mut event_names = Vec::new();
                let mut cmd_count = 0u64;
                for (event, val) in hooks_map {
                    let Some(groups) = val.as_array() else {
                        valid = false;
                        break;
                    };
                    event_names.push(event.clone());
                    for group in groups {
                        cmd_count = cmd_count.saturating_add(hook_command_count_of(group));
                    }
                }
                if !valid {
                    continue;
                }
                (event_names, cmd_count)
            }
            Some(_) => continue,
        };
        if env_key_names.is_empty() && hook_command_count == 0 {
            continue;
        }
        reports.push(SettingsExposureReport {
            file: file.clone(),
            env_key_names,
            hook_event_names,
            hook_command_count,
        });
    }
    reports
}

/// Selected provider state passed to [`run_check`].
#[derive(Clone, Debug)]
pub enum CheckProviderInput {
    Valid { name: String, definition: Value },
    Problem { name: String, problem: String },
}

/// Cache env wrapper for [`run_check`].
pub struct CheckCredentialCacheEnv<'a> {
    pub port: &'a dyn CredentialCachePort,
    pub is_macos: bool,
    pub now_ms: u64,
}

fn cached_state_to_json(state: &CachedCredentialState) -> Value {
    let store = match state {
        CachedCredentialState::Empty { store }
        | CachedCredentialState::Unreadable { store, .. }
        | CachedCredentialState::Present { store, .. } => store.as_str(),
    };
    match state {
        CachedCredentialState::Empty { .. } => json!({ "store": store, "status": "empty" }),
        CachedCredentialState::Unreadable { reason, .. } => {
            json!({ "store": store, "status": "unreadable", "reason": reason })
        }
        CachedCredentialState::Present {
            fresh,
            age_ms,
            expires_in_ms,
            ..
        } => {
            let mut obj = Map::new();
            obj.insert("store".to_owned(), json!(store));
            obj.insert(
                "status".to_owned(),
                json!(if *fresh { "fresh" } else { "expired" }),
            );
            #[allow(clippy::cast_precision_loss)]
            obj.insert("ageMs".to_owned(), json!(*age_ms as f64));
            if let Some(exp) = expires_in_ms {
                #[allow(clippy::cast_precision_loss)]
                obj.insert("expiresInMs".to_owned(), json!(*exp as f64));
            }
            Value::Object(obj)
        }
    }
}

/// Provider portion of [`CredentialReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialProviderReport {
    Valid {
        name: String,
        credential: Option<CredentialSummary>,
        cached: Option<CachedCredentialState>,
    },
    Problem {
        name: String,
        problem: String,
    },
}

/// Credential summary report attached to [`CheckReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialReport {
    pub applies: &'static str, // "provider" | "identity" | "stored-login"
    pub provider: Option<CredentialProviderReport>,
    pub identity: Option<CredentialSummary>,
    pub identity_cached: Option<CachedCredentialState>,
}

impl CredentialReport {
    /// Serializes to `CheckCredentialSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("applies".to_owned(), Value::String(self.applies.to_owned()));
        if let Some(ref prov) = self.provider {
            let prov_json = match prov {
                CredentialProviderReport::Problem { name, problem } => {
                    json!({ "name": name, "problem": problem })
                }
                CredentialProviderReport::Valid {
                    name,
                    credential,
                    cached,
                } => {
                    let mut m = Map::new();
                    m.insert("name".to_owned(), Value::String(name.clone()));
                    if let Some(c) = credential {
                        m.insert("credential".to_owned(), c.to_json());
                    }
                    if let Some(cs) = cached {
                        m.insert("cached".to_owned(), cached_state_to_json(cs));
                    }
                    Value::Object(m)
                }
            };
            obj.insert("provider".to_owned(), prov_json);
        }
        if let Some(ref id_cred) = self.identity {
            obj.insert("identity".to_owned(), id_cred.to_json());
        }
        if let Some(ref id_cached) = self.identity_cached {
            obj.insert("identityCached".to_owned(), cached_state_to_json(id_cached));
        }
        Value::Object(obj)
    }
}

/// Borrowed login entry attached to [`CheckReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckBorrowedLogin {
    pub from: String,
    pub features: Vec<String>,
    pub sessions: Option<Value>,
}

impl CheckBorrowedLogin {
    /// Serializes to JSON matching `CheckBorrowedLogin`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("from".to_owned(), Value::String(self.from.clone()));
        obj.insert("features".to_owned(), json!(self.features));
        if let Some(ref sessions) = self.sessions {
            obj.insert("sessions".to_owned(), sessions.clone());
        }
        Value::Object(obj)
    }
}

/// Candidate entry inside [`PoolPickReport`].
#[derive(Clone, Debug, PartialEq)]
pub struct PoolPickCandidateView {
    pub identity: String,
    pub class: CandidateClass,
    pub score: Option<f64>,
    pub score_window: Option<ScoreWindow>,
    pub feasible: bool,
    pub blocked_until: Option<String>,
    pub plan: PlanClass,
    pub provider: Option<String>,
    pub reasons: Vec<String>,
}

impl PoolPickCandidateView {
    /// Converts a ranked [`Candidate`] into its wire view.
    #[must_use]
    pub fn from_candidate(c: &Candidate) -> Self {
        Self {
            identity: c.identity.clone(),
            class: c.class,
            score: c.score,
            score_window: c.score_window,
            feasible: c.feasible,
            blocked_until: c.blocked_until_ms.and_then(iso_of),
            plan: c.plan.clone(),
            provider: c.provider.clone(),
            reasons: c.reasons.clone(),
        }
    }

    /// Serializes to `PoolPickCandidateViewSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        obj.insert(
            "class".to_owned(),
            Value::String(self.class.as_str().to_owned()),
        );
        if let Some(score) = self.score {
            obj.insert("score".to_owned(), json!(score));
        }
        if let Some(sw) = self.score_window {
            let sw_str = match sw {
                ScoreWindow::FiveHour => "fiveHour",
                ScoreWindow::SevenDay => "sevenDay",
            };
            obj.insert("scoreWindow".to_owned(), Value::String(sw_str.to_owned()));
        }
        obj.insert("feasible".to_owned(), json!(self.feasible));
        if let Some(ref until) = self.blocked_until {
            obj.insert("blockedUntil".to_owned(), Value::String(until.clone()));
        }
        let plan_json = match &self.plan {
            PlanClass::Subscription {
                capacity,
                recognised,
                tier,
            } => {
                let mut m = Map::new();
                m.insert("kind".to_owned(), json!("subscription"));
                m.insert("capacity".to_owned(), json!(*capacity));
                m.insert("recognised".to_owned(), json!(*recognised));
                if let Some(t) = tier {
                    m.insert("tier".to_owned(), json!(t));
                }
                Value::Object(m)
            }
            PlanClass::PayPerUse { tier } => {
                let mut m = Map::new();
                m.insert("kind".to_owned(), json!("pay-per-use"));
                if let Some(t) = tier {
                    m.insert("tier".to_owned(), json!(t));
                }
                Value::Object(m)
            }
        };
        obj.insert("plan".to_owned(), plan_json);
        if let Some(ref prov) = self.provider {
            obj.insert("provider".to_owned(), json!(prov));
        }
        obj.insert("reasons".to_owned(), json!(self.reasons));
        Value::Object(obj)
    }
}

/// Report printed by `agent-shim pool pick --json` and embedded in [`CheckReport`].
#[derive(Clone, Debug, PartialEq)]
pub struct PoolPickReport {
    pub pool: String,
    pub directory: String,
    pub pick: Option<String>,
    pub candidates: Vec<PoolPickCandidateView>,
    pub missing: Vec<String>,
    pub earliest_return: Option<(String, String)>,
    pub moved_off: Option<(String, String)>,
    pub sticky_problem: Option<String>,
}

impl PoolPickReport {
    /// Builds a [`PoolPickReport`] from a completed [`PoolRanking`].
    #[must_use]
    pub fn from_ranking(
        pool: &str,
        directory: &str,
        ranking: &PoolRanking,
        missing: Vec<String>,
        sticky_problem: Option<String>,
    ) -> Self {
        Self {
            pool: pool.to_owned(),
            directory: directory.to_owned(),
            pick: ranking.pick.as_ref().map(|c| c.identity.clone()),
            candidates: ranking
                .candidates
                .iter()
                .map(PoolPickCandidateView::from_candidate)
                .collect(),
            missing,
            earliest_return: ranking
                .earliest_return
                .as_ref()
                .and_then(|er| iso_of(er.at_ms).map(|at| (er.identity.clone(), at))),
            moved_off: ranking
                .moved_off
                .as_ref()
                .map(|m| (m.identity.clone(), m.reason.clone())),
            sticky_problem,
        }
    }

    /// Serializes to `PoolPickReport` (`schema/PoolPickReport.schema.json`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("pool".to_owned(), Value::String(self.pool.clone()));
        obj.insert(
            "directory".to_owned(),
            Value::String(self.directory.clone()),
        );
        if let Some(ref pick) = self.pick {
            obj.insert("pick".to_owned(), Value::String(pick.clone()));
        }
        obj.insert(
            "candidates".to_owned(),
            Value::Array(
                self.candidates
                    .iter()
                    .map(PoolPickCandidateView::to_json)
                    .collect(),
            ),
        );
        obj.insert("missing".to_owned(), json!(self.missing));
        if let Some((ref id, ref at)) = self.earliest_return {
            obj.insert(
                "earliestReturn".to_owned(),
                json!({ "identity": id, "at": at }),
            );
        }
        if let Some((ref id, ref reason)) = self.moved_off {
            obj.insert(
                "movedOff".to_owned(),
                json!({ "identity": id, "reason": reason }),
            );
        }
        if let Some(ref problem) = self.sticky_problem {
            obj.insert("stickyProblem".to_owned(), Value::String(problem.clone()));
        }
        Value::Object(obj)
    }
}

/// Claude Code version status reported by `check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeVersionReport {
    pub pinned: Option<(PinnedClaudeVersion, bool)>,
    pub highest_installed: Option<String>,
    pub installed: Vec<String>,
}

impl ClaudeVersionReport {
    /// Serializes to `CheckClaudeVersionSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some((ref pin, installed)) = self.pinned {
            obj.insert(
                "pinned".to_owned(),
                json!({
                    "version": pin.version,
                    "source": pin.source.as_str(),
                    "installed": installed,
                }),
            );
        }
        if let Some(ref highest) = self.highest_installed {
            obj.insert(
                "highestInstalled".to_owned(),
                Value::String(highest.clone()),
            );
        }
        obj.insert("installed".to_owned(), json!(self.installed));
        Value::Object(obj)
    }
}

/// Selected HTTP provider reachability summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderReachabilityReport {
    Ok {
        name: String,
        base_url: String,
    },
    Failed {
        name: String,
        base_url: String,
        message: String,
    },
}

impl ProviderReachabilityReport {
    /// Whether the probe succeeded.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// Serializes to `CheckProviderReachabilitySchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Ok { name, base_url } => {
                json!({ "name": name, "baseUrl": base_url, "ok": true })
            }
            Self::Failed {
                name,
                base_url,
                message,
            } => json!({ "name": name, "baseUrl": base_url, "ok": false, "message": message }),
        }
    }
}

/// Route overrides read input / report state in [`CheckReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckRouteOverrides {
    Applying(Vec<ApplyingOverride>),
    Fault(String),
}

impl CheckRouteOverrides {
    /// Serializes to `CheckReport.routeOverrides`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Fault(fault) => json!({ "fault": fault }),
            Self::Applying(list) => json!({
                "applying": list.iter().map(|entry| {
                    json!({
                        "model": entry.model,
                        "target": entry.target,
                        "scope": entry.scope,
                        "outranks": entry.outranks.iter().map(|o| {
                            json!({ "scope": o.scope, "target": o.target })
                        }).collect::<Vec<_>>(),
                    })
                }).collect::<Vec<_>>()
            }),
        }
    }
}

/// Pure inputs to [`run_check`].
pub struct RunCheckParams<'a> {
    pub is_codex: bool,
    pub home: &'a str,
    pub claude_home: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub config_dir_escape_hatch: bool,
    pub facts: &'a EntryFacts,
    pub cascade: &'a CascadeInput<'a>,
    pub classification_defaults: &'a Value,
    pub classification_overlay: Option<&'a Value>,
    pub identity_name: Option<&'a str>,
    pub identity_id: Option<&'a str>,
    /// One of `IDENTITY_DECISION_SOURCES` (`config-dir-escape-hatch`, `argv`, `env`, `directory-pin`, `active-identity-file`, `none`).
    pub identity_source: &'a str,
    pub borrowed_logins: Vec<CheckBorrowedLogin>,
    pub pool_pick: Option<PoolPickReport>,
    pub config_profile_name: Option<&'a str>,
    /// One of `CONFIG_PROFILE_DECISION_SOURCES` (`cli-flag`, `env`, `directory-rule`, `identity-default`, `global-default`, `none`).
    pub config_profile_source: &'a str,
    /// Resolved identity config object (validated `Identity`), if one exists.
    pub identity_config: Option<&'a Value>,
    pub settings_files: &'a BTreeMap<String, String>,
    pub command_run: Option<&'a dyn CommandRunPort>,
    pub farm_root: Option<&'a str>,
    pub is_darwin: bool,
    pub provider: Option<&'a CheckProviderInput>,
    pub installed_claude_versions: Option<&'a [String]>,
    pub credential_cache: Option<&'a CheckCredentialCacheEnv<'a>>,
    pub probe_base_url: Option<BaseUrlProbe<'a>>,
    /// Pre-read `route-overrides.json`: `Some(Ok(table))` or `Some(Err(fault))`.
    pub route_overrides: Option<Result<&'a Value, &'a str>>,
}

/// Full output of [`run_check`].
pub struct CheckReport {
    pub identity_name: Option<String>,
    pub identity_source: String,
    pub borrowed_logins: Vec<CheckBorrowedLogin>,
    pub pool_pick: Option<PoolPickReport>,
    pub config_profile_name: Option<String>,
    pub config_profile_source: String,
    pub resolved: ResolvedState,
    pub decision_lines: Vec<String>,
    pub project_encoding_ambiguities: Vec<EncodingAmbiguity>,
    pub ambient_credential: AmbientCredentialGuardResult,
    pub keychain: Option<KeychainLookupResult>,
    pub settings_exposure: Vec<SettingsExposureReport>,
    pub credential: CredentialReport,
    pub claude_version: Option<ClaudeVersionReport>,
    pub provider_reachability: Option<ProviderReachabilityReport>,
    pub route_overrides: Option<CheckRouteOverrides>,
}

pub(crate) fn parse_credential_block(val: &Value) -> Option<CredentialBlock> {
    let obj = val.as_object()?;
    let target = match obj.get("target") {
        None => None,
        Some(v) => Some(match v.as_str()? {
            "bearer" => CredentialTarget::Bearer,
            "apiKey" => CredentialTarget::ApiKey,
            "oauthToken" => CredentialTarget::OauthToken,
            _ => return None,
        }),
    };
    let sources_arr = obj.get("sources")?.as_array()?;
    if sources_arr.is_empty() {
        return None;
    }
    let mut sources = Vec::with_capacity(sources_arr.len());
    for item in sources_arr {
        sources.push(parse_credential_source(item)?);
    }
    let cache = match obj.get("cache") {
        None => None,
        Some(cache_val) => {
            let cache_obj = cache_val.as_object()?;
            let ttl = match cache_obj.get("ttl") {
                None => None,
                Some(v) => Some(v.as_str()?.to_owned()),
            };
            let store = match cache_obj.get("store") {
                None => None,
                Some(v) => Some(match v.as_str()? {
                    "file" => CredentialCacheStore::File,
                    "keychain" => CredentialCacheStore::Keychain,
                    _ => return None,
                }),
            };
            Some(CredentialCacheConfig { ttl, store })
        }
    };
    Some(CredentialBlock {
        target,
        sources,
        cache,
    })
}

fn cached_state(
    cache_env: Option<&CheckCredentialCacheEnv<'_>>,
    owner: &str,
    block: &CredentialBlock,
) -> Option<CachedCredentialState> {
    let env = cache_env?;
    let cfg: &CredentialCacheConfig = block.cache.as_ref()?;
    Some(describe_cached_credential(
        env.port,
        env.is_macos,
        owner,
        cfg,
        env.now_ms,
    ))
}

pub(crate) fn is_router_provider(provider_def: &Value) -> bool {
    provider_def.get("kind").and_then(Value::as_str) == Some("router")
}

pub(crate) fn is_http_provider(provider_def: &Value) -> bool {
    let kind = provider_def
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    kind == "http"
        && provider_def
            .get("baseUrl")
            .and_then(Value::as_str)
            .is_some()
}

fn build_credential_report(
    provider: Option<&CheckProviderInput>,
    identity_config: Option<&Value>,
    identity_id: Option<&str>,
    cache_env: Option<&CheckCredentialCacheEnv<'_>>,
) -> CredentialReport {
    let id_block = identity_config
        .and_then(|v| v.get("credential"))
        .and_then(parse_credential_block);
    let identity_summary = id_block.as_ref().map(summarise_credential);
    let identity_cached = match (&id_block, identity_id) {
        (Some(block), Some(id)) => cached_state(cache_env, &identity_cache_key(id), block),
        _ => None,
    };
    let provider_report = provider.map(|p| match p {
        CheckProviderInput::Problem { name, problem } => CredentialProviderReport::Problem {
            name: name.clone(),
            problem: problem.clone(),
        },
        CheckProviderInput::Valid { name, definition } => {
            let block = if is_router_provider(definition) {
                None
            } else {
                definition
                    .get("credential")
                    .and_then(parse_credential_block)
            };
            let cred = block.as_ref().map(summarise_credential);
            let cached = block
                .as_ref()
                .and_then(|b| cached_state(cache_env, &format!("provider {name}"), b));
            CredentialProviderReport::Valid {
                name: name.clone(),
                credential: cred,
                cached,
            }
        }
    });
    let applies = if provider.is_some() {
        "provider"
    } else if identity_summary.is_some() {
        "identity"
    } else {
        "stored-login"
    };
    CredentialReport {
        applies,
        provider: provider_report,
        identity: identity_summary,
        identity_cached,
    }
}

fn build_claude_version_report(
    env: &BTreeMap<String, String>,
    installed: Option<&[String]>,
    cascade_pin: Option<&str>,
) -> Result<Option<ClaudeVersionReport>, String> {
    let Some(installed_slice) = installed else {
        return Ok(None);
    };
    let pin = resolve_claude_version(None, env, cascade_pin).map_err(|e| e.to_string())?;
    let highest_installed = installed_slice.last().cloned();
    let pinned = pin.map(|p| {
        let is_inst = installed_slice.iter().any(|v| v == &p.version);
        (p, is_inst)
    });
    Ok(Some(ClaudeVersionReport {
        pinned,
        highest_installed,
        installed: installed_slice.to_vec(),
    }))
}

fn build_provider_reachability(
    provider: Option<&CheckProviderInput>,
    probe: Option<BaseUrlProbe<'_>>,
) -> Option<ProviderReachabilityReport> {
    let probe_fn = probe?;
    let CheckProviderInput::Valid { name, definition } = provider? else {
        return None;
    };
    if !is_http_provider(definition) {
        return None;
    }
    let raw_url = definition.get("baseUrl").and_then(Value::as_str)?;
    let shown = display_base_url(raw_url);
    let timeout = provider_connect_timeout_ms(definition);
    match probe_provider_reachability(name, raw_url, timeout, probe_fn) {
        ProviderReachability::Ok => Some(ProviderReachabilityReport::Ok {
            name: name.clone(),
            base_url: shown,
        }),
        ProviderReachability::Failed(message) => Some(ProviderReachabilityReport::Failed {
            name: name.clone(),
            base_url: shown,
            message,
        }),
    }
}

/// Evaluates the full `agent-shim check` report purely from pre-loaded facts and cascade inputs.
///
/// # Errors
///
/// Returns a usage/settings error string if env flags or statusline settings fail validation.
pub fn run_check(params: &RunCheckParams<'_>) -> Result<CheckReport, String> {
    let is_codex = params.is_codex
        || params
            .identity_config
            .and_then(|v| v.get("agent"))
            .and_then(Value::as_str)
            == Some("codex");

    let resolved = resolve_decisions(&ResolveDecisionsInput {
        facts: params.facts,
        claude_home: params.claude_home,
        cascade: params.cascade,
        defaults: params.classification_defaults,
        overlay: params.classification_overlay,
    })
    .map_err(|e| e.message())?;

    let mut decisions_sorted: Vec<&Decision> = resolved.decisions.iter().map(|(_, d)| d).collect();
    decisions_sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let decision_lines = decisions_sorted
        .into_iter()
        .map(|d| format_decision(d, &resolved.flattened))
        .collect();

    let project_encoding_ambiguities = flag_ambiguous_encodings(&resolved.flattened, params.facts);

    let guard_env = launch_environment(params.env, params.config_dir_escape_hatch);
    let allow_ambient = params
        .identity_config
        .and_then(|v| v.get("allowAmbientCredential"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ambient_credential = if is_codex {
        codex_credential_guard(params.env, allow_ambient)?
    } else {
        let override_flag = parse_env_bool(
            "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL",
            guard_env
                .get("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL")
                .map(String::as_str),
        )? == Some(true);
        evaluate_ambient_credential_guard(
            &guard_env,
            allow_ambient,
            override_flag,
            params.identity_name,
            false,
            None,
        )
    };

    let settings_shared = resolved
        .flattened
        .categories
        .iter()
        .rfind(|(k, _)| k == "settings")
        .is_none_or(|(_, v)| *v);
    let settings_exposure = inspect_settings_exposure(settings_shared, params.settings_files);

    let keychain = if !is_codex && params.is_darwin {
        match (params.command_run, params.farm_root) {
            (Some(run), Some(root)) => Some(lookup_keychain_service(run, root)),
            _ => None,
        }
    } else {
        None
    };

    let cascade_pin = resolved
        .flattened
        .launch
        .get("claudeVersion")
        .and_then(Value::as_str);
    let claude_version = if is_codex {
        None
    } else {
        build_claude_version_report(params.env, params.installed_claude_versions, cascade_pin)?
    };

    let provider_reachability = build_provider_reachability(params.provider, params.probe_base_url);
    let credential = build_credential_report(
        params.provider,
        params.identity_config,
        params.identity_id,
        params.credential_cache,
    );
    let provider_name = params.provider.map(|p| match p {
        CheckProviderInput::Valid { name, .. } | CheckProviderInput::Problem { name, .. } => {
            name.as_str()
        }
    });
    let route_overrides = params.route_overrides.map(|res| match res {
        Err(fault) => CheckRouteOverrides::Fault(fault.to_owned()),
        Ok(table) => CheckRouteOverrides::Applying(applying_overrides(
            table,
            &OverrideScopeIds {
                session_id: None,
                identity: params.identity_name,
                provider: provider_name,
            },
        )),
    });

    Ok(CheckReport {
        identity_name: params.identity_name.map(str::to_owned),
        identity_source: params.identity_source.to_owned(),
        borrowed_logins: params.borrowed_logins.clone(),
        pool_pick: params.pool_pick.clone(),
        config_profile_name: params.config_profile_name.map(str::to_owned),
        config_profile_source: params.config_profile_source.to_owned(),
        resolved,
        decision_lines,
        project_encoding_ambiguities,
        ambient_credential,
        keychain,
        settings_exposure,
        credential,
        claude_version,
        provider_reachability,
        route_overrides,
    })
}

/// Renders a [`CheckReport`] to plain-text output lines matching `src/checkReport.ts`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn format_check_report(report: &CheckReport) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "Identity: {} ({})",
        report.identity_name.as_deref().unwrap_or("(none)"),
        report.identity_source
    ));
    for loan in &report.borrowed_logins {
        lines.push(format!(
            "Borrows the login of {} for {}.",
            loan.from,
            loan.features.join(", ")
        ));
    }
    if let Some(ref pool) = report.pool_pick {
        let top = pool
            .pick
            .as_ref()
            .and_then(|p| pool.candidates.iter().find(|c| c.identity == *p));
        let desc = match top {
            None => ", every member is refused right now".to_owned(),
            Some(c) => format!(", would pick {} ({})", c.identity, c.reasons.join("; ")),
        };
        lines.push(format!("Pool: {}{desc}", pool.pool));
    }
    lines.push(format!(
        "Configuration profile: {} ({})",
        report.config_profile_name.as_deref().unwrap_or("(none)"),
        report.config_profile_source
    ));

    lines.push(String::new());
    lines.push("Layers (shallowest/earliest first):".to_owned());
    for layer in &report.resolved.assembled.layers {
        lines.push(format!(
            "  [{}] {}: {}",
            layer.id,
            layer.kind.name(),
            layer.source
        ));
    }

    lines.push(String::new());
    lines.push("Resolved entries:".to_owned());
    if report.decision_lines.is_empty() {
        lines.push("  (nothing in the canonical home to report)".to_owned());
    }
    for line in &report.decision_lines {
        lines.push(format!("  {line}"));
    }

    if !report.project_encoding_ambiguities.is_empty() {
        lines.push(String::new());
        lines.push("Ambiguous history/projects/ encodings:".to_owned());
        for amb in &report.project_encoding_ambiguities {
            let reason_str = match amb.reason {
                crate::resolve::projects::AmbiguityReason::LossyCharacters => "lossy-characters",
                crate::resolve::projects::AmbiguityReason::CollidesWithSiblingPattern => {
                    "collides-with-sibling-pattern"
                }
            };
            lines.push(format!(
                "  \"{}\" -> \"{}\" ({reason_str}): {}",
                amb.fragment, amb.encoded, amb.detail
            ));
        }
    }

    if !report.resolved.diagnostics.is_empty() {
        lines.push(String::new());
        lines.push("Diagnostics:".to_owned());
        for diag in &report.resolved.diagnostics {
            lines.push(format!(
                "  [{}] {}: {}",
                diag.severity.name(),
                diag.code,
                diag.message
            ));
        }
    }

    lines.push(String::new());
    lines.push("Credential (source kinds and targets only, never values):".to_owned());
    if let Some(ref prov) = report.credential.provider {
        match prov {
            CredentialProviderReport::Problem { name, problem } => {
                lines.push(format!("  Provider {name}: unusable: {problem}"));
            }
            CredentialProviderReport::Valid {
                name,
                credential,
                cached,
            } => {
                let cred_part = credential
                    .as_ref()
                    .map_or_else(String::new, format_credential_summary);
                let cache_part = cached.as_ref().map_or_else(String::new, |cs| {
                    format!("; {}", format_cached_credential_state(cs))
                });
                lines.push(format!("  Provider {name}: {cred_part}{cache_part}"));
            }
        }
    }
    if let Some(ref id_cred) = report.credential.identity {
        let id_name = report.identity_name.as_deref().unwrap_or("(none)");
        let cache_part = report
            .credential
            .identity_cached
            .as_ref()
            .map_or_else(String::new, |cs| {
                format!("; {}", format_cached_credential_state(cs))
            });
        let unused = if report.credential.applies == "provider" {
            " (not used: the provider's credential applies)"
        } else {
            ""
        };
        lines.push(format!(
            "  Identity {id_name}: {}{cache_part}{unused}",
            format_credential_summary(id_cred)
        ));
    }
    if report.credential.applies == "stored-login" {
        lines.push("  The identity's stored login (no credential block applies).".to_owned());
    }

    if let Some(ref reach) = report.provider_reachability {
        lines.push(String::new());
        lines.push("Provider reachability:".to_owned());
        match reach {
            ProviderReachabilityReport::Ok { name, base_url } => {
                lines.push(format!("  Provider {name}: {base_url} accepts connections"));
            }
            ProviderReachabilityReport::Failed { message, .. } => {
                lines.push(format!("  [FAIL] {message}"));
            }
        }
    }

    if let Some(ref cv) = report.claude_version {
        lines.push(String::new());
        lines.push("Claude Code version:".to_owned());
        if let Some((ref pin, is_inst)) = cv.pinned {
            if is_inst {
                lines.push(format!(
                    "  {}, pinned by the {} (installed)",
                    pin.version,
                    pin.source.as_str()
                ));
            } else {
                let inst = if cv.installed.is_empty() {
                    "none".to_owned()
                } else {
                    cv.installed.join(", ")
                };
                lines.push(format!(
                    "  {}, pinned by the {}, but NOT installed; a launch here fails. Installed: {inst}",
                    pin.version,
                    pin.source.as_str()
                ));
            }
        } else {
            match &cv.highest_installed {
                None => lines.push(
                    "  none installed in the versions directory (a launch falls back to a claude on PATH)".to_owned(),
                ),
                Some(highest) => lines.push(format!(
                    "  {highest} (the highest installed; nothing pins a version)"
                )),
            }
        }
    }

    lines.push(String::new());
    lines.push("Ambient-credential exposure:".to_owned());
    match &report.ambient_credential {
        AmbientCredentialGuardResult::Ok => lines.push(format!(
            "  OK — none of {} is set to a non-empty value.",
            AMBIENT_CREDENTIAL_VARS.join(", ")
        )),
        AmbientCredentialGuardResult::Blocked { message, .. } => {
            let indented = message
                .split('\n')
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            lines.push(indented);
        }
    }

    if let Some(ref ro) = report.route_overrides {
        lines.push(String::new());
        lines.push(
            "Route overrides (the main loop's requests for these names are routed by the target):"
                .to_owned(),
        );
        match ro {
            CheckRouteOverrides::Fault(fault) => lines.push(format!(
                "  {fault}: the front door refuses the main loop's requests for Claude names until it is fixed (agent-shim doctor)."
            )),
            CheckRouteOverrides::Applying(list) if list.is_empty() => {
                lines.push("  none apply here.".to_owned());
            }
            CheckRouteOverrides::Applying(list) => {
                for entry in list {
                    let outranked = if entry.outranks.is_empty() {
                        String::new()
                    } else {
                        let parts: Vec<String> = entry
                            .outranks
                            .iter()
                            .map(|o| format!("{} -> {}", o.scope, o.target))
                            .collect();
                        format!(" (outranks {})", parts.join(", "))
                    };
                    lines.push(format!(
                        "  {} -> {} [{}]{outranked}",
                        entry.model, entry.target, entry.scope
                    ));
                }
            }
        }
    }

    if let Some(ref kc) = report.keychain {
        lines.push(String::new());
        lines.push("macOS Keychain:".to_owned());
        lines.push(format!("  {}", kc.note));
    }

    if !report.settings_exposure.is_empty() {
        lines.push(String::new());
        lines.push("Settings exposure (names and counts only, never values):".to_owned());
        for exposure in &report.settings_exposure {
            lines.push(format!(
                "  {}: {} env key(s) [{}], {} hook event(s) [{}], {} hook command(s)",
                exposure.file,
                exposure.env_key_names.len(),
                exposure.env_key_names.join(", "),
                exposure.hook_event_names.len(),
                exposure.hook_event_names.join(", "),
                exposure.hook_command_count
            ));
        }
    }

    lines
}

/// Serializes [`CheckReport`] to JSON matching `CheckReportJsonSchema`.
#[must_use]
pub fn check_report_to_json(report: &CheckReport) -> Value {
    let mut decisions: Vec<&Decision> = report.resolved.decisions.iter().map(|(_, d)| d).collect();
    decisions.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let layers: Vec<Value> = report
        .resolved
        .assembled
        .layers
        .iter()
        .map(|layer| {
            json!({
                "id": layer.id,
                "kind": layer.kind.name(),
                "source": layer.source,
            })
        })
        .collect();

    let entries: Vec<Value> = decisions
        .into_iter()
        .map(|d| {
            let mut obj = Map::new();
            obj.insert("path".to_owned(), json!(d.rel_path));
            obj.insert("shared".to_owned(), json!(d.shared));
            let via_str = match d.via {
                Via::SecretFloor => "secret-floor",
                Via::Unclassified => "unclassified",
                Via::EntryRule => "entry-rule",
                Via::CategoryOverride => "category-override",
                Via::CategoryDefault => "category-default",
            };
            obj.insert("via".to_owned(), json!(via_str));
            obj.insert(
                "category".to_owned(),
                d.category.map_or(Value::Null, |c| json!(c)),
            );
            if let Some(rule_idx) = d.rule
                && let Some((_, rule)) = report.resolved.flattened.rules.get(rule_idx)
            {
                obj.insert(
                    "rule".to_owned(),
                    json!({ "key": rule.raw_key, "layer": rule.layer }),
                );
            }
            if !d.eliminated.is_empty() {
                let eliminated: Vec<Value> = d
                    .eliminated
                    .iter()
                    .filter_map(|e| {
                        report
                            .resolved
                            .flattened
                            .rules
                            .get(e.rule)
                            .map(|(_, r)| json!({ "key": r.raw_key, "failed": e.failed }))
                    })
                    .collect();
                obj.insert("eliminated".to_owned(), Value::Array(eliminated));
            }
            Value::Object(obj)
        })
        .collect();

    let mut out = Map::new();
    out.insert(
        "identity".to_owned(),
        json!({
            "name": report.identity_name,
            "source": report.identity_source,
        }),
    );
    if !report.borrowed_logins.is_empty() {
        out.insert(
            "borrowedLogins".to_owned(),
            Value::Array(
                report
                    .borrowed_logins
                    .iter()
                    .map(CheckBorrowedLogin::to_json)
                    .collect(),
            ),
        );
    }
    if let Some(ref pool) = report.pool_pick {
        out.insert("pool".to_owned(), pool.to_json());
    }
    out.insert(
        "configProfile".to_owned(),
        json!({
            "name": report.config_profile_name,
            "source": report.config_profile_source,
        }),
    );
    out.insert("layers".to_owned(), Value::Array(layers));
    out.insert("entries".to_owned(), Value::Array(entries));
    out.insert(
        "projectEncodingAmbiguities".to_owned(),
        Value::Array(
            report
                .project_encoding_ambiguities
                .iter()
                .map(EncodingAmbiguity::to_json)
                .collect(),
        ),
    );
    out.insert(
        "diagnostics".to_owned(),
        Value::Array(
            report
                .resolved
                .diagnostics
                .iter()
                .map(crate::resolve::types::Diagnostic::to_json)
                .collect(),
        ),
    );
    out.insert(
        "ambientCredential".to_owned(),
        report.ambient_credential.to_json(),
    );
    if let Some(ref kc) = report.keychain {
        out.insert("keychain".to_owned(), kc.to_json());
    }
    out.insert(
        "settingsExposure".to_owned(),
        Value::Array(
            report
                .settings_exposure
                .iter()
                .map(SettingsExposureReport::to_json)
                .collect(),
        ),
    );
    out.insert("credential".to_owned(), report.credential.to_json());
    if let Some(ref cv) = report.claude_version {
        out.insert("claudeVersion".to_owned(), cv.to_json());
    }
    if let Some(ref pr) = report.provider_reachability {
        out.insert("providerReachability".to_owned(), pr.to_json());
    }
    if let Some(ref ro) = report.route_overrides {
        out.insert("routeOverrides".to_owned(), ro.to_json());
    }
    Value::Object(out)
}

/// Whether `check --strict` fails on `report`.
#[must_use]
pub fn check_report_has_warnings(report: &CheckReport) -> bool {
    let diag_warn = report
        .resolved
        .diagnostics
        .iter()
        .any(|d| d.severity != crate::resolve::types::Severity::Info);
    let provider_problem = matches!(
        report.credential.provider,
        Some(CredentialProviderReport::Problem { .. })
    );
    let reach_fail = report
        .provider_reachability
        .as_ref()
        .is_some_and(|r| !r.is_ok());
    let pin_missing = report
        .claude_version
        .as_ref()
        .and_then(|c| c.pinned.as_ref())
        .is_some_and(|(_, installed)| !*installed);
    let route_fault = matches!(report.route_overrides, Some(CheckRouteOverrides::Fault(_)));

    diag_warn
        || !report.project_encoding_ambiguities.is_empty()
        || !report.ambient_credential.is_ok()
        || provider_problem
        || reach_fail
        || pin_missing
        || route_fault
}

/// Converts a `CheckReport` validation/config problem into a printable display error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReportError(pub String);

impl fmt::Display for CheckReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Computes which `descend` policy `run_check` uses alongside [`descend_policy`].
#[must_use]
pub fn default_classification_defaults() -> Value {
    json!({
        ".credentials.json": "secret",
        "projects": "history",
        "skills": "knowledge",
        "settings.json": "settings",
        "settings.local.json": "settings"
    })
}

/// Redacts credentials and query parameters from `url` inside `text`.
#[must_use]
pub fn redact_url_in(text: &str, url: &str, _parse_url: Option<UrlParser<'_>>) -> String {
    let shown = display_base_url(url);
    text.replace(url, &shown)
}

/// Helper building an empty `CascadeInput` without layers, primarily for embedded callers/tests.
#[must_use]
pub fn empty_cascade_input<'a>(
    load_profile: &'a dyn Fn(&str) -> Option<crate::resolve::extends::ProfileSource>,
) -> CascadeInput<'a> {
    CascadeInput {
        global_config: None,
        base_config_profile: None,
        load_profile,
        levels: Vec::new(),
        cli_override: None,
    }
}

/// Computes the directory descend policy for `cascade` under `home`.
///
/// # Errors
///
/// Returns [`CheckReportError`] when any statusline layer in the cascade fails validation.
pub fn check_descend_policy(
    cascade: &CascadeInput<'_>,
    home: &str,
) -> Result<crate::resolve::walk_policy::DescendPolicy, CheckReportError> {
    let assembled = assemble_cascade(cascade);
    let flattened =
        flatten_layers(&assembled.layers, home).map_err(|e| CheckReportError(e.message()))?;
    Ok(descend_policy(
        flattened.rules.into_iter().map(|(_, rule)| rule).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::decide::EntryFact;
    use crate::runtime_shapes::check_report_result;

    #[test]
    fn bool_parsing_and_custom_headers_and_injected_marker() {
        assert_eq!(parse_bool_word("true"), Some(true));
        assert_eq!(parse_bool_word("0"), Some(false));
        assert_eq!(parse_bool_word("yes"), None);
        assert_eq!(parse_env_bool("FLAG", Some("")), Ok(None));
        assert!(parse_env_bool("FLAG", Some("yes")).is_err());

        let merged = merge_anthropic_custom_headers(
            &[Some("x-user: a\nx-agent-shim-identity: old")],
            &[CustomHeaderEntry {
                name: "x-agent-shim-identity".to_owned(),
                value: "work".to_owned(),
            }],
        );
        assert_eq!(merged, "x-user: a\nx-agent-shim-identity: work");

        let mut base = BTreeMap::new();
        base.insert("USER_VAR".to_owned(), "keep".to_owned());
        base.insert("NO_PROXY".to_owned(), "internal.corp".to_owned());

        let mut rec = InjectionRecorder::start(&base);
        rec.set("CLAUDE_CODE_OAUTH_TOKEN", "oauth-work-token");
        rec.set(
            "ANTHROPIC_CUSTOM_HEADERS",
            &merge_anthropic_custom_headers(
                &[base.get("ANTHROPIC_CUSTOM_HEADERS").map(String::as_str)],
                &[CustomHeaderEntry {
                    name: "x-agent-shim-session".to_owned(),
                    value: "sess-1".to_owned(),
                }],
            ),
        );
        rec.record_headers(&["x-agent-shim-session"]);
        rec.env
            .insert("NO_PROXY".to_owned(), "internal.corp,127.0.0.1".to_owned());
        rec.record_bypass_hosts("NO_PROXY", &["127.0.0.1"]);
        rec.finish();

        // Child launch using launch_environment strips injected token/header/host, keeps USER_VAR & internal.corp.
        let child_env = launch_environment(&rec.env, false);
        assert!(!child_env.contains_key(INJECTED_ENV));
        assert!(!child_env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!child_env.contains_key("ANTHROPIC_CUSTOM_HEADERS"));
        assert_eq!(child_env.get("USER_VAR").map(String::as_str), Some("keep"));
        assert_eq!(
            child_env.get("NO_PROXY").map(String::as_str),
            Some("internal.corp")
        );

        // Escape hatch preserves injected credentials.
        let escape_env = launch_environment(&rec.env, true);
        assert!(escape_env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    }

    #[test]
    fn display_base_url_and_reachability() {
        assert_eq!(
            display_base_url("https://user:secret@api.example.com:8443/v1?key=123#top"),
            "https://api.example.com:8443/v1"
        );
        assert_eq!(
            display_base_url("https://user:secret@api.example.com?key=123"),
            "https://api.example.com"
        );
        assert_eq!(
            display_base_url("https://api.example.com:443/"),
            "https://api.example.com/"
        );
        let msg = could_not_connect_message(
            "provider z",
            "https://tok@z.example.com?k=v",
            "connection refused",
        );
        assert_eq!(
            msg,
            "provider z could not connect to https://z.example.com: connection refused"
        );
    }

    #[test]
    fn settings_exposure_ambient_guards_and_full_check_report_schema() {
        let mut settings_files = BTreeMap::new();
        settings_files.insert(
            "settings.json".to_owned(),
            json!({
                "env": { "SECRET_TOKEN_NAME": "should-never-leak" },
                "hooks": {
                    "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo" }] }]
                }
            })
            .to_string(),
        );
        let exp = inspect_settings_exposure(true, &settings_files);
        assert_eq!(exp.len(), 1);
        assert_eq!(exp[0].env_key_names, vec!["SECRET_TOKEN_NAME"]);
        assert_eq!(exp[0].hook_command_count, 1);

        let facts = EntryFacts {
            now_ms: 1_700_000_000_000.0,
            home: "/home/u".to_owned(),
            branch: None,
            branch_detached: None,
            env: Vec::new(),
            entries: vec![
                ("skills".to_owned(), EntryFact::default()),
                (".credentials.json".to_owned(), EntryFact::default()),
            ],
        };
        let load_none = |_: &str| None;
        let cascade = empty_cascade_input(&load_none);
        let defaults = default_classification_defaults();
        let mut env = BTreeMap::new();
        env.insert("ANTHROPIC_API_KEY".to_owned(), "sk-secret-raw".to_owned());

        let fake_runner = FakeRun;
        struct FakeRun;
        impl CommandRunPort for FakeRun {
            fn run(&self, _program: &str, _args: &[&str]) -> CommandRunResult {
                CommandRunResult {
                    status: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                }
            }
        }

        let installed = vec!["2.1.287".to_owned(), "2.1.289".to_owned()];
        let report = run_check(&RunCheckParams {
            is_codex: false,
            home: "/home/u",
            claude_home: "/home/u/.claude",
            env: &env,
            config_dir_escape_hatch: false,
            facts: &facts,
            cascade: &cascade,
            classification_defaults: &defaults,
            classification_overlay: None,
            identity_name: Some("work"),
            identity_id: Some("work"),
            identity_source: "argv",
            borrowed_logins: vec![CheckBorrowedLogin {
                from: "home".to_owned(),
                features: vec!["artifacts".to_owned()],
                sessions: None,
            }],
            pool_pick: None,
            config_profile_name: Some("default"),
            config_profile_source: "global-default",
            identity_config: None,
            settings_files: &settings_files,
            command_run: Some(&fake_runner),
            farm_root: Some("/farm/work"),
            is_darwin: true,
            provider: None,
            installed_claude_versions: Some(&installed),
            credential_cache: None,
            probe_base_url: None,
            route_overrides: Some(Ok(
                &json!({ "schemaVersion": 1, "global": { "opus": "anthropic/claude-opus-4-1" } }),
            )),
        })
        .expect("check");

        assert!(check_report_has_warnings(&report));
        let rendered = format_check_report(&report).join("\n");
        assert!(!rendered.contains("sk-secret-raw"));
        assert!(!rendered.contains("should-never-leak"));
        assert!(rendered.contains("Borrows the login of home for artifacts."));

        let report_json = check_report_to_json(&report);
        assert!(!report_json.to_string().contains("sk-secret-raw"));
        let validated = check_report_result(&report_json);
        assert!(validated.is_ok(), "CheckReport shape failed: {validated:?}");
    }
}
