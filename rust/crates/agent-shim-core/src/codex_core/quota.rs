//! Codex rate-limit header translation, forwarding filter, and statusline sidecar snapshot.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::iso_time::iso_of;
use crate::numbers::js_number_string;

use super::events::CodexErrorDetail;

const EXHAUSTED_PERCENT: f64 = 100.0;
const FULL_PERCENT: f64 = 100.0;
const MS_PER_SECOND: f64 = 1_000.0;
const FIVE_HOUR_MINUTES: i64 = 5 * 60;
const SEVEN_DAY_MINUTES: i64 = 7 * 24 * 60;

/// Subscription quota response headers forwarded verbatim by the Codex route.
pub const QUOTA_FORWARD_HEADERS: [&str; 11] = [
    "x-codex-active-limit",
    "x-codex-plan-type",
    "x-codex-primary-used-percent",
    "x-codex-secondary-used-percent",
    "x-codex-primary-window-minutes",
    "x-codex-secondary-window-minutes",
    "x-codex-primary-over-secondary-limit-percent",
    "x-codex-primary-reset-after-seconds",
    "x-codex-secondary-reset-after-seconds",
    "x-codex-primary-reset-at",
    "x-codex-secondary-reset-at",
];

fn header_get<'a>(headers: &'a BTreeMap<String, String>, target: &str) -> Option<&'a str> {
    if let Some(exact) = headers.get(target) {
        return Some(exact.as_str());
    }
    let lower = target.to_ascii_lowercase();
    headers
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase() == lower)
        .map(|(_, v)| v.as_str())
}

/// Extracts non-empty `x-codex-*` quota headers from upstream response headers.
#[must_use]
pub fn quota_headers(upstream: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for name in QUOTA_FORWARD_HEADERS {
        if let Some(value) = header_get(upstream, name).filter(|v| !v.is_empty()) {
            out.insert(name.to_owned(), value.to_owned());
        }
    }
    out
}

#[derive(Clone, Debug)]
struct WindowReading {
    used_percent: f64,
    reset_at: String,
}

fn parse_window_minutes(raw: Option<&str>) -> Option<i64> {
    let f = raw?.trim().parse::<f64>().ok()?;
    if f.is_finite() && f.fract() == 0.0 {
        #[allow(clippy::cast_possible_truncation)]
        return Some(f as i64);
    }
    None
}

fn window_readings(
    upstream: &BTreeMap<String, String>,
    exhausted: bool,
    quota_error: Option<&CodexErrorDetail>,
) -> (Option<WindowReading>, Option<WindowReading>) {
    let mut five_hour: Option<WindowReading> = None;
    let mut seven_day: Option<WindowReading> = None;

    for slot in ["primary", "secondary"] {
        let minutes = parse_window_minutes(header_get(
            upstream,
            &format!("x-codex-{slot}-window-minutes"),
        ));
        let Some(used_raw) =
            header_get(upstream, &format!("x-codex-{slot}-used-percent")).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(reset_raw) =
            header_get(upstream, &format!("x-codex-{slot}-reset-at")).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let used_percent = used_raw.trim().parse::<f64>().unwrap_or(f64::NAN);
        let reading = WindowReading {
            used_percent,
            reset_at: reset_raw.to_owned(),
        };
        if minutes == Some(FIVE_HOUR_MINUTES) {
            five_hour = Some(reading);
        } else if minutes == Some(SEVEN_DAY_MINUTES) {
            seven_day = Some(reading);
        }
    }

    if five_hour.is_none() && seven_day.is_none() && exhausted {
        let reset = header_get(upstream, "x-codex-primary-reset-at")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| quota_error.and_then(|q| q.resets_at).map(js_number_string));
        if let Some(reset_at) = reset {
            seven_day = Some(WindowReading {
                used_percent: EXHAUSTED_PERCENT,
                reset_at,
            });
        }
    }

    (five_hour, seven_day)
}

/// Derives `anthropic-ratelimit-unified-*` headers from Codex upstream quota headers.
#[must_use]
pub fn unified_quota_headers(
    upstream: &BTreeMap<String, String>,
    rejected: bool,
    quota_error: Option<&CodexErrorDetail>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-status".to_owned(),
        if rejected { "rejected" } else { "allowed" }.to_owned(),
    );
    let (five_hour, seven_day) = window_readings(upstream, rejected, quota_error);
    let mut earliest_reset: Option<f64> = None;

    for (name, reading) in [("7d", seven_day), ("5h", five_hour)] {
        if let Some(reading) = reading {
            headers.insert(
                format!("anthropic-ratelimit-unified-{name}-utilization"),
                js_number_string(reading.used_percent / FULL_PERCENT),
            );
            headers.insert(
                format!("anthropic-ratelimit-unified-{name}-reset"),
                reading.reset_at.clone(),
            );
            if let Ok(reset_num) = reading.reset_at.trim().parse::<f64>()
                && reset_num.is_finite()
            {
                earliest_reset = Some(match earliest_reset {
                    None => reset_num,
                    Some(cur) => cur.min(reset_num),
                });
            }
        }
    }

    if let Some(earliest) = earliest_reset {
        headers.insert(
            "anthropic-ratelimit-unified-reset".to_owned(),
            js_number_string(earliest),
        );
    }
    headers
}

fn snapshot_window(reading: Option<&WindowReading>) -> Option<Value> {
    let r = reading?;
    let reset_sec = r.reset_at.trim().parse::<f64>().ok()?;
    let resets_at = iso_of(reset_sec * MS_PER_SECOND)?;
    Some(json!({
        "used_percentage": r.used_percent,
        "resets_at": resets_at,
    }))
}

/// Builds the statusline external-usage snapshot payload from Codex quota headers.
#[must_use]
pub fn build_usage_snapshot(
    upstream: &BTreeMap<String, String>,
    quota_error: Option<&CodexErrorDetail>,
    now_ms: f64,
) -> Option<Value> {
    let (five_hour, seven_day) = window_readings(upstream, quota_error.is_some(), quota_error);
    let five_window = snapshot_window(five_hour.as_ref());
    let seven_window = snapshot_window(seven_day.as_ref());
    if five_window.is_none() && seven_window.is_none() {
        return None;
    }
    let updated_at = iso_of(now_ms)?;
    let mut obj = Map::new();
    obj.insert("updated_at".to_owned(), Value::String(updated_at));
    if let Some(w) = seven_window {
        obj.insert("seven_day".to_owned(), w);
    }
    if let Some(w) = five_window {
        obj.insert("five_hour".to_owned(), w);
    }
    Some(Value::Object(obj))
}

/// Computes `retry-after` seconds from a Codex 429 envelope or `x-codex-primary-reset-after-seconds`.
#[must_use]
pub fn retry_after_seconds(
    upstream: &BTreeMap<String, String>,
    quota_error: Option<&CodexErrorDetail>,
) -> Option<u64> {
    let seconds = quota_error.and_then(|q| q.resets_in_seconds).or_else(|| {
        header_get(upstream, "x-codex-primary-reset-after-seconds")
            .and_then(|s| s.trim().parse::<f64>().ok())
    })?;
    if seconds.is_finite() && seconds > 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(seconds.ceil() as u64)
    } else {
        None
    }
}
