//! Resolved launch flags, proxy bypass checks, launch hold, frontdoor/capability wire constants,
//! and child environment assembly.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::check_report::{
    CUSTOM_HEADERS_ENV, CustomHeaderEntry, InjectionRecorder, merge_anthropic_custom_headers,
    parse_anthropic_custom_headers, parse_env_bool,
};
use crate::credentials::{CredentialTarget, credential_variables, decode_standard_base64};
use crate::models::tier_env_variable;
use crate::path_join::join_path;
use crate::proxy_bypass::{is_dotted_decimal_ipv4, proxy_bypass_syntax_problem};
use crate::resolve::conditions::parse_duration;
use crate::resolve::flatten::CLAUDE_TIERS;
use crate::sanitise::is_js_space;
use crate::sha256::sha256;
use crate::statusline_settings::check_layer;

/// Environment variable holding JSON-encoded statusline overrides.
pub const STATUSLINE_ENV: &str = "AGENT_SHIM_STATUSLINE";

/// Placeholder credential placed in `ANTHROPIC_AUTH_TOKEN` for non-RC provider launches.
pub const PROVIDER_SESSION_PLACEHOLDER: &str = "agent-shim-provider-session";

/// Loopback hosts automatically added to child `NO_PROXY`/`no_proxy`.
pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// Header carrying resolved identity directory ID from launcher to frontdoor.
pub const IDENTITY_HEADER: &str = "x-agent-shim-identity";
/// Header carrying launch session ID.
pub const SESSION_HEADER: &str = "x-agent-shim-session";
/// Header carrying selected provider name.
pub const PROVIDER_HEADER: &str = "x-agent-shim-provider";
/// Header stamped by connect surface on self-hosted RC requests.
pub const SELF_HOSTED_HEADER: &str = "x-agent-shim-self-hosted";
/// Header enabling headroom hop.
pub const HEADROOM_FLAG_HEADER: &str = "x-agent-shim-headroom";
/// Header scoping headroom memory state.
pub const PROJECT_ID_HEADER: &str = "x-headroom-project-id";
/// Claude Code's session identifier header.
pub const CLIENT_SESSION_HEADER: &str = "x-claude-code-session-id";
/// Internal headroom upstream override header (stripped inbound).
pub const HEADROOM_BASE_URL_HEADER: &str = "x-headroom-base-url";
/// Per-launch frontdoor capability header.
pub const AUTH_HEADER: &str = "x-agent-shim-auth";
/// Internal headroom direct-listener capability header.
pub const HOP_SECRET_HEADER: &str = "x-agent-shim-hop";
/// Internal headroom credential custody identifier header.
pub const HOP_ID_HEADER: &str = "x-agent-shim-hop-id";
/// Response header reporting served model across direct listener -> hop.
pub const SERVED_MODEL_HEADER: &str = "x-agent-shim-served-model";

/// All internal headers stripped before reaching external upstreams.
pub const INTERNAL_HEADER_NAMES: [&str; 11] = [
    IDENTITY_HEADER,
    SESSION_HEADER,
    HEADROOM_FLAG_HEADER,
    AUTH_HEADER,
    PROVIDER_HEADER,
    HOP_SECRET_HEADER,
    HOP_ID_HEADER,
    SELF_HOSTED_HEADER,
    PROJECT_ID_HEADER,
    "x-headroom-session-id",
    HEADROOM_BASE_URL_HEADER,
];

/// Username encoded in the `HTTPS_PROXY` URL.
pub const CONNECT_PROXY_USER: &str = "agent-shim";
/// Proxy-Authenticate realm for CONNECT challenges.
pub const CONNECT_PROXY_REALM: &str = "agent-shim front door";
/// Primary Anthropic API hostname intercepted on CONNECT.
pub const CONNECT_INTERCEPT_HOST: &str = "api.anthropic.com";
/// Anthropic connector proxy hostname intercepted on CONNECT.
pub const CONNECT_CONNECTOR_PROXY_HOST: &str = "mcp-proxy.anthropic.com";
/// All CONNECT hostnames whose TLS the frontdoor terminates.
pub const CONNECT_INTERCEPT_HOSTS: [&str; 3] = [
    CONNECT_INTERCEPT_HOST,
    "platform.claude.com",
    CONNECT_CONNECTOR_PROXY_HOST,
];
/// Intercepted CONNECT hosts passed through as ALPN-matched byte taps.
pub const CONNECT_TAP_HOSTS: [&str; 1] = ["platform.claude.com"];
/// Path prefix routed through the frontdoor pipeline on `api.anthropic.com`.
pub const ROUTED_PATH_PREFIX: &str = "/v1/";
/// Default TLS port.
pub const HTTPS_PORT: u16 = 443;
/// HTTP status code returned when upstream dial fails.
pub const HTTP_BAD_GATEWAY: u16 = 502;

