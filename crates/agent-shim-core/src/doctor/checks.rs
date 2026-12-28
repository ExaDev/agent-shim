//! Pure diagnostic helpers for `agent-shim doctor`:
//! headroom allowlist & drift, Codex SIWC validation, pool shared logins & window reads,
//! models checks, identity records, farm links, name warnings, and front-door checks.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::check_report::{CommandRunPort, is_http_provider, lookup_keychain_service};
use crate::families::{FAMILY_PREFIX, build_families, family_key_of};
use crate::identity_records::{IdentityRecord, duplicate_identity_names};
use crate::models::{IdentityAssertions, ModelRelation, relate_models, without_context_marker};
use crate::names::{MAX_NAME_BYTES, is_file_name, is_stored_name};
use crate::pools::{pool_member_identity, pool_name_of};
use crate::resolve::conditions::references_fact;
use crate::sanitise::is_js_space;
use crate::sha256::{hex, sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}
use crate::stores::{
    AUTO_MODEL, SELECTOR_PREFIX, reserved_provider_name_reason, reserved_virtual_model_name_reason,
};
use crate::usage::rate_limit::sole_overage_window;
use crate::usage::windows::{
    AccountMetadata, UsageSnapshot, describe_account_holder, group_shared_logins, join_names,
    login_key_of, summarise_identity_account,
};

use super::report::{DoctorFinding, DoctorSection, DoctorSeverity};

// ---------------------------------------------------------------------------
// Headroom allowlist, source, drift & earlier-release helpers
// ---------------------------------------------------------------------------

/// Flag passing the allowlist file path to `headroom proxy`.
pub const HEADROOM_ALLOWLIST_FILE_FLAG: &str = "--allowed-base-urls-file";

/// Message explaining an earlier release daemon's fixed allowlist.
pub const EARLIER_RELEASE_ALLOWLIST: &str = "started by an earlier release with an allowlist fixed at start; it restarts once its sessions end";

/// Upstream origin always admitted by earlier releases.
pub const EARLIER_RELEASE_ANTHROPIC_UPSTREAM: &str = "https://api.anthropic.com";

const FRONT_DOOR_SUPERVISOR_ARGUMENT: &str = "__frontdoor-supervisor";

const fn is_allowlist_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{001c}'
            | '\u{001d}'
            | '\u{001e}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

const fn is_allowlist_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n'
            | '\u{000b}'
            | '\u{000c}'
            | '\r'
            | '\u{001c}'..='\u{001f}'
            | ' '
            | '\u{0085}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

const fn is_allowlist_separator(ch: char) -> bool {
    ch == ',' || ch == '\t' || is_allowlist_line_break(ch)
}

fn is_bare_host(entry: &str) -> bool {
    if entry.contains(['/', '?', '#', '@']) {
        return false;
    }
    if entry.starts_with('[') {
        let Some(close) = entry.find(']') else {
            return false;
        };
        return close > 1 && !entry[close + 1..].contains(':');
    }
    !entry.is_empty() && !entry.contains(':')
}

