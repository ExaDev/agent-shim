//! Translates third-party HTTP provider 429 quota-exhaustion refusals into
//! Anthropic's unified `anthropic-ratelimit-unified-*` headers.

use std::collections::BTreeMap;

use crate::iso_time::parse_iso_ms;

use super::rate_limit::{LimitKind, classify_limit, rate_limit_headers_of};
use super::scan::JsonScanner;

const MS_PER_SECOND: f64 = 1_000.0;
const TOO_MANY_REQUESTS: i64 = 429;
const UNIFIED_PREFIX: &str = "anthropic-ratelimit-unified-";
const MESSAGE_CLOCK_OFFSET: &str = "+08:00";

/// Subscription window a quota refusal can bind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusedWindow {
    FiveHour,
    SevenDay,
}

impl RefusedWindow {
    /// Value written in `anthropic-ratelimit-unified-representative-claim`.
    #[must_use]
    pub const fn claim_name(self) -> &'static str {
        match self {
            Self::FiveHour => "five_hour",
            Self::SevenDay => "seven_day",
        }
    }

    /// Infix written in `anthropic-ratelimit-unified-{infix}-*` headers.
    #[must_use]
    pub const fn header_infix(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::SevenDay => "7d",
        }
    }
}

/// Builds Anthropic's refusal binding/reset/retry headers (`retry-after >= 1`).
#[must_use]
pub fn exhaustion_headers(
    window: RefusedWindow,
    reset_sec: i64,
    now_sec: i64,
) -> BTreeMap<String, String> {
    let retry_sec = reset_sec.saturating_sub(now_sec).max(1);
    BTreeMap::from([
        (
            format!("{UNIFIED_PREFIX}representative-claim"),
            window.claim_name().to_owned(),
        ),
        (format!("{UNIFIED_PREFIX}reset"), reset_sec.to_string()),
        ("retry-after".to_owned(), retry_sec.to_string()),
        ("x-should-retry".to_owned(), "false".to_owned()),
    ])
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_word_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
    let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
    before_ok && after_ok
}

fn contains_word(haystack_lower: &str, needle: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let n_len = needle.len();
    let mut from = 0;
    while let Some(rel) = haystack_lower[from..].find(needle) {
        let start = from + rel;
        let end = start + n_len;
        if has_word_boundary(bytes, start, end) {
            return true;
        }
        from = start + 1;
    }
    false
}

fn matches_count_unit(haystack_lower: &str, counts: &[&str], units: &[&str]) -> bool {
    let bytes = haystack_lower.as_bytes();
    for count in counts {
        let mut from = 0;
        while let Some(rel) = haystack_lower[from..].find(count) {
            let start = from + rel;
            let after_count = start + count.len();
            let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            if before_ok {
                let mut rest_idx = after_count;
                if let Some(&sep) = bytes.get(rest_idx)
                    && (sep == b'-' || sep.is_ascii_whitespace())
                {
                    rest_idx += 1;
                }
                for unit in units {
                    if haystack_lower[rest_idx..].starts_with(unit)
                        && has_word_boundary(bytes, start, rest_idx + unit.len())
                    {
                        return true;
                    }
                }
            }
            from = start + 1;
        }
    }
    false
}

fn window_of_message(message: &str) -> Option<RefusedWindow> {
    let lower = message.to_ascii_lowercase();
    if matches_count_unit(&lower, &["5", "five"], &["hours", "hour"]) {
        return Some(RefusedWindow::FiveHour);
    }
    if contains_word(&lower, "week")
        || contains_word(&lower, "weekly")
        || matches_count_unit(&lower, &["7", "seven"], &["days", "day"])
    {
        return Some(RefusedWindow::SevenDay);
    }
    None
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn reset_of_message(message: &str) -> Option<i64> {
    let lower = message.to_ascii_lowercase();
    let needle = "reset at ";
    let mut from = 0;
    while let Some(rel) = lower[from..].find(needle) {
        let idx = from + rel + needle.len();
        let cand = message.get(idx..)?;
        if cand.len() >= 19 {
            let date = &cand[0..10];
            let sep = cand.as_bytes()[10];
            let time = &cand[11..19];
            let date_ok = is_digits(&date[0..4])
                && &date[4..5] == "-"
                && is_digits(&date[5..7])
                && &date[7..8] == "-"
                && is_digits(&date[8..10]);
            let sep_ok = matches!(sep, b' ' | b'T' | b't');
            let time_ok = is_digits(&time[0..2])
                && &time[2..3] == ":"
                && is_digits(&time[3..5])
                && &time[5..6] == ":"
                && is_digits(&time[6..8]);
            if date_ok
                && sep_ok
                && time_ok
                && let Some(ms) = parse_iso_ms(&format!("{date}T{time}{MESSAGE_CLOCK_OFFSET}"))
            {
                return f64_to_i64((ms / MS_PER_SECOND).floor());
            }
        }
        from += rel + 1;
    }
    None
}

fn f64_to_i64(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    // Epoch seconds fit comfortably within i64 precision (< 2^52).
    if truncated.abs() > 9_007_199_254_740_991.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(truncated as i64)
}

/// Synthesizes unified `anthropic-ratelimit-unified-*` refusal headers from an already-decoded
/// HTTP error response body when a third-party provider answers 429 with an exhausted quota and
/// carries no unified headers of its own.
#[must_use]
pub fn quota_refusal_headers(
    status: i64,
    headers: &BTreeMap<String, String>,
    body_text: &str,
    now_ms: f64,
) -> Option<BTreeMap<String, String>> {
    if status != TOO_MANY_REQUESTS
        || headers
            .keys()
            .any(|name| name.to_ascii_lowercase().starts_with(UNIFIED_PREFIX))
    {
        return None;
    }
    let mut scanner = JsonScanner::new();
    scanner.push(body_text);
    let error = scanner.finish().error;
    let rate_headers = rate_limit_headers_of(headers).unwrap_or_default();
    let limit = classify_limit(status, &rate_headers, error.as_ref(), now_ms)?;
    let message = error.as_ref()?.message.as_deref()?;
    let window = window_of_message(message)?;
    if limit.kind != LimitKind::QuotaExhausted {
        return None;
    }
    let now_sec = f64_to_i64((now_ms / MS_PER_SECOND).floor())?;
    let reset_sec = match limit.retry_after_seconds {
        Some(retry) => now_sec.saturating_add(f64_to_i64(retry.ceil())?),
        None => reset_of_message(message)?,
    };
    let infix = window.header_infix();
    let mut out = exhaustion_headers(window, reset_sec, now_sec);
    out.insert(format!("{UNIFIED_PREFIX}status"), "rejected".to_owned());
    out.insert(
        format!("{UNIFIED_PREFIX}{infix}-status"),
        "rejected".to_owned(),
    );
    out.insert(
        format!("{UNIFIED_PREFIX}{infix}-utilization"),
        "1".to_owned(),
    );
    out.insert(
        format!("{UNIFIED_PREFIX}{infix}-reset"),
        reset_sec.to_string(),
    );
    Some(out)
}