/// Exit code when user cancels a launch hold via Ctrl-C (`128 + SIGINT`).
pub const LAUNCH_CANCELLED_EXIT: i32 = 130;

const MS_PER_SECOND: u64 = 1_000;

fn is_uri_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if is_uri_unreserved(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            let hex_digit = |n: u8| char::from(if n < 10 { b'0' + n } else { b'A' + (n - 10) });
            out.push(hex_digit(hi));
            out.push(hex_digit(lo));
        }
    }
    out
}

/// Builds the `HTTPS_PROXY` URL pointing at the CONNECT listener with the launch capability token.
#[must_use]
pub fn connect_proxy_url(port: u16, token: &str) -> String {
    format!(
        "http://{}:{}@127.0.0.1:{port}",
        encode_uri_component(CONNECT_PROXY_USER),
        encode_uri_component(token)
    )
}

/// Extracts the password capability from a `Proxy-Authorization: Basic ...` header value.
#[must_use]
pub fn capability_from_proxy_authorization(value: &str) -> Option<String> {
    let trimmed = value.trim_matches(is_js_space);
    let (scheme, encoded) = trimmed.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded_bytes = decode_standard_base64(encoded.trim_matches(is_js_space))?;
    let user_pass = String::from_utf8(decoded_bytes).ok()?;
    let (_, password) = user_pass.split_once(':')?;
    (!password.is_empty()).then(|| password.to_owned())
}

/// Constant-time comparison checking `presented` against every live token without early exit.
#[must_use]
pub fn is_live_capability(presented: &str, live: &[&str]) -> bool {
    let presented_digest = sha256(presented.as_bytes());
    let mut matched = false;
    for token in live {
        let cand = sha256(token.as_bytes());
        let mut diff = 0u8;
        for (a, b) in presented_digest.iter().zip(cand.iter()) {
            diff |= a ^ b;
        }
        let equal = diff == 0;
        matched = equal || matched;
    }
    matched
}

/// Lowercased DNS name covered by a bypass entry (without leading `.`), or `None` for an IPv4 literal.
#[must_use]
pub fn proxy_bypass_name(entry: &str) -> Option<String> {
    if is_dotted_decimal_ipv4(entry) {
        None
    } else {
        Some(
            entry
                .strip_prefix('.')
                .unwrap_or(entry)
                .to_ascii_lowercase(),
        )
    }
}

/// Validates and normalises proxy bypass hosts, rejecting entries that would bypass required frontdoor hosts.
///
/// # Errors
///
/// Returns an error string naming `source` when an entry is syntactically invalid or covers an intercepted host.
pub fn checked_proxy_bypass(entries: &[String], source: &str) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut kept = Vec::new();
    for entry in entries {
        if let Some(problem) = proxy_bypass_syntax_problem(entry) {
            return Err(format!("{source}: \"{entry}\" {problem}."));
        }
        if let Some(name) = proxy_bypass_name(entry)
            && let Some(covered) = CONNECT_INTERCEPT_HOSTS
                .iter()
                .find(|&&host| host == name || host.ends_with(&format!(".{name}")))
        {
            return Err(format!(
                "{source}: \"{entry}\" would take {covered} off the door, and a session needs the door for it."
            ));
        }
        let host = entry.to_ascii_lowercase();
        if seen.insert(host.clone()) {
            kept.push(host);
        }
    }
    Ok(kept)
}

/// Entries of `hosts` not already listed in `existing` (`NO_PROXY`), compared case-insensitively.
#[must_use]
pub fn appended_bypass_hosts(existing: Option<&str>, hosts: &[String]) -> Vec<String> {
    let mut have: BTreeSet<String> = existing
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim_matches(is_js_space).to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut added = Vec::new();
    for host in hosts {
        let key = host.to_ascii_lowercase();
        if have.insert(key) {
            added.push(host.clone());
        }
    }
    added
}

