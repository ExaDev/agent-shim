//! Terminal log styling, launch banner report rendering, diagnostic lines, and account/quota summaries.

use std::collections::BTreeSet;

use crate::iso_time::parse_iso_ms;
use crate::resolve::decide::{unclassified_entry_fix, unclassified_entry_summary};
use crate::resolve::types::{Diagnostic, Severity};
use crate::usage::ANTHROPIC_PROVIDER;
use crate::usage::pick::{Candidate, MovedOff, candidate_heading, describe_window};
use crate::usage::rate_limit::QuotaWindow;
use crate::usage::resets::format_period;
use crate::usage::windows::{
    AccountMetadata, PlanClass, UsageSnapshot, effective_window, format_usage_age_ms, plan_of,
};

const REPORT_HEADING: &str = "agent-shim";
const COLUMN_GAP: &str = "  ";

/// Terminal text formatting tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextFormat {
    Bold,
    Dim,
    Red,
    Yellow,
}

/// Terminal text styler callback, returning unstyled or ANSI-wrapped text.
pub type StyleText<'a> = &'a dyn Fn(&[TextFormat], &str) -> String;

/// Plain no-op styler for piped output or `NO_COLOR`.
#[must_use]
pub fn plain_style(_formats: &[TextFormat], text: &str) -> String {
    text.to_owned()
}

/// ANSI SGR styler matching `node:util` `styleText` open/close escape codes.
#[must_use]
pub fn ansi_style(formats: &[TextFormat], text: &str) -> String {
    if formats.is_empty() {
        return text.to_owned();
    }
    let mut open = String::new();
    let mut close = String::new();
    for fmt in formats {
        let (o, c) = match fmt {
            TextFormat::Bold => ("\x1b[1m", "\x1b[22m"),
            TextFormat::Dim => ("\x1b[2m", "\x1b[22m"),
            TextFormat::Red => ("\x1b[31m", "\x1b[39m"),
            TextFormat::Yellow => ("\x1b[33m", "\x1b[39m"),
        };
        open.push_str(o);
        close.insert_str(0, c);
    }
    format!("{open}{text}{close}")
}

fn split_diagnostic_lead(line: &str) -> Option<(&str, &str, &str, &str)> {
    let after_prefix = line.strip_prefix("agent-shim: ")?;
    let colon_pos = after_prefix.find(": ")?;
    let code = &after_prefix[..colon_pos];
    let mut chars = code.chars();
    let first = chars.next()?;
    if !first.is_ascii_uppercase()
        || !chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
    {
        return None;
    }
    let rest = &after_prefix[colon_pos + 2..];
    Some(("agent-shim: ", code, ": ", rest))
}

