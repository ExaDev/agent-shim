//! Response rate-limit header extraction, Anthropic unified rate-limit parsing,
//! and 429/402 limit vs quota-exhaustion classification.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::iso_time::{iso_of, parse_iso_ms};
use crate::numbers::js_number_string;

const TOO_MANY_REQUESTS: i64 = 429;
const PAYMENT_REQUIRED: i64 = 402;
const MS_PER_SECOND: f64 = 1_000.0;
const UNIFIED_PREFIX: &str = "anthropic-ratelimit-unified-";

/// Non-secret machine-readable summary of an HTTP error response body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorInfo {
    pub error_type: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
}

/// Whether `name` belongs to the allow-listed rate-limit / quota header families.
#[must_use]
pub fn is_rate_limit_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "retry-after"
        || lower.starts_with("anthropic-ratelimit-")
        || lower.starts_with("x-ratelimit-")
        || lower.starts_with("ratelimit")
        || lower.starts_with("x-codex-")
}

/// Extracts allow-listed rate-limit headers with lowercased keys, or `None` when none match.
#[must_use]
pub fn rate_limit_headers_of(
    headers: &BTreeMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    let mut kept = BTreeMap::new();
    for (name, value) in headers {
        if is_rate_limit_header(name) {
            kept.insert(name.to_ascii_lowercase(), value.clone());
        }
    }
    (!kept.is_empty()).then_some(kept)
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, target_lower: &str) -> Option<&'a str> {
    if let Some(exact) = headers.get(target_lower) {
        return Some(exact.as_str());
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target_lower))
        .map(|(_, v)| v.as_str())
}

fn non_negative_number(value: Option<&str>) -> Option<f64> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: f64 = raw.parse().ok()?;
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

fn epoch_seconds_to_iso(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let seconds: f64 = raw.parse().ok()?;
    if seconds.is_finite() && seconds > 0.0 {
        iso_of(seconds * MS_PER_SECOND)
    } else {
        None
    }
}

fn boolean_header(value: Option<&str>) -> Option<bool> {
    match value? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn json_f64(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

/// One quota window parsed from Anthropic's unified headers (or pulled provider quota).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaWindow {
    pub utilization: Option<f64>,
    pub resets_at: Option<String>,
    pub status: Option<String>,
    pub grace_utilization: Option<f64>,
}

impl QuotaWindow {
    /// Parses a [`QuotaWindow`] from its `usage_schema` JSON object representation.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            utilization: obj
                .get("utilization")
                .and_then(json_f64)
                .filter(|n| *n >= 0.0),
            resets_at: obj
                .get("resetsAt")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            status: obj
                .get("status")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            grace_utilization: obj
                .get("graceUtilization")
                .and_then(json_f64)
                .filter(|n| *n >= 0.0),
        })
    }

    /// Serializes this window into a `usage_schema::QUOTA_WINDOW` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(u) = self.utilization {
            obj.insert("utilization".to_owned(), crate::numbers::json_number(u));
        }
        if let Some(ref r) = self.resets_at {
            obj.insert("resetsAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(ref s) = self.status {
            obj.insert("status".to_owned(), Value::String(s.clone()));
        }
        if let Some(g) = self.grace_utilization {
            obj.insert(
                "graceUtilization".to_owned(),
                crate::numbers::json_number(g),
            );
        }
        Value::Object(obj)
    }
}

/// Extra-usage spend reported in minor currency units (e.g., Enterprise spend caps).
#[derive(Clone, Debug, PartialEq)]
pub struct ExtraUsageSpend {
    pub used_minor: f64,
    pub limit_minor: Option<f64>,
    pub currency: String,
}

impl ExtraUsageSpend {
    /// Parses [`ExtraUsageSpend`] from a JSON object.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let used_minor = obj
            .get("usedMinor")
            .and_then(json_f64)
            .filter(|n| *n >= 0.0)?;
        let limit_minor = obj
            .get("limitMinor")
            .and_then(json_f64)
            .filter(|n| *n >= 0.0);
        let currency = obj.get("currency")?.as_str()?.to_owned();
        Some(Self {
            used_minor,
            limit_minor,
            currency,
        })
    }

    /// Serializes [`ExtraUsageSpend`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "usedMinor".to_owned(),
            crate::numbers::json_number(self.used_minor),
        );
        if let Some(limit) = self.limit_minor {
            obj.insert("limitMinor".to_owned(), crate::numbers::json_number(limit));
        }
        obj.insert("currency".to_owned(), Value::String(self.currency.clone()));
        Value::Object(obj)
    }
}