fn is_admissible_url(entry: &str) -> bool {
    if entry.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = entry.split_once("://") else {
        return false;
    };
    let lower_scheme = scheme.to_ascii_lowercase();
    if !matches!(lower_scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    if host_port.is_empty() {
        return false;
    }
    if host_port.starts_with('[') {
        let Some(close) = host_port.find(']') else {
            return false;
        };
        let host = &host_port[1..close];
        if host.is_empty() || host.chars().any(is_allowlist_whitespace) {
            return false;
        }
        let after = &host_port[close + 1..];
        if after.is_empty() {
            return true;
        }
        let Some(port_str) = after.strip_prefix(':') else {
            return false;
        };
        return port_str.is_empty() || port_str.parse::<u16>().is_ok();
    }
    match host_port.split_once(':') {
        Some((host, port_str)) => {
            !host.is_empty()
                && !host.contains(['[', ']'])
                && !host.chars().any(is_allowlist_whitespace)
                && (port_str.is_empty() || port_str.parse::<u16>().is_ok())
        }
        None => {
            !host_port.is_empty()
                && !host_port.contains(['[', ']'])
                && !host_port.chars().any(is_allowlist_whitespace)
        }
    }
}

/// Formats an allowlist as one newline-terminated entry per line.
#[must_use]
pub fn format_allowlist_file(allowlist: &[String]) -> String {
    let mut out = String::new();
    for entry in allowlist {
        out.push_str(entry);
        out.push('\n');
    }
    out
}

/// Stable SHA-256 hex digest of an allowlist slice.
#[must_use]
pub fn hash_allowlist(allowlist: &[String]) -> String {
    sha256_hex(allowlist.join("\n").as_bytes())
}

/// Parses admissible entries from a headroom allowlist file following Python `upstream_guard.py`.
#[must_use]
pub fn parse_allowlist_file(content: &str) -> Vec<String> {
    let without_bom = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut stripped = String::with_capacity(without_bom.len());
    let mut chars = without_bom.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(ch) = chars.next() {
        if ch == '#' && prev.is_none_or(is_allowlist_whitespace) {
            while let Some(&next) = chars.peek() {
                if is_allowlist_line_break(next) {
                    break;
                }
                let _ = chars.next();
            }
            continue;
        }
        stripped.push(ch);
        prev = Some(ch);
    }

    let mut out = Vec::new();
    for raw in stripped.split(is_allowlist_separator) {
        let trimmed = raw.trim_matches(is_allowlist_whitespace);
        if trimmed.is_empty() || trimmed.chars().any(is_allowlist_whitespace) {
            continue;
        }
        let valid = if trimmed.contains("://") {
            is_admissible_url(trimmed)
        } else {
            is_bare_host(trimmed)
        };
        if valid {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn utf16_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// Hash of the deduplicated, sorted set of entries accepted from `content`.
#[must_use]
pub fn hash_allowlist_file(content: &str) -> String {
    let mut unique: Vec<String> = Vec::new();
    for entry in parse_allowlist_file(content) {
        if !unique.contains(&entry) {
            unique.push(entry);
        }
    }
    unique.sort_by(|l, r| utf16_cmp(l, r));
    hash_allowlist(&unique)
}

/// Classification of a running headroom daemon process command line against a socket path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonIdentity {
    ThisRelease,
    EarlierRelease,
    NotHeadroom,
    Unreadable,
}

fn without_our_socket(command_line: &str, socket_path: &str) -> Option<String> {
    for arg in [
        format!("--uds {socket_path}"),
        format!("--uds={socket_path}"),
    ] {
        let mut from = 0;
        while let Some(offset) = command_line[from..].find(&arg) {
            let idx = from + offset;
            let end = idx + arg.len();
            let starts = idx == 0
                || command_line[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(is_js_space);
            let ends = end == command_line.len()
                || command_line[end..].chars().next().is_some_and(is_js_space);
            if starts && ends {
                return Some(format!("{} {}", &command_line[..idx], &command_line[end..]));
            }
            from = idx + 1;
        }
    }
    None
}

/// Classifies `command_line` against `socket_path` matching `src/headroom/earlierRelease.ts`.
#[must_use]
pub fn daemon_identity(command_line: Option<&str>, socket_path: &str) -> DaemonIdentity {
    let Some(cmd) = command_line else {
        return DaemonIdentity::Unreadable;
    };
    let Some(rest) = without_our_socket(cmd, socket_path) else {
        return DaemonIdentity::NotHeadroom;
    };
    let args: Vec<&str> = rest
        .trim_matches(is_js_space)
        .split(is_js_space)
        .filter(|s| !s.is_empty())
        .collect();
    if !args.contains(&"proxy") {
        return DaemonIdentity::NotHeadroom;
    }
    let prefix = format!("{HEADROOM_ALLOWLIST_FILE_FLAG}=");
    if args
        .iter()
        .any(|a| *a == HEADROOM_ALLOWLIST_FILE_FLAG || a.starts_with(&prefix))
    {
        DaemonIdentity::ThisRelease
    } else {
        DaemonIdentity::EarlierRelease
    }
}

/// Computes the legacy `allowlistHash` formula used by earlier releases.
#[must_use]
pub fn earlier_release_allowlist_hash(providers: &[Value], door_origin: Option<&str>) -> String {
    let mut entries: Vec<String> = vec![EARLIER_RELEASE_ANTHROPIC_UPSTREAM.to_owned()];
    for provider in providers {
        if is_http_provider(provider)
            && let Some(base_url) = provider.get("baseUrl").and_then(Value::as_str)
            && !entries.iter().any(|existing| existing == base_url)
        {
            entries.push(base_url.to_owned());
        }
    }
    if !providers.is_empty()
        && let Some(origin) = door_origin
        && !entries.iter().any(|existing| existing == origin)
    {
        entries.push(origin.to_owned());
    }
    entries.sort_by(|l, r| utf16_cmp(l, r));
    hash_allowlist(&entries)
}

/// Facts about a serving earlier-release headroom daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarlierReleaseDaemon {
    pub admits_serving_door: bool,
}

/// Drift between computed allowlist, on-disk allowlist file, and recorded supervisor hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllowlistDrift {
    EarlierRelease,
    File {
        missing_from_file: Vec<String>,
        stale_in_file: Vec<String>,
        hash_lags: bool,
    },
}

/// Compares `allowlist`, `file_content`, `recorded_hash`, and `earlier_release` state.
#[must_use]
pub fn diagnose_allowlist_drift(
    allowlist: &[String],
    file_content: Option<&str>,
    recorded_hash: Option<&str>,
    earlier_release: Option<EarlierReleaseDaemon>,
) -> Option<AllowlistDrift> {
    let recorded = recorded_hash?;
    if let Some(earlier) = earlier_release {
        return (!earlier.admits_serving_door).then_some(AllowlistDrift::EarlierRelease);
    }
    let served = file_content.map(parse_allowlist_file).unwrap_or_default();
    let listed: BTreeSet<&str> = served.iter().map(String::as_str).collect();
    let computed: BTreeSet<&str> = allowlist.iter().map(String::as_str).collect();
    let missing_from_file: Vec<String> = allowlist
        .iter()
        .filter(|entry| !listed.contains(entry.as_str()))
        .cloned()
        .collect();
    let mut stale_in_file: Vec<String> = served
        .into_iter()
        .filter(|entry| !computed.contains(entry.as_str()))
        .collect();
    stale_in_file.sort_by(|l, r| utf16_cmp(l, r));
    let file_hash = file_content.map(hash_allowlist_file);
    let hash_lags = file_hash.as_deref() != Some(recorded);
    if missing_from_file.is_empty() && stale_in_file.is_empty() && !hash_lags {
        None
    } else {
        Some(AllowlistDrift::File {
            missing_from_file,
            stale_in_file,
            hash_lags,
        })
    }
}

/// Explains allowlist drift in plain language, matching `describeAllowlistDrift`.
#[must_use]
pub fn describe_allowlist_drift(
    drift: &AllowlistDrift,
    allowlist_file: &str,
    live_supervisor_pid: Option<u32>,
    log_path: &str,
) -> String {
    match drift {
        AllowlistDrift::EarlierRelease => format!(
            "the daemon was {EARLIER_RELEASE_ALLOWLIST}, its allowlist cannot be shown to admit the serving front door (the door moved, or a provider changed, since it started), and until then provider launches are refused"
        ),
        AllowlistDrift::File {
            missing_from_file,
            stale_in_file,
            hash_lags,
        } => {
            let mut parts = Vec::new();
            if !missing_from_file.is_empty() {
                parts.push(format!(
                    "{allowlist_file} lacks {} (live front doors' direct origins, so the daemon refuses every request a provider launch sends back through those doors)",
                    missing_from_file.join(", ")
                ));
            }
            if !stale_in_file.is_empty() {
                parts.push(format!(
                    "{allowlist_file} still lists {}",
                    stale_in_file.join(", ")
                ));
            }
            if *hash_lags {
                parts.push(
                    "the supervisor has not yet recorded the file's allowlist as served, and provider launches through headroom wait until it does".to_owned(),
                );
            }
            let healing = match live_supervisor_pid {
                None => "the supervisor is not running, so nothing rewrites the file until the next launch through headroom starts one".to_owned(),
                Some(pid) => format!(
                    "supervisor {pid} rewrites the file on its next tick, so drift that persists means it cannot write it (see {log_path})"
                ),
            };
            format!("{}; {healing}", parts.join("; "))
        }
    }
}

fn git_spec_ref(spec: &str) -> Option<Option<&str>> {
    let pos = spec.find("git+")?;
    let after = &spec[pos + "git+".len()..];
    let head = after.split(is_js_space).next().unwrap_or("");
    if head.is_empty() || head.starts_with('@') {
        return None;
    }
    match head.split_once('@') {
        None => Some(None),
        Some((_, after_at)) => {
            let reference = after_at.split(['#']).next().unwrap_or("");
            if reference.is_empty() {
                Some(None)
            } else {
                Some(Some(reference))
            }
        }
    }
}

fn is_commit_sha(reference: &str) -> bool {
    reference.len() == 40 && reference.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a headroom install spec resolves through a git ref that can move.
#[must_use]
pub fn is_moving_git_source(spec: &str) -> bool {
    match git_spec_ref(spec) {
        None => false,
        Some(None) => true,
        Some(Some(reference)) => !is_commit_sha(reference),
    }
}

/// Lowercased 40-character SHA pinned in a git install spec, or `None`.
#[must_use]
pub fn pinned_git_commit(spec: &str) -> Option<String> {
    let reference = git_spec_ref(spec)?.filter(|r| is_commit_sha(r))?;
    Some(reference.to_ascii_lowercase())
}

/// Parses `.vcs_info.commit_id` from PEP 610 `direct_url.json`.
#[must_use]
pub fn parse_installed_commit(direct_url_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(direct_url_json).ok()?;
    let commit = val
        .as_object()?
        .get("vcs_info")?
        .as_object()?
        .get("commit_id")?
        .as_str()?;
    Some(commit.to_ascii_lowercase())
}

/// Allowlist file problem reported by socket trust checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowlistFileProblem {
    pub message: String,
    pub repairable: bool,
}

/// Recorded front door whose supervisor PID could not be verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndeterminedFrontDoor {
    pub pid: u32,
    pub origin: String,
    pub reason: String,
}

/// Headroom allowlist audit facts passed to [`super::report::run_doctor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorHeadroomAllowlist {
    pub drift: Option<AllowlistDrift>,
    pub file: String,
    pub log_path: String,
    pub undetermined_front_doors: Vec<UndeterminedFrontDoor>,
    pub file_problem: Option<AllowlistFileProblem>,
}