/// Styles a diagnostic message in `colour` (`Red` or `Yellow`), emboldening a leading `agent-shim: CODE: ` code.
#[must_use]
pub fn styled_diagnostic(style: StyleText<'_>, colour: TextFormat, text: &str) -> String {
    text.split('\n')
        .enumerate()
        .map(|(index, line)| {
            if index == 0
                && let Some((prefix, code, sep, rest)) = split_diagnostic_lead(line)
            {
                return format!(
                    "{}{}{}",
                    style(&[colour], prefix),
                    style(&[colour, TextFormat::Bold], code),
                    style(&[colour], &format!("{sep}{rest}")),
                );
            }
            style(&[colour], line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One row of the pre-launch report printed before Claude starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportRow {
    pub label: String,
    pub value: String,
    pub detail: Option<String>,
    pub notes: Vec<String>,
    pub notice: bool,
}

/// Formats `rows` into aligned terminal lines with a leading `agent-shim` heading.
#[must_use]
pub fn render_report(rows: &[ReportRow], style: StyleText<'_>) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let label_width = rows.iter().map(|r| r.label.len()).max().unwrap_or(0);
    let indent = " ".repeat(COLUMN_GAP.len());
    let mut lines = vec![style(&[TextFormat::Bold], REPORT_HEADING)];
    for row in rows {
        let detail = row.detail.as_deref().map_or_else(String::new, |d| {
            format!(" {}", style(&[TextFormat::Dim], &format!("({d})")))
        });
        let padded_label = format!("{:<width$}", row.label, width = label_width);
        let line = if row.notice {
            format!(
                "{indent}{}{COLUMN_GAP}{}{detail}",
                style(&[TextFormat::Yellow, TextFormat::Bold], &padded_label),
                style(&[TextFormat::Yellow, TextFormat::Bold], &row.value),
            )
        } else {
            format!(
                "{indent}{}{COLUMN_GAP}{}{detail}",
                style(&[TextFormat::Dim], &padded_label),
                row.value
            )
        };
        lines.push(line);
        for note in &row.notes {
            lines.push(format!(
                "{indent}{}{COLUMN_GAP}{}",
                " ".repeat(label_width),
                style(&[TextFormat::Dim], note)
            ));
        }
    }
    lines
}

/// Account & recorded snapshot state consulted for the launch report's `account` and `quota` rows.
pub struct BillingFacts<'a> {
    pub login: Option<&'a AccountMetadata>,
    pub snapshot: Option<&'a UsageSnapshot>,
    pub provider: Option<&'a str>,
    pub now_ms: f64,
}

/// Identity that the current directory last ran under before this launch.
#[derive(Clone, Debug, PartialEq)]
pub struct LastRanAs {
    pub identity: String,
    pub ago_ms: f64,
}

/// Summary of the pool pick that selected the launch's identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPoolDecision {
    pub name: String,
    pub reasons: Vec<String>,
    pub provider: Option<String>,
    pub moved_off: Option<MovedOff>,
}

/// Structured inputs describing what the launcher decided before starting Claude.
pub struct DecisionFacts<'a> {
    pub identity: Option<&'a str>,
    pub identity_label: Option<&'a str>,
    pub identity_source: &'a str,
    pub pool: Option<&'a LaunchPoolDecision>,
    pub ranking: Option<&'a [Candidate]>,
    pub profile: Option<(&'a str, &'a str)>,
    pub provider: Option<(&'a str, &'a str)>,
    pub identity_credential: Option<&'a str>,
    pub billing: Option<&'a BillingFacts<'a>>,
    pub last_ran_as: Option<&'a LastRanAs>,
    pub limit_relaunch_from: Option<&'a str>,
}

fn plan_text(account: &AccountMetadata) -> Option<String> {
    match plan_of(Some(account)) {
        PlanClass::PayPerUse { .. } => Some("pay-per-use".to_owned()),
        PlanClass::Subscription {
            capacity,
            recognised: true,
            ..
        } => Some(format!("{}x", crate::numbers::js_number_string(capacity))),
        PlanClass::Subscription {
            recognised: false, ..
        } => None,
    }
}

fn login_account_text(account: &AccountMetadata) -> Option<String> {
    let org = match (
        account.organization_name.as_deref(),
        account.organization_type.as_deref(),
    ) {
        (Some(name), Some("claude_team" | "claude_enterprise")) => {
            Some(match account.organization_role.as_deref() {
                Some(role) => format!("{name} ({role})"),
                None => name.to_owned(),
            })
        }
        _ => None,
    };
    let mut parts = Vec::new();
    if let Some(ref email) = account.email_address {
        parts.push(email.clone());
    }
    if let Some(org_text) = org {
        parts.push(org_text);
    }
    if let Some(plan) = plan_text(account) {
        parts.push(plan);
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Renders the `account` row for an OAuth or provider launch, or empty when nothing is recorded.
#[must_use]
pub fn account_rows(billing: Option<&BillingFacts<'_>>) -> Vec<ReportRow> {
    let Some(billing) = billing else {
        return Vec::new();
    };
    if let Some(provider_name) = billing.provider {
        let quota = billing
            .snapshot
            .and_then(|s| s.providers.get(provider_name))
            .and_then(|p| p.quota.as_ref());
        let Some(quota) = quota else {
            return Vec::new();
        };
        let mut parts = Vec::new();
        if let Some(ref acct) = quota.account
            && let Some(ref email) = acct.email
        {
            parts.push(email.clone());
        }
        if let Some(ref level) = quota.level {
            parts.push(level.clone());
        }
        if parts.is_empty() {
            return Vec::new();
        }
        return vec![ReportRow {
            label: "account".to_owned(),
            value: parts.join(", "),
            detail: Some(format!("provider {provider_name}")),
            ..Default::default()
        }];
    }
    let account = billing
        .login
        .or_else(|| billing.snapshot.and_then(|s| s.account.as_ref()));
    let Some(text) = account.and_then(login_account_text) else {
        return Vec::new();
    };
    vec![ReportRow {
        label: "account".to_owned(),
        value: text,
        ..Default::default()
    }]
}

fn is_informative(window: &QuotaWindow, now_ms: f64) -> bool {
    let effective = effective_window(window, now_ms);
    effective.reset || effective.utilization.is_some() || effective.resets_at_ms.is_some()
}

/// Renders the `quota` row from recorded unified or provider quota windows, or empty when unrecorded.
#[must_use]
pub fn quota_rows(billing: Option<&BillingFacts<'_>>) -> Vec<ReportRow> {
    let Some(billing) = billing else {
        return Vec::new();
    };
    let now_ms = billing.now_ms;
    let provider_key = billing.provider.unwrap_or(ANTHROPIC_PROVIDER);
    let state = billing.snapshot.and_then(|s| s.providers.get(provider_key));

    let (observed_at, windows): (Option<&str>, Vec<(String, QuotaWindow)>) =
        if billing.provider.is_none() {
            let rl = state.and_then(|s| s.rate_limit.as_ref());
            let mut wins = Vec::new();
            if let Some(unified) = rl.and_then(|r| r.unified.as_ref()) {
                if let Some(ref w5) = unified.five_hour {
                    wins.push(("5h".to_owned(), w5.clone()));
                }
                if let Some(ref w7) = unified.seven_day {
                    wins.push(("7d".to_owned(), w7.clone()));
                }
            }
            (rl.map(|r| r.observed_at.as_str()), wins)
        } else {
            let quota = state.and_then(|s| s.quota.as_ref());
            let wins = quota
                .map(|q| {
                    q.windows
                        .iter()
                        .map(|pw| {
                            let label = format!("{} {}", format_period(pw), pw.measures);
                            let qw = QuotaWindow {
                                utilization: Some(pw.utilization),
                                resets_at: pw.resets_at.clone(),
                                status: None,
                                grace_utilization: None,
                            };
                            (label, qw)
                        })
                        .collect()
                })
                .unwrap_or_default();
            (quota.map(|q| q.observed_at.as_str()), wins)
        };

    let Some(obs_iso) = observed_at else {
        return Vec::new();
    };
    let described: Vec<String> = windows
        .into_iter()
        .filter(|(_, w)| is_informative(w, now_ms))
        .map(|(label, w)| {
            let eff = effective_window(&w, now_ms);
            describe_window(&label, &w, &eff, now_ms)
        })
        .collect();
    if described.is_empty() {
        return Vec::new();
    }
    let obs_ms = parse_iso_ms(obs_iso).unwrap_or(f64::NAN);
    vec![ReportRow {
        label: "quota".to_owned(),
        value: described.join("; "),
        detail: Some(format!(
            "recorded {} ago",
            format_usage_age_ms(now_ms - obs_ms)
        )),
        ..Default::default()
    }]
}

fn pool_detail(pool: &LaunchPoolDecision) -> Option<String> {
    let reason = pool.reasons.first()?;
    Some(match &pool.provider {
        None => reason.clone(),
        Some(p) => format!("{reason} (ranked on provider {p})"),
    })
}

fn ranking_notes(ranking: &[Candidate], picked: Option<&str>) -> Vec<String> {
    let mut notes = Vec::with_capacity(ranking.len() * 2);
    for (index, candidate) in ranking.iter().enumerate() {
        let marker = if picked == Some(candidate.identity.as_str()) {
            " (picked)"
        } else {
            ""
        };
        notes.push(format!(
            "{}. {} {}{marker}",
            index + 1,
            candidate.identity,
            candidate_heading(candidate)
        ));
        notes.push(format!("   {}", candidate.reasons.join("; ")));
    }
    notes
}

fn moved_rows(facts: &DecisionFacts<'_>) -> Vec<ReportRow> {
    let Some(identity) = facts.identity else {
        return Vec::new();
    };
    let make_moved = |from: &str, detail: String| -> Vec<ReportRow> {
        vec![ReportRow {
            label: "moved".to_owned(),
            value: format!("{from} -> {identity}"),
            detail: Some(detail),
            notes: Vec::new(),
            notice: true,
        }]
    };
    if let Some(from) = facts.limit_relaunch_from {
        return make_moved(
            from,
            format!("{from} ran out of quota; the session resumed here"),
        );
    }
    if let Some(pool) = facts.pool
        && let Some(ref moved_off) = pool.moved_off
    {
        return make_moved(
            &moved_off.identity,
            format!(
                "the resumed conversation could not stay: {}",
                moved_off.reason
            ),
        );
    }
    if let Some(last) = facts.last_ran_as
        && last.identity != identity
    {
        return make_moved(
            &last.identity,
            format!(
                "this directory last ran as {} {} ago",
                last.identity,
                format_usage_age_ms(last.ago_ms)
            ),
        );
    }
    Vec::new()
}

fn identity_text(facts: &DecisionFacts<'_>) -> String {
    let Some(identity) = facts.identity else {
        return "(none)".to_owned();
    };
    match facts.identity_label {
        None => identity.to_owned(),
        Some(label) => format!("{identity} ({label})"),
    }
}

/// Builds the full decision summary rows for a launch banner.
#[must_use]
pub fn decision_rows(facts: &DecisionFacts<'_>) -> Vec<ReportRow> {
    let mut rows = vec![ReportRow {
        label: "identity".to_owned(),
        value: identity_text(facts),
        detail: Some(facts.identity_source.to_owned()),
        ..Default::default()
    }];
    if let Some(pool) = facts.pool {
        rows.push(ReportRow {
            label: "pool".to_owned(),
            value: pool.name.clone(),
            detail: pool_detail(pool),
            notes: facts
                .ranking
                .map_or_else(Vec::new, |r| ranking_notes(r, facts.identity)),
            notice: false,
        });
    }
    rows.extend(moved_rows(facts));
    rows.extend(account_rows(facts.billing));
    rows.extend(quota_rows(facts.billing));
    if let Some((name, source)) = facts.profile {
        rows.push(ReportRow {
            label: "profile".to_owned(),
            value: name.to_owned(),
            detail: Some(source.to_owned()),
            ..Default::default()
        });
    }
    if let Some((name, credential)) = facts.provider {
        rows.push(ReportRow {
            label: "provider".to_owned(),
            value: name.to_owned(),
            detail: Some(format!("credential {credential}")),
            ..Default::default()
        });
    }
    if let Some(cred) = facts.identity_credential {
        rows.push(ReportRow {
            label: "credential".to_owned(),
            value: cred.to_owned(),
            detail: Some("the identity's own".to_owned()),
            ..Default::default()
        });
    }
    rows
}

/// Builds the `claude` version pin row.
#[must_use]
pub fn pinned_version_row(version: &str, source: &str) -> ReportRow {
    ReportRow {
        label: "claude".to_owned(),
        value: version.to_owned(),
        detail: Some(format!("pinned by {source}")),
        ..Default::default()
    }
}

/// Routing listener summary for the launch report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingFacts {
    pub front_door: Option<(u16, u16)>,
    pub headroom_project_id: Option<String>,
    pub provider: bool,
}

/// Builds `routing` and optional `headroom` rows for a routed launch.
#[must_use]
pub fn routing_rows(facts: &RoutingFacts) -> Vec<ReportRow> {
    let Some((port, connect_port)) = facts.front_door else {
        return Vec::new();
    };
    let mut rows = vec![ReportRow {
        label: "routing".to_owned(),
        value: format!("front door 127.0.0.1:{port}"),
        detail: (!facts.provider).then(|| format!("OAuth via CONNECT 127.0.0.1:{connect_port}")),
        ..Default::default()
    }];
    if let Some(ref proj) = facts.headroom_project_id {
        rows.push(ReportRow {
            label: "headroom".to_owned(),
            value: "on".to_owned(),
            detail: Some(format!("project {proj}")),
            ..Default::default()
        });
    }
    rows
}

/// Builds the `farm` resync summary row.
#[must_use]
pub fn farm_row(links: usize, built_directories: usize, adopted: usize) -> ReportRow {
    let counted = |count: usize, singular: &str, plural: &str| {
        format!("{count} {}", if count == 1 { singular } else { plural })
    };
    let mut parts = vec![
        counted(links, "link", "links"),
        counted(built_directories, "built directory", "built directories"),
    ];
    if adopted > 0 {
        parts.push(format!("{adopted} adopted"));
    }
    ReportRow {
        label: "farm".to_owned(),
        value: "resynced".to_owned(),
        detail: Some(parts.join(", ")),
        ..Default::default()
    }
}

/// Builds a trailing advisory `note` row.
#[must_use]
pub fn note_row(text: &str) -> ReportRow {
    ReportRow {
        label: "note".to_owned(),
        value: text.to_owned(),
        ..Default::default()
    }
}

/// Severity of a printed diagnostic line (`error` or `warning`; informational diagnostics are suppressed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticLevel {
    Error,
    Warning,
}

/// Formatted diagnostic line ready to log through stderr/warnings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticLine {
    pub severity: DiagnosticLevel,
    pub text: String,
}