/// Appends missing `hosts` to a comma-separated `NO_PROXY` list preserving original entries and order.
#[must_use]
pub fn with_bypass_hosts(existing: Option<&str>, hosts: &[String]) -> String {
    let mut listed: Vec<String> = existing
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim_matches(is_js_space).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    listed.extend(appended_bypass_hosts(existing, hosts));
    listed.join(",")
}

/// Pre-launch hold configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchHold {
    pub delay_ms: u64,
    pub pause: bool,
}

/// Result of waiting for a key during `--pause`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldKey {
    Key,
    Interrupt,
}

/// Decision returned by [`hold_before_launch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldOutcome {
    Go,
    Cancelled,
}

/// Host port supplying terminal attendance check, sleep, and single-key pause wait.
pub trait HoldPort {
    fn attended(&self) -> bool;
    fn sleep(&self, ms: u64);
    fn wait_for_key(&self) -> HoldKey;
}

/// Formats `ms` as `5s` for whole seconds or `<ms>ms` otherwise.
#[must_use]
pub fn describe_delay(ms: u64) -> String {
    if ms.is_multiple_of(MS_PER_SECOND) {
        format!("{}s", ms / MS_PER_SECOND)
    } else {
        format!("{ms}ms")
    }
}

/// Executes a pre-launch pause or delay if `port` is interactive and a hold is active.
pub fn hold_before_launch(
    hold: &LaunchHold,
    port: Option<&dyn HoldPort>,
    info_sink: &mut dyn FnMut(&str),
) -> HoldOutcome {
    let Some(port) = port else {
        return HoldOutcome::Go;
    };
    if !port.attended() || (!hold.pause && hold.delay_ms == 0) {
        return HoldOutcome::Go;
    }
    if hold.pause {
        info_sink("agent-shim: paused before launch; press any key to start, or Ctrl-C to cancel");
        return match port.wait_for_key() {
            HoldKey::Interrupt => HoldOutcome::Cancelled,
            HoldKey::Key => HoldOutcome::Go,
        };
    }
    info_sink(&format!(
        "agent-shim: starting in {}",
        describe_delay(hold.delay_ms)
    ));
    port.sleep(hold.delay_ms);
    HoldOutcome::Go
}

/// One-off boolean and delay flag overrides from CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchFlagOverrides {
    pub skip_permissions: Option<bool>,
    pub remote_control: Option<bool>,
    pub headroom: Option<bool>,
    pub track_usage: Option<bool>,
    pub pause: Option<bool>,
    pub explain: Option<bool>,
    pub delay: Option<String>,
}

/// Fully resolved launch flags for one invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedLaunchFlags {
    pub skip_permissions: bool,
    pub remote_control: bool,
    pub headroom: bool,
    pub track_usage: bool,
    pub pause: bool,
    pub explain: bool,
    pub delay_ms: u64,
    pub proxy_bypass: Vec<String>,
    pub statusline: Option<Value>,
}

/// Inputs to [`resolve_launch_flags`].
pub struct ResolveLaunchFlagsParams<'a> {
    pub cascade_launch: Option<&'a Value>,
    pub flags: Option<&'a LaunchFlagOverrides>,
    pub env: &'a BTreeMap<String, String>,
}

fn cascade_bool(launch: Option<&Value>, key: &str) -> Option<bool> {
    launch?.get(key)?.as_bool()
}

fn non_empty_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key).map(String::as_str).filter(|v| !v.is_empty())
}