/// Carried-forward extra-usage properties when merging endpoint updates with header state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverageFacts {
    pub overage_status: Option<String>,
    pub overage_utilization: Option<f64>,
    pub overage_resets_at: Option<String>,
    pub overage_disabled_reason: Option<String>,
    pub overage_in_use: Option<bool>,
}

/// Parsed `anthropic-ratelimit-unified-*` rate-limit state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnifiedRateLimit {
    pub status: Option<String>,
    pub five_hour: Option<QuotaWindow>,
    pub seven_day: Option<QuotaWindow>,
    pub seven_day_overage_included: Option<QuotaWindow>,
    pub representative_claim: Option<String>,
    pub reset_at: Option<String>,
    pub overage_status: Option<String>,
    pub overage_utilization: Option<f64>,
    pub overage_resets_at: Option<String>,
    pub overage_disabled_reason: Option<String>,
    pub overage_in_use: Option<bool>,
    pub extra_usage_spend: Option<ExtraUsageSpend>,
    pub fallback_available: Option<bool>,
}

impl UnifiedRateLimit {
    /// Parses [`UnifiedRateLimit`] from a `usage_schema` JSON object.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            status: obj
                .get("status")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            five_hour: obj.get("fiveHour").and_then(QuotaWindow::from_json),
            seven_day: obj.get("sevenDay").and_then(QuotaWindow::from_json),
            seven_day_overage_included: obj
                .get("sevenDayOverageIncluded")
                .and_then(QuotaWindow::from_json),
            representative_claim: obj
                .get("representativeClaim")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            reset_at: obj
                .get("resetAt")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            overage_status: obj
                .get("overageStatus")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            overage_utilization: obj
                .get("overageUtilization")
                .and_then(json_f64)
                .filter(|n| *n >= 0.0),
            overage_resets_at: obj
                .get("overageResetsAt")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            overage_disabled_reason: obj
                .get("overageDisabledReason")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            overage_in_use: obj.get("overageInUse").and_then(Value::as_bool),
            extra_usage_spend: obj
                .get("extraUsageSpend")
                .and_then(ExtraUsageSpend::from_json),
            fallback_available: obj.get("fallbackAvailable").and_then(Value::as_bool),
        })
    }

    /// Serializes this state to a `usage_schema::UNIFIED_RATE_LIMIT` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(ref s) = self.status {
            obj.insert("status".to_owned(), Value::String(s.clone()));
        }
        if let Some(ref w) = self.five_hour {
            obj.insert("fiveHour".to_owned(), w.to_json());
        }
        if let Some(ref w) = self.seven_day {
            obj.insert("sevenDay".to_owned(), w.to_json());
        }
        if let Some(ref w) = self.seven_day_overage_included {
            obj.insert("sevenDayOverageIncluded".to_owned(), w.to_json());
        }
        if let Some(ref c) = self.representative_claim {
            obj.insert("representativeClaim".to_owned(), Value::String(c.clone()));
        }
        if let Some(ref r) = self.reset_at {
            obj.insert("resetAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(ref s) = self.overage_status {
            obj.insert("overageStatus".to_owned(), Value::String(s.clone()));
        }
        if let Some(u) = self.overage_utilization {
            obj.insert(
                "overageUtilization".to_owned(),
                crate::numbers::json_number(u),
            );
        }
        if let Some(ref r) = self.overage_resets_at {
            obj.insert("overageResetsAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(ref d) = self.overage_disabled_reason {
            obj.insert("overageDisabledReason".to_owned(), Value::String(d.clone()));
        }
        if let Some(b) = self.overage_in_use {
            obj.insert("overageInUse".to_owned(), Value::Bool(b));
        }
        if let Some(ref e) = self.extra_usage_spend {
            obj.insert("extraUsageSpend".to_owned(), e.to_json());
        }
        if let Some(b) = self.fallback_available {
            obj.insert("fallbackAvailable".to_owned(), Value::Bool(b));
        }
        Value::Object(obj)
    }
}