/// Emits failure finding when headroom refuses its allowlist file due to unrepairable parent directory.
pub fn push_refused_allowlist_file(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    allowlist: &DoctorHeadroomAllowlist,
) {
    if let Some(ref problem) = allowlist.file_problem
        && !problem.repairable
    {
        push(
            DoctorSection::Headroom,
            DoctorSeverity::Fail,
            format!(
                "Headroom refuses its allowlist file, so it admits nothing and every provider request through headroom fails: {}.",
                problem.message
            ),
            Some(&allowlist.file),
        );
    }
}

/// Emits allowlist warnings/failures while a headroom daemon is running.
pub fn push_headroom_allowlist(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    allowlist: &DoctorHeadroomAllowlist,
    headroom_pid: u32,
    live_supervisor_pid: Option<u32>,
) {
    if let Some(ref problem) = allowlist.file_problem
        && problem.repairable
    {
        push(
            DoctorSection::Headroom,
            DoctorSeverity::Warn,
            format!(
                "Headroom's allowlist file breaks agent-shim's owner-only rule for it: {}. Its supervisor repairs this on its next tick, and stops the daemon if it cannot.",
                problem.message
            ),
            Some(&allowlist.file),
        );
    }
    let pid_str = headroom_pid.to_string();
    if let Some(ref drift) = allowlist.drift {
        let blocking = match drift {
            AllowlistDrift::EarlierRelease => true,
            AllowlistDrift::File {
                missing_from_file,
                hash_lags,
                ..
            } => !missing_from_file.is_empty() || *hash_lags,
        };
        let described = describe_allowlist_drift(
            drift,
            &allowlist.file,
            live_supervisor_pid,
            &allowlist.log_path,
        );
        push(
            DoctorSection::Headroom,
            if blocking {
                DoctorSeverity::Fail
            } else {
                DoctorSeverity::Warn
            },
            format!(
                "Headroom daemon {headroom_pid}'s allowlist lags the current one: {described}. `--no-headroom` launches are unaffected."
            ),
            Some(&pid_str),
        );
    }
    for door in &allowlist.undetermined_front_doors {
        let door_pid = door.pid.to_string();
        push(
            DoctorSection::Headroom,
            DoctorSeverity::Warn,
            format!(
                "Could not tell whether front door {} is still running ({}), so headroom keeps admitting its direct origin {} until a later read can.",
                door.pid, door.reason, door.origin
            ),
            Some(&door_pid),
        );
    }
}

// ---------------------------------------------------------------------------
// Codex Sign in with ChatGPT (SIWC) & Codex identity findings
// ---------------------------------------------------------------------------

/// Required OAuth scope allowing Codex requests to use the signed-in ChatGPT plan.
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

/// Signed-in OAuth grant persisted inside `chatgpt-sign-in.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct SiwcGrant {
    pub client_id: String,
    pub sub: String,
    pub email: Option<String>,
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    pub scopes: Vec<String>,
    pub expires_at: f64,
}

/// Contents of `chatgpt-sign-in.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct SiwcFile {
    pub registered_client_id: Option<String>,
    pub grant: Option<SiwcGrant>,
}

fn parse_siwc_grant(val: &Value) -> Option<SiwcGrant> {
    let obj = val.as_object()?;
    if !obj.keys().all(|k| {
        matches!(
            k.as_str(),
            "clientId"
                | "sub"
                | "email"
                | "idToken"
                | "accessToken"
                | "refreshToken"
                | "scopes"
                | "expiresAt"
        )
    }) {
        return None;
    }
    let req_str = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let client_id = req_str("clientId")?;
    let sub = req_str("sub")?;
    let email = match obj.get("email") {
        None => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let id_token = req_str("idToken")?;
    let access_token = req_str("accessToken")?;
    let refresh_token = req_str("refreshToken")?;
    let scopes = obj
        .get("scopes")?
        .as_array()?
        .iter()
        .map(|s| s.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()?;
    let expires_at = obj.get("expiresAt")?.as_f64().filter(|n| n.is_finite())?;
    Some(SiwcGrant {
        client_id,
        sub,
        email,
        id_token,
        access_token,
        refresh_token,
        scopes,
        expires_at,
    })
}

/// Parses and validates `chatgpt-sign-in.json`, naming the login command on failure.
///
/// # Errors
///
/// Returns an error string matching `CodexAuthError` if malformed or wrong shape.
pub fn parse_siwc_file(raw: &str, file_path: &str) -> Result<SiwcFile, String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Err(format!(
            "{file_path} is not valid JSON: run `agent-shim codex login` again"
        ));
    };
    let invalid = || {
        format!(
            "{file_path} is not a Sign in with ChatGPT file: run `agent-shim codex login` again"
        )
    };
    let obj = val.as_object().ok_or_else(invalid)?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "registeredClientId" | "grant"))
    {
        return Err(invalid());
    }
    let registered_client_id = match obj.get("registeredClientId") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(invalid)?
                .to_owned(),
        ),
    };
    let grant = match obj.get("grant") {
        None => None,
        Some(v) => Some(parse_siwc_grant(v).ok_or_else(invalid)?),
    };
    Ok(SiwcFile {
        registered_client_id,
        grant,
    })
}

/// Doctor findings for a Codex-agent identity (`identity` + `sign-in` sections).
#[must_use]
pub fn codex_identity_findings(
    name: &str,
    farm_root: &str,
    identity: &Value,
) -> Vec<DoctorFinding> {
    let incompatible = identity.get("provider").is_some()
        || identity.get("credential").is_some()
        || identity.get("anchors").is_some();
    vec![
        DoctorFinding {
            section: DoctorSection::Identity,
            subject: Some(name.to_owned()),
            severity: if incompatible {
                DoctorSeverity::Fail
            } else {
                DoctorSeverity::Pass
            },
            message: if incompatible {
                format!(
                    "{name} is a Codex identity with Claude-only provider, credential or anchor settings."
                )
            } else {
                format!("{name} is a valid Codex identity; its home is {farm_root}.")
            },
            subject_precedes_message: true,
        },
        DoctorFinding {
            section: DoctorSection::SignIn,
            subject: Some(name.to_owned()),
            severity: DoctorSeverity::Warn,
            message: format!(
                "Codex login not queried. Run agent-shim run --agent codex @{name} login status to validate its isolated login."
            ),
            subject_precedes_message: true,
        },
    ]
}

// ---------------------------------------------------------------------------
// Pool shared-login & window-read checks
// ---------------------------------------------------------------------------

/// Direct members of one pool sharing one login account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedLoginMembers {
    pub members: Vec<String>,
    pub account: AccountMetadata,
}

/// Groups direct identity members of a pool that share one `loginKeyOf`.
#[must_use]
pub fn shared_login_members<'a>(
    members: &[String],
    account_of: impl Fn(&str) -> Option<&'a AccountMetadata>,
) -> Vec<SharedLoginMembers> {
    let known: Vec<(&str, &AccountMetadata)> = members
        .iter()
        .filter_map(|identity| {
            if pool_name_of(identity).is_some() {
                None
            } else {
                account_of(identity).map(|acct| (identity.as_str(), acct))
            }
        })
        .collect();
    group_shared_logins(&known, |(_, acct)| login_key_of(acct))
        .into_iter()
        .filter_map(|indices| {
            let &first_idx = indices.first()?;
            let first = known.get(first_idx)?;
            Some(SharedLoginMembers {
                members: indices
                    .iter()
                    .filter_map(|&idx| known.get(idx).map(|(id, _)| (*id).to_owned()))
                    .collect(),
                account: first.1.clone(),
            })
        })
        .collect()
}

