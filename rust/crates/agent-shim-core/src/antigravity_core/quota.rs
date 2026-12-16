//! Antigravity quota pressure, exhaustion learning, unified header synthesis, and `agy` keyring envelopes.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::credentials::decode_standard_base64;
use crate::iso_time::parse_iso_ms;
use crate::usage::unified_refusal::{RefusedWindow, exhaustion_headers};

const MS_PER_SECOND: f64 = 1_000.0;
const SECONDS_PER_HOUR: f64 = 3_600.0;
const FIVE_HOUR_PERIOD_SECONDS: f64 = 5.0 * SECONDS_PER_HOUR;
const WEEK_PERIOD_SECONDS: f64 = 7.0 * 24.0 * SECONDS_PER_HOUR;
const DEFAULT_RETRY_AFTER_SECONDS: u64 = 60;
const GO_KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

/// Remaining fraction and countdown of a single Antigravity quota bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AntigravityQuotaBucket {
    pub remaining_fraction: Option<f64>,
    pub reset_in_seconds: Option<f64>,
}

/// Account quota buckets keyed by backend bucket id (`gemini-5h`, `3p-weekly`, etc.).
pub type AntigravityQuotaMap = BTreeMap<String, AntigravityQuotaBucket>;

const GEMINI_5H_KEYS: &[&str] = &["gemini-5h", "gemini_5h", "gemini"];
const GEMINI_WEEKLY_KEYS: &[&str] = &["gemini-weekly", "gemini_weekly"];
const ARGON_WEEKLY_KEYS: &[&str] = &["gemini-argon-wtu-weekly"];
const THIRD_PARTY_5H_KEYS: &[&str] = &["3p-5h", "claude-5h", "3p_5h", "claude_5h", "claude"];
const THIRD_PARTY_WEEKLY_KEYS: &[&str] =
    &["3p-weekly", "claude-weekly", "3p_weekly", "claude_weekly"];

fn find_bucket(quota: &AntigravityQuotaMap, keys: &[&str]) -> Option<AntigravityQuotaBucket> {
    for &key in keys {
        if let Some(bucket) = quota.get(key) {
            return Some(*bucket);
        }
    }
    None
}

/// Display-ordered bucket summary entry across the account's model families.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FamilyBucketEntry {
    pub label: &'static str,
    pub bucket: AntigravityQuotaBucket,
}

const QUOTA_FAMILY_WINDOWS: [(&str, &[&str]); 5] = [
    ("Gem 5h", GEMINI_5H_KEYS),
    ("Gem Wk", GEMINI_WEEKLY_KEYS),
    ("3P 5h", THIRD_PARTY_5H_KEYS),
    ("3P Wk", THIRD_PARTY_WEEKLY_KEYS),
    ("Argon Wk", ARGON_WEEKLY_KEYS),
];

/// Every quota window the map holds, labelled by family in fixed display order.
#[must_use]
pub fn antigravity_family_buckets(quota: &AntigravityQuotaMap) -> Vec<FamilyBucketEntry> {
    QUOTA_FAMILY_WINDOWS
        .iter()
        .filter_map(|&(label, keys)| {
            find_bucket(quota, keys).map(|bucket| FamilyBucketEntry { label, bucket })
        })
        .collect()
}

/// Selected five-hour and weekly buckets for `model`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SelectedAntigravityBuckets {
    pub five_hour: Option<AntigravityQuotaBucket>,
    pub weekly: Option<AntigravityQuotaBucket>,
}

/// Selects the five-hour and weekly buckets `model` draws from.
#[must_use]
pub fn select_antigravity_buckets(
    quota: &AntigravityQuotaMap,
    model: Option<&str>,
) -> SelectedAntigravityBuckets {
    let lower = model.unwrap_or("").to_lowercase();
    if lower.contains("argon") {
        return SelectedAntigravityBuckets {
            five_hour: None,
            weekly: find_bucket(quota, ARGON_WEEKLY_KEYS),
        };
    }
    let is_gemini = lower.contains("gemini");
    SelectedAntigravityBuckets {
        five_hour: find_bucket(
            quota,
            if is_gemini {
                GEMINI_5H_KEYS
            } else {
                THIRD_PARTY_5H_KEYS
            },
        ),
        weekly: find_bucket(
            quota,
            if is_gemini {
                GEMINI_WEEKLY_KEYS
            } else {
                THIRD_PARTY_WEEKLY_KEYS
            },
        ),
    }
}