fn unified_window(headers: &BTreeMap<String, String>, window: &str) -> Option<QuotaWindow> {
    let utilization = non_negative_number(header_ci(
        headers,
        &format!("{UNIFIED_PREFIX}{window}-utilization"),
    ));
    let resets_at = epoch_seconds_to_iso(header_ci(
        headers,
        &format!("{UNIFIED_PREFIX}{window}-reset"),
    ));
    let status =
        header_ci(headers, &format!("{UNIFIED_PREFIX}{window}-status")).map(ToOwned::to_owned);
    if utilization.is_none() && resets_at.is_none() && status.is_none() {
        return None;
    }
    Some(QuotaWindow {
        utilization,
        resets_at,
        status,
        grace_utilization: None,
    })
}

fn with_grace(
    window: Option<QuotaWindow>,
    headers: &BTreeMap<String, String>,
) -> Option<QuotaWindow> {
    let mut win = window?;
    if header_ci(headers, &format!("{UNIFIED_PREFIX}grace-status")) == Some("active") {
        let grace = non_negative_number(header_ci(
            headers,
            &format!("{UNIFIED_PREFIX}grace-5h-utilization"),
        ));
        if grace.is_some() {
            win.grace_utilization = grace;
        }
    }
    Some(win)
}

/// Parses Anthropic's unified subscription rate-limit headers, or `None` when none are present.
#[must_use]
pub fn parse_unified_rate_limit(headers: &BTreeMap<String, String>) -> Option<UnifiedRateLimit> {
    let has_unified = headers
        .keys()
        .any(|k| k.to_ascii_lowercase().starts_with(UNIFIED_PREFIX));
    if !has_unified {
        return None;
    }
    Some(UnifiedRateLimit {
        status: header_ci(headers, &format!("{UNIFIED_PREFIX}status")).map(ToOwned::to_owned),
        five_hour: with_grace(unified_window(headers, "5h"), headers),
        seven_day: unified_window(headers, "7d"),
        seven_day_overage_included: unified_window(headers, "7d_oi"),
        representative_claim: header_ci(headers, &format!("{UNIFIED_PREFIX}representative-claim"))
            .map(ToOwned::to_owned),
        reset_at: epoch_seconds_to_iso(header_ci(headers, &format!("{UNIFIED_PREFIX}reset"))),
        overage_status: header_ci(headers, &format!("{UNIFIED_PREFIX}overage-status"))
            .map(ToOwned::to_owned),
        overage_utilization: non_negative_number(header_ci(
            headers,
            &format!("{UNIFIED_PREFIX}overage-utilization"),
        )),
        overage_resets_at: epoch_seconds_to_iso(header_ci(
            headers,
            &format!("{UNIFIED_PREFIX}overage-reset"),
        )),
        overage_disabled_reason: header_ci(
            headers,
            &format!("{UNIFIED_PREFIX}overage-disabled-reason"),
        )
        .map(ToOwned::to_owned),
        overage_in_use: boolean_header(header_ci(
            headers,
            &format!("{UNIFIED_PREFIX}overage-in-use"),
        )),
        extra_usage_spend: None,
        fallback_available: (header_ci(headers, &format!("{UNIFIED_PREFIX}fallback"))
            == Some("available"))
        .then_some(true),
    })
}

/// Extracts extra-usage fields from `unified` for carrying forward onto newer headerless updates.
#[must_use]
pub fn overage_facts_of(unified: &UnifiedRateLimit) -> OverageFacts {
    OverageFacts {
        overage_status: unified.overage_status.clone(),
        overage_utilization: unified.overage_utilization,
        overage_resets_at: unified.overage_resets_at.clone(),
        overage_disabled_reason: unified.overage_disabled_reason.clone(),
        overage_in_use: unified.overage_in_use,
    }
}

