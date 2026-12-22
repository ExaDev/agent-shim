//! CLI handlers for `agent-shim usage` and `agent-shim account show` matching
//! `src/usage/commands.ts` and `src/usage/read.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::check_report::{CommandRunPort, SignInAnswer, SignInState};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{
    gone_identity_label, identity_directory, identity_records, list_identities,
    read_identity_by_id, require_identity_id, unreadable_identity_label,
};
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::rate_limit::{QuotaWindow, UnifiedRateLimit, overage_window_of};
use agent_shim_core::usage::resets::{collect_resets, format_period, format_reset_row};
use agent_shim_core::usage::store::{
    UsageStore, UsageSummary, list_usage_snapshots, read_account_metadata_strict, read_usage_log,
    read_usage_snapshot, summarise_usage,
};
use agent_shim_core::usage::windows::{
    AccountMetadata, LimitEvent, ProviderQuota, ProviderUsageState, RateLimitState, UsageSnapshot,
    describe_account_organisation,
};
use agent_shim_door::codex::{PooledUpstreamFetch, UpstreamFetch};
use agent_shim_door::keepers::{
    AnthropicRefreshOutcome, QuotaRefreshOutcome, QuotaRefresher, QuotaRefresherDeps,
    UpstreamQuotaHttp, create_provider_lookup, is_anthropic_usage_probeable,
};
use agent_shim_door::provider_route::{
    AsyncCredentialPort, RealAsyncCredentialPort, SharedCredentialResolver,
};
use agent_shim_door::real_port::run_async_sync;
use agent_shim_door::state::RealDoorFs;
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::PooledHttpClient;
use serde_json::{Map, Value, json};

use crate::launcher::pool::real_anthropic_usage_refresher;
use crate::launcher::real_ports::{
    RealConfigFs, RealFarmFs, RealRunPort, identity_sign_in, now_epoch_ms, resolve_home_dir,
};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};
use super::parsers::{is_time_zone, parse_duration_option};

const PERCENT: f64 = 100.0;
const DECIMAL_RADIX: f64 = 10.0;
const QUOTA_CONTINUATION_INDENT: &str = "                                           ";

/// Callback invoked by `--refresh` before collecting usage or account output.
pub type RefreshQuotasFn<'a> =
    &'a dyn Fn(&LayoutPaths, Option<&str>, Option<&str>) -> Result<Vec<String>, CliError>;

/// Injectable ports for `usage` and `account` handlers so tests avoid probing live processes or the network.
pub struct UsageCommandPorts<'a> {
    pub now_ms: f64,
    pub run_port: &'a dyn CommandRunPort,
    pub refresh: Option<RefreshQuotasFn<'a>>,
}

/// Filters for `agent-shim usage`.
#[derive(Clone, Debug, Default)]
pub struct UsageFilters<'a> {
    pub identity: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub since_ms: Option<f64>,
}

/// Collected `agent-shim usage` report matching TS `UsageReport`.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageReport {
    pub since: Option<String>,
    pub log_dir: String,
    pub summaries: Vec<UsageSummary>,
    pub snapshots: Vec<UsageSnapshot>,
    pub invalid_lines: usize,
}

impl UsageReport {
    /// Serializes [`UsageReport`] to JSON matching the TS command's `--json` schema.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(ref since) = self.since {
            obj.insert("since".to_owned(), Value::String(since.clone()));
        }
        obj.insert("logDir".to_owned(), Value::String(self.log_dir.clone()));
        obj.insert(
            "summaries".to_owned(),
            Value::Array(self.summaries.iter().map(usage_summary_to_json).collect()),
        );
        obj.insert(
            "snapshots".to_owned(),
            Value::Array(self.snapshots.iter().map(UsageSnapshot::to_json).collect()),
        );
        obj.insert("invalidLines".to_owned(), json!(self.invalid_lines));
        Value::Object(obj)
    }
}