fn window_pressure(bucket: Option<AntigravityQuotaBucket>, period_seconds: f64) -> Option<f64> {
    let b = bucket?;
    let remaining = b.remaining_fraction.filter(|v| v.is_finite())?;
    let reset_in = b.reset_in_seconds.filter(|v| v.is_finite())?;
    let period_left = (reset_in.max(1.0) / period_seconds).min(1.0);
    Some(remaining.max(0.0) / period_left)
}

/// Tighter of five-hour and weekly pressures for `model`, or `None` if neither is known.
#[must_use]
pub fn antigravity_quota_pressure(quota: Option<&AntigravityQuotaMap>, model: &str) -> Option<f64> {
    let empty = AntigravityQuotaMap::new();
    let selected = select_antigravity_buckets(quota.unwrap_or(&empty), Some(model));
    let mut min_pressure: Option<f64> = None;
    for pressure in [
        window_pressure(selected.five_hour, FIVE_HOUR_PERIOD_SECONDS),
        window_pressure(selected.weekly, WEEK_PERIOD_SECONDS),
    ]
    .into_iter()
    .flatten()
    {
        min_pressure = Some(match min_pressure {
            None => pressure,
            Some(cur) => cur.min(pressure),
        });
    }
    min_pressure
}

/// Model refused as spent plus the instant (`reset_at_ms`) its allowance lifts.
#[derive(Clone, Debug, PartialEq)]
pub struct LearnedExhaustion {
    pub model: String,
    pub reset_at_ms: f64,
}

fn parse_retry_delay_seconds(raw: &str) -> Option<f64> {
    let digits = raw.strip_suffix('s')?;
    if digits.is_empty() {
        return None;
    }
    if let Some((whole, frac)) = digits.split_once('.') {
        if whole.is_empty()
            || frac.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
    } else if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Reads a `QUOTA_EXHAUSTED` 429 error body, returning the spent model and reset timestamp.
#[must_use]
pub fn parse_quota_exhaustion(body: &str, now_ms: f64) -> Option<LearnedExhaustion> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let details = parsed
        .get("error")?
        .as_object()?
        .get("details")?
        .as_array()?;
    let mut model: Option<String> = None;
    let mut reset_at_ms: Option<f64> = None;
    for detail in details {
        let Some(d) = detail.as_object() else {
            continue;
        };
        if d.get("reason").and_then(Value::as_str) == Some("QUOTA_EXHAUSTED")
            && let Some(meta) = d.get("metadata").and_then(Value::as_object)
        {
            model = meta
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            reset_at_ms = meta
                .get("quotaResetTimeStamp")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms);
        } else if reset_at_ms.is_none()
            && let Some(delay) = d.get("retryDelay").and_then(Value::as_str)
            && let Some(sec) = parse_retry_delay_seconds(delay)
        {
            reset_at_ms = Some(now_ms + (sec * MS_PER_SECOND).ceil());
        }
    }
    match (model, reset_at_ms) {
        (Some(m), Some(ms)) => Some(LearnedExhaustion {
            model: m,
            reset_at_ms: ms,
        }),
        _ => None,
    }
}

fn bucket_key_of(model: &str, reset_in_seconds: f64) -> &'static str {
    let lower = model.to_lowercase();
    if lower.contains("argon") {
        return "gemini-argon-wtu-weekly";
    }
    let within_five_hours = reset_in_seconds <= FIVE_HOUR_PERIOD_SECONDS;
    if lower.contains("gemini") {
        if within_five_hours {
            "gemini-5h"
        } else {
            "gemini-weekly"
        }
    } else if within_five_hours {
        "3p-5h"
    } else {
        "3p-weekly"
    }
}

