//! Pure `run_doctor` aggregator over pre-loaded files and host probes.
//!
//! Mirrors `src/doctorReport.ts` verbatim without touching the filesystem, network,
//! or child processes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::check_report::{
    CommandRunPort, ambient_credential_finding, decide_sign_in, keychain_has_item,
    parse_credential_block, probe_provider_reachabilities,
};
use crate::claude_shim::{ClaudeShimState, PathShadowStatus};
use crate::config_parse::{
    UrlParser, parse_config_profile, parse_directory_rules, parse_global_config, parse_identity,
    parse_provider,
};
use crate::config_schema::TimeZoneCheck;
use crate::config_shapes::category_classification_overlay_result;
use crate::config_store::{ConfigStoreError, describe_ignored_keys, strip_unknown_keys_and_parse};
use crate::credentials::cache::{
    CredentialCacheEnv, describe_cached_credential, format_cached_credential_state,
};
use crate::credentials::{CredentialBlock, describe_credential};
use crate::identity_records::IdentityRecord;
use crate::identity_rename::journal::{
    RenameJournalListing, describe_unfinished_rename, finishability_of,
};
use crate::legacy::{ENV_PREFIX, LEGACY_ENV_PREFIX};
use crate::pools::{pool_cycle_of, pool_member_identity, pool_name_of};
use crate::provider_files::legacy_provider_conversion;
use crate::resolve::extends::{ProfileSource, linearise_profile};
use crate::runtime_shapes::{
    front_door_state_result, headroom_state_result, provider_aliases_result, route_overrides_result,
};
use crate::selectors::SelectorPorts;
use crate::stores::identities::{
    UnreachableIdentityEntry, grant_scope_problem, identity_cache_key,
};
use crate::stores::providers::{alias_findings, describe_provider_endpoint};
use crate::stores::route_overrides::{
    RouteOverrideScope, route_override_doctor_findings_with_ports,
};
use crate::usage::windows::{
    AccountMetadata, UsageSnapshot, describe_account_holder, group_shared_logins, join_names,
    login_key_of, summarise_identity_account,
};
use crate::version_discovery::{
    ClaudeCodeVersionGate, DiscoveredClaudeBinary, claude_code_version_gate,
};

use super::checks::{
    DisplacedIdentityRecord, DoctorFarmLinksInput, DoctorHeadroomAllowlist,
    FrontDoorListenerReading, FrontDoorSessionSummary, FrontDoorSupervisorListing,
    RcSelfHostMintFacts, SIWC_PLAN_SCOPE, codex_identity_findings, describe_shared_login_members,
    identity_record_findings, is_moving_git_source, job_window_read_findings, models_findings,
    parse_siwc_file, pool_window_read_findings, push_catalogue_redirect_finding,
    push_farm_link_findings, push_front_door, push_front_door_readings, push_headroom_allowlist,
    push_keychain_findings, push_name_finding, push_refused_allowlist_file, received_windows,
    shared_login_members,
};

/// Legacy dotdir basename for the former `claude-use` installation.
pub const LEGACY_HOME_DIRNAME: &str = ".claude-use";

/// Ordered severity list.
pub const DOCTOR_SEVERITIES: [DoctorSeverity; 3] = [
    DoctorSeverity::Pass,
    DoctorSeverity::Warn,
    DoctorSeverity::Fail,
];

/// Severity level of one diagnostic finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorSeverity {
    Pass,
    Warn,
    Fail,
}

impl DoctorSeverity {
    /// Wire string (`"pass"`, `"warn"`, or `"fail"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// Ordered section list as declared in `DOCTOR_SECTIONS`.
pub const DOCTOR_SECTIONS: [DoctorSection; 20] = [
    DoctorSection::AmbientCredential,
    DoctorSection::BinaryDiscovery,
    DoctorSection::ClaudeShim,
    DoctorSection::PathResolution,
    DoctorSection::LegacyName,
    DoctorSection::ConfigProfile,
    DoctorSection::Identity,
    DoctorSection::SignIn,
    DoctorSection::FarmLinks,
    DoctorSection::Pool,
    DoctorSection::Provider,
    DoctorSection::Keychain,
    DoctorSection::DirectoryRules,
    DoctorSection::GlobalConfig,
    DoctorSection::CategoriesLocal,
    DoctorSection::ActiveIdentity,
    DoctorSection::Headroom,
    DoctorSection::Frontdoor,
    DoctorSection::Models,
    DoctorSection::RouteOverrides,
];

/// Diagnostic category of a doctor finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorSection {
    AmbientCredential,
    BinaryDiscovery,
    ClaudeShim,
    PathResolution,
    LegacyName,
    ConfigProfile,
    Identity,
    SignIn,
    FarmLinks,
    Pool,
    Provider,
    Keychain,
    DirectoryRules,
    GlobalConfig,
    CategoriesLocal,
    ActiveIdentity,
    Headroom,
    Frontdoor,
    Models,
    RouteOverrides,
}

impl DoctorSection {
    /// Wire section slug matching `DOCTOR_SECTIONS` in TypeScript.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AmbientCredential => "ambient-credential",
            Self::BinaryDiscovery => "binary-discovery",
            Self::ClaudeShim => "claude-shim",
            Self::PathResolution => "path-resolution",
            Self::LegacyName => "legacy-name",
            Self::ConfigProfile => "config-profile",
            Self::Identity => "identity",
            Self::SignIn => "sign-in",
            Self::FarmLinks => "farm-links",
            Self::Pool => "pool",
            Self::Provider => "provider",
            Self::Keychain => "keychain",
            Self::DirectoryRules => "directory-rules",
            Self::GlobalConfig => "global-config",
            Self::CategoriesLocal => "categories-local",
            Self::ActiveIdentity => "active-identity",
            Self::Headroom => "headroom",
            Self::Frontdoor => "frontdoor",
            Self::Models => "models",
            Self::RouteOverrides => "route-overrides",
        }
    }
}

/// One diagnostic line produced by [`run_doctor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorFinding {
    pub section: DoctorSection,
    pub subject: Option<String>,
    pub severity: DoctorSeverity,
    pub message: String,
    /// Whether the JSON form writes `subject` before `message`, as the Codex identity findings do; every other finding writes it last.
    pub subject_precedes_message: bool,
}

impl DoctorFinding {
    /// Serializes one finding into JSON matching `doctorReport.ts`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "section".to_owned(),
            Value::String(self.section.as_str().to_owned()),
        );
        obj.insert(
            "severity".to_owned(),
            Value::String(self.severity.as_str().to_owned()),
        );
        let subject = self
            .subject
            .as_ref()
            .map(|subject| Value::String(subject.clone()));
        let message = Value::String(self.message.clone());
        if self.subject_precedes_message {
            if let Some(subject) = subject {
                obj.insert("subject".to_owned(), subject);
            }
            obj.insert("message".to_owned(), message);
        } else {
            obj.insert("message".to_owned(), message);
            if let Some(subject) = subject {
                obj.insert("subject".to_owned(), subject);
            }
        }
        Value::Object(obj)
    }
}

/// Aggregate result returned by [`run_doctor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorReport {
    pub findings: Vec<DoctorFinding>,
    pub ok: bool,
}

/// Serializes [`DoctorReport`] to `{ findings, ok }`.
#[must_use]
pub fn doctor_report_to_json(report: &DoctorReport) -> Value {
    json!({
        "findings": report.findings.iter().map(DoctorFinding::to_json).collect::<Vec<_>>(),
        "ok": report.ok,
    })
}

/// Raw identity file input pre-loaded for [`run_doctor`].
#[derive(Clone, Debug, PartialEq)]
pub struct DoctorIdentityInput {
    pub name: String,
    pub id: String,
    pub path: String,
    pub raw: Option<String>,
    pub unreadable: Option<String>,
    pub farm_root: String,
    pub credentials_file_present: bool,
    pub account: Option<AccountMetadata>,
}