fn usage_summary_to_json(summary: &UsageSummary) -> Value {
    let mut obj = Map::new();
    if let Some(ref identity) = summary.identity {
        obj.insert("identity".to_owned(), Value::String(identity.clone()));
    }
    obj.insert(
        "provider".to_owned(),
        Value::String(summary.provider.clone()),
    );
    obj.insert("requests".to_owned(), json!(summary.requests));
    obj.insert("failed".to_owned(), json!(summary.failed));
    obj.insert(
        "limits".to_owned(),
        json!({
            "rate-limited": summary.limits.rate_limited,
            "quota-exhausted": summary.limits.quota_exhausted,
        }),
    );
    obj.insert(
        "tokens".to_owned(),
        json!({
            "inputTokens": summary.tokens.input_tokens,
            "outputTokens": summary.tokens.output_tokens,
            "cacheCreationInputTokens": summary.tokens.cache_creation_input_tokens,
            "cacheReadInputTokens": summary.tokens.cache_read_input_tokens,
        }),
    );
    obj.insert(
        "firstAt".to_owned(),
        Value::String(summary.first_at.clone()),
    );
    obj.insert("lastAt".to_owned(), Value::String(summary.last_at.clone()));
    obj.insert("models".to_owned(), json!(summary.models));
    Value::Object(obj)
}

/// One identity's `agent-shim account show` view.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountView {
    pub identity: String,
    pub account: Option<AccountMetadata>,
    pub sign_in: SignInAnswer,
    pub usage: Option<UsageSnapshot>,
}

impl AccountView {
    /// Serializes [`AccountView`] to JSON matching TS `account show --json`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        if let Some(ref account) = self.account {
            obj.insert("account".to_owned(), account.to_json());
        }
        let sign_in_state = match self.sign_in.state {
            SignInState::SignedIn => "signed-in",
            SignInState::SignedOut => "signed-out",
            SignInState::Token => "token",
        };
        obj.insert(
            "signIn".to_owned(),
            json!({
                "state": sign_in_state,
                "detail": self.sign_in.detail,
            }),
        );
        if let Some(ref usage) = self.usage {
            obj.insert("usage".to_owned(), usage.to_json());
        }
        Value::Object(obj)
    }
}

fn identity_label_map(paths: &LayoutPaths) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    for rec in identity_records(&RealConfigFs, paths) {
        let label = match rec.name {
            Some(name) => name,
            None => unreadable_identity_label(&rec.id),
        };
        labels.insert(rec.id, label);
    }
    labels
}

fn label_for(labels: &BTreeMap<String, String>, id: &str) -> String {
    labels
        .get(id)
        .cloned()
        .unwrap_or_else(|| gone_identity_label(id))
}

/// Collects `agent-shim usage` purely from disk (`collectUsageReport`).
///
/// # Errors
///
/// Returns [`CliError`] when an explicit `identity` does not exist or a snapshot file is invalid.
pub fn collect_usage_report(
    paths: &LayoutPaths,
    filters: &UsageFilters<'_>,
) -> Result<UsageReport, CliError> {
    let fs = RealConfigFs;
    let id = match filters.identity {
        Some(name) => Some(require_identity_id(&fs, paths, name)?),
        None => None,
    };
    let labels = identity_label_map(paths);
    let log = read_usage_log(&fs, Path::new(&paths.usage_log_dir), filters.since_ms);

    let filtered_records: Vec<_> = log
        .records
        .into_iter()
        .filter(|rec| {
            id.as_deref()
                .is_none_or(|target_id| rec.identity.as_deref() == Some(target_id))
                && filters
                    .provider
                    .is_none_or(|target_prov| rec.provider == target_prov)
        })
        .map(|mut rec| {
            if let Some(ref raw_id) = rec.identity {
                rec.identity = Some(label_for(&labels, raw_id));
            }
            rec
        })
        .collect();

    let raw_snapshots = match id.as_deref() {
        Some(target_id) => {
            read_usage_snapshot(&fs, Path::new(&paths.usage_snapshots_dir), target_id)
                .map_err(|err| CliError::Failure(err.to_string()))?
                .into_iter()
                .collect()
        }
        None => list_usage_snapshots(&fs, Path::new(&paths.usage_snapshots_dir))
            .map_err(|err| CliError::Failure(err.to_string()))?,
    };

    let snapshots: Vec<UsageSnapshot> = raw_snapshots
        .into_iter()
        .filter_map(|mut snap| {
            if let Some(target_prov) = filters.provider {
                snap.providers.retain(|name, _| name == target_prov);
            }
            if snap.providers.is_empty() {
                return None;
            }
            snap.identity = label_for(&labels, &snap.identity);
            Some(snap)
        })
        .collect();

    let since = match filters.since_ms {
        None => None,
        Some(ms) => Some(
            iso_of(ms).ok_or_else(|| CliError::Usage(format!("Invalid timestamp \"{ms}\".")))?,
        ),
    };

    Ok(UsageReport {
        since,
        log_dir: paths.usage_log_dir.clone(),
        summaries: summarise_usage(&filtered_records),
        snapshots,
        invalid_lines: log.invalid_lines,
    })
}