/// Overlays still-active learned exhaustions onto an account's quota map.
#[must_use]
pub fn quota_with_exhaustions(
    quota: Option<&AntigravityQuotaMap>,
    exhaustions: &BTreeMap<String, f64>,
    now_ms: f64,
) -> Option<AntigravityQuotaMap> {
    let spent: Vec<(&String, f64)> = exhaustions
        .iter()
        .filter(|(_, reset_at_ms)| **reset_at_ms > now_ms)
        .map(|(m, ms)| (m, *ms))
        .collect();
    if spent.is_empty() {
        return quota.cloned();
    }
    let mut merged = quota.cloned().unwrap_or_default();
    for (model, reset_at_ms) in spent {
        let reset_in = ((reset_at_ms - now_ms) / MS_PER_SECOND).ceil();
        let key = bucket_key_of(model, reset_in);
        if let Some(known) = merged.get(key)
            && known.remaining_fraction == Some(0.0)
            && known.reset_in_seconds.unwrap_or(0.0) >= reset_in
        {
            continue;
        }
        merged.insert(
            key.to_owned(),
            AntigravityQuotaBucket {
                remaining_fraction: Some(0.0),
                reset_in_seconds: Some(reset_in),
            },
        );
    }
    Some(merged)
}

fn calculate_utilization(remaining_fraction: Option<f64>) -> Option<String> {
    let rem = remaining_fraction.filter(|v| v.is_finite())?;
    let clamped_rem = rem.clamp(0.0, 1.0);
    let used = (1.0 - clamped_rem).max(0.0);
    Some(format!("{used:.3}"))
}

fn calculate_reset_timestamp(now_sec: i64, reset_in_seconds: Option<f64>) -> Option<i64> {
    let sec = reset_in_seconds.filter(|v| v.is_finite() && *v >= 0.0)?;
    #[allow(clippy::cast_possible_truncation)]
    let ceil_sec = sec.ceil() as i64;
    Some(now_sec + ceil_sec)
}

/// Parses an IMF-fixdate string like `"Wed, 21 Oct 2015 07:28:00 GMT"` into UTC epoch ms.
fn parse_imf_fixdate_ms(raw: &str) -> Option<f64> {
    let (_, rest) = raw.trim().split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || parts[4] != "GMT" {
        return None;
    }
    let day = parts[0].parse::<i64>().ok()?;
    let month = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts[2].parse::<i64>().ok()?;
    let mut hms = parts[3].split(':');
    let hour = hms.next()?.parse::<i64>().ok()?;
    let min = hms.next()?.parse::<i64>().ok()?;
    let sec = hms.next()?.parse::<i64>().ok()?;
    if hms.next().is_some() {
        return None;
    }
    let iso = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z");
    parse_iso_ms(&iso)
}

/// Parses a `retry-after` header value (seconds or HTTP date relative to `now_ms`).
#[must_use]
pub fn parse_retry_after_seconds(raw: Option<&str>, now_ms: f64, default_seconds: u64) -> u64 {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_seconds;
    };
    if let Ok(num) = text.parse::<f64>()
        && num.is_finite()
        && num > 0.0
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return num.ceil() as u64;
    }
    if let Some(date_ms) = parse_imf_fixdate_ms(text).or_else(|| parse_iso_ms(text)) {
        let diff_sec = ((date_ms - now_ms) / MS_PER_SECOND).ceil();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return (diff_sec.max(1.0)) as u64;
    }
    default_seconds
}

/// Parses a `retry-after` header value with the default 60-second fallback.
#[must_use]
pub fn parse_retry_after_default_seconds(raw: Option<&str>, now_ms: f64) -> u64 {
    parse_retry_after_seconds(raw, now_ms, DEFAULT_RETRY_AFTER_SECONDS)
}

/// Exhaustion summary for a model's spent quota windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityExhaustion {
    pub window: RefusedWindow,
    pub reset_sec: i64,
    pub exhausted_windows: Vec<RefusedWindow>,
}