/// Converts the extra-usage fields of `unified` into a [`QuotaWindow`], if any are present.
#[must_use]
pub fn overage_window_of(unified: &UnifiedRateLimit) -> Option<QuotaWindow> {
    if unified.overage_utilization.is_none()
        && unified.overage_resets_at.is_none()
        && unified.overage_status.is_none()
    {
        return None;
    }
    Some(QuotaWindow {
        utilization: unified.overage_utilization,
        resets_at: unified.overage_resets_at.clone(),
        status: unified.overage_status.clone(),
        grace_utilization: None,
    })
}

/// Returns [`overage_window_of`] only when neither `five_hour` nor `seven_day` is present.
#[must_use]
pub fn sole_overage_window(unified: &UnifiedRateLimit) -> Option<QuotaWindow> {
    if unified.five_hour.is_none() && unified.seven_day.is_none() {
        overage_window_of(unified)
    } else {
        None
    }
}

/// Distinction between a short throttle and an exhausted quota window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    RateLimited,
    QuotaExhausted,
}

impl LimitKind {
    /// Schema wire string (`"rate-limited"` or `"quota-exhausted"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate-limited",
            Self::QuotaExhausted => "quota-exhausted",
        }
    }

    /// Parses [`LimitKind`] from its wire string.
    #[must_use]
    pub fn from_str_wire(raw: &str) -> Option<Self> {
        match raw {
            "rate-limited" => Some(Self::RateLimited),
            "quota-exhausted" => Some(Self::QuotaExhausted),
            _ => None,
        }
    }
}

/// Classification result for a 429 or 402 response.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitClassification {
    pub kind: LimitKind,
    pub retry_after_seconds: Option<f64>,
    pub reset_at: Option<String>,
    pub window: Option<String>,
    pub evidence: Vec<String>,
}

impl LimitClassification {
    /// Parses [`LimitClassification`] from a JSON object.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let kind = LimitKind::from_str_wire(obj.get("kind")?.as_str()?)?;
        let retry_after_seconds = obj
            .get("retryAfterSeconds")
            .and_then(json_f64)
            .filter(|n| *n >= 0.0);
        let reset_at = obj
            .get("resetAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let window = obj
            .get("window")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let evidence = obj
            .get("evidence")?
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(ToOwned::to_owned))
            .collect::<Option<Vec<String>>>()?;
        Some(Self {
            kind,
            retry_after_seconds,
            reset_at,
            window,
            evidence,
        })
    }

    /// Serializes this classification into a `usage_schema::LIMIT_CLASSIFICATION` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "kind".to_owned(),
            Value::String(self.kind.as_str().to_owned()),
        );
        if let Some(retry) = self.retry_after_seconds {
            obj.insert(
                "retryAfterSeconds".to_owned(),
                crate::numbers::json_number(retry),
            );
        }
        if let Some(ref r) = self.reset_at {
            obj.insert("resetAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(ref w) = self.window {
            obj.insert("window".to_owned(), Value::String(w.clone()));
        }
        obj.insert(
            "evidence".to_owned(),
            Value::Array(self.evidence.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(obj)
    }
}

fn month_number(abbr: &str) -> Option<&'static str> {
    match abbr.to_ascii_lowercase().as_str() {
        "jan" => Some("01"),
        "feb" => Some("02"),
        "mar" => Some("03"),
        "apr" => Some("04"),
        "may" => Some("05"),
        "jun" => Some("06"),
        "jul" => Some("07"),
        "aug" => Some("08"),
        "sep" => Some("09"),
        "oct" => Some("10"),
        "nov" => Some("11"),
        "dec" => Some("12"),
        _ => None,
    }
}

