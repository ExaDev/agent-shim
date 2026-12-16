//! Quota reset schedules and handled-stamp checkpoint persistence.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use crate::config_store::ConfigFs;
use crate::iso_time::{iso_of, parse_iso_ms};
use crate::numbers::js_number_string;

use super::rate_limit::sole_overage_window;
use super::windows::{ProviderQuotaWindow, UsageSnapshot, effective_window, format_usage_age_ms};
use crate::usage::rate_limit::QuotaWindow;

const MS_PER_HOUR: f64 = 3_600_000.0;
const HOURS_PER_DAY: f64 = 24.0;
const PERCENT_SCALE: f64 = 100.0;
const STAMPS_SCHEMA_VERSION: u64 = 1;

/// Single quota window row reported by `usage --resets`.
#[derive(Clone, Debug, PartialEq)]
pub struct ResetRow {
    pub identity: String,
    pub provider: String,
    pub window: String,
    pub observed_at: String,
    pub resets_at: Option<String>,
    pub reset: bool,
    pub utilization: Option<f64>,
    pub status: Option<String>,
}

impl ResetRow {
    /// Serializes this row to a JSON object matching `ResetSchedule.schema.json`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        obj.insert("provider".to_owned(), Value::String(self.provider.clone()));
        obj.insert("window".to_owned(), Value::String(self.window.clone()));
        obj.insert(
            "observedAt".to_owned(),
            Value::String(self.observed_at.clone()),
        );
        if let Some(ref r) = self.resets_at {
            obj.insert("resetsAt".to_owned(), Value::String(r.clone()));
        }
        obj.insert("reset".to_owned(), Value::Bool(self.reset));
        if let Some(u) = self.utilization
            && let Some(num) = serde_json::Number::from_f64(u)
        {
            obj.insert("utilization".to_owned(), Value::Number(num));
        }
        if let Some(ref s) = self.status {
            obj.insert("status".to_owned(), Value::String(s.clone()));
        }
        Value::Object(obj)
    }
}

/// Sorted collection of reset rows across all recorded identities and providers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetSchedule {
    pub resets: Vec<ResetRow>,
}

impl ResetSchedule {
    /// Serializes this schedule to `{ "resets": [...] }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        Value::Object(Map::from_iter([(
            "resets".to_owned(),
            Value::Array(self.resets.iter().map(ResetRow::to_json).collect()),
        )]))
    }
}

/// Formats a provider quota window period as `<d>d` or `<h>h`, falling back to `window.period`.
#[must_use]
pub fn format_period(window: &ProviderQuotaWindow) -> String {
    let Some(ms) = window.period_ms else {
        return window
            .period
            .clone()
            .unwrap_or_else(|| "unknown period".to_owned());
    };
    #[allow(clippy::cast_precision_loss)]
    let hours = (ms as f64) / MS_PER_HOUR;
    let days = hours / HOURS_PER_DAY;
    if hours >= HOURS_PER_DAY && days.is_finite() && days.fract() == 0.0 {
        format!("{}d", js_number_string(days))
    } else {
        format!("{}h", js_number_string(hours))
    }
}

const fn group_of(row: &ResetRow) -> u8 {
    if row.resets_at.is_none() {
        2
    } else if row.reset {
        1
    } else {
        0
    }
}

fn compare_rows(left: &ResetRow, right: &ResetRow) -> Ordering {
    group_of(left)
        .cmp(&group_of(right))
        .then_with(|| {
            left.resets_at
                .as_deref()
                .unwrap_or("")
                .cmp(right.resets_at.as_deref().unwrap_or(""))
        })
        .then_with(|| left.identity.cmp(&right.identity))
        .then_with(|| left.provider.cmp(&right.provider))
        .then_with(|| left.window.cmp(&right.window))
}

fn row_of(
    snapshot: &UsageSnapshot,
    provider: &str,
    window: &str,
    observed_at: &str,
    recorded: &QuotaWindow,
    now_ms: f64,
) -> ResetRow {
    let effective = effective_window(recorded, now_ms);
    ResetRow {
        identity: snapshot.identity.clone(),
        provider: provider.to_owned(),
        window: window.to_owned(),
        observed_at: observed_at.to_owned(),
        resets_at: recorded.resets_at.clone(),
        reset: effective.reset,
        utilization: effective.utilization,
        status: effective.status,
    }
}