/// Returns which windows of `model`'s buckets are exhausted and the latest reset instant.
#[must_use]
pub fn antigravity_quota_exhaustion(
    quota: Option<&AntigravityQuotaMap>,
    model: Option<&str>,
    now_ms: f64,
) -> Option<AntigravityExhaustion> {
    let empty = AntigravityQuotaMap::new();
    let selected = select_antigravity_buckets(quota.unwrap_or(&empty), model);
    #[allow(clippy::cast_possible_truncation)]
    let now_sec = (now_ms / MS_PER_SECOND).floor() as i64;
    let mut spent: Vec<(RefusedWindow, i64)> = Vec::new();

    for (window, bucket) in [
        (RefusedWindow::FiveHour, selected.five_hour),
        (RefusedWindow::SevenDay, selected.weekly),
    ] {
        if let Some(b) = bucket
            && let Some(rem) = b.remaining_fraction.filter(|v| v.is_finite() && *v <= 0.0)
            && rem <= 0.0
            && let Some(reset_in) = b.reset_in_seconds.filter(|v| v.is_finite() && *v >= 0.0)
        {
            #[allow(clippy::cast_possible_truncation)]
            let reset_sec = now_sec + (reset_in.ceil() as i64);
            spent.push((window, reset_sec));
        }
    }

    let &(binding_window, binding_reset) = spent.iter().max_by_key(|(_, reset)| *reset)?;
    Some(AntigravityExhaustion {
        window: binding_window,
        reset_sec: binding_reset,
        exhausted_windows: spent.into_iter().map(|(w, _)| w).collect(),
    })
}

/// Inputs to [`unified_antigravity_quota_headers`].
pub struct AntigravityQuotaParams<'a> {
    pub quota: Option<&'a AntigravityQuotaMap>,
    pub rejected: bool,
    pub now_ms: f64,
    pub model: Option<&'a str>,
}

/// Derives `anthropic-ratelimit-unified-*` headers from Antigravity quota state.
#[must_use]
pub fn unified_antigravity_quota_headers(
    params: &AntigravityQuotaParams<'_>,
) -> BTreeMap<String, String> {
    let empty = AntigravityQuotaMap::new();
    #[allow(clippy::cast_possible_truncation)]
    let now_sec = (params.now_ms / MS_PER_SECOND).floor() as i64;
    let selected = select_antigravity_buckets(params.quota.unwrap_or(&empty), params.model);

    let used_5h = calculate_utilization(selected.five_hour.and_then(|b| b.remaining_fraction));
    let reset_5h =
        calculate_reset_timestamp(now_sec, selected.five_hour.and_then(|b| b.reset_in_seconds));
    let used_7d = calculate_utilization(selected.weekly.and_then(|b| b.remaining_fraction));
    let reset_7d =
        calculate_reset_timestamp(now_sec, selected.weekly.and_then(|b| b.reset_in_seconds));

    let exhaustion = if params.rejected {
        antigravity_quota_exhaustion(params.quota, params.model, params.now_ms)
    } else {
        None
    };

    if params.rejected && exhaustion.is_none() {
        return BTreeMap::new();
    }
    if !params.rejected
        && used_5h.is_none()
        && reset_5h.is_none()
        && used_7d.is_none()
        && reset_7d.is_none()
    {
        return BTreeMap::new();
    }

    let mut headers = BTreeMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-status".to_owned(),
        if params.rejected {
            "rejected"
        } else {
            "allowed"
        }
        .to_owned(),
    );

    let mut earliest_reset_sec: Option<i64> = None;

    if let (Some(u5), Some(r5)) = (used_5h, reset_5h) {
        headers.insert("anthropic-ratelimit-unified-5h-utilization".to_owned(), u5);
        headers.insert(
            "anthropic-ratelimit-unified-5h-reset".to_owned(),
            r5.to_string(),
        );
        earliest_reset_sec = Some(r5);
        if params.rejected {
            let status = if exhaustion
                .as_ref()
                .is_some_and(|e| e.exhausted_windows.contains(&RefusedWindow::FiveHour))
            {
                "rejected"
            } else {
                "allowed"
            };
            headers.insert(
                "anthropic-ratelimit-unified-5h-status".to_owned(),
                status.to_owned(),
            );
        }
    }

    if let (Some(u7), Some(r7)) = (used_7d, reset_7d) {
        headers.insert("anthropic-ratelimit-unified-7d-utilization".to_owned(), u7);
        headers.insert(
            "anthropic-ratelimit-unified-7d-reset".to_owned(),
            r7.to_string(),
        );
        earliest_reset_sec = Some(earliest_reset_sec.map_or(r7, |cur| cur.min(r7)));
        if params.rejected {
            let status = if exhaustion
                .as_ref()
                .is_some_and(|e| e.exhausted_windows.contains(&RefusedWindow::SevenDay))
            {
                "rejected"
            } else {
                "allowed"
            };
            headers.insert(
                "anthropic-ratelimit-unified-7d-status".to_owned(),
                status.to_owned(),
            );
        }
    }

    if let Some(ex) = exhaustion {
        for (k, v) in exhaustion_headers(ex.window, ex.reset_sec, now_sec) {
            headers.insert(k, v);
        }
        return headers;
    }

    if let Some(earliest) = earliest_reset_sec {
        headers.insert(
            "anthropic-ratelimit-unified-reset".to_owned(),
            earliest.to_string(),
        );
    }

    headers
}