/// Parses an HTTP-date (RFC 9110 IMF-fixdate / common variants) or ISO-8601 instant into epoch ms.
#[must_use]
pub fn parse_http_date_ms(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if let Some(ms) = parse_iso_ms(trimmed) {
        return Some(ms);
    }
    // IMF-fixdate: "Wed, 21 Oct 2015 07:28:00 GMT" (or optional comma / UTC / +0000)
    let after_day = trimmed
        .split_once(',')
        .map_or(trimmed, |(_, rest)| rest.trim_start());
    let parts: Vec<&str> = after_day.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let day_num: u32 = parts[0].parse().ok().filter(|d| (1..=31).contains(d))?;
    let month = month_number(parts[1])?;
    let year_num: u32 = parts[2].parse().ok().filter(|_| parts[2].len() == 4)?;
    let time = parts[3];
    let tz = parts[4];
    if !matches!(tz.to_ascii_uppercase().as_str(), "GMT" | "UTC" | "+0000") {
        return None;
    }
    parse_iso_ms(&format!("{year_num:04}-{month}-{day_num:02}T{time}Z"))
}

fn retry_after_seconds(value: Option<&str>, now_ms: f64) -> Option<f64> {
    let raw = value?;
    if let Some(sec) = non_negative_number(Some(raw)) {
        return Some(sec);
    }
    let date_ms = parse_http_date_ms(raw)?;
    Some(((date_ms - now_ms) / MS_PER_SECOND).ceil().max(0.0))
}

fn is_evidence_token(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_quota_exhausted_code_or_type(value: &str) -> bool {
    matches!(
        value,
        "usage_limit_reached"
            | "insufficient_quota"
            | "1308"
            | "1309"
            | "1310"
            | "1316"
            | "1317"
            | "1318"
            | "1319"
            | "1320"
            | "1321"
    )
}

fn is_quota_exhausted_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "usage limit",
        "quota exceeded",
        "quota exhausted",
        "limit exhausted",
        "insufficient balance",
        "insufficient credits",
        "insufficient quota",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Classifies a 429 or 402 response into a short rate limit vs exhausted quota.
#[must_use]
pub fn classify_limit(
    status: i64,
    headers: &BTreeMap<String, String>,
    error: Option<&ErrorInfo>,
    now_ms: f64,
) -> Option<LimitClassification> {
    if status != TOO_MANY_REQUESTS && status != PAYMENT_REQUIRED {
        return None;
    }
    let mut evidence = vec![format!("status={status}")];
    let unified = parse_unified_rate_limit(headers);
    let unified_rejected = unified.as_ref().is_some_and(|u| {
        u.status.as_deref() == Some("rejected")
            && matches!(u.overage_status.as_deref(), None | Some("rejected"))
    });
    if let Some(ref u) = unified {
        if let Some(ref st) = u.status {
            evidence.push(format!("{UNIFIED_PREFIX}status={st}"));
        }
        if let Some(ref ost) = u.overage_status {
            evidence.push(format!("{UNIFIED_PREFIX}overage-status={ost}"));
        }
    }
    for (name, val) in [
        ("error.type", error.and_then(|e| e.error_type.as_deref())),
        ("error.code", error.and_then(|e| e.code.as_deref())),
    ] {
        if let Some(v) = val
            && is_evidence_token(v)
        {
            evidence.push(format!("{name}={v}"));
        }
    }
    let error_exhausted = error.is_some_and(|e| {
        e.error_type
            .as_deref()
            .is_some_and(is_quota_exhausted_code_or_type)
            || e.code
                .as_deref()
                .is_some_and(is_quota_exhausted_code_or_type)
    });
    let message_exhausted = error
        .and_then(|e| e.message.as_deref())
        .is_some_and(is_quota_exhausted_message);
    if message_exhausted {
        evidence.push("error.message=names a usage limit".to_owned());
    }
    let exhausted =
        status == PAYMENT_REQUIRED || unified_rejected || error_exhausted || message_exhausted;
    let retry_after = retry_after_seconds(header_ci(headers, "retry-after"), now_ms);
    Some(LimitClassification {
        kind: if exhausted {
            LimitKind::QuotaExhausted
        } else {
            LimitKind::RateLimited
        },
        retry_after_seconds: retry_after,
        reset_at: unified.as_ref().and_then(|u| u.reset_at.clone()),
        window: unified.and_then(|u| u.representative_claim),
        evidence,
    })
}

#[allow(dead_code)]
fn _keep_js_number_string_used() {
    let _ = js_number_string(0.0);
}