/// Raw configuration profile input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorConfigProfileInput {
    pub name: String,
    pub path: String,
    pub raw: Option<String>,
    pub unreadable: Option<String>,
}

/// Raw provider file input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorProviderInput {
    pub name: String,
    pub path: String,
    pub raw: Option<String>,
    pub unreadable: Option<String>,
}

/// Optional top-level configuration/state file input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorFileInput {
    pub path: String,
    pub raw: Option<String>,
    pub unreadable: Option<String>,
}

/// Pre-resolved result of locating the Claude Code executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoctorBinaryDiscovery {
    Ok(DiscoveredClaudeBinary),
    Err(String),
}

/// Pre-resolved `PATH` shadow statuses for `agent-shim` and optional `claude` shim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorPathResolution {
    pub own_executable_path: String,
    pub agent_shim: PathShadowStatus,
    pub claude: Option<PathShadowStatus>,
}

/// Pre-loaded `claude-shim.json` state and target existence.
#[derive(Clone, Debug, PartialEq)]
pub struct DoctorClaudeShimInput {
    pub state: Option<ClaudeShimState>,
    pub target_exists: bool,
    pub problem: Option<String>,
}

/// Pre-collected identity record diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctorIdentityRecordsInput {
    pub all: Vec<IdentityRecord>,
    pub displaced: Vec<DisplacedIdentityRecord>,
    pub name_renames: Vec<(String, String)>,
    pub stray_name_rename_files: Vec<String>,
}

/// Headroom state file and live daemon checks for [`run_doctor`].
pub struct DoctorHeadroomInput<'a> {
    pub state: DoctorFileInput,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub allowlist: Option<DoctorHeadroomAllowlist>,
}

/// Front-door state, supervisor listing, listeners, and RC mint facts.
pub struct DoctorFrontDoorInput {
    pub state: DoctorFileInput,
    pub supervisors: FrontDoorSupervisorListing,
    pub live_sessions: Vec<FrontDoorSessionSummary>,
    pub draining: Vec<u32>,
    pub listeners: Option<Vec<FrontDoorListenerReading>>,
    pub rc_self_host_mint: Option<RcSelfHostMintFacts>,
}

/// Callback building route-override [`SelectorPorts`] for an optional target directory.
pub type SelectorPortsFactory<'a> = &'a dyn Fn(Option<&str>) -> Box<dyn SelectorPorts>;

/// Pure inputs to [`run_doctor`].
pub struct RunDoctorParams<'a> {
    pub env: &'a BTreeMap<String, String>,
    pub is_time_zone: TimeZoneCheck<'a>,
    pub parse_url: UrlParser<'a>,
    pub installed_claude_versions: Option<&'a [String]>,
    pub credential_cache: Option<&'a CredentialCacheEnv<'a>>,
    pub chatgpt_sign_in: Option<&'a DoctorFileInput>,
    pub identities: &'a [DoctorIdentityInput],
    pub farm_links: Option<&'a [DoctorFarmLinksInput]>,
    pub usage_snapshots: Option<&'a BTreeMap<String, UsageSnapshot>>,
    pub config_profiles: &'a [DoctorConfigProfileInput],
    pub providers: &'a [DoctorProviderInput],
    pub provider_aliases: Option<&'a DoctorFileInput>,
    pub probe_base_urls: Option<crate::check_report::BatchUrlProbe<'a>>,
    pub catalogue_redirects: Option<&'a BTreeMap<String, String>>,
    pub rename_journals: Option<&'a RenameJournalListing>,
    pub unreachable_identities: Option<&'a [UnreachableIdentityEntry]>,
    pub identity_records: Option<&'a DoctorIdentityRecordsInput>,
    pub directory_rules: &'a DoctorFileInput,
    pub global_config: &'a DoctorFileInput,
    pub models: Option<&'a Value>,
    pub model_targets: Option<&'a [String]>,
    pub route_overrides: Option<&'a DoctorFileInput>,
    pub route_override_target_ports: Option<SelectorPortsFactory<'a>>,
    pub categories_local: &'a DoctorFileInput,
    pub active_identity: &'a DoctorFileInput,
    pub binary_discovery: &'a DoctorBinaryDiscovery,
    pub claude_shim: &'a DoctorClaudeShimInput,
    pub path_resolution: &'a DoctorPathResolution,
    pub root_path: &'a str,
    pub run: Option<&'a dyn CommandRunPort>,
    pub platform: &'a str,
    pub headroom: DoctorHeadroomInput<'a>,
    pub front_door: Option<DoctorFrontDoorInput>,
}

/// Message for a file that exists on disk and cannot be read.
#[must_use]
pub fn unreadable_message(file: &str, code: &str) -> String {
    format!(
        "{file} cannot be read ({code}): check its permissions, or that a directory has not taken its place."
    )
}

/// Whether a doctor file input represents an absent file (neither present nor unreadable).
#[must_use]
pub const fn is_absent_raw(raw: Option<&String>, unreadable: Option<&String>) -> bool {
    raw.is_none() && unreadable.is_none()
}

/// Convenience check over [`DoctorFileInput`].
#[must_use]
pub const fn is_absent(input: &DoctorFileInput) -> bool {
    is_absent_raw(input.raw.as_ref(), input.unreadable.as_ref())
}

/// Whether `raw` is a legacy TCP-port-era headroom record (`port` or `lastPort`, no `socketPath`).
#[must_use]
pub fn tcp_port_era_record(raw: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    (obj.contains_key("port") || obj.contains_key("lastPort")) && !obj.contains_key("socketPath")
}

struct ValidatedJson {
    data: Value,
    warning: Option<String>,
}

fn validate_json_raw(
    path: &str,
    raw: Option<&str>,
    unreadable: Option<&str>,
    parse: &dyn Fn(&Value) -> crate::config_parse::Parsed,
) -> Result<ValidatedJson, String> {
    if let Some(code) = unreadable {
        return Err(unreadable_message(path, code));
    }
    let Some(text) = raw else {
        return Err(format!("{path} is missing."));
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return Err(format!("{path} is not valid JSON."));
    };
    match strip_unknown_keys_and_parse(&parsed, parse) {
        Ok((data, ignored)) => Ok(ValidatedJson {
            data,
            warning: if ignored.is_empty() {
                None
            } else {
                Some(describe_ignored_keys(path, &ignored))
            },
        }),
        Err(issues) => Err(ConfigStoreError::Validation {
            file: PathBuf::from(path),
            issues,
        }
        .to_string()),
    }
}

fn dir_and_basename(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if let Some(pos) = trimmed.rfind(['/', '\\']) {
        let dir = if pos == 0 {
            trimmed[..1].to_owned()
        } else {
            trimmed[..pos].to_owned()
        };
        (dir, trimmed[pos + 1..].to_owned())
    } else {
        (".".to_owned(), trimmed.to_owned())
    }
}

fn push_path_resolution(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    resolution: &DoctorPathResolution,
) {
    let (own_dir, _) = dir_and_basename(&resolution.own_executable_path);
    match &resolution.agent_shim {
        PathShadowStatus::Ok => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Pass,
            format!(
                "`agent-shim` on PATH resolves to this running executable, {}.",
                resolution.own_executable_path
            ),
            Some("agent-shim"),
        ),
        PathShadowStatus::NotOnPath => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Warn,
            format!(
                "{own_dir} is not on PATH, so a bare `agent-shim` does not reach {}. Add it to PATH, or keep invoking this executable by its full path.",
                resolution.own_executable_path
            ),
            Some("agent-shim"),
        ),
        PathShadowStatus::Shadowed { by } => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Fail,
            format!(
                "`agent-shim` on PATH resolves to {by}, not this running executable, {}. Every command you type runs that one instead, at whatever version it happens to be — including the checks in this report, which describe this executable. Remove {by}, repoint it at {}, or put {own_dir} ahead of it on PATH.",
                resolution.own_executable_path, resolution.own_executable_path
            ),
            Some("agent-shim"),
        ),
    }

    let Some(claude) = &resolution.claude else {
        return;
    };
    match claude {
        PathShadowStatus::Ok => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Pass,
            "`claude` on PATH resolves to the enabled shim.".to_owned(),
            Some("claude"),
        ),
        PathShadowStatus::NotOnPath => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Warn,
            "The enabled `claude` shim's directory is not on PATH — add it, or use `agent-shim run` instead.".to_owned(),
            Some("claude"),
        ),
        PathShadowStatus::Shadowed { by } => push(
            DoctorSection::PathResolution,
            DoctorSeverity::Warn,
            format!(
                "`claude` on PATH resolves to {by}, not the enabled shim. Put the shim's directory ahead of it on PATH, or run `agent-shim shim disable` if you meant to launch that one directly."
            ),
            Some("claude"),
        ),
    }
}