fn format_pct(utilization: f64) -> String {
    let rounded = (utilization * PERCENT).round();
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    #[allow(clippy::cast_possible_truncation)]
    if clean.is_finite() && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&clean) {
        format!("{}", clean as i64)
    } else {
        clean.to_string()
    }
}

fn format_js_number(value: f64) -> String {
    let clean = if value == 0.0 { 0.0 } else { value };
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    if clean.is_finite()
        && clean.fract() == 0.0
        && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&clean)
    {
        format!("{}", clean as i64)
    } else {
        clean.to_string()
    }
}

/// Formats `minor` currency units in `en-GB` currency notation matching JS `Intl.NumberFormat`.
#[must_use]
pub fn format_money(minor: f64, currency: &str) -> String {
    if !minor.is_finite() {
        return minor.to_string();
    }
    let upper = currency.to_ascii_uppercase();
    let decimals: usize = match upper.as_str() {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "HUF" | "TWD" | "UGX" | "RWF" | "PYG" | "XAF"
        | "XOF" | "XPF" | "BIF" | "DJF" | "GNF" | "KMF" | "MGA" | "VUV" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    };
    let factor = DECIMAL_RADIX.powi(i32::try_from(decimals).unwrap_or(2));
    let major = minor / factor;
    let abs_rounded_minor = (major.abs() * factor).round();
    let neg = major < 0.0 && abs_rounded_minor > 0.0;
    let formatted_num = format!("{:.decimals$}", abs_rounded_minor / factor);

    let (int_part, frac_part) = formatted_num
        .split_once('.')
        .map_or((formatted_num.as_str(), None), |(i, f)| (i, Some(f)));

    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (int_part.len() - idx) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }

    let num_str = match frac_part {
        Some(frac) if !frac.is_empty() => format!("{grouped}.{frac}"),
        _ => grouped,
    };

    let prefix = match upper.as_str() {
        "GBP" => "£".to_owned(),
        "USD" => "US$".to_owned(),
        "EUR" => "€".to_owned(),
        "JPY" => "JP¥".to_owned(),
        "CNY" => "CN¥".to_owned(),
        "CAD" => "CA$".to_owned(),
        "AUD" => "A$".to_owned(),
        "NZD" => "NZ$".to_owned(),
        "HKD" => "HK$".to_owned(),
        "INR" => "₹".to_owned(),
        "KRW" => "₩".to_owned(),
        "BRL" => "R$".to_owned(),
        "MXN" => "MX$".to_owned(),
        _ => format!("{upper}\u{00A0}"),
    };

    if neg {
        format!("-{prefix}{num_str}")
    } else {
        format!("{prefix}{num_str}")
    }
}

fn format_window(label: &str, window: &QuotaWindow) -> String {
    let used = match window.utilization {
        None => "usage unknown".to_owned(),
        Some(u) => format!("{}% used", format_pct(u)),
    };
    let grace = match window.grace_utilization {
        None => String::new(),
        Some(g) => format!(", in grace, {}% of the allowance used", format_pct(g)),
    };
    let resets = match window.resets_at.as_deref() {
        None => String::new(),
        Some(r) => format!(", resets {r}"),
    };
    let status = match window.status.as_deref() {
        None => String::new(),
        Some(s) => format!(" ({s})"),
    };
    format!("{label} {used}{grace}{resets}{status}")
}

fn extra_usage_parts(unified: &UnifiedRateLimit) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(window) = overage_window_of(unified) {
        let measured = window.utilization.is_some() || window.resets_at.is_some();
        if measured {
            parts.push(format_window("extra usage", &window));
        } else {
            let status = window.status.as_deref().unwrap_or("unknown");
            parts.push(format!("extra usage {status}"));
        }
    }
    if let Some(ref spend) = unified.extra_usage_spend {
        let cap = spend.limit_minor.map_or_else(String::new, |lim| {
            format!(" of {}", format_money(lim, &spend.currency))
        });
        parts.push(format!(
            "extra usage spend {}{cap}",
            format_money(spend.used_minor, &spend.currency)
        ));
    }
    if unified.overage_in_use == Some(true) {
        parts.push("served on extra usage".to_owned());
    }
    if let Some(ref reason) = unified.overage_disabled_reason {
        parts.push(format!("extra usage disabled: {reason}"));
    }
    parts
}