/// Warning sentence describing shared-login members of `pool_name`.
#[must_use]
pub fn describe_shared_login_members(pool_name: &str, shared: &SharedLoginMembers) -> String {
    let holder = summarise_identity_account(&shared.account)
        .as_ref()
        .and_then(describe_account_holder);
    let holder_note = holder.map_or_else(String::new, |h| format!(" ({h})"));
    format!(
        "Pool \"{pool_name}\" lists {}, which hold the same login{holder_note}, so they share one quota window. A launch ranks them as one candidate and never fails over from one to another; keep one of them in the pool.",
        join_names(&shared.members)
    )
}

/// Quota window referenced by a condition, compaction trigger, or job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaWindowName {
    FiveHour,
    SevenDay,
    ExtraUsage,
}

impl QuotaWindowName {
    const fn prose(self) -> &'static str {
        match self {
            Self::FiveHour => "five-hour",
            Self::SevenDay => "seven-day",
            Self::ExtraUsage => "extra-usage",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::FiveHour => "fiveHour",
            Self::SevenDay => "sevenDay",
            Self::ExtraUsage => "extraUsage",
        }
    }
}

const WINDOW_NAMES: [QuotaWindowName; 3] = [
    QuotaWindowName::FiveHour,
    QuotaWindowName::SevenDay,
    QuotaWindowName::ExtraUsage,
];
const WINDOW_FACTS: [&str; 3] = ["remaining", "utilization", "hoursUntilReset"];
const ANTHROPIC_PROVIDER: &str = "anthropic";

/// Set of quota windows received by an identity's last Anthropic state, or `None` if unknown.
#[must_use]
pub fn received_windows(snapshot: Option<&UsageSnapshot>) -> Option<BTreeSet<QuotaWindowName>> {
    let unified = snapshot?
        .providers
        .get(ANTHROPIC_PROVIDER)?
        .rate_limit
        .as_ref()?
        .unified
        .as_ref()?;
    let mut set = BTreeSet::new();
    if unified.five_hour.is_some() {
        set.insert(QuotaWindowName::FiveHour);
    }
    if unified.seven_day.is_some() {
        set.insert(QuotaWindowName::SevenDay);
    }
    if sole_overage_window(unified).is_some() {
        set.insert(QuotaWindowName::ExtraUsage);
    }
    Some(set)
}

fn condition_reads(when: &Value) -> Vec<(QuotaWindowName, String)> {
    let mut reads = Vec::new();
    for window in WINDOW_NAMES {
        let key = window.key();
        if WINDOW_FACTS
            .iter()
            .any(|fact| references_fact(Some(when), &format!("quota.{key}.{fact}")))
        {
            reads.push((window, format!("quota.{key}")));
        }
    }
    if references_fact(Some(when), "quota.burnPerHour") {
        reads.push((QuotaWindowName::FiveHour, "quota.burnPerHour".to_owned()));
    }
    reads
}

fn identities_of(selector: &str, pools: &BTreeMap<String, Value>) -> Vec<String> {
    fn walk(
        selector: &str,
        pools: &BTreeMap<String, Value>,
        visited: &mut BTreeSet<String>,
        out: &mut Vec<String>,
    ) {
        let Some(nested) = pool_name_of(selector) else {
            if !out.iter().any(|s| s == selector) {
                out.push(selector.to_owned());
            }
            return;
        };
        let Some(pool) = pools.get(nested) else {
            return;
        };
        if !visited.insert(nested.to_owned()) {
            return;
        }
        if let Some(items) = pool.get("identities").and_then(Value::as_array) {
            for item in items {
                let member_id = pool_member_identity(item);
                walk(&member_id, pools, visited, out);
            }
        }
    }
    let mut visited = BTreeSet::new();
    let mut out = Vec::new();
    walk(selector, pools, &mut visited, &mut out);
    out
}

/// Warning produced when a pool or job reads a quota window an identity does not receive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowReadFinding {
    pub subject: String,
    pub message: String,
}

/// Pools whose condition or `compactBeforeLimit` reads a window absent from a member's state.
#[must_use]
pub fn pool_window_read_findings(
    pools: &BTreeMap<String, Value>,
    windows_of: &dyn Fn(&str) -> Option<BTreeSet<QuotaWindowName>>,
) -> Vec<WindowReadFinding> {
    let mut findings = Vec::new();
    for (pool_name, pool) in pools {
        let Some(members) = pool.get("identities").and_then(Value::as_array) else {
            continue;
        };
        for member in members {
            let Some(obj) = member.as_object() else {
                continue;
            };
            let Some(member_sel) = obj.get("identity").and_then(Value::as_str) else {
                continue;
            };
            let Some(when) = obj.get("when") else {
                continue;
            };
            let reads = condition_reads(when);
            for identity in identities_of(member_sel, pools) {
                let Some(received) = windows_of(&identity) else {
                    continue;
                };
                for (window, reference) in &reads {
                    if !received.contains(window) {
                        findings.push(WindowReadFinding {
                            subject: pool_name.clone(),
                            message: format!(
                                "Pool \"{pool_name}\" guards {member_sel} with a condition that reads {reference}, but {identity} reports no {} window, so the condition is undecided for it and it always ranks last within its class.",
                                window.prose()
                            ),
                        });
                    }
                }
            }
        }
        if pool.get("compactBeforeLimit").and_then(Value::as_bool) == Some(true) {
            for identity in identities_of(&format!("pool:{pool_name}"), pools) {
                if let Some(received) = windows_of(&identity)
                    && !received.contains(&QuotaWindowName::FiveHour)
                    && !received.contains(&QuotaWindowName::SevenDay)
                {
                    findings.push(WindowReadFinding {
                        subject: pool_name.clone(),
                        message: format!(
                            "Pool \"{pool_name}\" compacts before the limit, but {identity} reports no five-hour or seven-day window, so its sessions are never compacted before the limit."
                        ),
                    });
                }
            }
        }
    }
    findings
}

