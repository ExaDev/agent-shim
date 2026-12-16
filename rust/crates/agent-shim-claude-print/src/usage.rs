//! Anthropic `get_usage` response conversion to [`UnifiedRateLimit`] and freshness constants
//! matching `src/usage/anthropicUsageRefresh.ts`.

use std::time::Duration;

use agent_shim_core::claude_print_protocol::{GetUsageExtra, GetUsageSummary, GetUsageWindow};
use agent_shim_core::iso_time::{iso_of, parse_iso_ms};
use agent_shim_core::usage::rate_limit::{ExtraUsageSpend, QuotaWindow, UnifiedRateLimit};
use agent_shim_core::usage::{FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS};

const PERCENT: f64 = 100.0;

/// Freshness period (`5h / 100 = 180_000ms`) for recorded Anthropic plan window states.
pub const ANTHROPIC_USAGE_FRESHNESS_MS: u64 = FIVE_HOUR_WINDOW_MS / 100;

/// Freshness period (`7d / 100 = 6_048_000ms`) when the usage endpoint reported no plan windows.
pub const NO_PLAN_WINDOWS_FRESHNESS_MS: u64 = SEVEN_DAY_WINDOW_MS / 100;

/// Default timeout (`10s`) bounded on one usage probe request (`QUOTA_REQUEST_TIMEOUT_MS`).
pub const QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn normalised_instant(value: &str) -> Option<String> {
    let ms = parse_iso_ms(value)?;
    iso_of(ms)
}

fn window_of(reported: Option<&GetUsageWindow>) -> Option<QuotaWindow> {
    let reported = reported?;
    let utilization = reported.utilization.map(|pct| pct / PERCENT);
    let resets_at = reported.resets_at.as_deref().and_then(normalised_instant);
    if utilization.is_none() && resets_at.is_none() {
        return None;
    }
    let status = utilization.and_then(|u| (u >= 1.0).then(|| "rejected".to_owned()));
    Some(QuotaWindow {
        utilization,
        resets_at,
        status,
        grace_utilization: None,
    })
}

fn extra_usage_of(
    extra: Option<&GetUsageExtra>,
) -> Option<(String, Option<f64>, Option<ExtraUsageSpend>)> {
    let extra = extra?;
    let utilization = extra.utilization.map(|pct| pct / PERCENT);
    let overage_status = if !extra.is_enabled || utilization.is_some_and(|u| u >= 1.0) {
        "rejected".to_owned()
    } else {
        "allowed".to_owned()
    };
    let spend = match (extra.used_credits, &extra.currency) {
        (Some(used_minor), Some(currency)) => Some(ExtraUsageSpend {
            used_minor,
            limit_minor: extra.monthly_limit,
            currency: currency.clone(),
        }),
        _ => None,
    };
    Some((overage_status, utilization, spend))
}