fn resolve_statusline_settings(
    params: &ResolveLaunchFlagsParams<'_>,
) -> Result<Option<Value>, String> {
    if let Some(raw_env) = non_empty_env(params.env, STATUSLINE_ENV) {
        let parsed: Value = serde_json::from_str(raw_env)
            .map_err(|_| format!("{STATUSLINE_ENV}: must be valid JSON"))?;
        return check_layer(&parsed)
            .map(Some)
            .map_err(|err| format!("{STATUSLINE_ENV}: {}", err.message()));
    }
    let Some(layer) = params
        .cascade_launch
        .and_then(|l| l.get("statusline"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    check_layer(layer)
        .map(Some)
        .map_err(|err| format!("launch.statusline: {}", err.message()))
}

fn resolve_proxy_bypass(params: &ResolveLaunchFlagsParams<'_>) -> Result<Vec<String>, String> {
    if let Some(raw_env) = non_empty_env(params.env, "AGENT_SHIM_PROXY_BYPASS") {
        let entries: Vec<String> = raw_env
            .split(',')
            .map(|e| e.trim_matches(is_js_space).to_owned())
            .collect();
        return checked_proxy_bypass(&entries, "AGENT_SHIM_PROXY_BYPASS");
    }
    let entries: Vec<String> = params
        .cascade_launch
        .and_then(|l| l.get("proxyBypass"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    checked_proxy_bypass(&entries, "launch.proxyBypass")
}

fn resolve_delay_ms(params: &ResolveLaunchFlagsParams<'_>) -> Result<u64, String> {
    let from_cli = params.flags.and_then(|f| f.delay.as_deref());
    let from_env = non_empty_env(params.env, "AGENT_SHIM_DELAY");
    let from_cascade = params
        .cascade_launch
        .and_then(|l| l.get("delay"))
        .and_then(Value::as_str);

    let (literal, source) = if let Some(lit) = from_cli {
        (Some(lit), "--delay")
    } else if let Some(lit) = from_env {
        (Some(lit), "AGENT_SHIM_DELAY")
    } else {
        (from_cascade, "launch.delay")
    };

    let Some(literal) = literal else {
        return Ok(0);
    };
    let ms = parse_duration(literal).map_err(|msg| format!("{source}: {msg}"))?;
    if !ms.is_finite() || ms < 0.0 {
        return Err(format!("{source}: invalid duration \"{literal}\""));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(ms.round() as u64)
}

fn resolve_bool_setting(
    cli: Option<bool>,
    env: &BTreeMap<String, String>,
    env_var: &str,
    cascade_launch: Option<&Value>,
    cascade_key: &str,
    default: bool,
) -> Result<bool, String> {
    if let Some(val) = cli {
        return Ok(val);
    }
    if let Some(val) = parse_env_bool(env_var, env.get(env_var).map(String::as_str))? {
        return Ok(val);
    }
    Ok(cascade_bool(cascade_launch, cascade_key).unwrap_or(default))
}

/// Resolves launch flags with CLI > env > cascade > default precedence.
///
/// # Errors
///
/// Returns an error string when any env boolean, delay duration, proxy bypass entry, or statusline layer is invalid.
pub fn resolve_launch_flags(
    params: &ResolveLaunchFlagsParams<'_>,
) -> Result<ResolvedLaunchFlags, String> {
    let flags = params.flags;
    let statusline = resolve_statusline_settings(params)?;
    Ok(ResolvedLaunchFlags {
        skip_permissions: resolve_bool_setting(
            flags.and_then(|f| f.skip_permissions),
            params.env,
            "AGENT_SHIM_SKIP_PERMISSIONS",
            params.cascade_launch,
            "skipPermissions",
            false,
        )?,
        remote_control: resolve_bool_setting(
            flags.and_then(|f| f.remote_control),
            params.env,
            "AGENT_SHIM_REMOTE_CONTROL",
            params.cascade_launch,
            "remoteControl",
            false,
        )?,
        headroom: resolve_bool_setting(
            flags.and_then(|f| f.headroom),
            params.env,
            "AGENT_SHIM_HEADROOM",
            params.cascade_launch,
            "headroom",
            false,
        )?,
        track_usage: resolve_bool_setting(
            flags.and_then(|f| f.track_usage),
            params.env,
            "AGENT_SHIM_TRACK_USAGE",
            params.cascade_launch,
            "trackUsage",
            true,
        )?,
        pause: resolve_bool_setting(
            flags.and_then(|f| f.pause),
            params.env,
            "AGENT_SHIM_PAUSE",
            params.cascade_launch,
            "pause",
            false,
        )?,
        explain: resolve_bool_setting(
            flags.and_then(|f| f.explain),
            params.env,
            "AGENT_SHIM_EXPLAIN",
            params.cascade_launch,
            "explain",
            false,
        )?,
        delay_ms: resolve_delay_ms(params)?,
        proxy_bypass: resolve_proxy_bypass(params)?,
        statusline,
    })
}

/// Extracts `--name <val>`, `--name=<val>`, or `-n <val>` (last occurrence before `--`).
#[must_use]
pub fn session_name_from_args(args: &[String]) -> Option<String> {
    let mut name: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if let Some(inline) = arg.strip_prefix("--name=") {
            name = Some(inline.to_owned());
        } else if arg == "--name" || arg == "-n" {
            name = args.get(index + 1).cloned();
            index += 1;
        }
        index += 1;
    }
    name.filter(|n| !n.is_empty())
}

/// Builds Claude Code flags from resolved boolean settings (`--dangerously-skip-permissions`, `--remote-control=...`).
#[must_use]
pub fn build_flag_args(
    skip_permissions: bool,
    remote_control: bool,
    session_name: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    if skip_permissions {
        args.push("--dangerously-skip-permissions".to_owned());
    }
    if remote_control {
        args.push(format!("--remote-control={}", session_name.unwrap_or("")));
    }
    args
}

/// Assembles child argv in exact order: `tool_flags`, then `extra_flags`, then `passthrough`.
#[must_use]
pub fn build_argv(
    tool_flags: &[String],
    extra_flags: &[String],
    passthrough: &[String],
) -> Vec<String> {
    let mut out = Vec::with_capacity(tool_flags.len() + extra_flags.len() + passthrough.len());
    out.extend(tool_flags.iter().cloned());
    out.extend(extra_flags.iter().cloned());
    out.extend(passthrough.iter().cloned());
    out
}

/// Frontdoor endpoint & capability data passed into child environment assembly.
pub struct FrontDoorUpRef<'a> {
    pub port: u16,
    pub connect_port: u16,
    pub trust_bundle_path: &'a str,
    pub session_token: &'a str,
}

/// Headroom daemon info passed into child environment assembly.
pub struct HeadroomUpRef<'a> {
    pub project_id: &'a str,
}

/// Selected provider info passed into child environment assembly.
pub struct ResolvedProviderRef<'a> {
    pub name: &'a str,
    pub definition: &'a Value,
}

/// Resolved credential passed into child environment assembly.
pub struct IdentityCredentialRef<'a> {
    pub target: CredentialTarget,
    pub token: &'a str,
}