/// Before-reset jobs whose trigger window is absent from a target identity's state.
#[must_use]
pub fn job_window_read_findings(
    jobs: &BTreeMap<String, Value>,
    pools: &BTreeMap<String, Value>,
    windows_of: &dyn Fn(&str) -> Option<BTreeSet<QuotaWindowName>>,
) -> Vec<WindowReadFinding> {
    let mut findings = Vec::new();
    for (job_name, job) in jobs {
        let Some(trigger_window_str) = job
            .get("trigger")
            .and_then(|t| t.get("beforeReset"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let window = match trigger_window_str {
            "fiveHour" => QuotaWindowName::FiveHour,
            "sevenDay" => QuotaWindowName::SevenDay,
            "extraUsage" => QuotaWindowName::ExtraUsage,
            _ => continue,
        };
        let Some(target) = job.get("target").and_then(Value::as_object) else {
            continue;
        };
        let selector = if let Some(pool) = target.get("pool").and_then(Value::as_str) {
            format!("pool:{pool}")
        } else if let Some(identity) = target.get("identity").and_then(Value::as_str) {
            identity.to_owned()
        } else {
            continue;
        };
        for identity in identities_of(&selector, pools) {
            let Some(received) = windows_of(&identity) else {
                continue;
            };
            if !received.contains(&window) {
                findings.push(WindowReadFinding {
                    subject: job_name.clone(),
                    message: format!(
                        "Job \"{job_name}\" runs before the {} window resets, but {identity} reports no {} window, so the job is skipped whenever it runs as {identity}.",
                        window.prose(),
                        window.prose()
                    ),
                });
            }
        }
    }
    findings
}

// ---------------------------------------------------------------------------
// Models section findings
// ---------------------------------------------------------------------------

/// Classification of one virtual model member reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelMemberKind {
    Virtual,
    Account,
    Family,
    Provider,
}

/// Classifies a member reference under `models`.
#[must_use]
pub fn member_kind_of(reference: &str, models: Option<&Value>) -> ModelMemberKind {
    if reference.starts_with("acct:") {
        return ModelMemberKind::Account;
    }
    if reference.starts_with("family:") {
        return ModelMemberKind::Family;
    }
    let has_virtual = models
        .and_then(|m| m.get("virtual"))
        .and_then(Value::as_object)
        .is_some_and(|v| v.contains_key(reference));
    if has_virtual {
        ModelMemberKind::Virtual
    } else {
        ModelMemberKind::Provider
    }
}

/// Expands nested virtual model references, detecting cycles.
///
/// # Errors
///
/// Returns an error string naming the cycle or missing virtual model.
pub fn expand_members(name: &str, models: Option<&Value>) -> Result<Vec<String>, String> {
    let virtual_map = models
        .and_then(|m| m.get("virtual"))
        .and_then(Value::as_object);
    let top = virtual_map
        .and_then(|v| v.get(name))
        .ok_or_else(|| format!("No virtual model named \"{name}\"."))?;
    let mut expanded = Vec::new();
    fn walk(
        current: &str,
        chain: &[String],
        virtual_map: Option<&serde_json::Map<String, Value>>,
        expanded: &mut Vec<String>,
    ) -> Result<(), String> {
        if let Some(nested) = virtual_map.and_then(|v| v.get(current)) {
            if chain.iter().any(|c| c == current) {
                let mut cycle = chain.to_vec();
                cycle.push(current.to_owned());
                return Err(format!("virtual model cycle: {}", cycle.join(" -> ")));
            }
            if let Some(members) = nested.get("members").and_then(Value::as_array) {
                let mut next_chain = chain.to_vec();
                next_chain.push(current.to_owned());
                for member in members {
                    if let Some(m_str) = member.as_str() {
                        walk(m_str, &next_chain, virtual_map, expanded)?;
                    }
                }
            }
            return Ok(());
        }
        if !expanded.iter().any(|e| e == current) {
            expanded.push(current.to_owned());
        }
        Ok(())
    }
    let chain = vec![name.to_owned()];
    if let Some(members) = top.get("members").and_then(Value::as_array) {
        for member in members {
            if let Some(m_str) = member.as_str() {
                walk(m_str, &chain, virtual_map, &mut expanded)?;
            }
        }
    }
    Ok(expanded)
}

/// Severity of one finding in [`models_findings`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelsFindingSeverity {
    Fail,
    Warn,
}

/// One finding produced by [`models_findings`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelsFinding {
    pub severity: ModelsFindingSeverity,
    pub message: String,
}

fn model_of_ref(reference: &str) -> &str {
    reference
        .find('/')
        .map_or(reference, |idx| &reference[idx + 1..])
}

/// Consistency findings for `config.json` `models`.
#[must_use]
pub fn models_findings(
    models: &Value,
    providers: &[String],
    identities: &[String],
    targets: Option<&[String]>,
) -> Vec<ModelsFinding> {
    let mut findings = Vec::new();
    let provider_set: BTreeSet<&str> = providers.iter().map(String::as_str).collect();
    let identity_set: BTreeSet<&str> = identities.iter().map(String::as_str).collect();
    let empty_obj = serde_json::Map::new();
    let virtual_map = models
        .get("virtual")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let virtual_names: BTreeSet<&str> = virtual_map.keys().map(String::as_str).collect();
    let prices_map = models
        .get("prices")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    let same: Vec<Vec<String>> = models
        .get("same")
        .and_then(Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|g| {
                    g.as_array().map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let distinct: Vec<(String, String)> = models
        .get("distinct")
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|p| {
                    let arr = p.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    for (name, model) in virtual_map {
        if let Some(reserved) = reserved_virtual_model_name_reason(name) {
            findings.push(ModelsFinding {
                severity: ModelsFindingSeverity::Warn,
                message: format!(
                    "Virtual model \"{name}\" is called a reserved name: {reserved}, so no session reaches it by that name. Define it under another name and remove this one with `agent-shim model remove {name} --yes`."
                ),
            });
        }
        let members: Vec<&str> = model
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for &member in &members {
            let kind = member_kind_of(member, Some(models));
            if kind == ModelMemberKind::Provider && !member.contains('/') {
                findings.push(ModelsFinding {
                    severity: ModelsFindingSeverity::Fail,
                    message: format!(
                        "Virtual model \"{name}\" names member \"{member}\", which is neither a defined virtual model nor a provider model (a provider model is <provider>/<model>)."
                    ),
                });
            } else if kind == ModelMemberKind::Provider {
                let prov = member.split('/').next().unwrap_or("");
                if !provider_set.contains(prov) {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Fail,
                        message: format!(
                            "Virtual model \"{name}\" names member \"{member}\", but no provider \"{prov}\" is defined."
                        ),
                    });
                }
            }
            if kind == ModelMemberKind::Virtual && !virtual_names.contains(member) {
                findings.push(ModelsFinding {
                    severity: ModelsFindingSeverity::Fail,
                    message: format!(
                        "Virtual model \"{name}\" names member \"{member}\", but no virtual model \"{member}\" is defined."
                    ),
                });
            }
            if kind == ModelMemberKind::Account {
                let id = member["acct:".len()..].split('/').next().unwrap_or("");
                if !identity_set.contains(id) {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Fail,
                        message: format!(
                            "Virtual model \"{name}\" names member \"{member}\", but no identity \"{id}\" is defined."
                        ),
                    });
                }
            }
        }
        match expand_members(name, Some(models)) {
            Err(err) => {
                findings.push(ModelsFinding {
                    severity: ModelsFindingSeverity::Fail,
                    message: format!("Virtual model \"{name}\" cannot be expanded: {err}"),
                });
            }
            Ok(expanded) => {
                if model.get("mode").and_then(Value::as_str) == Some("cheapest") {
                    let unpriced: Vec<String> = expanded
                        .into_iter()
                        .filter(|m| {
                            !prices_map.contains_key(m)
                                && member_kind_of(m, Some(models)) != ModelMemberKind::Virtual
                        })
                        .collect();
                    if !unpriced.is_empty() {
                        findings.push(ModelsFinding {
                            severity: ModelsFindingSeverity::Warn,
                            message: format!(
                                "Virtual model \"{name}\" chooses by price, but no prices are set for: {}.",
                                unpriced.join(", ")
                            ),
                        });
                    }
                }
            }
        }
    }

    if let Some(tiers) = models.get("tiers").and_then(Value::as_object) {
        for (tier, ref_val) in tiers {
            let Some(ref_str) = ref_val.as_str() else {
                continue;
            };
            let kind = member_kind_of(ref_str, Some(models));
            let known = match kind {
                ModelMemberKind::Virtual => virtual_names.contains(ref_str),
                ModelMemberKind::Provider => {
                    provider_set.contains(ref_str.split('/').next().unwrap_or(""))
                }
                ModelMemberKind::Account | ModelMemberKind::Family => true,
            };
            if !known {
                findings.push(ModelsFinding {
                    severity: ModelsFindingSeverity::Fail,
                    message: format!(
                        "Tier {tier} points at \"{ref_str}\", which names nothing defined."
                    ),
                });
            }
        }
    }

    for group in &same {
        for outer in 0..group.len() {
            for inner in (outer + 1)..group.len() {
                let left = group.get(outer).map_or("", String::as_str);
                let right = group.get(inner).map_or("", String::as_str);
                if !left.starts_with("acct:")
                    && !right.starts_with("acct:")
                    && relate_models(model_of_ref(left), model_of_ref(right))
                        == ModelRelation::Distinct
                {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Warn,
                        message: format!(
                            "\"{left}\" and \"{right}\" are asserted to be one model, but their names say they are different models; check the assertion is not a typo."
                        ),
                    });
                }
                if distinct
                    .iter()
                    .any(|(a, b)| (a == left && b == right) || (a == right && b == left))
                {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Fail,
                        message: format!(
                            "\"{left}\" and \"{right}\" are asserted to be both one model and two models."
                        ),
                    });
                }
            }
        }
    }

    for (name, model) in virtual_map {
        let concrete: Vec<&str> = model
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|m| {
                member_kind_of(m, Some(models)) == ModelMemberKind::Provider && m.contains('/')
            })
            .collect();
        for (idx, &left) in concrete.iter().enumerate() {
            for &right in &concrete[idx + 1..] {
                if relate_models(model_of_ref(left), model_of_ref(right)) == ModelRelation::Same {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Warn,
                        message: format!(
                            "Virtual model \"{name}\" lists \"{left}\" and \"{right}\", which look like one model; a member {FAMILY_PREFIX}{} names every target of it.",
                            family_key_of(model_of_ref(left))
                        ),
                    });
                }
            }
        }
    }

    if let Some(target_refs) = targets {
        let assertions = IdentityAssertions { same, distinct };
        let settings: Vec<(String, Value)> = models
            .get("families")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let families = build_families(target_refs, &assertions, &settings);
        for (name, model) in virtual_map {
            for member in model
                .get("members")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|m| m.starts_with(FAMILY_PREFIX))
            {
                if !families
                    .iter()
                    .any(|f| format!("{FAMILY_PREFIX}{}", f.key) == member)
                {
                    findings.push(ModelsFinding {
                        severity: ModelsFindingSeverity::Warn,
                        message: format!(
                            "Virtual model \"{name}\" names {member}, but no target the providers offer belongs to that family."
                        ),
                    });
                }
            }
        }
    }

    let hidden: Vec<&str> = models
        .get("hide")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let shown: BTreeSet<&str> = models
        .get("show")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut seen_hidden = BTreeSet::new();
    for reference in hidden {
        if seen_hidden.insert(reference) && shown.contains(reference) {
            findings.push(ModelsFinding {
                severity: ModelsFindingSeverity::Fail,
                message: format!(
                    "Model ref \"{reference}\" is both hidden and in the show-only list."
                ),
            });
        }
    }
    findings
}