fn cache_clause(
    cache_env: Option<&CredentialCacheEnv<'_>>,
    owner: &str,
    block: &CredentialBlock,
) -> (String, bool) {
    let (Some(env), Some(cfg)) = (cache_env, block.cache.as_ref()) else {
        return (String::new(), false);
    };
    let state = describe_cached_credential(env.port, env.is_macos, owner, cfg, (env.now_ms)());
    let unreadable = matches!(
        state,
        crate::credentials::cache::CachedCredentialState::Unreadable { .. }
    );
    (
        format!("; {}", format_cached_credential_state(&state)),
        unreadable,
    )
}

fn sign_in_problem(sign_in: &DoctorFileInput) -> Option<String> {
    if let Some(ref code) = sign_in.unreadable {
        return Some(unreadable_message(&sign_in.path, code));
    }
    let Some(ref raw) = sign_in.raw else {
        return Some("nobody is signed in: run `agent-shim codex login`.".to_owned());
    };
    match parse_siwc_file(raw, &sign_in.path) {
        Err(err) => Some(err),
        Ok(file) => match file.grant {
            None => Some("nobody is signed in: run `agent-shim codex login`.".to_owned()),
            Some(grant) => {
                if grant.scopes.iter().any(|s| s == SIWC_PLAN_SCOPE) {
                    None
                } else {
                    Some(
                        "the login was not given permission to use your ChatGPT plan: run `agent-shim codex login` again and allow it.".to_owned(),
                    )
                }
            }
        },
    }
}

fn valid_provider_target<'a>(
    entry: &'a DoctorProviderInput,
    parse_url: UrlParser<'_>,
) -> Option<(&'a str, String, u64)> {
    let raw = entry.raw.as_deref()?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    if legacy_provider_conversion(raw).is_some() {
        return None;
    }
    let (validated, _) =
        strip_unknown_keys_and_parse(&parsed, &|v| parse_provider(v, parse_url)).ok()?;
    if !crate::check_report::is_http_provider(&validated) {
        return None;
    }
    let base_url = validated.get("baseUrl")?.as_str()?.to_owned();
    let timeout_ms = crate::check_report::provider_connect_timeout_ms(&validated);
    Some((entry.name.as_str(), base_url, timeout_ms))
}

fn push_provider(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    entry: &DoctorProviderInput,
    parse_url: UrlParser<'_>,
    cache_env: Option<&CredentialCacheEnv<'_>>,
    sign_in: Option<&DoctorFileInput>,
    unreachable: Option<&str>,
) {
    if let Some(ref code) = entry.unreadable {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Fail,
            unreadable_message(&entry.path, code),
            Some(&entry.name),
        );
        return;
    }
    let Some(ref raw_text) = entry.raw else {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Fail,
            format!("{} is missing.", entry.path),
            Some(&entry.name),
        );
        return;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw_text) else {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Fail,
            format!("{} is not valid JSON.", entry.path),
            Some(&entry.name),
        );
        return;
    };
    if let Some(conversion) = legacy_provider_conversion(raw_text) {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Fail,
            format!(
                "{} uses {}, which a credential block replaced. Rewrite it as:\n{}",
                entry.path,
                conversion.fields.join(", "),
                conversion.replacement
            ),
            Some(&entry.name),
        );
        return;
    }
    let validated = match strip_unknown_keys_and_parse(&parsed, &|v| parse_provider(v, parse_url)) {
        Ok(res) => res,
        Err(issues) => {
            push(
                DoctorSection::Provider,
                DoctorSeverity::Fail,
                ConfigStoreError::Validation {
                    file: PathBuf::from(&entry.path),
                    issues,
                }
                .to_string(),
                Some(&entry.name),
            );
            return;
        }
    };
    let (data, ignored) = validated;
    if !ignored.is_empty() {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Warn,
            describe_ignored_keys(&entry.path, &ignored),
            Some(&entry.name),
        );
    }
    let router = crate::check_report::is_router_provider(&data);
    let block = if router {
        None
    } else {
        data.get("credential").and_then(parse_credential_block)
    };
    let (cache_text, cache_unreadable) = block.as_ref().map_or_else(
        || (String::new(), false),
        |b| cache_clause(cache_env, &format!("provider {}", entry.name), b),
    );
    let endpoint = describe_provider_endpoint(&data);
    let valid_msg = if router {
        format!("{} is valid ({endpoint})", entry.name)
    } else {
        let cred_desc = block.as_ref().map(describe_credential).unwrap_or_default();
        format!(
            "{} is valid ({endpoint}, credential {cred_desc}){cache_text}.",
            entry.name
        )
    };
    push(
        DoctorSection::Provider,
        if cache_unreadable {
            DoctorSeverity::Fail
        } else {
            DoctorSeverity::Pass
        },
        valid_msg,
        Some(&entry.name),
    );
    if !router
        && data
            .get("env")
            .and_then(Value::as_object)
            .and_then(|e| e.get("ENABLE_TOOL_SEARCH"))
            .is_none()
    {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Warn,
            format!(
                "{} does not set ENABLE_TOOL_SEARCH: a session on this provider keeps Claude Code's own API as its base URL, so it defers MCP tool loading and sends tool_reference payloads the upstream backend must understand. Set ENABLE_TOOL_SEARCH=false in the provider's env block to load tools upfront instead, when the backend does not support them.",
                entry.name
            ),
            Some(&entry.name),
        );
    }
    if let Some(msg) = unreachable {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Fail,
            msg.to_owned(),
            Some(&entry.name),
        );
    }
    if let Some(sign_in_input) = sign_in
        && data.get("kind").and_then(Value::as_str) == Some("codex")
        && data
            .get("codex")
            .and_then(|c| c.get("login"))
            .and_then(Value::as_str)
            == Some("chatgpt-sign-in")
        && let Some(problem) = sign_in_problem(sign_in_input)
    {
        push(
            DoctorSection::Provider,
            DoctorSeverity::Warn,
            format!(
                "{} uses the Sign in with ChatGPT login, but {problem}",
                entry.name
            ),
            Some(&entry.name),
        );
    }
}

fn push_legacy_name(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    env: &BTreeMap<String, String>,
    root_path: &str,
) {
    let mut legacy_vars: Vec<&str> = env
        .keys()
        .filter(|name| name.starts_with(LEGACY_ENV_PREFIX))
        .map(String::as_str)
        .collect();
    legacy_vars.sort_by(|l, r| l.encode_utf16().cmp(r.encode_utf16()));
    let (_, root_base) = dir_and_basename(root_path);
    if legacy_vars.is_empty() && root_base != LEGACY_HOME_DIRNAME {
        push(
            DoctorSection::LegacyName,
            DoctorSeverity::Pass,
            "Nothing here still uses the former `claude-use` name.".to_owned(),
            None,
        );
        return;
    }
    for name in legacy_vars {
        let replacement = format!("{ENV_PREFIX}{}", &name[LEGACY_ENV_PREFIX.len()..]);
        push(
            DoctorSection::LegacyName,
            DoctorSeverity::Warn,
            format!(
                "{name} is the former name of {replacement}. Rename it; the old name still works but is only a fallback."
            ),
            Some(name),
        );
    }
    if root_base == LEGACY_HOME_DIRNAME {
        push(
            DoctorSection::LegacyName,
            DoctorSeverity::Warn,
            format!(
                "The state root is the former {root_path}, used in place. Leave it where it is: macOS Claude Code keys each identity's Keychain login on its exact configuration directory path, so moving it signs every identity out."
            ),
            None,
        );
    }
}