fn format_rate_limit(state: &RateLimitState) -> String {
    let Some(ref unified) = state.unified else {
        let hdrs = state
            .headers
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("rate-limit headers (as of {}): {hdrs}", state.observed_at);
    };

    let mut parts = Vec::new();
    if let Some(ref w) = unified.five_hour {
        parts.push(format_window("5h", w));
    }
    if let Some(ref w) = unified.seven_day {
        parts.push(format_window("7d", w));
    }
    if let Some(ref w) = unified.seven_day_overage_included {
        parts.push(format_window("7d overage-included", w));
    }
    parts.push(format!(
        "status {}",
        unified.status.as_deref().unwrap_or("unknown")
    ));
    if unified.fallback_available == Some(true) {
        parts.push("fallback available".to_owned());
    }
    parts.extend(extra_usage_parts(unified));
    format!("quota (as of {}): {}", state.observed_at, parts.join("; "))
}

fn format_limit(limit: &LimitEvent) -> String {
    let mut wait = Vec::new();
    if let Some(ref r) = limit.classification.reset_at {
        wait.push(format!("resets {r}"));
    }
    if let Some(sec) = limit.classification.retry_after_seconds {
        wait.push(format!("retry after {}s", format_js_number(sec)));
    }
    let window_part = match limit.classification.window.as_deref() {
        None => String::new(),
        Some(w) => format!(" on the {w} window"),
    };
    let wait_part = if wait.is_empty() {
        String::new()
    } else {
        format!(", {}", wait.join(", "))
    };
    format!(
        "last limit: {} ({}) at {}{window_part}{wait_part}",
        limit.classification.kind.as_str(),
        limit.status,
        limit.observed_at
    )
}

fn format_count(value: f64) -> String {
    let rounded = (value * PERCENT).round() / PERCENT;
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    let mut out = format!("{clean:.2}");
    if out.contains('.') {
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            out.pop();
        }
    }
    out
}

fn format_quota(quota: &ProviderQuota) -> Vec<String> {
    quota
        .windows
        .iter()
        .enumerate()
        .map(|(index, window)| {
            let counts = match (window.used, window.limit) {
                (Some(used), Some(limit)) => {
                    format!(", {} of {}", format_count(used), format_count(limit))
                }
                _ => String::new(),
            };
            let resets = match window.resets_at.as_deref() {
                None => String::new(),
                Some(r) => format!(", resets {r}"),
            };
            let head = if index == 0 {
                let level = match quota.level.as_deref() {
                    None => String::new(),
                    Some(lvl) => format!(" ({lvl})"),
                };
                format!(
                    "quota via {}{level}, observed {}: ",
                    quota.source, quota.observed_at
                )
            } else {
                QUOTA_CONTINUATION_INDENT.to_owned()
            };
            format!(
                "  {head}{} {} {}% used{counts}{resets}",
                window.measures,
                format_period(window),
                format_pct(window.utilization)
            )
        })
        .collect()
}

fn snapshot_lines_for_state(state: &ProviderUsageState) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(ref rl) = state.rate_limit {
        lines.push(format!("  {}", format_rate_limit(rl)));
    }
    if let Some(ref quota) = state.quota {
        lines.extend(format_quota(quota));
    }
    if let Some(ref last_limit) = state.last_limit {
        lines.push(format!("  {}", format_limit(last_limit)));
    }
    lines
}

fn snapshot_lines(snapshot: Option<&UsageSnapshot>, provider: &str) -> Vec<String> {
    match snapshot.and_then(|s| s.providers.get(provider)) {
        None => Vec::new(),
        Some(state) => snapshot_lines_for_state(state),
    }
}