// ---------------------------------------------------------------------------
// Identity records, farm links, names & catalogue redirects
// ---------------------------------------------------------------------------

/// Displaced identity record read from a superseded resync farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplacedIdentityRecord {
    pub id: String,
    pub name: Option<String>,
    pub directory_present: bool,
}

/// Finding about identity records themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityRecordFinding {
    pub severity: DoctorSeverity,
    pub message: String,
    pub subject: String,
}

fn file_basename(file: &str) -> String {
    file.rsplit(['/', '\\']).next().unwrap_or(file).to_owned()
}

/// Produces findings for stray rename files, interrupted name renames, duplicate names, and displaced farms.
#[must_use]
pub fn identity_record_findings(
    records: &[IdentityRecord],
    displaced: &[DisplacedIdentityRecord],
    name_renames: &[(String, String)],
    stray_name_rename_files: &[String],
) -> Vec<IdentityRecordFinding> {
    let mut findings = Vec::new();
    for file in stray_name_rename_files {
        findings.push(IdentityRecordFinding {
            severity: DoctorSeverity::Warn,
            message: format!(
                "{file} holds the record of a rename of an identity's name, but not under the file name that rename keeps it in, so nothing reads it or removes it. Remove it."
            ),
            subject: file_basename(file),
        });
    }
    for (from, description) in name_renames {
        findings.push(IdentityRecordFinding {
            severity: DoctorSeverity::Fail,
            message: description.clone(),
            subject: from.clone(),
        });
    }
    for (name, ids) in duplicate_identity_names(records) {
        let dirs: Vec<String> = ids.iter().map(|id| format!("identities/{id}")).collect();
        let first_id = ids.first().map_or("<id>", String::as_str);
        findings.push(IdentityRecordFinding {
            severity: DoctorSeverity::Fail,
            message: format!(
                "Identity name \"{name}\" is claimed by more than one identity ({}), so nothing that names it can be resolved. Rename all but one by its id: agent-shim identity rename {first_id} <new name> --id",
                dirs.join(", ")
            ),
            subject: name,
        });
    }
    for entry in displaced {
        let dir_state = if entry.directory_present {
            "holds none yet"
        } else {
            "is missing"
        };
        let message = match &entry.name {
            Some(name) => format!(
                "Identity \"{name}\" has no identity.json in identities/{}, which {dir_state}: its identity.json is in a superseded farm a resync left when it was interrupted. The next launch of \"{name}\" puts it back.",
                entry.id
            ),
            None => {
                let recovery = if records
                    .iter()
                    .any(|record| record.name.as_deref() == Some(entry.id.as_str()))
                {
                    format!(
                        "and its id is the name of another identity, so a launch by its id reaches that one: repair the file in the superseded farm and launch it by the name the file gives, or rename the identity named \"{}\" first and then launch this one by its id (`agent-shim run @{}`) to put it back.",
                        entry.id, entry.id
                    )
                } else {
                    format!(
                        "so launch it by its id (`agent-shim run @{}`) to put it back, then repair the file.",
                        entry.id
                    )
                };
                format!(
                    "The identity stored under identities/{} has no identity.json in identities/{}, which {dir_state}: its identity.json is in a superseded farm a resync left when it was interrupted. Its identity.json gives no name that can be read, {recovery}",
                    entry.id, entry.id
                )
            }
        };
        findings.push(IdentityRecordFinding {
            severity: DoctorSeverity::Warn,
            message,
            subject: entry.name.clone().unwrap_or_else(|| entry.id.clone()),
        });
    }
    findings
}

/// Dangling symlink in an identity's farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DanglingFarmLink {
    pub rel: String,
    pub target: Option<String>,
}

/// Farm link audit facts for one identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorFarmLinksInput {
    pub name: String,
    pub id: String,
    pub dangling: Vec<DanglingFarmLink>,
}