fn grants_cover_server_tools(
    identities: &[DoctorIdentityInput],
    lender_id: &str,
    borrower_id: &str,
) -> bool {
    let Some(lender) = identities.iter().find(|entry| entry.id == lender_id) else {
        return false;
    };
    let Some(ref raw) = lender.raw else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let Some(grants) = parsed.get("grants").and_then(Value::as_array) else {
        return false;
    };
    grants.iter().any(|grant| {
        let Some(obj) = grant.as_object() else {
            return false;
        };
        if obj.get("to").and_then(Value::as_str) != Some(borrower_id) {
            return false;
        }
        obj.get("features")
            .and_then(Value::as_array)
            .is_some_and(|feats| feats.iter().any(|f| f.as_str() == Some("server-tools")))
    })
}

fn extract_grant_from_value(grant_val: &Value) -> Option<crate::stores::identities::IdentityGrant> {
    use crate::stores::identities::{GrantSessions, IdentityGrant};
    let obj = grant_val.as_object()?;
    let to = obj.get("to")?.as_str()?.to_owned();
    let features = obj
        .get("features")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let sessions = match obj.get("sessions") {
        None => None,
        Some(Value::String(s)) if s == "all" => Some(GrantSessions::All),
        Some(Value::Array(arr)) => Some(GrantSessions::Sessions(
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
        )),
        Some(_) => None,
    };
    Some(IdentityGrant {
        to,
        features,
        sessions,
    })
}