/// Converts resolver diagnostics into deduplicated printable lines (`Severity::Info` omitted;
/// `UNCLASSIFIED_ENTRY` aggregated at its first occurrence).
#[must_use]
pub fn diagnostic_lines(diagnostics: &[Diagnostic]) -> Vec<DiagnosticLine> {
    let mut unclassified_seen = BTreeSet::new();
    let mut unclassified = Vec::new();
    for d in diagnostics {
        if d.code == "UNCLASSIFIED_ENTRY"
            && let Some(ref subj) = d.subject
            && unclassified_seen.insert(subj.clone())
        {
            unclassified.push(subj.clone());
        }
    }

    let mut lines = Vec::new();
    let mut unclassified_reported = false;
    for d in diagnostics {
        let severity = match d.severity {
            Severity::Info => continue,
            Severity::Error => DiagnosticLevel::Error,
            Severity::Warning => DiagnosticLevel::Warning,
        };
        if d.code == "UNCLASSIFIED_ENTRY" {
            if !unclassified_reported {
                unclassified_reported = true;
                lines.push(DiagnosticLine {
                    severity,
                    text: format!(
                        "agent-shim: {}: {}\n  {}.",
                        d.code,
                        unclassified_entry_summary(&unclassified),
                        unclassified_entry_fix(&unclassified)
                    ),
                });
            }
            continue;
        }
        lines.push(DiagnosticLine {
            severity,
            text: format!("agent-shim: {}: {}", d.code, d.message),
        });
    }
    lines
}