fn dangling_remedy(is_codex: bool, name: &str, rel: &str) -> String {
    if is_codex {
        return format!(
            "Codex cannot write through it. A launch with `agent-shim run --agent codex @{name}` resyncs the farm and leaves the link out."
        );
    }
    let lost = if rel == "sessions" {
        " (an interactive session's record under sessions/ is lost, so the session is missing from `claude agents`)"
    } else {
        ""
    };
    format!(
        "Claude Code cannot write through it{lost}. A launch through agent-shim resyncs the farm and leaves the link out, but a session started with this directory as CLAUDE_CONFIG_DIR does not. Run `agent-shim identity resync {name}` in the directory those sessions start in to bring the farm up to date without launching."
    )
}

/// Emits findings for dangling farm links across identities.
pub fn push_farm_link_findings(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    farms: &[DoctorFarmLinksInput],
    codex_names: &BTreeSet<String>,
) {
    let mut found = false;
    for farm in farms {
        let is_codex = codex_names.contains(&farm.name);
        for link in &farm.dangling {
            found = true;
            let points = link
                .target
                .as_deref()
                .map_or_else(String::new, |t| format!(" to {t}"));
            push(
                DoctorSection::FarmLinks,
                DoctorSeverity::Warn,
                format!(
                    "identities/{}/{} is a farm link{points} that leads nowhere, so {}",
                    farm.id,
                    link.rel,
                    dangling_remedy(is_codex, &farm.name, &link.rel)
                ),
                Some(&farm.name),
            );
        }
    }
    if !found {
        push(
            DoctorSection::FarmLinks,
            DoctorSeverity::Pass,
            "Every identity's farm links lead somewhere.".to_owned(),
            None,
        );
    }
}

fn qualified_spelling(name: &str) -> String {
    if without_context_marker(name) == AUTO_MODEL {
        format!("{SELECTOR_PREFIX}provider:{name}/<model>")
    } else {
        format!("{name}/<model>")
    }
}

/// Audits a stored file name (`profile` or `provider`) and reports whether it is usable.
pub fn push_name_finding(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    section: DoctorSection,
    kind: &str,
    name: &str,
    path: &str,
) -> bool {
    if section == DoctorSection::Provider
        && let Some(reason) = reserved_provider_name_reason(name)
    {
        let q_name = json!(name).to_string();
        let q_spelling = json!(qualified_spelling(name)).to_string();
        push(
            DoctorSection::Provider,
            DoctorSeverity::Warn,
            format!(
                "The provider {q_name} is called a bare model name: {reason}, so a session's bare {q_name} follows its route and never selects this provider. Rename it, or select it with {q_spelling}."
            ),
            Some(name),
        );
    }
    if is_file_name(name) {
        return true;
    }
    let rule = format!(
        "must start with a letter or digit, contain only letters, digits, dots, dashes, underscores and at signs, and be at most {MAX_NAME_BYTES} bytes"
    );
    let q_name = json!(name).to_string();
    if !is_stored_name(name) {
        push(
            section,
            DoctorSeverity::Fail,
            format!(
                "{path} cannot be used as a {kind}: its name is {q_name}, and a name {rule}. Rename or remove the file."
            ),
            Some(name),
        );
        return false;
    }
    push(
        section,
        DoctorSeverity::Warn,
        format!(
            "The {kind} {q_name} is stored under a name that does not fit the shape names are given now (a name {rule}). It still works from your own configuration, but a project file cannot name it. Rename {path} to a name that fits, and change what names it."
        ),
        Some(name),
    );
    true
}

/// Emits warning when a provider catalogue refresh hit a redirect.
pub fn push_catalogue_redirect_finding(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    provider_name: &str,
    reason: &str,
) {
    let q_name = json!(provider_name).to_string();
    let q_reason = json!(reason).to_string();
    push(
        DoctorSection::Provider,
        DoctorSeverity::Warn,
        format!(
            "The catalogue refresh of provider {q_name} reached a redirect, which a catalogue read never follows (its request carries the provider's credential, and a redirect target is another origin), so its catalogue is not being kept current. Set the provider's base URL (or its catalogue.url) to the address it redirects to, which running agent-shim provider models <name> --refresh from a shell prints. The refresh recorded: {q_reason}."
        ),
        Some(provider_name),
    );
}

/// Reports macOS Keychain status for each non-Codex identity, or skips off macOS.
pub fn push_keychain_findings(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    platform: &str,
    run: Option<&dyn CommandRunPort>,
    identities: &[(String, String)],
    codex_names: &BTreeSet<String>,
) {
    let Some(runner) = (platform == "darwin").then_some(run).flatten() else {
        push(
            DoctorSection::Keychain,
            DoctorSeverity::Pass,
            "Skipped (not macOS).".to_owned(),
            None,
        );
        return;
    };
    for (name, farm_root) in identities {
        if codex_names.contains(name) {
            continue;
        }
        let result = lookup_keychain_service(runner, farm_root);
        let msg = if result.found {
            result.note
        } else {
            format!(
                "{} The sign-in section reports whether a login is stored elsewhere.",
                result.note
            )
        };
        push(
            DoctorSection::Keychain,
            DoctorSeverity::Pass,
            msg,
            Some(name.as_str()),
        );
    }
}

// ---------------------------------------------------------------------------
// Front door process & listener checks
// ---------------------------------------------------------------------------

/// Result of listing running front-door supervisor PIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontDoorSupervisorListing {
    Ok { pids: Vec<u32> },
    Err(String),
}

/// Parses ascending PIDs of `__frontdoor-supervisor` processes from `ps -o pid=,command=`.
#[must_use]
pub fn parse_front_door_supervisor_pids(ps_output: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in ps_output.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid_text) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_text.parse::<u32>() else {
            continue;
        };
        if pid > 0 && parts.any(|arg| arg == FRONT_DOOR_SUPERVISOR_ARGUMENT) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Raw `ps -o pid=,stat=,command= -p <pids>` output for pure liveness parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsRun<'a> {
    pub status: Option<i32>,
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub error: Option<&'a str>,
}

/// Zombie-aware liveness verdict across asked PIDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontDoorLiveness {
    pub doors: BTreeSet<u32>,
    pub unknown: BTreeMap<u32, String>,
}

fn parse_pid_too_large(line: &str) -> Option<u32> {
    line.trim()
        .strip_prefix("ps: process id too large: ")?
        .parse::<u32>()
        .ok()
}

fn refused_every_pid_as_too_large(run: &PsRun<'_>, asked: &[u32]) -> bool {
    let lines: Vec<&str> = run
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if run.status != Some(1) || !run.stdout.trim().is_empty() || lines.is_empty() {
        return false;
    }
    let mut too_large = BTreeSet::new();
    for line in &lines {
        let Some(pid) = parse_pid_too_large(line) else {
            return false;
        };
        too_large.insert(pid);
    }
    !asked.is_empty() && asked.iter().all(|pid| too_large.contains(pid))
}

fn ps_failure(run: &PsRun<'_>) -> Option<String> {
    if let Some(err) = run.error {
        return Some(err.to_owned());
    }
    let Some(status) = run.status else {
        return Some("ps was terminated before it answered".to_owned());
    };
    let none_exist = status == 1 && run.stdout.trim().is_empty() && run.stderr.trim().is_empty();
    if status != 0 && !none_exist {
        let stderr = run.stderr.trim();
        return Some(if stderr.is_empty() {
            format!("ps exited {status}")
        } else {
            format!("ps exited {status}: {stderr}")
        });
    }
    None
}