/// Audits the full `agent-shim` configuration and runtime state cleanly and without side effects.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn run_doctor(params: &RunDoctorParams<'_>) -> DoctorReport {
    let mut findings: Vec<DoctorFinding> = Vec::new();
    let mut push = |section: DoctorSection,
                    severity: DoctorSeverity,
                    message: String,
                    subject: Option<&str>| {
        findings.push(DoctorFinding {
            section,
            subject: subject.map(str::to_owned),
            severity,
            message,
            subject_precedes_message: false,
        });
    };

    type FindingPush<'f> = &'f mut dyn FnMut(DoctorSection, DoctorSeverity, String, Option<&str>);

    let validate = |push: FindingPush<'_>,
                    parse: &dyn Fn(&Value) -> crate::config_parse::Parsed,
                    path: &str,
                    raw: Option<&str>,
                    unreadable: Option<&str>,
                    section: DoctorSection,
                    subject: Option<&str>|
     -> Result<Value, String> {
        let res = validate_json_raw(path, raw, unreadable, parse)?;
        if let Some(warning) = res.warning {
            push(section, DoctorSeverity::Warn, warning, subject);
        }
        Ok(res.data)
    };

    let check_pin = |push: FindingPush<'_>,
                     section: DoctorSection,
                     subject: Option<&str>,
                     where_label: &str,
                     version: Option<&str>| {
        let Some(ver) = version else {
            return;
        };
        let Some(installed) = params.installed_claude_versions else {
            return;
        };
        if installed.iter().any(|v| v == ver) {
            return;
        }
        let list_text = if installed.is_empty() {
            "none".to_owned()
        } else {
            installed.join(", ")
        };
        push(
            section,
            DoctorSeverity::Warn,
            format!(
                "{where_label} pins Claude Code {ver}, which is not installed (installed: {list_text}); a launch that resolves to it fails."
            ),
            subject,
        );
    };

    let ambient = ambient_credential_finding(params.env);
    push(
        DoctorSection::AmbientCredential,
        if ambient.severity_warn {
            DoctorSeverity::Warn
        } else {
            DoctorSeverity::Pass
        },
        ambient.message,
        None,
    );

    match params.binary_discovery {
        DoctorBinaryDiscovery::Ok(binary) => {
            let version_note = binary
                .version
                .as_deref()
                .map_or_else(String::new, |v| format!(", version {v}"));
            push(
                DoctorSection::BinaryDiscovery,
                DoctorSeverity::Pass,
                format!(
                    "Found {} ({}{version_note}).",
                    binary.path,
                    binary.source.as_str()
                ),
                None,
            );
            if let ClaudeCodeVersionGate::UnverifiedPatch { warning } =
                claude_code_version_gate(binary.version.as_deref())
            {
                push(
                    DoctorSection::BinaryDiscovery,
                    DoctorSeverity::Warn,
                    format!("{warning}."),
                    None,
                );
            }
        }
        DoctorBinaryDiscovery::Err(message) => push(
            DoctorSection::BinaryDiscovery,
            DoctorSeverity::Fail,
            message.clone(),
            None,
        ),
    }

    if let Some(ref problem) = params.claude_shim.problem {
        push(
            DoctorSection::ClaudeShim,
            DoctorSeverity::Fail,
            problem.clone(),
            None,
        );
    } else if let Some(ref state) = params.claude_shim.state {
        if !params.claude_shim.target_exists {
            push(
                DoctorSection::ClaudeShim,
                DoctorSeverity::Warn,
                format!(
                    "claude-shim.json records a `claude` shim at {}, but nothing is there. Run `agent-shim shim enable` again, or `agent-shim shim disable` to clear the stale record.",
                    state.target_path
                ),
                None,
            );
        } else {
            push(
                DoctorSection::ClaudeShim,
                DoctorSeverity::Pass,
                format!(
                    "`claude` is enabled at {} ({}). If you've upgraded agent-shim since, re-run `agent-shim shim enable` to refresh it.",
                    state.target_path,
                    state.method.as_str()
                ),
                None,
            );
        }
    } else {
        push(
            DoctorSection::ClaudeShim,
            DoctorSeverity::Pass,
            "No `claude` command shim enabled (the default). Run `agent-shim shim enable` to add one.".to_owned(),
            None,
        );
    }

    push_path_resolution(&mut push, params.path_resolution);
    push_legacy_name(&mut push, params.env, params.root_path);

    let mut profile_sources: BTreeMap<String, ProfileSource> = BTreeMap::new();
    let mut profile_order: Vec<String> = Vec::new();
    for entry in params.config_profiles {
        if !push_name_finding(
            &mut push,
            DoctorSection::ConfigProfile,
            "configuration profile",
            &entry.name,
            &entry.path,
        ) {
            continue;
        }
        match validate(
            &mut push,
            &parse_config_profile,
            &entry.path,
            entry.raw.as_deref(),
            entry.unreadable.as_deref(),
            DoctorSection::ConfigProfile,
            Some(&entry.name),
        ) {
            Err(msg) => push(
                DoctorSection::ConfigProfile,
                DoctorSeverity::Fail,
                msg,
                Some(&entry.name),
            ),
            Ok(data) => {
                let pin = data
                    .get("launch")
                    .and_then(|l| l.get("claudeVersion"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                profile_sources.insert(
                    entry.name.clone(),
                    ProfileSource {
                        profile: data,
                        entry_order: None,
                        filepath: Some(entry.path.clone()),
                    },
                );
                profile_order.push(entry.name.clone());
                check_pin(
                    &mut push,
                    DoctorSection::ConfigProfile,
                    Some(&entry.name),
                    &format!("Configuration profile \"{}\"", entry.name),
                    pin.as_deref(),
                );
            }
        }
    }
    let load_profile = |name: &str| {
        profile_sources.get(name).map(|src| ProfileSource {
            profile: src.profile.clone(),
            entry_order: src.entry_order.clone(),
            filepath: src.filepath.clone(),
        })
    };
    for name in &profile_order {
        let linearised = linearise_profile(name, &load_profile);
        if linearised.diagnostics.is_empty() {
            push(
                DoctorSection::ConfigProfile,
                DoctorSeverity::Pass,
                format!("{name} is valid and its extends chain resolves cleanly."),
                Some(name),
            );
        } else {
            for diag in linearised.diagnostics {
                push(
                    DoctorSection::ConfigProfile,
                    DoctorSeverity::Fail,
                    diag.message,
                    Some(name),
                );
            }
        }
    }
    let valid_profile_names: BTreeSet<&str> = profile_sources.keys().map(String::as_str).collect();

    let provider_aliases: BTreeMap<String, String> = match params.provider_aliases {
        Some(input) if !is_absent(input) => match validate(
            &mut push,
            &provider_aliases_result,
            &input.path,
            input.raw.as_deref(),
            input.unreadable.as_deref(),
            DoctorSection::Provider,
            None,
        ) {
            Err(msg) => {
                push(DoctorSection::Provider, DoctorSeverity::Fail, msg, None);
                BTreeMap::new()
            }
            Ok(data) => data
                .as_object()
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default(),
        },
        _ => BTreeMap::new(),
    };
    let mut valid_provider_names: BTreeSet<&str> =
        params.providers.iter().map(|e| e.name.as_str()).collect();
    for alias in provider_aliases.keys() {
        valid_provider_names.insert(alias.as_str());
    }

    let identity_ids: BTreeSet<&str> = params
        .identities
        .iter()
        .filter(|e| !is_absent_raw(e.raw.as_ref(), e.unreadable.as_ref()))
        .map(|e| e.id.as_str())
        .collect();

    if let Some(journals) = params.rename_journals {
        for journal in &journals.journals {
            let desc = describe_unfinished_rename(
                journal,
                finishability_of(journal, &|name| identity_ids.contains(name)),
            );
            push(
                DoctorSection::Identity,
                DoctorSeverity::Fail,
                format!("There is {desc}"),
                Some(&journal.from),
            );
        }
    }
    if let Some(records) = params.identity_records {
        for finding in identity_record_findings(
            &records.all,
            &records.displaced,
            &records.name_renames,
            &records.stray_name_rename_files,
        ) {
            push(
                DoctorSection::Identity,
                finding.severity,
                finding.message,
                Some(&finding.subject),
            );
        }
    }
    if let Some(unreachable) = params.unreachable_identities {
        for entry in unreachable {
            push(
                DoctorSection::Identity,
                DoctorSeverity::Warn,
                format!(
                    "identities/{} cannot be reached ({}), so it is not counted as an identity. Repair the permissions of the directory or of what a symlink points through, or remove the entry.",
                    entry.name, entry.code
                ),
                Some(&entry.name),
            );
        }
    }
    if let Some(journals) = params.rename_journals {
        for unread in &journals.unreadable {
            let file_str = unread.file.to_string_lossy();
            let (_, base) = dir_and_basename(&file_str);
            push(
                DoctorSection::Identity,
                DoctorSeverity::Fail,
                format!(
                    "{file_str} is not a rename journal this agent-shim can read ({}), so no identity can be renamed until it is fixed or removed, and it may be the trace of a rename that was left unfinished.",
                    unread.detail
                ),
                Some(&base),
            );
        }
    }

    let mut valid_identity_names: BTreeSet<String> = BTreeSet::new();
    let mut codex_identity_names: BTreeSet<String> = BTreeSet::new();
    let mut signed_in_accounts: Vec<(&str, &AccountMetadata)> = Vec::new();

    for entry in params.identities {
        let data = match validate(
            &mut push,
            &|v| parse_identity(v, params.is_time_zone),
            &entry.path,
            entry.raw.as_deref(),
            entry.unreadable.as_deref(),
            DoctorSection::Identity,
            Some(&entry.name),
        ) {
            Ok(data) => data,
            Err(msg) => {
                push(
                    DoctorSection::Identity,
                    DoctorSeverity::Fail,
                    msg,
                    Some(&entry.name),
                );
                continue;
            }
        };
        let is_codex = data.get("agent").and_then(Value::as_str) == Some("codex");
        valid_identity_names.insert(entry.name.clone());
        if is_codex {
            codex_identity_names.insert(entry.name.clone());
        }

        let mut consistent = true;
        if let Some(default_profile) = data.get("defaultConfigProfile").and_then(Value::as_str)
            && !valid_profile_names.contains(default_profile)
        {
            consistent = false;
            push(
                DoctorSection::Identity,
                DoctorSeverity::Fail,
                format!(
                    "Identity \"{}\" names configuration profile \"{default_profile}\" as its default, but no such profile exists.",
                    entry.name
                ),
                Some(&entry.name),
            );
        }
        let identity_provider = data.get("provider").and_then(Value::as_str);
        if let Some(id_prov) = identity_provider
            && !valid_provider_names.contains(id_prov)
        {
            consistent = false;
            push(
                DoctorSection::Identity,
                DoctorSeverity::Fail,
                format!(
                    "Identity \"{}\" names provider \"{id_prov}\" as its provider, but no such provider exists.",
                    entry.name
                ),
                Some(&entry.name),
            );
        }
        if !consistent {
            continue;
        }
        if is_codex {
            for finding in codex_identity_findings(&entry.name, &entry.farm_root, &data) {
                push(
                    finding.section,
                    finding.severity,
                    finding.message,
                    finding.subject.as_deref(),
                );
            }
            continue;
        }
        let cred_block = data.get("credential").and_then(parse_credential_block);
        let (cache_text, cache_unreadable) = cred_block.as_ref().map_or_else(
            || (String::new(), false),
            |block| {
                cache_clause(
                    params.credential_cache,
                    &identity_cache_key(&entry.id),
                    block,
                )
            },
        );
        let authenticates_with = if let Some(ref block) = cred_block {
            format!("credential {}", describe_credential(block))
        } else if let Some(id_prov) = identity_provider {
            format!("the credential of provider \"{id_prov}\"")
        } else {
            "its stored login".to_owned()
        };
        push(
            DoctorSection::Identity,
            if cache_unreadable {
                DoctorSeverity::Fail
            } else {
                DoctorSeverity::Pass
            },
            format!(
                "{} is valid and authenticates with {authenticates_with}{cache_text}.",
                entry.name
            ),
            Some(&entry.name),
        );

        let keychain_item = if params.platform == "darwin" {
            params
                .run
                .map(|runner| keychain_has_item(runner, &entry.farm_root))
        } else {
            None
        };

        let grants_arr = data.get("grants").and_then(Value::as_array);
        if let Some(grants) = grants_arr {
            for grant_val in grants {
                let Some(grant) = extract_grant_from_value(grant_val) else {
                    continue;
                };
                if !identity_ids.contains(grant.to.as_str()) {
                    push(
                        DoctorSection::Identity,
                        DoctorSeverity::Warn,
                        format!(
                            "{} lends its login to identity id \"{}\", which does not exist. Remove that entry from its identity.json.",
                            entry.name, grant.to
                        ),
                        Some(&entry.name),
                    );
                }
                match grant_scope_problem(&grant) {
                    Some("missing-scope") => {
                        let borrower_name = params
                            .identities
                            .iter()
                            .find(|c| c.id == grant.to)
                            .map_or(grant.to.as_str(), |c| c.name.as_str());
                        push(
                            DoctorSection::Identity,
                            DoctorSeverity::Warn,
                            format!(
                                "{} grants remote-control to \"{borrower_name}\" without naming the sessions it covers, so it covers none. Run `agent-shim identity grant {} --to {borrower_name} --feature remote-control --session <id>` (ids from `agent-shim frontdoor rc list`) or add `--all-sessions`.",
                                entry.name, entry.name
                            ),
                            Some(&entry.name),
                        );
                    }
                    Some("scope-without-feature") => {
                        push(
                            DoctorSection::Identity,
                            DoctorSeverity::Warn,
                            format!(
                                "{} names remote-control sessions for identity id \"{}\" without granting the remote-control feature, so they cover nothing. Remove `sessions` from that entry in its identity.json.",
                                entry.name, grant.to
                            ),
                            Some(&entry.name),
                        );
                    }
                    _ => {}
                }
            }
        }
        if let Some(tool_logins) = data.get("toolLogins").and_then(Value::as_object) {
            for (surface, lender_val) in tool_logins {
                let Some(lender_id) = lender_val.as_str() else {
                    continue;
                };
                if !identity_ids.contains(lender_id) {
                    push(
                        DoctorSection::Identity,
                        DoctorSeverity::Warn,
                        format!(
                            "{} serves \"{surface}\" from identity id \"{lender_id}\", which does not exist. Remove that entry from its identity.json.",
                            entry.name
                        ),
                        Some(&entry.name),
                    );
                } else if !grants_cover_server_tools(params.identities, lender_id, &entry.id) {
                    push(
                        DoctorSection::Identity,
                        DoctorSeverity::Warn,
                        format!(
                            "{} serves \"{surface}\" from identity id \"{lender_id}\", which does not currently grant it \"server-tools\". Grant it, or remove the tool login.",
                            entry.name
                        ),
                        Some(&entry.name),
                    );
                }
            }
        }

        if grants_arr.is_some() && keychain_item != Some(true) && !entry.credentials_file_present {
            push(
                DoctorSection::SignIn,
                DoctorSeverity::Warn,
                format!(
                    "{} lends its login but has none stored, so every borrowed request fails. Run `agent-shim run @{}` and sign in.",
                    entry.name, entry.name
                ),
                Some(&entry.name),
            );
        }

        let standing = if cred_block.is_some() {
            "uses a credential block".to_owned()
        } else if let Some(id_prov) = identity_provider {
            format!("exists for provider \"{id_prov}\"")
        } else {
            "is signed in".to_owned()
        };
        let sign_in = decide_sign_in(&crate::check_report::SignInFacts {
            has_credential_block: cred_block.is_some(),
            provider: identity_provider,
            keychain_item,
            credentials_file: entry.credentials_file_present,
            is_darwin: params.platform == "darwin",
        });
        let (sign_sev, sign_msg) = match sign_in.state {
            crate::check_report::SignInState::SignedOut => (
                DoctorSeverity::Warn,
                format!(
                    "{} is signed out ({}). Run `agent-shim run @{}` and sign in.",
                    entry.name, sign_in.detail, entry.name
                ),
            ),
            _ => (
                DoctorSeverity::Pass,
                format!("{} {standing} ({}).", entry.name, sign_in.detail),
            ),
        };
        push(DoctorSection::SignIn, sign_sev, sign_msg, Some(&entry.name));
        if sign_in.state == crate::check_report::SignInState::SignedIn
            && let Some(ref acct) = entry.account
        {
            signed_in_accounts.push((entry.name.as_str(), acct));
        }
    }

    for group in group_shared_logins(&signed_in_accounts, |(_, acct)| login_key_of(acct)) {
        let names: Vec<String> = group
            .iter()
            .filter_map(|&idx| signed_in_accounts.get(idx).map(|(n, _)| (*n).to_owned()))
            .collect();
        let holder = group
            .iter()
            .filter_map(|&idx| {
                signed_in_accounts
                    .get(idx)
                    .and_then(|(_, acct)| summarise_identity_account(acct))
                    .and_then(|summary| describe_account_holder(&summary))
            })
            .next();
        let holder_note = holder.map_or_else(String::new, |h| format!(" ({h})"));
        push(
            DoctorSection::SignIn,
            DoctorSeverity::Warn,
            format!(
                "Identities {} hold the same login{holder_note}, so they share one quota window and all but one are redundant. Remove the redundant ones with `agent-shim identity remove <name>`.",
                join_names(&names)
            ),
            None,
        );
    }

    let validated_global = if is_absent(params.global_config) {
        None
    } else {
        Some(validate_json_raw(
            &params.global_config.path,
            params.global_config.raw.as_deref(),
            params.global_config.unreadable.as_deref(),
            &|v| parse_global_config(v, params.is_time_zone),
        ))
    };
    let pools: BTreeMap<String, Value> = validated_global
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .and_then(|v| v.data.get("pools"))
        .and_then(Value::as_object)
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let account_by_identity: BTreeMap<&str, &AccountMetadata> = params
        .identities
        .iter()
        .filter_map(|entry| {
            if valid_identity_names.contains(&entry.name) {
                entry.account.as_ref().map(|a| (entry.name.as_str(), a))
            } else {
                None
            }
        })
        .collect();

    for (pool_name, pool) in &pools {
        let member_ids: Vec<String> = pool
            .get("identities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(pool_member_identity)
            .collect();
        let missing: Vec<&str> = member_ids
            .iter()
            .map(String::as_str)
            .filter(|id| pool_name_of(id).is_none() && !valid_identity_names.contains(*id))
            .collect();
        let undefined_pools: Vec<&str> = member_ids
            .iter()
            .filter_map(|id| pool_name_of(id).filter(|nested| !pools.contains_key(*nested)))
            .collect();
        if missing.is_empty() && undefined_pools.is_empty() {
            push(
                DoctorSection::Pool,
                DoctorSeverity::Pass,
                format!("{pool_name} is valid ({}).", member_ids.join(", ")),
                Some(pool_name),
            );
        } else {
            let mut problems = Vec::new();
            for id in missing {
                problems.push(format!("identity \"{id}\", which does not exist"));
            }
            for nested in undefined_pools {
                problems.push(format!("pool \"{nested}\", which is not defined"));
            }
            push(
                DoctorSection::Pool,
                DoctorSeverity::Fail,
                format!("Pool \"{pool_name}\" names {}.", problems.join(" and ")),
                Some(pool_name),
            );
        }
        for shared in shared_login_members(&member_ids, |id| account_by_identity.get(id).copied()) {
            push(
                DoctorSection::Pool,
                DoctorSeverity::Warn,
                describe_shared_login_members(pool_name, &shared),
                Some(pool_name),
            );
        }
    }

    let pools_vec: Vec<(String, Value)> =
        pools.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut reported_cycles: BTreeSet<String> = BTreeSet::new();
    for pool_name in pools.keys() {
        let Some(chain) = pool_cycle_of(&pools_vec, pool_name) else {
            continue;
        };
        let mut nodes = chain[..chain.len().saturating_sub(1)].to_vec();
        nodes.sort();
        let key = nodes.join(">");
        if reported_cycles.insert(key) {
            push(
                DoctorSection::Pool,
                DoctorSeverity::Fail,
                format!(
                    "Pool cycle: {}. A pool cannot nest itself, directly or through another pool.",
                    chain.join(" -> ")
                ),
                chain.first().map(String::as_str),
            );
        }
    }

    if let Some(snapshots) = params.usage_snapshots {
        let windows_of = |name: &str| received_windows(snapshots.get(name));
        for finding in pool_window_read_findings(&pools, &windows_of) {
            push(
                DoctorSection::Pool,
                DoctorSeverity::Warn,
                finding.message,
                Some(&finding.subject),
            );
        }
        let jobs: BTreeMap<String, Value> = validated_global
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .and_then(|v| v.data.get("jobs"))
            .and_then(Value::as_object)
            .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        for finding in job_window_read_findings(&jobs, &pools, &windows_of) {
            push(
                DoctorSection::GlobalConfig,
                DoctorSeverity::Warn,
                finding.message,
                Some(&finding.subject),
            );
        }
    }

    let selection_exists = |selector: &str| match pool_name_of(selector) {
        None => valid_identity_names.contains(selector),
        Some(pool_name) => pools.contains_key(pool_name),
    };

    let unreachable_lines: BTreeMap<String, String> = match params.probe_base_urls {
        None => BTreeMap::new(),
        Some(batch_probe) => {
            let owned_targets: Vec<(&str, String, u64)> = params
                .providers
                .iter()
                .filter_map(|e| valid_provider_target(e, params.parse_url))
                .collect();
            let borrowed_targets: Vec<(&str, &str, u64)> = owned_targets
                .iter()
                .map(|(n, u, ms)| (*n, u.as_str(), *ms))
                .collect();
            probe_provider_reachabilities(&borrowed_targets, batch_probe)
        }
    };
    for entry in params.providers {
        if !push_name_finding(
            &mut push,
            DoctorSection::Provider,
            "provider",
            &entry.name,
            &entry.path,
        ) {
            continue;
        }
        push_provider(
            &mut push,
            entry,
            params.parse_url,
            params.credential_cache,
            params.chatgpt_sign_in,
            unreachable_lines.get(&entry.name).map(String::as_str),
        );
        if let Some(reason) = params.catalogue_redirects.and_then(|m| m.get(&entry.name)) {
            push_catalogue_redirect_finding(&mut push, &entry.name, reason);
        }
    }

    let provider_names_set: BTreeSet<String> =
        params.providers.iter().map(|e| e.name.clone()).collect();
    for finding in alias_findings(&provider_aliases, &provider_names_set) {
        let sev = match finding.level {
            "pass" => DoctorSeverity::Pass,
            "warn" => DoctorSeverity::Warn,
            _ => DoctorSeverity::Fail,
        };
        push(
            DoctorSection::Provider,
            sev,
            finding.message,
            Some(&finding.alias),
        );
    }

    let all_keychain_entries: Vec<(String, String)> = params
        .identities
        .iter()
        .map(|entry| (entry.name.clone(), entry.farm_root.clone()))
        .collect();
    push_keychain_findings(
        &mut push,
        params.platform,
        params.run,
        &all_keychain_entries,
        &codex_identity_names,
    );
    if let Some(farms) = params.farm_links {
        push_farm_link_findings(&mut push, farms, &codex_identity_names);
    }

    if is_absent(params.directory_rules) {
        push(
            DoctorSection::DirectoryRules,
            DoctorSeverity::Pass,
            "No directory-rules.json configured.".to_owned(),
            None,
        );
    } else {
        match validate(
            &mut push,
            &parse_directory_rules,
            &params.directory_rules.path,
            params.directory_rules.raw.as_deref(),
            params.directory_rules.unreadable.as_deref(),
            DoctorSection::DirectoryRules,
            None,
        ) {
            Err(msg) => push(
                DoctorSection::DirectoryRules,
                DoctorSeverity::Fail,
                msg,
                None,
            ),
            Ok(data) => {
                push(
                    DoctorSection::DirectoryRules,
                    DoctorSeverity::Pass,
                    format!("{} is valid.", params.directory_rules.path),
                    None,
                );
                if let Some(rules) = data.get("rules").and_then(Value::as_array) {
                    for rule in rules {
                        let Some(rule_path) = rule.get("path").and_then(Value::as_str) else {
                            continue;
                        };
                        let mut bad_refs = Vec::new();
                        if let Some(ident) = rule.get("identity").and_then(Value::as_str)
                            && !selection_exists(ident)
                        {
                            bad_refs.push(match pool_name_of(ident) {
                                None => format!("identity \"{ident}\""),
                                Some(pname) => format!("pool \"{pname}\""),
                            });
                        }
                        if let Some(prof) = rule.get("configProfile").and_then(Value::as_str)
                            && !valid_profile_names.contains(prof)
                        {
                            bad_refs.push(format!("configuration profile \"{prof}\""));
                        }
                        let pin = rule
                            .get("launch")
                            .and_then(|l| l.get("claudeVersion"))
                            .and_then(Value::as_str);
                        check_pin(
                            &mut push,
                            DoctorSection::DirectoryRules,
                            Some(rule_path),
                            &format!("Rule for \"{rule_path}\""),
                            pin,
                        );
                        if bad_refs.is_empty() {
                            push(
                                DoctorSection::DirectoryRules,
                                DoctorSeverity::Pass,
                                format!("Rule for \"{rule_path}\" is valid."),
                                Some(rule_path),
                            );
                        } else {
                            push(
                                DoctorSection::DirectoryRules,
                                DoctorSeverity::Fail,
                                format!(
                                    "Rule for \"{rule_path}\" names {}, which do not exist.",
                                    bad_refs.join(" and ")
                                ),
                                Some(rule_path),
                            );
                        }
                    }
                }
            }
        }
    }

    if is_absent(params.global_config) {
        push(
            DoctorSection::GlobalConfig,
            DoctorSeverity::Pass,
            "No config.json configured.".to_owned(),
            None,
        );
    } else {
        match validate(
            &mut push,
            &|v| parse_global_config(v, params.is_time_zone),
            &params.global_config.path,
            params.global_config.raw.as_deref(),
            params.global_config.unreadable.as_deref(),
            DoctorSection::GlobalConfig,
            None,
        ) {
            Err(msg) => push(DoctorSection::GlobalConfig, DoctorSeverity::Fail, msg, None),
            Ok(data) => {
                if let Some(default_profile) =
                    data.get("defaultConfigProfile").and_then(Value::as_str)
                    && !valid_profile_names.contains(default_profile)
                {
                    push(
                        DoctorSection::GlobalConfig,
                        DoctorSeverity::Fail,
                        format!(
                            "config.json names configuration profile \"{default_profile}\" as its default, but no such profile exists."
                        ),
                        None,
                    );
                } else {
                    push(
                        DoctorSection::GlobalConfig,
                        DoctorSeverity::Pass,
                        format!("{} is valid.", params.global_config.path),
                        None,
                    );
                    let pin = data
                        .get("launch")
                        .and_then(|l| l.get("claudeVersion"))
                        .and_then(Value::as_str);
                    check_pin(
                        &mut push,
                        DoctorSection::GlobalConfig,
                        None,
                        "config.json",
                        pin,
                    );
                }
            }
        }
    }

    if let Some(models) = params.models {
        let prov_names: Vec<String> = params.providers.iter().map(|e| e.name.clone()).collect();
        let ident_names: Vec<String> = params.identities.iter().map(|e| e.name.clone()).collect();
        for finding in models_findings(models, &prov_names, &ident_names, params.model_targets) {
            let sev = match finding.severity {
                super::checks::ModelsFindingSeverity::Fail => DoctorSeverity::Fail,
                super::checks::ModelsFindingSeverity::Warn => DoctorSeverity::Warn,
            };
            push(DoctorSection::Models, sev, finding.message, None);
        }
        push(
            DoctorSection::Models,
            DoctorSeverity::Pass,
            "The models block is consistent.".to_owned(),
            None,
        );
    } else {
        push(
            DoctorSection::Models,
            DoctorSeverity::Pass,
            "No models block configured.".to_owned(),
            None,
        );
    }

    if let Some(route_overrides) = params.route_overrides {
        let validated_overrides: Option<Result<Value, String>> = if is_absent(route_overrides) {
            None
        } else {
            Some(validate(
                &mut push,
                &route_overrides_result,
                &route_overrides.path,
                route_overrides.raw.as_deref(),
                route_overrides.unreadable.as_deref(),
                DoctorSection::RouteOverrides,
                None,
            ))
        };
        let prov_names: Vec<String> = params.providers.iter().map(|e| e.name.clone()).collect();
        let ident_names: Vec<String> = params.identities.iter().map(|e| e.name.clone()).collect();
        let prof_names: Vec<String> = params
            .config_profiles
            .iter()
            .map(|e| e.name.clone())
            .collect();
        let pool_names: Vec<String> = pools.keys().cloned().collect();
        let targets: &[String] = params.model_targets.unwrap_or(&[]);
        let ports_closure = |scope: &RouteOverrideScope| -> Option<Box<dyn SelectorPorts>> {
            let factory = params.route_override_target_ports?;
            let route_prov = match scope {
                RouteOverrideScope::Provider(name) => Some(name.as_str()),
                RouteOverrideScope::Global
                | RouteOverrideScope::Identity(_)
                | RouteOverrideScope::Session(_) => None,
            };
            Some(factory(route_prov))
        };
        for finding in route_override_doctor_findings_with_ports(
            &route_overrides.path,
            validated_overrides.as_ref(),
            &prov_names,
            &ident_names,
            &prof_names,
            &pool_names,
            params.models,
            targets,
            &ports_closure,
        ) {
            let sev = match finding.severity {
                crate::stores::route_overrides::OverrideFindingSeverity::Pass => {
                    DoctorSeverity::Pass
                }
                crate::stores::route_overrides::OverrideFindingSeverity::Warn => {
                    DoctorSeverity::Warn
                }
                crate::stores::route_overrides::OverrideFindingSeverity::Fail => {
                    DoctorSeverity::Fail
                }
            };
            push(DoctorSection::RouteOverrides, sev, finding.message, None);
        }
    }

    if is_absent(params.categories_local) {
        push(
            DoctorSection::CategoriesLocal,
            DoctorSeverity::Pass,
            "No categories.local.json configured.".to_owned(),
            None,
        );
    } else {
        match validate(
            &mut push,
            &category_classification_overlay_result,
            &params.categories_local.path,
            params.categories_local.raw.as_deref(),
            params.categories_local.unreadable.as_deref(),
            DoctorSection::CategoriesLocal,
            None,
        ) {
            Ok(_) => push(
                DoctorSection::CategoriesLocal,
                DoctorSeverity::Pass,
                format!("{} is valid.", params.categories_local.path),
                None,
            ),
            Err(msg) => push(
                DoctorSection::CategoriesLocal,
                DoctorSeverity::Fail,
                msg,
                None,
            ),
        }
    }

    if let Some(ref code) = params.headroom.state.unreadable {
        push(
            DoctorSection::Headroom,
            DoctorSeverity::Fail,
            unreadable_message(&params.headroom.state.path, code),
            None,
        );
    } else if let Some(ref raw) = params.headroom.state.raw {
        if tcp_port_era_record(raw) {
            push(
                DoctorSection::Headroom,
                DoctorSeverity::Pass,
                format!(
                    "{} holds a previous release's TCP-port state record; the next launch through headroom claims over it.",
                    params.headroom.state.path
                ),
                None,
            );
        } else {
            match validate_json_raw(
                &params.headroom.state.path,
                Some(raw),
                None,
                &headroom_state_result,
            ) {
                Err(msg) => push(DoctorSection::Headroom, DoctorSeverity::Fail, msg, None),
                Ok(validated) => {
                    let state = &validated.data;
                    let supervisor_pid = state
                        .get("supervisorPid")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let headroom_pid = state
                        .get("headroomPid")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let socket_path = state.get("socketPath").and_then(Value::as_str);
                    let last_error = state.get("lastError").and_then(Value::as_str);
                    let installed_source = state.get("installedSource").and_then(Value::as_str);

                    let supervisor_alive =
                        supervisor_pid.is_some_and(|pid| (params.headroom.is_running)(pid));
                    let headroom_alive =
                        headroom_pid.is_some_and(|pid| (params.headroom.is_running)(pid));

                    if let Some(sup_pid) = supervisor_pid {
                        if !supervisor_alive {
                            push(
                                DoctorSection::Headroom,
                                DoctorSeverity::Warn,
                                format!(
                                    "Headroom state names supervisor pid {sup_pid}, which is not running; the next launch through headroom will start a replacement."
                                ),
                                None,
                            );
                        } else if let (Some(hr_pid), Some(sock)) = (headroom_pid, socket_path) {
                            if !headroom_alive {
                                push(
                                    DoctorSection::Headroom,
                                    DoctorSeverity::Warn,
                                    format!(
                                        "Headroom state names daemon pid {hr_pid}, which is not running; its supervisor should be restarting it."
                                    ),
                                    None,
                                );
                            } else {
                                push(
                                    DoctorSection::Headroom,
                                    DoctorSeverity::Pass,
                                    format!(
                                        "Headroom daemon is up on unix socket {sock} (supervisor {sup_pid}, daemon {hr_pid})."
                                    ),
                                    None,
                                );
                            }
                        } else {
                            let msg = match last_error {
                                None => "Headroom supervisor is running but the daemon has no healthy process; it should be restarting it.".to_owned(),
                                Some(err) => format!("Headroom supervisor is running but the daemon is down; last error: {err}"),
                            };
                            push(DoctorSection::Headroom, DoctorSeverity::Warn, msg, None);
                        }
                    } else {
                        match last_error {
                            None => push(
                                DoctorSection::Headroom,
                                DoctorSeverity::Pass,
                                "Headroom daemon is stopped (idle shutdown) with no recorded error.".to_owned(),
                                None,
                            ),
                            Some(err) => push(
                                DoctorSection::Headroom,
                                DoctorSeverity::Warn,
                                format!("Headroom supervisor is not running; last error: {err}"),
                                None,
                            ),
                        }
                    }

                    if let Some(ref allowlist) = params.headroom.allowlist {
                        push_refused_allowlist_file(&mut push, allowlist);
                        if headroom_alive && let Some(hr_pid) = headroom_pid {
                            push_headroom_allowlist(
                                &mut push,
                                allowlist,
                                hr_pid,
                                if supervisor_alive {
                                    supervisor_pid
                                } else {
                                    None
                                },
                            );
                        }
                    }
                    if let Some(err) = last_error
                        && supervisor_alive
                    {
                        push(
                            DoctorSection::Headroom,
                            DoctorSeverity::Warn,
                            format!("Headroom recorded a previous error: {err}"),
                            None,
                        );
                    }
                    if let Some(src) = installed_source
                        && is_moving_git_source(src)
                    {
                        push(
                            DoctorSection::Headroom,
                            DoctorSeverity::Warn,
                            format!(
                                "Headroom is installed from a git ref that can move ({src}); pin headroom.source to a full commit SHA so a rebased or deleted branch cannot change or break the install."
                            ),
                            None,
                        );
                    }
                }
            }
        }
    } else {
        push(
            DoctorSection::Headroom,
            DoctorSeverity::Pass,
            "No headroom daemon has ever run; nothing to check.".to_owned(),
            None,
        );
    }

    if let Some(ref front_door) = params.front_door {
        let validated_fd = if is_absent(&front_door.state) {
            None
        } else {
            validate_json_raw(
                &front_door.state.path,
                front_door.state.raw.as_deref(),
                front_door.state.unreadable.as_deref(),
                &front_door_state_result,
            )
            .ok()
        };
        if let Some(ref code) = front_door.state.unreadable {
            push(
                DoctorSection::Frontdoor,
                DoctorSeverity::Fail,
                unreadable_message(&front_door.state.path, code),
                None,
            );
        }
        let registered_pid = validated_fd.and_then(|v| {
            v.data
                .get("supervisorPid")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        });
        push_front_door(
            &mut push,
            &front_door.supervisors,
            registered_pid,
            &front_door.live_sessions,
            &front_door.draining,
        );
        push_front_door_readings(
            &mut push,
            front_door.listeners.as_deref(),
            front_door.rc_self_host_mint,
        );
    }

    if let Some(ref code) = params.active_identity.unreadable {
        push(
            DoctorSection::ActiveIdentity,
            DoctorSeverity::Fail,
            unreadable_message(&params.active_identity.path, code),
            None,
        );
    } else if let Some(ref raw) = params.active_identity.raw {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            push(
                DoctorSection::ActiveIdentity,
                DoctorSeverity::Warn,
                "active-identity is present but empty — treated the same as unset.".to_owned(),
                None,
            );
        } else if !selection_exists(trimmed) {
            push(
                DoctorSection::ActiveIdentity,
                DoctorSeverity::Fail,
                format!("active-identity names \"{trimmed}\", which does not exist."),
                None,
            );
        } else {
            push(
                DoctorSection::ActiveIdentity,
                DoctorSeverity::Pass,
                format!("Active identity \"{trimmed}\" is valid."),
                None,
            );
        }
    } else {
        push(
            DoctorSection::ActiveIdentity,
            DoctorSeverity::Pass,
            "No active identity set.".to_owned(),
            None,
        );
    }

    let ok = !findings.iter().any(|f| f.severity == DoctorSeverity::Fail);
    DoctorReport { findings, ok }
}