/// Formats `agent-shim usage` output lines matching `src/usage/commands.ts::formatUsageReport`.
#[must_use]
pub fn format_usage_report(report: &UsageReport) -> Vec<String> {
    let header = match report.since.as_deref() {
        None => format!("usage over the retained log ({})", report.log_dir),
        Some(since) => format!("usage since {since} ({})", report.log_dir),
    };
    let mut lines = vec![header];
    let mut reported: BTreeSet<(String, String)> = BTreeSet::new();

    for summary in &report.summaries {
        let ident_key = summary.identity.as_deref().unwrap_or("").to_owned();
        reported.insert((ident_key, summary.provider.clone()));

        let ident_label = summary.identity.as_deref().unwrap_or("(no identity)");
        lines.push(format!(
            "{ident_label} / {}: {} request(s), {} failed, {} rate-limited, {} quota-exhausted",
            summary.provider,
            summary.requests,
            summary.failed,
            summary.limits.rate_limited,
            summary.limits.quota_exhausted
        ));
        lines.push(format!(
            "  tokens: {} in, {} out, {} cache read, {} cache write",
            summary.tokens.input_tokens,
            summary.tokens.output_tokens,
            summary.tokens.cache_read_input_tokens,
            summary.tokens.cache_creation_input_tokens
        ));
        if !summary.models.is_empty() {
            lines.push(format!("  models: {}", summary.models.join(", ")));
        }
        let matching_snap = summary
            .identity
            .as_deref()
            .and_then(|name| report.snapshots.iter().find(|s| s.identity == name));
        lines.extend(snapshot_lines(matching_snap, &summary.provider));
    }

    for snapshot in &report.snapshots {
        for (provider, state) in &snapshot.providers {
            if !reported.contains(&(snapshot.identity.clone(), provider.clone())) {
                let latest = snapshot_lines_for_state(state);
                if !latest.is_empty() {
                    lines.push(format!(
                        "{} / {provider}: no requests in this period",
                        snapshot.identity
                    ));
                    lines.extend(latest);
                }
            }
        }
    }

    if lines.len() == 1 {
        lines.push(
            "no usage recorded (only sessions routed through the front door are recorded: provider launches, --headroom launches, and launches with --track-usage)"
                .to_owned(),
        );
    }
    if report.invalid_lines > 0 {
        lines.push(format!(
            "warning: {} log line(s) could not be read as usage records and were skipped",
            report.invalid_lines
        ));
    }
    lines
}

/// Collects `agent-shim account show` views using an injectable [`CommandRunPort`].
///
/// # Errors
///
/// Returns [`CliError`] if a named identity does not exist, a store fails to read, or account
/// metadata is corrupt.
pub fn collect_accounts_with_runner(
    paths: &LayoutPaths,
    identity: Option<&str>,
    run_port: &dyn CommandRunPort,
) -> Result<Vec<AccountView>, CliError> {
    let fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let named: Vec<(String, String)> = match identity {
        None => list_identities(&fs, paths, &is_time_zone)?
            .into_iter()
            .map(|entry| (entry.name, entry.id))
            .collect(),
        Some(name) => vec![(name.to_owned(), require_identity_id(&fs, paths, name)?)],
    };

    let identities_dir = Path::new(&paths.identities_dir);
    let snapshots_dir = Path::new(&paths.usage_snapshots_dir);
    let mut views = Vec::with_capacity(named.len());

    for (name, id) in named {
        let stored = read_identity_by_id(&fs, paths, &id, &is_time_zone)?;
        let account = read_account_metadata_strict(&fs, identities_dir, &id)
            .map_err(|err| CliError::Failure(err.to_string()))?;
        let has_cred_block = stored
            .as_ref()
            .is_some_and(|v| v.get("credential").is_some_and(|c| !c.is_null()));
        let provider = stored
            .as_ref()
            .and_then(|v| v.get("provider").and_then(Value::as_str));
        let farm_root = identity_directory(paths, &id);
        let sign_in = identity_sign_in(
            &farm_fs,
            run_port,
            &farm_root.to_string_lossy(),
            has_cred_block,
            provider,
        );
        let usage = read_usage_snapshot(&fs, snapshots_dir, &id)
            .map_err(|err| CliError::Failure(err.to_string()))?
            .map(|mut snap| {
                snap.identity = name.clone();
                snap
            });
        views.push(AccountView {
            identity: name,
            account,
            sign_in,
            usage,
        });
    }

    Ok(views)
}