/// Interprets one `ps -o pid=,stat=,command= -p <pids>` output for `asked` PIDs.
#[must_use]
pub fn front_door_liveness_from_ps(run: &PsRun<'_>, asked: &[u32]) -> FrontDoorLiveness {
    if refused_every_pid_as_too_large(run, asked) {
        return FrontDoorLiveness::default();
    }
    if let Some(failure) = ps_failure(run) {
        return FrontDoorLiveness {
            doors: BTreeSet::new(),
            unknown: asked.iter().map(|&pid| (pid, failure.clone())).collect(),
        };
    }
    let asked_set: BTreeSet<u32> = asked.iter().copied().collect();
    let mut seen = BTreeSet::new();
    let mut doors = BTreeSet::new();
    for line in run.stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if !asked_set.contains(&pid) || !seen.insert(pid) {
            continue;
        }
        let Some(stat) = parts.next() else {
            continue;
        };
        if !stat.starts_with('Z') && parts.any(|arg| arg == FRONT_DOOR_SUPERVISOR_ARGUMENT) {
            doors.insert(pid);
        }
    }
    FrontDoorLiveness {
        doors,
        unknown: BTreeMap::new(),
    }
}

/// Front-door listener role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontDoorListenerKind {
    Provider,
    Connect,
}

impl FrontDoorListenerKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Connect => "connect",
        }
    }

    const fn routes_description(self) -> &'static str {
        match self {
            Self::Provider => "provider sessions (`z`, `m` and the like)",
            Self::Connect => "every plain OAuth session, which reaches Anthropic through it",
        }
    }
}

/// Probe result for one front-door listener.
#[derive(Clone, Debug, PartialEq)]
pub struct FrontDoorListenerReading {
    pub listener: FrontDoorListenerKind,
    pub port: u16,
    pub ok: bool,
    pub reason: Option<String>,
    pub elapsed_ms: f64,
}

/// Registered launch session summary inspected by doctor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontDoorSessionSummary {
    pub pid: u32,
    pub started_at: u64,
    pub supervisor_pid: Option<u32>,
}

/// Attribution facts for a self-hosted Remote Control mint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcSelfHostMintFacts {
    pub attributable: bool,
    pub holders: Option<usize>,
}

/// Emits front-door supervisor process findings.
pub fn push_front_door(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    supervisors: &FrontDoorSupervisorListing,
    registered_pid: Option<u32>,
    live_sessions: &[FrontDoorSessionSummary],
    draining: &[u32],
) {
    let all_pids = match supervisors {
        FrontDoorSupervisorListing::Err(msg) => {
            push(
                DoctorSection::Frontdoor,
                DoctorSeverity::Warn,
                format!(
                    "Could not list processes to look for duplicate front door supervisors: {msg}."
                ),
                None,
            );
            return;
        }
        FrontDoorSupervisorListing::Ok { pids } => pids,
    };
    let draining_pids: Vec<u32> = all_pids
        .iter()
        .copied()
        .filter(|pid| draining.contains(pid))
        .collect();
    for &pid in &draining_pids {
        let pid_str = pid.to_string();
        push(
            DoctorSection::Frontdoor,
            DoctorSeverity::Warn,
            format!(
                "Front door supervisor pid {pid} is draining: it has released its addresses and exits once the connections it carried have ended."
            ),
            Some(&pid_str),
        );
    }
    let pids: Vec<u32> = all_pids
        .iter()
        .copied()
        .filter(|pid| !draining.contains(pid))
        .collect();
    if pids.is_empty() {
        push(
            DoctorSection::Frontdoor,
            DoctorSeverity::Pass,
            if draining_pids.is_empty() {
                "No front door supervisor is running.".to_owned()
            } else {
                "No front door supervisor is serving.".to_owned()
            },
            None,
        );
        return;
    }
    if pids.len() == 1 {
        push(
            DoctorSection::Frontdoor,
            DoctorSeverity::Pass,
            format!("One front door supervisor is running (pid {}).", pids[0]),
            None,
        );
        return;
    }
    let registered_alive = registered_pid.is_some_and(|reg| pids.contains(&reg));
    let serving = match (registered_pid, registered_alive) {
        (Some(reg), true) => {
            format!("The front door state file names pid {reg} as the serving supervisor.")
        }
        _ => "The front door state file names no running supervisor.".to_owned(),
    };
    for &pid in &pids {
        if Some(pid) == registered_pid {
            continue;
        }
        let pid_str = pid.to_string();
        let served = live_sessions
            .iter()
            .filter(|s| s.supervisor_pid == Some(pid))
            .count();
        if let Some(reg) = registered_pid
            && registered_alive
            && served > 0
        {
            let suffix = if served == 1 { "" } else { "es" };
            push(
                DoctorSection::Frontdoor,
                DoctorSeverity::Warn,
                format!(
                    "Front door supervisor pid {pid} has been superseded by pid {reg} and still serves {served} launch{suffix} registered against it; it exits once they end."
                ),
                Some(&pid_str),
            );
            continue;
        }
        push(
            DoctorSection::Frontdoor,
            DoctorSeverity::Fail,
            format!(
                "Front door supervisor pid {pid} is running beside {} other(s). {serving} Stop it with `kill {pid}`; launches still connected to it lose their door.",
                pids.len() - 1
            ),
            Some(&pid_str),
        );
    }
}

/// Emits listener probe findings and self-hosted Remote Control mint attribution checks.
pub fn push_front_door_readings(
    push: &mut impl FnMut(DoctorSection, DoctorSeverity, String, Option<&str>),
    listeners: Option<&[FrontDoorListenerReading]>,
    rc_self_host_mint: Option<RcSelfHostMintFacts>,
) {
    if let Some(readings) = listeners {
        for reading in readings {
            let where_addr = format!("127.0.0.1:{}", reading.port);
            let label = reading.listener.label();
            if reading.ok {
                let rounded = reading.elapsed_ms.round();
                #[allow(clippy::cast_possible_truncation)]
                let ms_int = if rounded.is_finite() {
                    rounded as i64
                } else {
                    0
                };
                push(
                    DoctorSection::Frontdoor,
                    DoctorSeverity::Pass,
                    format!(
                        "The front door's {label} listener on {where_addr} accepted a probe in {ms_int} ms."
                    ),
                    Some(label),
                );
                continue;
            }
            let reason_part = reading
                .reason
                .as_deref()
                .map_or_else(String::new, |r| format!(" ({r})"));
            push(
                DoctorSection::Frontdoor,
                DoctorSeverity::Fail,
                format!(
                    "The front door's {label} listener on {where_addr} did not accept a probe{reason_part}, so {} cannot get through while it stays like this. The supervisor is alive but is not serving: `agent-shim frontdoor restart` replaces it.",
                    reading.listener.routes_description()
                ),
                Some(label),
            );
        }
    }
    if let Some(mint) = rc_self_host_mint
        && !mint.attributable
    {
        let holders_msg = if mint.holders == Some(0) {
            "no identity holds it"
        } else {
            "more than one identity holds it"
        };
        push(
            DoctorSection::Frontdoor,
            DoctorSeverity::Fail,
            format!(
                "The self-hosted Remote Control credential was minted before the door recorded its identity, and {holders_msg}, so a door with the mode on refuses every launch's calls on the intercepted hosts. Mint it again: agent-shim frontdoor rc selfhost mint <identity>."
            ),
            None,
        );
    }
}