/// Collects and sorts every quota window across `snapshots` as of `now_ms`.
#[must_use]
pub fn collect_resets(snapshots: &[UsageSnapshot], now_ms: f64) -> ResetSchedule {
    let mut rows = Vec::new();
    for snapshot in snapshots {
        for (provider, state) in &snapshot.providers {
            if let Some(ref rl) = state.rate_limit
                && let Some(ref unified) = rl.unified
            {
                let obs = &rl.observed_at;
                if let Some(ref w) = unified.five_hour {
                    rows.push(row_of(snapshot, provider, "5h", obs, w, now_ms));
                }
                if let Some(ref w) = unified.seven_day {
                    rows.push(row_of(snapshot, provider, "7d", obs, w, now_ms));
                }
                if let Some(ref w) = sole_overage_window(unified) {
                    rows.push(row_of(snapshot, provider, "extra usage", obs, w, now_ms));
                }
            }
            if let Some(ref quota) = state.quota {
                for pw in &quota.windows {
                    let window_label = format!("{} {}", pw.measures, format_period(pw));
                    let synthetic = QuotaWindow {
                        utilization: Some(pw.utilization),
                        resets_at: pw.resets_at.clone(),
                        status: None,
                        grace_utilization: None,
                    };
                    rows.push(row_of(
                        snapshot,
                        provider,
                        &window_label,
                        &quota.observed_at,
                        &synthetic,
                        now_ms,
                    ));
                }
            }
        }
    }
    rows.sort_by(compare_rows);
    ResetSchedule { resets: rows }
}

/// Formats one [`ResetRow`] onto a human-readable line.
#[must_use]
pub fn format_reset_row(row: &ResetRow, now_ms: f64) -> String {
    let used = row.utilization.map_or_else(
        || "usage unknown".to_owned(),
        |u| format!("{}% used", js_number_string((u * PERCENT_SCALE).round())),
    );
    let when = match row.resets_at.as_deref() {
        None => "no reset time reported".to_owned(),
        Some(at) if row.reset => format!("reset at {at}"),
        Some(at) => {
            let at_ms = parse_iso_ms(at).unwrap_or(now_ms);
            format!("resets {at} (in {})", format_usage_age_ms(at_ms - now_ms))
        }
    };
    let status = row
        .status
        .as_deref()
        .map_or_else(String::new, |s| format!(" ({s})"));
    format!(
        "{} / {}: {} {used}, {when}{status}",
        row.identity, row.provider, row.window
    )
}

fn parse_stamps_doc(raw: &str) -> Option<Map<String, Value>> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let obj = parsed.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "schemaVersion" | "handled"))
    {
        return None;
    }
    let version = obj.get("schemaVersion")?.as_u64()?;
    if version != STAMPS_SCHEMA_VERSION {
        return None;
    }
    let handled = obj.get("handled")?.as_object()?;
    for (k, v) in handled {
        if k.is_empty() {
            return None;
        }
        let iso = v.as_str()?;
        parse_iso_ms(iso)?;
    }
    Some(handled.clone())
}

/// Reads handled timestamp checkpoints from `file` (returning empty map if absent or unreadable).
#[must_use]
pub fn read_handled_stamps(fs: &dyn ConfigFs, file: &Path) -> BTreeMap<String, f64> {
    let Ok(Some(raw)) = fs.read_utf8(file) else {
        return BTreeMap::new();
    };
    let Some(handled) = parse_stamps_doc(&raw) else {
        return BTreeMap::new();
    };
    handled
        .into_iter()
        .filter_map(|(k, v)| v.as_str().and_then(parse_iso_ms).map(|ms| (k, ms)))
        .collect()
}

/// Atomically replaces `file` with `handled` timestamps (`schemaVersion: 1`).
///
/// # Errors
///
/// Returns an I/O error string if creating the parent directory or writing the file fails.
pub fn write_handled_stamps(
    fs: &dyn ConfigFs,
    file: &Path,
    handled: &BTreeMap<String, f64>,
) -> Result<(), String> {
    let mut handled_obj = Map::new();
    for (k, &ms) in handled {
        let iso = iso_of(ms).ok_or_else(|| format!("invalid timestamp {ms} for stamp \"{k}\""))?;
        handled_obj.insert(k.clone(), Value::String(iso));
    }
    let doc = serde_json::json!({
        "schemaVersion": STAMPS_SCHEMA_VERSION,
        "handled": Value::Object(handled_obj),
    });
    if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs.create_dir_private(parent).map_err(|e| e.to_string())?;
    }
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
    );
    fs.write_private(file, &text, false)
        .map_err(|e| e.to_string())
}

/// Rewrites `raw` moving stamp key `from` to `to`, replacing any existing `to` entry.
/// Returns `None` if `raw` is not a valid stamps document or contains no `from` key.
#[must_use]
pub fn stamps_with_key_renamed(raw: &str, from: &str, to: &str) -> Option<String> {
    let handled = parse_stamps_doc(raw)?;
    if !handled.contains_key(from) {
        return None;
    }
    let mut next_handled = Map::new();
    for (k, v) in handled {
        if k == to {
            continue;
        }
        let next_key = if k == from { to.to_owned() } else { k };
        next_handled.insert(next_key, v);
    }
    let doc = serde_json::json!({
        "schemaVersion": STAMPS_SCHEMA_VERSION,
        "handled": Value::Object(next_handled),
    });
    Some(format!("{}\n", serde_json::to_string_pretty(&doc).ok()?))
}