/// Formats `agent-shim account show` lines matching `src/usage/commands.ts::formatAccounts`.
#[must_use]
pub fn format_accounts(views: &[AccountView]) -> Vec<String> {
    if views.is_empty() {
        return vec!["no identities".to_owned()];
    }
    let mut lines = Vec::new();
    for (index, view) in views.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        lines.push(format!("Identity: {}", view.identity));
        let sign_in_label = match view.sign_in.state {
            SignInState::SignedOut => "signed out",
            SignInState::Token => "token",
            SignInState::SignedIn => "signed in",
        };
        lines.push(format!(
            "Sign-in: {sign_in_label} ({})",
            view.sign_in.detail
        ));

        match &view.account {
            None => {
                lines.push(
                    "Account: (no stored login profile: never logged in, or a setup-token identity, which has no profile scope)"
                        .to_owned(),
                );
            }
            Some(account) => {
                let organisation = describe_account_organisation(
                    account.organization_name.as_deref(),
                    account.organization_type.as_deref(),
                );
                let org_suffix = organisation
                    .as_deref()
                    .map_or_else(String::new, |org| format!(" ({org})"));
                lines.push(format!(
                    "Account: {}{org_suffix}",
                    account.email_address.as_deref().unwrap_or("(no email)")
                ));
                lines.push(format!(
                    "Plan: billing {}, seat tier {}",
                    account.billing_type.as_deref().unwrap_or("unknown"),
                    account.seat_tier.as_deref().unwrap_or("none")
                ));
                lines.push(format!(
                    "Rate-limit tier: organisation {}, user {}",
                    account
                        .organization_rate_limit_tier
                        .as_deref()
                        .unwrap_or("unknown"),
                    account.user_rate_limit_tier.as_deref().unwrap_or("unknown")
                ));
                let extra = match account.has_extra_usage_enabled {
                    None => "unknown",
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                };
                lines.push(format!("Extra usage: {extra}"));
            }
        }

        let Some(ref usage) = view.usage else {
            lines.push("Usage: nothing recorded yet".to_owned());
            continue;
        };
        if usage.providers.is_empty() {
            lines.push("Usage: nothing recorded yet".to_owned());
            continue;
        }
        for (provider, state) in &usage.providers {
            let req_part = match state.last_request_at.as_deref() {
                None => "no request yet".to_owned(),
                Some(at) => {
                    let status = state
                        .last_status
                        .map_or_else(|| "unknown".to_owned(), |s| s.to_string());
                    format!("last request {at} ({status})")
                }
            };
            lines.push(format!("Usage via {provider}: {req_part}"));
            lines.extend(snapshot_lines_for_state(state));
        }
    }
    lines
}