/// Parses the JSON body of `retrieveUserQuotaSummary` into a bucket map.
#[must_use]
pub fn parse_quota_summary_response(body: &Value, now_ms: f64) -> Option<AntigravityQuotaMap> {
    let groups = body.get("groups")?.as_array()?;
    let mut map = AntigravityQuotaMap::new();
    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let Some(obj) = bucket.as_object() else {
                continue;
            };
            let Some(key) = obj.get("bucketId").and_then(Value::as_str) else {
                continue;
            };
            let remaining_fraction = obj
                .get("remainingFraction")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let reset_in_seconds = obj
                .get("resetTime")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .map(|reset_ms| ((reset_ms - now_ms) / MS_PER_SECOND).ceil().max(0.0));
            if remaining_fraction.is_none() && reset_in_seconds.is_none() {
                continue;
            }
            map.insert(
                key.to_owned(),
                AntigravityQuotaBucket {
                    remaining_fraction,
                    reset_in_seconds,
                },
            );
        }
    }
    (!map.is_empty()).then_some(map)
}

/// Ages every bucket's `reset_in_seconds` forward by `elapsed_ms` since it was read.
#[must_use]
pub fn age_quota_map(quota: &AntigravityQuotaMap, elapsed_ms: f64) -> AntigravityQuotaMap {
    let elapsed_sec = elapsed_ms / MS_PER_SECOND;
    quota
        .iter()
        .map(|(key, bucket)| {
            let aged = AntigravityQuotaBucket {
                remaining_fraction: bucket.remaining_fraction,
                reset_in_seconds: bucket
                    .reset_in_seconds
                    .map(|sec| (sec - elapsed_sec).max(0.0)),
            };
            (key.clone(), aged)
        })
        .collect()
}

/// Parsed `go-keyring-base64:` envelope from the `gemini` / `antigravity` keychain entry.
#[derive(Clone, Debug, PartialEq)]
pub struct AgyCredentialEnvelope {
    pub token: String,
    pub expiry_ms: f64,
}

/// Extracts `access_token` and parsed `expiry` timestamp from a `go-keyring-base64:` string.
#[must_use]
pub fn parse_agy_credential_envelope(raw: &str) -> Option<AgyCredentialEnvelope> {
    let encoded = raw.strip_prefix(GO_KEYRING_BASE64_PREFIX)?;
    let bytes = decode_standard_base64(encoded)?;
    let decoded = String::from_utf8(bytes).ok()?;
    let data: Value = serde_json::from_str(&decoded).ok()?;
    let token_obj = data.get("token")?.as_object()?;
    let access_token = token_obj
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let expiry_str = token_obj.get("expiry").and_then(Value::as_str)?;
    let expiry_ms = parse_iso_ms(expiry_str)?;
    expiry_ms.is_finite().then(|| AgyCredentialEnvelope {
        token: access_token.to_owned(),
        expiry_ms,
    })
}