/// Converts a parsed [`GetUsageSummary`] (with `0..100` percentage fields) into the normalized
/// [`UnifiedRateLimit`] stored by `UsageStore`, matching `unifiedFromReportedLimits` in
/// `src/usage/anthropicUsageRefresh.ts`. Returns `None` when neither plan windows nor an
/// extra-usage section yield usable state.
#[must_use]
pub fn unified_from_reported_limits(summary: &GetUsageSummary) -> Option<UnifiedRateLimit> {
    let five_hour = window_of(summary.five_hour.as_ref());
    let seven_day = window_of(summary.seven_day.as_ref());
    let extra = extra_usage_of(summary.extra_usage.as_ref());
    if five_hour.is_none() && seven_day.is_none() && extra.is_none() {
        return None;
    }
    let (overage_status, overage_utilization, extra_usage_spend) = match extra {
        Some((status, util, spend)) => (Some(status), util, spend),
        None => (None, None, None),
    };
    Some(UnifiedRateLimit {
        five_hour,
        seven_day,
        overage_status,
        overage_utilization,
        extra_usage_spend,
        ..UnifiedRateLimit::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_summary() -> GetUsageSummary {
        GetUsageSummary {
            five_hour: None,
            seven_day: None,
            extra_usage: None,
            subscription_type: None,
        }
    }

    #[test]
    fn converts_percentages_and_normalises_reset_instants_to_utc_milliseconds() {
        let summary = GetUsageSummary {
            five_hour: Some(GetUsageWindow {
                utilization: Some(24.0),
                resets_at: Some("2026-10-08T10:59:58.695666+00:00".to_owned()),
            }),
            seven_day: Some(GetUsageWindow {
                utilization: Some(16.0),
                resets_at: Some("2026-10-11T12:59:58.695696+01:00".to_owned()),
            }),
            extra_usage: None,
            subscription_type: Some("max".to_owned()),
        };

        let unified = unified_from_reported_limits(&summary).expect("some");
        assert_eq!(
            unified.five_hour,
            Some(QuotaWindow {
                utilization: Some(0.24),
                resets_at: Some("2026-10-08T10:59:58.695Z".to_owned()),
                status: None,
                grace_utilization: None,
            })
        );
        assert_eq!(
            unified.seven_day,
            Some(QuotaWindow {
                utilization: Some(0.16),
                resets_at: Some("2026-10-11T11:59:58.695Z".to_owned()),
                status: None,
                grace_utilization: None,
            })
        );
    }

    #[test]
    fn marks_full_window_rejected_and_drops_unparseable_resets() {
        let summary = GetUsageSummary {
            five_hour: Some(GetUsageWindow {
                utilization: Some(100.0),
                resets_at: Some("2026-10-08T10:59:58.000Z".to_owned()),
            }),
            seven_day: Some(GetUsageWindow {
                utilization: Some(99.0),
                resets_at: None,
            }),
            extra_usage: None,
            subscription_type: None,
        };
        let unified = unified_from_reported_limits(&summary).expect("some");
        assert_eq!(
            unified.five_hour.as_ref().and_then(|w| w.status.as_deref()),
            Some("rejected")
        );
        assert_eq!(
            unified.seven_day,
            Some(QuotaWindow {
                utilization: Some(0.99),
                resets_at: None,
                status: None,
                grace_utilization: None,
            })
        );

        let bad_date = GetUsageSummary {
            five_hour: Some(GetUsageWindow {
                utilization: Some(24.0),
                resets_at: Some("soon".to_owned()),
            }),
            ..empty_summary()
        };
        assert_eq!(
            unified_from_reported_limits(&bad_date).and_then(|u| u.five_hour),
            Some(QuotaWindow {
                utilization: Some(0.24),
                resets_at: None,
                status: None,
                grace_utilization: None,
            })
        );

        let only_bad_date = GetUsageSummary {
            seven_day: Some(GetUsageWindow {
                utilization: None,
                resets_at: Some("soon".to_owned()),
            }),
            ..empty_summary()
        };
        assert_eq!(unified_from_reported_limits(&only_bad_date), None);
    }

    #[test]
    fn converts_extra_usage_enabled_disabled_capped_and_missing_currency() {
        let base_extra = |is_enabled: bool,
                          monthly_limit: Option<f64>,
                          used_credits: Option<f64>,
                          utilization: Option<f64>,
                          currency: Option<&str>| GetUsageSummary {
            extra_usage: Some(GetUsageExtra {
                is_enabled,
                monthly_limit,
                used_credits,
                utilization,
                currency: currency.map(str::to_owned),
            }),
            ..empty_summary()
        };

        let allowed = unified_from_reported_limits(&base_extra(
            true,
            Some(200_000.0),
            Some(84_900.0),
            Some(42.45),
            Some("USD"),
        ))
        .expect("allowed");
        assert_eq!(allowed.overage_status.as_deref(), Some("allowed"));
        assert!((allowed.overage_utilization.expect("util") - 0.4245).abs() < 1e-12);
        assert_eq!(
            allowed.extra_usage_spend,
            Some(ExtraUsageSpend {
                used_minor: 84_900.0,
                limit_minor: Some(200_000.0),
                currency: "USD".to_owned(),
            })
        );

        let capped = unified_from_reported_limits(&base_extra(
            true,
            Some(200_000.0),
            Some(200_000.0),
            Some(100.0),
            Some("USD"),
        ))
        .expect("capped");
        assert_eq!(capped.overage_status.as_deref(), Some("rejected"));

        let disabled =
            unified_from_reported_limits(&base_extra(false, None, None, None, None)).expect("off");
        assert_eq!(
            disabled,
            UnifiedRateLimit {
                overage_status: Some("rejected".to_owned()),
                ..UnifiedRateLimit::default()
            }
        );

        let uncapped = unified_from_reported_limits(&base_extra(
            true,
            None,
            Some(84_900.0),
            Some(10.0),
            Some("USD"),
        ))
        .expect("uncapped");
        assert_eq!(
            uncapped.extra_usage_spend,
            Some(ExtraUsageSpend {
                used_minor: 84_900.0,
                limit_minor: None,
                currency: "USD".to_owned(),
            })
        );

        let no_currency = unified_from_reported_limits(&base_extra(
            true,
            Some(200_000.0),
            Some(84_900.0),
            Some(10.0),
            None,
        ))
        .expect("no currency");
        assert_eq!(no_currency.extra_usage_spend, None);
        assert_eq!(unified_from_reported_limits(&empty_summary()), None);
    }
}