fn refresh_quotas_real(
    ctx: &CliContext<'_>,
    identity: Option<&str>,
    provider: Option<&str>,
) -> Result<Vec<String>, CliError> {
    let fs = RealConfigFs;
    let id = match identity {
        Some(name) => Some(require_identity_id(&fs, &ctx.paths, name)?),
        None => None,
    };
    let labels = identity_label_map(&ctx.paths);
    let snapshots_dir = Path::new(&ctx.paths.usage_snapshots_dir);
    let identities_dir = Path::new(&ctx.paths.identities_dir);

    let snapshots = list_usage_snapshots(&fs, snapshots_dir)
        .map_err(|err| CliError::Failure(err.to_string()))?;

    let pairs: Vec<(String, String)> = snapshots
        .iter()
        .filter(|snap| id.as_deref().is_none_or(|want| snap.identity == want))
        .flat_map(|snap| {
            snap.providers
                .keys()
                .filter(|prov| {
                    prov.as_str() != ANTHROPIC_PROVIDER
                        && provider.is_none_or(|want| prov.as_str() == want)
                })
                .map(|prov| (snap.identity.clone(), prov.clone()))
                .collect::<Vec<_>>()
        })
        .collect();

    let mut anthropic_names: Vec<String> = Vec::new();
    if provider.is_none() || provider == Some(ANTHROPIC_PROVIDER) {
        let name_by_id: BTreeMap<String, String> = identity_records(&fs, &ctx.paths)
            .into_iter()
            .filter_map(|rec| rec.name.map(|name| (rec.id, name)))
            .collect();
        let candidate_ids: Vec<String> = match id {
            Some(one) => vec![one],
            None => snapshots.iter().map(|s| s.identity.clone()).collect(),
        };
        for cand_id in candidate_ids {
            let Some(name) = name_by_id.get(&cand_id) else {
                continue;
            };
            let snap = read_usage_snapshot(&fs, snapshots_dir, &cand_id)
                .map_err(|err| CliError::Failure(err.to_string()))?;
            let acct = read_account_metadata_strict(&fs, identities_dir, &cand_id)
                .map_err(|err| CliError::Failure(err.to_string()))?;
            if is_anthropic_usage_probeable(snap.as_ref(), acct.as_ref()) {
                anthropic_names.push(name.clone());
            }
        }
    }

    if anthropic_names.is_empty() && pairs.is_empty() {
        return Ok(Vec::new());
    }

    let paths = ctx.paths.clone();
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let env = ctx.env.clone();
    let home = resolve_home_dir(&env);
    let warnings = run_async_sync(move || async move {
        let mut warnings = Vec::new();

        if !anthropic_names.is_empty() {
            let noop_log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});
            let anthropic = real_anthropic_usage_refresher(
                paths.clone(),
                cwd,
                env.clone(),
                home,
                Arc::clone(&noop_log),
            );
            for name in anthropic_names {
                if let AnthropicRefreshOutcome::Failed(msg) = anthropic.refresh(&name).await {
                    warnings.push(format!(
                        "warning: could not refresh {name} via {ANTHROPIC_PROVIDER}: {msg}"
                    ));
                }
            }
        }

        if !pairs.is_empty() {
            let door_fs: Arc<dyn agent_shim_door::state::DoorFs> = Arc::new(RealDoorFs);
            let dns_cfg = DnsConfig::system().unwrap_or_default();
            let lookup = Arc::new(DoorLookup::with_config(dns_cfg));
            let dialer = Arc::new(DoorDialer::new(
                Arc::new(SourcePortRange::default_door_range()),
                lookup,
            ));
            let http_client = Arc::new(PooledHttpClient::new(dialer));
            let upstream_fetch: Arc<dyn UpstreamFetch> =
                Arc::new(PooledUpstreamFetch::new(http_client));
            let async_creds: Arc<dyn AsyncCredentialPort> =
                Arc::new(RealAsyncCredentialPort::new(false));
            let shared_resolver = Arc::new(SharedCredentialResolver::new());
            let record_paths = paths.clone();
            let read_paths = paths.clone();
            let refresher = QuotaRefresher::new(QuotaRefresherDeps {
                lookup: create_provider_lookup(door_fs, paths, env, async_creds, shared_resolver),
                http: Arc::new(UpstreamQuotaHttp(upstream_fetch)),
                read_quota: Arc::new(move |ident_id, prov| {
                    let fs = RealConfigFs;
                    let snap = read_usage_snapshot(
                        &fs,
                        Path::new(&read_paths.usage_snapshots_dir),
                        ident_id,
                    )
                    .map_err(|e| e.detail)?;
                    Ok(snap.and_then(|s| s.providers.get(prov).and_then(|st| st.quota.clone())))
                }),
                record: Arc::new(move |ident_id, prov, quota| {
                    let fs = RealConfigFs;
                    let idents_dir = Path::new(&record_paths.identities_dir);
                    let read_account =
                        |aid: &str| read_account_metadata_strict(&fs, idents_dir, aid);
                    let log_fn = |_: &str| {};
                    let store = UsageStore::new(
                        &fs,
                        &record_paths,
                        std::process::id(),
                        &now_epoch_ms,
                        &read_account,
                        &log_fn,
                    );
                    store.record_quota(ident_id, prov, quota)
                }),
                now_ms: Arc::new(now_epoch_ms),
                log: Arc::new(|_| {}),
            });
            for (ident_id, prov) in pairs {
                if let QuotaRefreshOutcome::Failed(msg) =
                    refresher.refresh(&ident_id, &prov, true).await
                {
                    let display_name = label_for(&labels, &ident_id);
                    warnings.push(format!(
                        "warning: could not refresh {display_name} via {prov}: {msg}"
                    ));
                }
            }
        }

        warnings
    });

    Ok(warnings)
}

/// Executes `agent-shim usage`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid `--since` duration, unknown identity, or unreadable usage stores.
pub fn handle_usage(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let run_port = RealRunPort;
    let ports = UsageCommandPorts {
        now_ms: now_epoch_ms(),
        run_port: &run_port,
        refresh: None,
    };
    handle_usage_with_ports(parsed, ctx, &ports)
}