/// Inputs to [`build_env`].
pub struct BuildEnvParams<'a> {
    pub base_env: &'a BTreeMap<String, String>,
    pub config_dir_escape_hatch: bool,
    pub identity_id: Option<&'a str>,
    pub identities_dir: &'a str,
    pub provider: Option<ResolvedProviderRef<'a>>,
    pub identity_credential: Option<IdentityCredentialRef<'a>>,
    pub frontdoor: Option<FrontDoorUpRef<'a>>,
    pub headroom: Option<HeadroomUpRef<'a>>,
    pub session_id: &'a str,
    pub remote_control: bool,
    pub tier_models: Option<&'a BTreeMap<String, String>>,
    pub proxy_bypass: &'a [String],
    pub statusline: Option<&'a Value>,
}

/// Assembles the child `claude` environment with anti-inheritance tracking (`AGENT_SHIM_INJECTED`).
#[must_use]
pub fn build_env(params: &BuildEnvParams<'_>) -> BTreeMap<String, String> {
    let mut recorder = InjectionRecorder::start(params.base_env);
    let mut injected_header_names: Vec<String> = Vec::new();
    let parent_custom_headers = params.base_env.get(CUSTOM_HEADERS_ENV).map(String::as_str);
    let mut provider_custom_headers: Option<String> = None;

    if !params.config_dir_escape_hatch
        && let Some(id) = params.identity_id
    {
        recorder.env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            join_path(params.identities_dir, id),
        );
    }

    if let Some(ref provider) = params.provider {
        let kind = provider.definition.get("kind").and_then(Value::as_str);
        let provider_env: Map<String, Value> = if kind.is_some_and(|k| k != "http") {
            Map::new()
        } else {
            provider
                .definition
                .get("env")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        provider_custom_headers = provider_env
            .get(CUSTOM_HEADERS_ENV)
            .and_then(Value::as_str)
            .map(str::to_owned);

        recorder.unset("ANTHROPIC_BASE_URL");
        let display_name = provider
            .definition
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(provider.name);
        recorder.set("AGENT_SHIM_PROVIDER", display_name);

        for (key, val) in &provider_env {
            let Some(val_str) = val.as_str() else {
                continue;
            };
            if key == CUSTOM_HEADERS_ENV {
                recorder.env.insert(key.clone(), val_str.to_owned());
                for entry in parse_anthropic_custom_headers(val_str) {
                    injected_header_names.push(entry.name);
                }
            } else if key == "NO_PROXY" || key == "no_proxy" {
                recorder.env.insert(key.clone(), val_str.to_owned());
                let hosts: Vec<&str> = val_str.split(',').collect();
                recorder.record_bypass_hosts(key, &hosts);
            } else {
                recorder.set(key, val_str);
            }
        }
    }

    if let Some(tier_models) = params.tier_models {
        for tier in CLAUDE_TIERS {
            if let Some(reference) = tier_models.get(tier)
                && let Some(env_var) = tier_env_variable(tier)
            {
                recorder.set(env_var, reference);
            }
        }
    }

    if params.provider.is_some() {
        if params.remote_control {
            recorder.unset("ANTHROPIC_AUTH_TOKEN");
        } else {
            recorder.set("ANTHROPIC_AUTH_TOKEN", PROVIDER_SESSION_PLACEHOLDER);
        }
        recorder.unset("ANTHROPIC_API_KEY");
        recorder.unset("CLAUDE_CODE_OAUTH_TOKEN");
    } else if let Some(ref cred) = params.identity_credential {
        let vars = credential_variables(cred.target, cred.token);
        for (name, val) in [
            ("ANTHROPIC_AUTH_TOKEN", vars.anthropic_auth_token),
            ("ANTHROPIC_API_KEY", vars.anthropic_api_key),
            ("CLAUDE_CODE_OAUTH_TOKEN", vars.claude_code_oauth_token),
        ] {
            match val {
                Some(v) => recorder.set(name, &v),
                None => recorder.unset(name),
            }
        }
    }

    if let Some(ref fd) = params.frontdoor {
        let mut launcher_headers: Vec<CustomHeaderEntry> = Vec::new();
        if let Some(id) = params.identity_id {
            launcher_headers.push(CustomHeaderEntry {
                name: IDENTITY_HEADER.to_owned(),
                value: id.to_owned(),
            });
        }
        launcher_headers.push(CustomHeaderEntry {
            name: SESSION_HEADER.to_owned(),
            value: params.session_id.to_owned(),
        });
        launcher_headers.push(CustomHeaderEntry {
            name: AUTH_HEADER.to_owned(),
            value: fd.session_token.to_owned(),
        });
        if let Some(ref provider) = params.provider {
            launcher_headers.push(CustomHeaderEntry {
                name: PROVIDER_HEADER.to_owned(),
                value: provider.name.to_owned(),
            });
        }
        if let Some(ref hr) = params.headroom {
            launcher_headers.push(CustomHeaderEntry {
                name: HEADROOM_FLAG_HEADER.to_owned(),
                value: "1".to_owned(),
            });
            launcher_headers.push(CustomHeaderEntry {
                name: PROJECT_ID_HEADER.to_owned(),
                value: hr.project_id.to_owned(),
            });
        }
        for entry in &launcher_headers {
            injected_header_names.push(entry.name.clone());
        }
        let existing_blocks: Vec<Option<&str>> =
            [parent_custom_headers, provider_custom_headers.as_deref()]
                .into_iter()
                .flatten()
                .map(Some)
                .collect();
        let merged_headers = merge_anthropic_custom_headers(&existing_blocks, &launcher_headers);
        recorder
            .env
            .insert(CUSTOM_HEADERS_ENV.to_owned(), merged_headers);

        recorder.set("NODE_EXTRA_CA_CERTS", fd.trust_bundle_path);
        recorder.set("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1");
        recorder.set(
            "HTTPS_PROXY",
            &connect_proxy_url(fd.connect_port, fd.session_token),
        );

        let mut bypassed: Vec<String> = LOOPBACK_HOSTS.iter().map(|s| (*s).to_owned()).collect();
        bypassed.extend(params.proxy_bypass.iter().cloned());
        for list in ["NO_PROXY", "no_proxy"] {
            // Both spellings are one variable on Windows, where the second would otherwise replace the first and the hosts the person listed in it.
            let existing = crate::process_env::value_of(&recorder.env, list).cloned();
            let appended = appended_bypass_hosts(existing.as_deref(), &bypassed);
            let appended_refs: Vec<&str> = appended.iter().map(String::as_str).collect();
            let updated = with_bypass_hosts(existing.as_deref(), &bypassed);
            recorder.record_bypass_hosts(list, &appended_refs);
            recorder.env.insert(list.to_owned(), updated);
        }
    }

    if let Some(sl) = params.statusline
        && let Ok(json_text) = serde_json::to_string(sl)
    {
        recorder.set(STATUSLINE_ENV, &json_text);
    }

    let header_refs: Vec<&str> = injected_header_names.iter().map(String::as_str).collect();
    recorder.record_headers(&header_refs);
    recorder.finish();
    recorder.env
}