/// Executes `agent-shim usage` with injected [`UsageCommandPorts`].
///
/// # Errors
///
/// Returns [`CliError`] on invalid `--since` duration, unknown identity, or unreadable usage stores.
pub fn handle_usage_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &UsageCommandPorts<'_>,
) -> Result<(), CliError> {
    let identity = parsed.str_opt("identity");
    let provider = parsed.str_opt("provider");
    let since_ms = match parsed.str_opt("since") {
        None => None,
        Some(raw) => {
            let duration_ms =
                parse_duration_option(raw).map_err(|refused| CliError::InvalidOptionArgument {
                    flags: "--since <duration>".to_owned(),
                    value: raw.to_owned(),
                    message: refused.to_string(),
                })?;
            Some(ports.now_ms - duration_ms)
        }
    };
    let refresh = parsed.flag("refresh");
    let resets = parsed.flag("resets");
    let json = parsed.flag("json");

    if refresh {
        let warnings = match ports.refresh {
            Some(cb) => cb(&ctx.paths, identity, provider)?,
            None => refresh_quotas_real(ctx, identity, provider)?,
        };
        for warning in warnings {
            ctx.io.err_line(&warning);
        }
    }

    let report = collect_usage_report(
        &ctx.paths,
        &UsageFilters {
            identity,
            provider,
            since_ms,
        },
    )?;

    if resets {
        let schedule = collect_resets(&report.snapshots, ports.now_ms);
        if json {
            print_json(&mut ctx.io, &schedule.to_json());
            return Ok(());
        }
        if schedule.resets.is_empty() {
            ctx.io.out_line("no quota windows recorded yet");
        } else {
            for row in &schedule.resets {
                ctx.io.out_line(&format_reset_row(row, ports.now_ms));
            }
        }
        return Ok(());
    }

    if json {
        print_json(&mut ctx.io, &report.to_json());
        return Ok(());
    }

    for line in format_usage_report(&report) {
        ctx.io.out_line(&line);
    }
    Ok(())
}

/// Executes `agent-shim account <verb>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, unknown identity, or corrupt metadata/snapshots.
pub fn handle_account(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let run_port = RealRunPort;
    let ports = UsageCommandPorts {
        now_ms: now_epoch_ms(),
        run_port: &run_port,
        refresh: None,
    };
    handle_account_with_ports(parsed, ctx, &ports)
}

/// Executes `agent-shim account <verb>` with injected [`UsageCommandPorts`].
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, unknown identity, or corrupt metadata/snapshots.
pub fn handle_account_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &UsageCommandPorts<'_>,
) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    if verb != "show" {
        return Err(CliError::Usage(format!(
            "Unknown account subcommand \"{verb}\"."
        )));
    }

    let identity = parsed.args.first().map(String::as_str);
    let refresh = parsed.flag("refresh");
    let json = parsed.flag("json");

    if refresh {
        let warnings = match ports.refresh {
            Some(cb) => cb(&ctx.paths, identity, None)?,
            None => refresh_quotas_real(ctx, identity, None)?,
        };
        for warning in warnings {
            ctx.io.err_line(&warning);
        }
    }

    let views = collect_accounts_with_runner(&ctx.paths, identity, ports.run_port)?;
    if json {
        if identity.is_some() {
            print_json(&mut ctx.io, &views[0].to_json());
        } else {
            let arr: Vec<Value> = views.iter().map(AccountView::to_json).collect();
            print_json(&mut ctx.io, &Value::Array(arr));
        }
        return Ok(());
    }

    for line in format_accounts(&views) {
        ctx.io.out_line(&line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_money_matches_en_gb_intl_formatting() {
        assert_eq!(format_money(84_900.0, "USD"), "US$849.00");
        assert_eq!(format_money(200_000.0, "USD"), "US$2,000.00");
        assert_eq!(format_money(123_456.0, "GBP"), "£1,234.56");
        assert_eq!(format_money(123_456.0, "EUR"), "€1,234.56");
        assert_eq!(format_money(1_500.0, "JPY"), "JP¥1,500");
        assert_eq!(format_money(-123_456.0, "USD"), "-US$1,234.56");
        assert_eq!(format_money(123_456.0, "CHF"), "CHF\u{00A0}1,234.56");
    }
}
