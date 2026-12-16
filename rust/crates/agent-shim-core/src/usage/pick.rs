//! Use-it-or-lose-it pool member ranking, feasibility projection, prompt-cache
//! stickiness, policy guard evaluation, and candidate text formatting.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::iso_time::{iso_of, parse_iso_ms};
use crate::numbers::js_number_string;
use crate::resolve::conditions::{ConditionContext, NamedFact, WhenEvaluation, evaluate_when};

use super::rate_limit::{QuotaWindow, parse_unified_rate_limit, sole_overage_window};
use super::windows::{
    AccountMetadata, EffectiveWindow, PlanClass, ProviderUsageState, QuotaFacts, UsageRecord,
    UsageSnapshot, effective_window, format_usage_age_ms, plan_of, plan_of_provider_quota,
    quota_facts_of, ranking_windows_of,
};
use super::{ANTHROPIC_PROVIDER, FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS};

const MS_PER_SECOND: f64 = 1_000.0;
const MS_PER_HOUR: f64 = 3_600_000.0;
const PERCENT_SCALE: f64 = 100.0;

/// Prompt cache lifetime in milliseconds (1 hour).
pub const PROMPT_CACHE_TTL_MS: f64 = MS_PER_HOUR;

/// Subscription window names tracked by burn and token cost estimators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanWindowName {
    FiveHour,
    SevenDay,
}

/// Earliest return instant of an ineligible pool member or nested pool.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolReturnTarget {
    pub identity: String,
    pub at_ms: f64,
}

impl PoolReturnTarget {
    /// Serializes this target into a JSON object (`{ identity, at }`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        if let Some(at) = iso_of(self.at_ms) {
            obj.insert("at".to_owned(), Value::String(at));
        }
        Value::Object(obj)
    }
}

/// Contribution from a nested `pool:<name>` member entry inside an outer pool.
#[derive(Clone, Debug, PartialEq)]
pub enum NestedContribution {
    Pick {
        pool: String,
        reasons: Vec<String>,
    },
    Refused {
        pool: String,
        earliest_return: Option<PoolReturnTarget>,
    },
}

/// Ranking preference for a pool (`"score"` or `"listed"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RankPreference {
    #[default]
    Score,
    Listed,
}

impl RankPreference {
    /// Parses a pool preference string (`"score"` or `"listed"`).
    #[must_use]
    pub fn from_str_wire(raw: &str) -> Option<Self> {
        match raw {
            "score" => Some(Self::Score),
            "listed" => Some(Self::Listed),
            _ => None,
        }
    }
}

/// Candidate class in pick priority order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateClass {
    Scored,
    Unknown,
    PayPerUse,
    Ineligible,
}

impl CandidateClass {
    /// Wire class string matching `PoolPickReport.schema.json`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scored => "scored",
            Self::Unknown => "unknown",
            Self::PayPerUse => "pay-per-use",
            Self::Ineligible => "ineligible",
        }
    }

    const fn order(self) -> u8 {
        match self {
            Self::Scored => 0,
            Self::Unknown => 1,
            Self::PayPerUse => 2,
            Self::Ineligible => 3,
        }
    }
}

/// Which window determined a scored candidate's score.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScoreWindow {
    SevenDay,
    FiveHour,
}

impl ScoreWindow {
    /// Wire name (`"sevenDay"` or `"fiveHour"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SevenDay => "sevenDay",
            Self::FiveHour => "fiveHour",
        }
    }
}

/// Input state assembled for one pool member before ranking.
#[derive(Clone, Debug, Default)]
pub struct PoolMember {
    pub identity: String,
    pub snapshot: Option<UsageSnapshot>,
    pub read_error: Option<String>,
    pub account: Option<AccountMetadata>,
    pub records: Vec<UsageRecord>,
    pub nested: Option<NestedContribution>,
    pub same_login_as: Option<String>,
    pub provider: Option<String>,
    pub provider_error: Option<String>,
    pub policy: Option<Value>,
}

/// Previously selected member recorded for a working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickyPick {
    pub identity: String,
    pub at: String,
}

impl StickyPick {
    /// Serializes this pick into `{ "identity": ..., "at": ... }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "identity": self.identity,
            "at": self.at,
        })
    }
}

/// Input parameters to [`rank_pool`].
pub struct RankPoolInput<'a> {
    pub members: &'a [PoolMember],
    pub now_ms: f64,
    pub sticky: Option<&'a StickyPick>,
    pub resuming: bool,
    pub resume_context_tokens: Option<f64>,
    pub committed_context_tokens: Option<&'a BTreeMap<String, f64>>,
    pub preference: RankPreference,
}

/// Ranked candidate produced by [`rank_pool`].
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub identity: String,
    pub class: CandidateClass,
    pub score: Option<f64>,
    pub score_window: Option<ScoreWindow>,
    pub feasible: bool,
    pub runs_dry_at_ms: Option<f64>,
    pub headroom: Option<f64>,
    pub usage_unrecorded: Option<bool>,
    pub blocked_until_ms: Option<f64>,
    pub plan_returns_at_ms: Option<f64>,
    pub plan: PlanClass,
    pub provider: Option<String>,
    pub policy_demoted: Option<bool>,
    pub reasons: Vec<String>,
}

/// Explanation emitted when a resumed session cannot remain on its sticky member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedOff {
    pub identity: String,
    pub reason: String,
}

/// Full pool ranking output matching `src/usage/pick.ts::PoolRanking`.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolRanking {
    pub candidates: Vec<Candidate>,
    pub pick: Option<Candidate>,
    pub earliest_return: Option<PoolReturnTarget>,
    pub plan_return: Option<PoolReturnTarget>,
    pub hold_for_return: Option<PoolReturnTarget>,
    pub moved_off: Option<MovedOff>,
}

/// Formats a fraction in `[0, 1]` as a whole percentage string (e.g. `0.25 -> "25%"`).
#[must_use]
pub fn percent(fraction: f64) -> String {
    if !fraction.is_finite() {
        return "0%".to_owned();
    }
    format!("{}%", js_number_string((fraction * PERCENT_SCALE).round()))
}

/// Formats the leading bracketed summary line for a ranked [`Candidate`].
#[must_use]
pub fn candidate_heading(candidate: &Candidate) -> String {
    let score = match candidate.score {
        None => String::new(),
        Some(s) => {
            let win = match candidate.score_window {
                Some(ScoreWindow::FiveHour) => " by 5h reset",
                Some(ScoreWindow::SevenDay) | None => " by 7d reset",
            };
            format!(" score {s:.2}{win}")
        }
    };
    let dry = if candidate.feasible {
        ""
    } else {
        " (5h would run dry)"
    };
    let on_provider = candidate
        .provider
        .as_deref()
        .map_or_else(String::new, |p| format!(" on provider {p}"));
    format!("[{}{score}]{dry}{on_provider}", candidate.class.as_str())
}

/// Describes one quota window for pool candidate reasons and status output.
#[must_use]
pub fn describe_window(
    label: &str,
    window: &QuotaWindow,
    effective: &EffectiveWindow,
    now_ms: f64,
) -> String {
    if effective.reset {
        return format!("{label} window has reset");
    }
    let used = effective.utilization.map_or_else(
        || "usage unknown".to_owned(),
        |u| format!("{} used", percent(u)),
    );
    let resets = effective.resets_at_ms.map_or_else(String::new, |at| {
        format!(", resets in {}", format_usage_age_ms(at - now_ms))
    });
    let warn = if window.status.as_deref() == Some("allowed_warning") {
        " (nearly used)"
    } else {
        ""
    };
    format!("{label} {used}{resets}{warn}")
}

fn limit_blocked_until(state: Option<&ProviderUsageState>, now_ms: f64) -> Option<f64> {
    let st = state?;
    let limit = st.last_limit.as_ref()?;
    if let Some(ref last_req) = st.last_request_at
        && let (Some(req_ms), Some(obs_ms)) =
            (parse_iso_ms(last_req), parse_iso_ms(&limit.observed_at))
        && req_ms > obs_ms
    {
        return None;
    }
    let until = if let Some(ref reset) = limit.classification.reset_at {
        parse_iso_ms(reset)
    } else {
        let retry = limit.classification.retry_after_seconds?;
        let obs_ms = parse_iso_ms(&limit.observed_at)?;
        Some(obs_ms + retry * MS_PER_SECOND)
    };
    until.filter(|u| *u > now_ms)
}

fn window_blocked_until(windows: &[&EffectiveWindow]) -> Option<f64> {
    windows
        .iter()
        .filter_map(|w| {
            if w.status.as_deref() == Some("rejected") {
                w.resets_at_ms
            } else {
                None
            }
        })
        .reduce(f64::max)
}

fn window_burn(records: &[UsageRecord], which: PlanWindowName) -> Option<f64> {
    let mut seq: Vec<(String, f64, f64)> = Vec::new();
    for rec in records {
        let Some(ref hdrs) = rec.rate_limit_headers else {
            continue;
        };
        let Some(unified) = parse_unified_rate_limit(hdrs) else {
            continue;
        };
        let win = match which {
            PlanWindowName::FiveHour => unified.five_hour,
            PlanWindowName::SevenDay => unified.seven_day,
        };
        if let Some(w) = win
            && let (Some(util), Some(resets)) = (w.utilization, w.resets_at)
            && let Some(at_ms) = parse_iso_ms(&rec.at)
        {
            seq.push((resets, at_ms, util));
        }
    }
    let latest = seq.last().map(|(r, _, _)| r.clone())?;
    let current: Vec<(f64, f64)> = seq
        .into_iter()
        .filter(|(r, _, _)| *r == latest)
        .map(|(_, at, u)| (at, u))
        .collect();
    let (first_at, first_u) = *current.first()?;
    let (last_at, last_u) = *current.last()?;
    if last_at <= first_at || last_u <= first_u {
        return None;
    }
    Some((last_u - first_u) / (last_at - first_at))
}

fn billed_tokens_of(record: &UsageRecord) -> f64 {
    let Some(ref u) = record.usage else {
        return 0.0;
    };
    let sum = u.input_tokens.unwrap_or(0)
        + u.cache_creation_input_tokens.unwrap_or(0)
        + u.output_tokens.unwrap_or(0);
    #[allow(clippy::cast_precision_loss)]
    let out = sum as f64;
    out
}

/// Estimates how much of `which` window's utilisation one billed token costs this member,
/// over the current instance of that window (`None` without at least two rising readings).
#[must_use]
pub fn utilisation_per_billed_token(records: &[UsageRecord], which: PlanWindowName) -> Option<f64> {
    let mut seq: Vec<(String, f64, f64)> = Vec::new();
    for rec in records {
        let Some(ref hdrs) = rec.rate_limit_headers else {
            continue;
        };
        let Some(unified) = parse_unified_rate_limit(hdrs) else {
            continue;
        };
        let win = match which {
            PlanWindowName::FiveHour => unified.five_hour,
            PlanWindowName::SevenDay => unified.seven_day,
        };
        if let Some(w) = win
            && let (Some(util), Some(resets)) = (w.utilization, w.resets_at)
        {
            seq.push((resets, util, billed_tokens_of(rec)));
        }
    }
    let latest = seq.last().map(|(r, _, _)| r.clone())?;
    let current: Vec<(f64, f64)> = seq
        .into_iter()
        .filter(|(r, _, _)| *r == latest)
        .map(|(_, u, billed)| (u, billed))
        .collect();
    let (first_u, _) = *current.first()?;
    let (last_u, _) = *current.last()?;
    if last_u <= first_u {
        return None;
    }
    let billed: f64 = current.iter().skip(1).map(|(_, b)| *b).sum();
    (billed > 0.0).then(|| (last_u - first_u) / billed)
}

fn window_ratio(records: &[UsageRecord]) -> Option<f64> {
    let mut seq: Vec<(String, String, f64, f64)> = Vec::new();
    for rec in records {
        let Some(ref hdrs) = rec.rate_limit_headers else {
            continue;
        };
        let Some(unified) = parse_unified_rate_limit(hdrs) else {
            continue;
        };
        if let (Some(five), Some(seven)) = (unified.five_hour, unified.seven_day)
            && let (Some(f_u), Some(f_r), Some(s_u), Some(s_r)) = (
                five.utilization,
                five.resets_at,
                seven.utilization,
                seven.resets_at,
            )
        {
            seq.push((f_r, s_r, f_u, s_u));
        }
    }
    let (latest_f, latest_s, _, _) = seq.last()?.clone();
    let current: Vec<(f64, f64)> = seq
        .into_iter()
        .filter(|(f_r, s_r, _, _)| *f_r == latest_f && *s_r == latest_s)
        .map(|(_, _, f_u, s_u)| (f_u, s_u))
        .collect();
    let (first_five, first_seven) = *current.first()?;
    let (last_five, last_seven) = *current.last()?;
    if last_five <= first_five || last_seven <= first_seven {
        return None;
    }
    Some((last_seven - first_seven) / (last_five - first_five))
}

#[derive(Clone, Debug)]
struct DraftCandidate {
    identity: String,
    class: CandidateClass,
    score: Option<f64>,
    score_window: Option<ScoreWindow>,
    runs_dry_at_ms: Option<f64>,
    headroom: Option<f64>,
    usage_unrecorded: Option<bool>,
    blocked_until_ms: Option<f64>,
    plan_returns_at_ms: Option<f64>,
    plan: PlanClass,
    provider: Option<String>,
    policy_demoted: Option<bool>,
    reasons: Vec<String>,
}

impl DraftCandidate {
    const fn simple(
        identity: String,
        class: CandidateClass,
        plan: PlanClass,
        reasons: Vec<String>,
    ) -> Self {
        Self {
            identity,
            class,
            score: None,
            score_window: None,
            runs_dry_at_ms: None,
            headroom: None,
            usage_unrecorded: None,
            blocked_until_ms: None,
            plan_returns_at_ms: None,
            plan,
            provider: None,
            policy_demoted: None,
            reasons,
        }
    }

    fn into_candidate(self, feasible: bool) -> Candidate {
        Candidate {
            identity: self.identity,
            class: self.class,
            score: self.score,
            score_window: self.score_window,
            feasible,
            runs_dry_at_ms: self.runs_dry_at_ms,
            headroom: self.headroom,
            usage_unrecorded: self.usage_unrecorded,
            blocked_until_ms: self.blocked_until_ms,
            plan_returns_at_ms: self.plan_returns_at_ms,
            plan: self.plan,
            provider: self.provider,
            policy_demoted: self.policy_demoted,
            reasons: self.reasons,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct WindowProjection {
    remaining: f64,
    until_reset_ms: f64,
}

struct Assessment<'a> {
    member: &'a PoolMember,
    candidate: DraftCandidate,
    five_hour: Option<WindowProjection>,
    burn: Option<f64>,
    seven_day: Option<WindowProjection>,
    seven_day_burn: Option<f64>,
}

const fn capacity_of(plan: &PlanClass) -> f64 {
    match plan {
        PlanClass::Subscription { capacity, .. } => *capacity,
        PlanClass::PayPerUse { .. } => 1.0,
    }
}

fn slice_of(member: &PoolMember) -> Option<&ProviderUsageState> {
    let prov = member.provider.as_deref().unwrap_or(ANTHROPIC_PROVIDER);
    member.snapshot.as_ref()?.providers.get(prov)
}

fn assess_refused_nested<'a>(
    member: &'a PoolMember,
    pool: &str,
    earliest_return: Option<&PoolReturnTarget>,
    now_ms: f64,
) -> Assessment<'a> {
    let (reason, blocked_until_ms) = match earliest_return {
        None => (format!("no member of pool \"{pool}\" can be picked"), None),
        Some(ret) => {
            let iso = iso_of(ret.at_ms).unwrap_or_else(|| "unknown".to_owned());
            let age = format_usage_age_ms(ret.at_ms - now_ms);
            (
                format!(
                    "every member of pool \"{pool}\" is refused; {} returns at {iso} (in {age})",
                    ret.identity
                ),
                Some(ret.at_ms),
            )
        }
    };
    let mut candidate = DraftCandidate::simple(
        member.identity.clone(),
        CandidateClass::Ineligible,
        plan_of(member.account.as_ref()),
        vec![reason],
    );
    candidate.blocked_until_ms = blocked_until_ms;
    Assessment {
        member,
        candidate,
        five_hour: None,
        burn: None,
        seven_day: None,
        seven_day_burn: None,
    }
}

fn assess_provider_without_windows<'a>(
    member: &'a PoolMember,
    provider: &str,
    state: Option<&ProviderUsageState>,
    plan: PlanClass,
    plan_reasons: Vec<String>,
    now_ms: f64,
) -> Assessment<'a> {
    if let Some(blocked_until) = limit_blocked_until(state, now_ms) {
        let iso = iso_of(blocked_until).unwrap_or_else(|| "unknown".to_owned());
        let age = format_usage_age_ms(blocked_until - now_ms);
        let mut reasons = vec![format!("refused until {iso} (in {age})")];
        reasons.extend(plan_reasons);
        let mut candidate = DraftCandidate::simple(
            member.identity.clone(),
            CandidateClass::Ineligible,
            plan,
            reasons,
        );
        candidate.blocked_until_ms = Some(blocked_until);
        return Assessment {
            member,
            candidate,
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }
    if matches!(plan, PlanClass::PayPerUse { .. }) {
        let mut reasons = plan_reasons;
        reasons.push(format!(
            "provider {provider} reports no plan windows, so its spend is not tracked"
        ));
        let mut candidate = DraftCandidate::simple(
            member.identity.clone(),
            CandidateClass::PayPerUse,
            plan,
            reasons,
        );
        candidate.usage_unrecorded = Some(true);
        return Assessment {
            member,
            candidate,
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }
    let why = if state.is_none() {
        format!("no usage recorded for provider {provider} yet, so its quota is unknown")
    } else {
        format!("provider {provider} reports no plan windows, so its quota is unknown")
    };
    let mut reasons = vec![why];
    reasons.extend(plan_reasons);
    Assessment {
        member,
        candidate: DraftCandidate::simple(
            member.identity.clone(),
            CandidateClass::Unknown,
            plan,
            reasons,
        ),
        five_hour: None,
        burn: None,
        seven_day: None,
        seven_day_burn: None,
    }
}

fn assess_identity<'a>(member: &'a PoolMember, now_ms: f64) -> Assessment<'a> {
    let state = slice_of(member);
    let plan = match member.provider {
        None => plan_of(member.account.as_ref()),
        Some(_) => plan_of_provider_quota(state.and_then(|s| s.quota.as_ref())),
    };
    let plan_reasons = match &plan {
        PlanClass::PayPerUse { .. } => vec!["billed by use (no plan allowance)".to_owned()],
        PlanClass::Subscription {
            capacity,
            recognised: true,
            ..
        } => vec![format!("{}x plan", js_number_string(*capacity))],
        PlanClass::Subscription {
            recognised: false,
            tier,
            ..
        } => {
            let desc = tier.as_deref().map_or_else(
                || "not known".to_owned(),
                |t| format!("\"{t}\" not recognised"),
            );
            vec![format!("plan tier {desc}, counted as 1x")]
        }
    };

    if let Some(ref read_err) = member.read_error {
        let mut reasons = vec![format!("usage state unreadable: {read_err}")];
        reasons.extend(plan_reasons);
        return Assessment {
            member,
            candidate: DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::Unknown,
                plan,
                reasons,
            ),
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }
    if let Some(ref prov_err) = member.provider_error {
        let mut reasons = vec![format!("provider configuration unreadable: {prov_err}")];
        reasons.extend(plan_reasons);
        return Assessment {
            member,
            candidate: DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::Unknown,
                plan,
                reasons,
            ),
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }

    let windows = ranking_windows_of(member.provider.as_deref(), state);
    let (Some(_snapshot), Some(st), Some(rw)) = (&member.snapshot, state, windows) else {
        if let Some(ref prov) = member.provider {
            return assess_provider_without_windows(
                member,
                prov,
                state,
                plan,
                plan_reasons,
                now_ms,
            );
        }
        if matches!(plan, PlanClass::PayPerUse { .. }) {
            let mut reasons = plan_reasons;
            reasons.push(
                "no usage recorded yet, so its spend is not tracked (turn on trackUsage for it)"
                    .to_owned(),
            );
            let mut candidate = DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::PayPerUse,
                plan,
                reasons,
            );
            candidate.usage_unrecorded = Some(true);
            return Assessment {
                member,
                candidate,
                five_hour: None,
                burn: None,
                seven_day: None,
                seven_day_burn: None,
            };
        }
        let mut reasons = vec![
            "no usage recorded yet, so its quota is unknown (turn on trackUsage for it)".to_owned(),
        ];
        reasons.extend(plan_reasons);
        return Assessment {
            member,
            candidate: DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::Unknown,
                plan,
                reasons,
            ),
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    };

    let unified = rw.unified;
    let obs_ms = parse_iso_ms(&rw.observed_at).unwrap_or(now_ms);
    let observed_ago = format!(" (last seen {} ago)", format_usage_age_ms(now_ms - obs_ms));

    let five = unified
        .five_hour
        .as_ref()
        .map(|w| (w, effective_window(w, now_ms)));
    let seven = unified
        .seven_day
        .as_ref()
        .map(|w| (w, effective_window(w, now_ms)));
    let mut window_reasons = Vec::new();
    if let Some((raw_w, ref eff)) = five {
        window_reasons.push(describe_window("5h", raw_w, eff, now_ms));
    }
    if let Some((raw_w, ref eff)) = seven {
        window_reasons.push(describe_window("7d", raw_w, eff, now_ms));
    }

    let overage_raw = sole_overage_window(&unified);
    let overage = overage_raw
        .as_ref()
        .map(|w| (w, effective_window(w, now_ms)));
    let mut overage_reasons = Vec::new();
    if let Some((raw_w, ref eff)) = overage {
        overage_reasons.push(describe_window("extra usage", raw_w, eff, now_ms));
    }

    if let Some(ref prov) = member.provider {
        let mut spent = Vec::new();
        for (name, eff_opt) in [
            ("5h", five.as_ref().map(|(_, e)| e)),
            ("7d", seven.as_ref().map(|(_, e)| e)),
        ] {
            if let Some(eff) = eff_opt
                && eff.status.as_deref() == Some("rejected")
                && eff.resets_at_ms.is_none()
            {
                spent.push(name);
            }
        }
        if !spent.is_empty() {
            let mut reasons = vec![format!(
                "provider {prov} {} window used in full with no reset time reported, so it is refused until it reports one",
                spent.join(" and ")
            )];
            reasons.extend(window_reasons);
            reasons.extend(plan_reasons);
            return Assessment {
                member,
                candidate: DraftCandidate::simple(
                    member.identity.clone(),
                    CandidateClass::Ineligible,
                    plan,
                    reasons,
                ),
                five_hour: None,
                burn: None,
                seven_day: None,
                seven_day_burn: None,
            };
        }
    }

    let mut eff_refs: Vec<&EffectiveWindow> = Vec::new();
    if let Some((_, ref e)) = five {
        eff_refs.push(e);
    }
    if let Some((_, ref e)) = seven {
        eff_refs.push(e);
    }
    if let Some((_, ref e)) = overage {
        eff_refs.push(e);
    }
    let blocked_until = [
        window_blocked_until(&eff_refs),
        limit_blocked_until(Some(st), now_ms),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::max);

    if let Some(until) = blocked_until
        && until > now_ms
    {
        let iso = iso_of(until).unwrap_or_else(|| "unknown".to_owned());
        let age = format_usage_age_ms(until - now_ms);
        if unified.overage_status.as_deref() == Some("allowed") {
            let mut reasons = vec![format!(
                "plan exhausted until {iso} (in {age}), continues as extra usage"
            )];
            reasons.extend(window_reasons);
            reasons.extend(plan_reasons);
            let mut candidate = DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::PayPerUse,
                plan,
                reasons,
            );
            candidate.plan_returns_at_ms = Some(until);
            return Assessment {
                member,
                candidate,
                five_hour: None,
                burn: None,
                seven_day: None,
                seven_day_burn: None,
            };
        }
        let mut reasons = vec![format!("refused until {iso} (in {age})")];
        if unified.fallback_available == Some(true) {
            reasons.push(
                "a fallback is on offer, so requests for some models may still be served"
                    .to_owned(),
            );
        }
        reasons.extend(window_reasons);
        reasons.extend(overage_reasons);
        reasons.extend(plan_reasons);
        let mut candidate = DraftCandidate::simple(
            member.identity.clone(),
            CandidateClass::Ineligible,
            plan,
            reasons,
        );
        candidate.blocked_until_ms = Some(until);
        return Assessment {
            member,
            candidate,
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }

    if matches!(plan, PlanClass::PayPerUse { .. })
        || (unified.five_hour.is_none() && unified.seven_day.is_none())
    {
        let headroom = overage
            .as_ref()
            .and_then(|(_, e)| e.utilization)
            .map(|u| (1.0 - u).max(0.0));
        let mut reasons = if matches!(plan, PlanClass::PayPerUse { .. }) {
            plan_reasons
        } else {
            vec!["no plan windows reported, so usage bills as extra usage".to_owned()]
        };
        reasons.extend(overage_reasons);
        let mut candidate = DraftCandidate::simple(
            member.identity.clone(),
            CandidateClass::PayPerUse,
            plan,
            reasons,
        );
        candidate.headroom = headroom;
        return Assessment {
            member,
            candidate,
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }

    #[allow(clippy::cast_precision_loss)]
    let five_len_ms = FIVE_HOUR_WINDOW_MS as f64;
    #[allow(clippy::cast_precision_loss)]
    let seven_len_ms = SEVEN_DAY_WINDOW_MS as f64;

    let basis = if let Some((_, ref s)) = seven
        && let Some(u) = s.utilization
    {
        Some((s, u, seven_len_ms, ScoreWindow::SevenDay))
    } else if let Some((_, ref f)) = five
        && let Some(u) = f.utilization
    {
        Some((f, u, five_len_ms, ScoreWindow::FiveHour))
    } else {
        None
    };

    let Some((basis_win, basis_util, basis_len_ms, basis_kind)) = basis else {
        let mut reasons = vec!["quota windows reported no utilisation".to_owned()];
        reasons.extend(window_reasons);
        reasons.extend(plan_reasons);
        return Assessment {
            member,
            candidate: DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::Unknown,
                plan,
                reasons,
            ),
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    };

    let capacity = capacity_of(&plan);
    let remaining = (1.0 - basis_util).max(0.0);
    let until_reset_ms = basis_win
        .resets_at_ms
        .map_or(basis_len_ms, |at| (at - now_ms).max(MS_PER_SECOND));
    let weekly_score = (remaining * capacity) / (until_reset_ms / MS_PER_HOUR);

    let five_remaining = five
        .as_ref()
        .and_then(|(_, f)| f.utilization)
        .map(|u| (1.0 - u).max(0.0));
    let five_until = five
        .as_ref()
        .and_then(|(_, f)| f.resets_at_ms)
        .map_or(five_len_ms, |at| (at - now_ms).max(MS_PER_SECOND));

    let ratio = window_ratio(&member.records);
    let five_hour_score = if basis_kind == ScoreWindow::SevenDay
        && let (Some(f_rem), Some(r)) = (five_remaining, ratio)
    {
        Some(((f_rem * r).min(remaining) * capacity) / (five_until / MS_PER_HOUR))
    } else {
        None
    };
    let five_hour_leads = five_hour_score.is_some_and(|s| s > weekly_score);
    let score = if five_hour_leads {
        five_hour_score.unwrap_or(weekly_score)
    } else {
        weekly_score
    };
    let score_window = if five_hour_leads {
        ScoreWindow::FiveHour
    } else {
        basis_kind
    };

    let mut reasons = Vec::new();
    if basis_kind == ScoreWindow::SevenDay
        && let Some(f_rem) = five_remaining
    {
        match ratio {
            None => reasons.push("5h reset not scored: no measured 5h to 7d ratio yet".to_owned()),
            Some(r) if five_hour_leads => reasons.push(format!(
                "5h term leads: {} of 5h unused is about {} of the week at the measured ratio, resets in {}",
                percent(f_rem),
                percent((f_rem * r).min(remaining)),
                format_usage_age_ms(five_until)
            )),
            Some(_) => {}
        }
    }
    let last_w = window_reasons.len();
    for (idx, reason) in window_reasons.into_iter().enumerate() {
        if idx + 1 == last_w {
            reasons.push(format!("{reason}{observed_ago}"));
        } else {
            reasons.push(reason);
        }
    }
    reasons.extend(plan_reasons);

    let burn = window_burn(&member.records, PlanWindowName::FiveHour);
    let seven_remaining = seven
        .as_ref()
        .and_then(|(_, s)| s.utilization)
        .map(|u| (1.0 - u).max(0.0));
    let seven_until = seven
        .as_ref()
        .and_then(|(_, s)| s.resets_at_ms)
        .map_or(seven_len_ms, |at| (at - now_ms).max(MS_PER_SECOND));
    let seven_day_burn = window_burn(&member.records, PlanWindowName::SevenDay);

    let mut candidate = DraftCandidate::simple(
        member.identity.clone(),
        CandidateClass::Scored,
        plan,
        reasons,
    );
    candidate.score = Some(score);
    candidate.score_window = Some(score_window);

    Assessment {
        member,
        candidate,
        five_hour: five_remaining.map(|rem| WindowProjection {
            remaining: rem,
            until_reset_ms: five_until,
        }),
        burn,
        seven_day: seven_remaining.map(|rem| WindowProjection {
            remaining: rem,
            until_reset_ms: seven_until,
        }),
        seven_day_burn,
    }
}

fn assess_member<'a>(member: &'a PoolMember, now_ms: f64) -> Assessment<'a> {
    if let Some(ref rep) = member.same_login_as {
        return Assessment {
            member,
            candidate: DraftCandidate::simple(
                member.identity.clone(),
                CandidateClass::Ineligible,
                plan_of(member.account.as_ref()),
                vec![format!("same login as {rep}")],
            ),
            five_hour: None,
            burn: None,
            seven_day: None,
            seven_day_burn: None,
        };
    }
    let mut assessment = match &member.nested {
        None => assess_identity(member, now_ms),
        Some(NestedContribution::Refused {
            pool,
            earliest_return,
        }) => assess_refused_nested(member, pool, earliest_return.as_ref(), now_ms),
        Some(NestedContribution::Pick { pool, reasons }) => {
            let mut inner = assess_identity(member, now_ms);
            let mut merged = Vec::with_capacity(1 + reasons.len());
            merged.push(format!("picked by pool \"{pool}\""));
            merged.extend(reasons.iter().cloned());
            inner.candidate.reasons = merged;
            inner
        }
    };
    if let Some(ref prov) = member.provider {
        assessment.candidate.provider = Some(prov.clone());
    }
    assessment
}

fn push_quota_fact(
    named: &mut Vec<(String, NamedFact)>,
    prefix: &str,
    facts: Option<super::windows::PoolWindowFacts>,
) {
    let Some(f) = facts else {
        return;
    };
    named.push((
        format!("{prefix}.remaining"),
        NamedFact::Number(f.remaining),
    ));
    named.push((
        format!("{prefix}.utilization"),
        NamedFact::Number(f.utilization),
    ));
    named.push((
        format!("{prefix}.hoursUntilReset"),
        NamedFact::Number(f.hours_until_reset),
    ));
}

fn pool_condition_context(
    member: &PoolMember,
    now_ms: f64,
    resuming: bool,
    sticky: Option<&StickyPick>,
) -> ConditionContext {
    let unified =
        ranking_windows_of(member.provider.as_deref(), slice_of(member)).map(|rw| rw.unified);
    let QuotaFacts {
        five_hour,
        seven_day,
        extra_usage,
    } = quota_facts_of(unified.as_ref(), now_ms);
    let mut named = Vec::new();
    push_quota_fact(&mut named, "quota.fiveHour", five_hour);
    push_quota_fact(&mut named, "quota.sevenDay", seven_day);
    push_quota_fact(&mut named, "quota.extraUsage", extra_usage);
    if let Some(burn) = window_burn(&member.records, PlanWindowName::FiveHour) {
        named.push((
            "quota.burnPerHour".to_owned(),
            NamedFact::Number(burn * MS_PER_HOUR),
        ));
    }
    named.push(("session.resuming".to_owned(), NamedFact::Boolean(resuming)));
    if let Some(s) = sticky
        && s.identity == member.identity
        && let Some(at_ms) = parse_iso_ms(&s.at)
    {
        named.push((
            "session.lastPickHoursAgo".to_owned(),
            NamedFact::Number(((now_ms - at_ms) / MS_PER_HOUR).max(0.0)),
        ));
    }
    ConditionContext {
        now_ms,
        named,
        ..ConditionContext::default()
    }
}

fn apply_policy_guard<'a>(
    mut assessment: Assessment<'a>,
    now_ms: f64,
    resuming: bool,
    sticky: Option<&StickyPick>,
) -> Assessment<'a> {
    if assessment.candidate.class == CandidateClass::Ineligible {
        return assessment;
    }
    let Some(ref policy) = assessment.member.policy else {
        return assessment;
    };
    let ctx = pool_condition_context(assessment.member, now_ms, resuming, sticky);
    match evaluate_when(Some(policy), &ctx) {
        WhenEvaluation::Definite { passed: true, .. } => assessment,
        WhenEvaluation::Indeterminate { reason, checked } => {
            let joined = checked.join(", ");
            let mut next_reasons = vec![format!("policy undecided ({joined}): {reason}")];
            next_reasons.append(&mut assessment.candidate.reasons);
            assessment.candidate.policy_demoted = Some(true);
            assessment.candidate.reasons = next_reasons;
            assessment
        }
        WhenEvaluation::Definite {
            passed: false,
            checked,
            ..
        } => {
            let joined = checked.join(", ");
            let mut next_reasons = vec![format!("skipped by policy ({joined}: did not hold)")];
            next_reasons.append(&mut assessment.candidate.reasons);
            assessment.candidate.class = CandidateClass::Ineligible;
            assessment.candidate.reasons = next_reasons;
            assessment
        }
    }
}

fn check_dry_spots(
    assessment: &Assessment<'_>,
    shared_demand: Option<f64>,
    input: &RankPoolInput<'_>,
) -> (Vec<String>, Vec<f64>) {
    let mut dry_spots = Vec::new();
    let mut dry_after_ms = Vec::new();
    let capacity = capacity_of(&assessment.candidate.plan);
    let pace = assessment
        .burn
        .or_else(|| shared_demand.map(|d| d / capacity));

    if let (Some(fh), Some(p)) = (assessment.five_hour, pace)
        && p > 0.0
    {
        let runs_dry_in = fh.remaining / p;
        if runs_dry_in < fh.until_reset_ms {
            dry_after_ms.push(runs_dry_in);
            dry_spots.push(format!(
                "5h window would run dry in {}, before it resets in {}",
                format_usage_age_ms(runs_dry_in),
                format_usage_age_ms(fh.until_reset_ms)
            ));
        }
    }
    if let (Some(sd), Some(sd_p)) = (assessment.seven_day, assessment.seven_day_burn)
        && sd_p > 0.0
    {
        let runs_dry_in = sd.remaining / sd_p;
        if runs_dry_in < sd.until_reset_ms {
            dry_after_ms.push(runs_dry_in);
            dry_spots.push(format!(
                "7d window would run dry in {}, before it resets in {}",
                format_usage_age_ms(runs_dry_in),
                format_usage_age_ms(sd.until_reset_ms)
            ));
        }
    }

    let warm_here = input.sticky.is_some_and(|s| {
        s.identity == assessment.candidate.identity
            && parse_iso_ms(&s.at).is_some_and(|at| input.now_ms - at <= PROMPT_CACHE_TTL_MS)
    });
    if input.resuming
        && let Some(resume_tokens) = input.resume_context_tokens
        && !warm_here
    {
        let committed = input
            .committed_context_tokens
            .and_then(|m| m.get(&assessment.candidate.identity))
            .copied()
            .unwrap_or(0.0);
        let alongside = if committed == 0.0 {
            String::new()
        } else {
            format!(
                " (with {} tokens of other conversations already moving here)",
                js_number_string(committed)
            )
        };
        for (win_kind, label, win_opt) in [
            (PlanWindowName::FiveHour, "5h", assessment.five_hour),
            (PlanWindowName::SevenDay, "7d", assessment.seven_day),
        ] {
            if let Some(w) = win_opt
                && let Some(per_tok) =
                    utilisation_per_billed_token(&assessment.member.records, win_kind)
            {
                let cost = (resume_tokens + committed) * per_tok;
                if cost > w.remaining {
                    dry_after_ms.push(0.0);
                    dry_spots.push(format!(
                        "resuming a {}-token conversation here{alongside} would cost about {} of the {label} window, which has {} left",
                        js_number_string(resume_tokens),
                        percent(cost),
                        percent(w.remaining)
                    ));
                }
            }
        }
    }
    (dry_spots, dry_after_ms)
}

fn compare_f64_desc(a: f64, b: f64) -> Ordering {
    let a_val = if a.is_finite() { a } else { 0.0 };
    let b_val = if b.is_finite() { b } else { 0.0 };
    b_val.total_cmp(&a_val)
}

fn compare_candidates(left: &Candidate, right: &Candidate) -> Ordering {
    left.class
        .order()
        .cmp(&right.class.order())
        .then_with(|| {
            left.policy_demoted
                .unwrap_or(false)
                .cmp(&right.policy_demoted.unwrap_or(false))
        })
        .then_with(|| right.feasible.cmp(&left.feasible))
        .then_with(|| {
            left.usage_unrecorded
                .unwrap_or(false)
                .cmp(&right.usage_unrecorded.unwrap_or(false))
        })
        .then_with(|| compare_f64_desc(left.headroom.unwrap_or(1.0), right.headroom.unwrap_or(1.0)))
        .then_with(|| compare_f64_desc(left.score.unwrap_or(0.0), right.score.unwrap_or(0.0)))
        .then_with(|| left.identity.cmp(&right.identity))
}

/// Ranks pool members by quota score, feasibility, policy guards, and prompt-cache stickiness.
#[must_use]
pub fn rank_pool(input: &RankPoolInput<'_>) -> PoolRanking {
    let assessments: Vec<Assessment<'_>> = input
        .members
        .iter()
        .map(|m| assess_member(m, input.now_ms))
        .collect();

    let shared_demand = assessments
        .iter()
        .filter_map(|a| a.burn.map(|b| b * capacity_of(&a.candidate.plan)))
        .reduce(f64::max);

    let guarded: Vec<Assessment<'_>> = assessments
        .into_iter()
        .map(|a| apply_policy_guard(a, input.now_ms, input.resuming, input.sticky))
        .collect();

    let candidates: Vec<Candidate> = guarded
        .into_iter()
        .map(|mut a| {
            if a.candidate.class != CandidateClass::Scored {
                return a.candidate.into_candidate(true);
            }
            let (dry_spots, dry_after_ms) = check_dry_spots(&a, shared_demand, input);
            if dry_spots.is_empty() {
                a.candidate.into_candidate(true)
            } else {
                let min_dry = dry_after_ms.into_iter().reduce(f64::min).unwrap_or(0.0);
                a.candidate.runs_dry_at_ms = Some(input.now_ms + min_dry);
                let mut merged = dry_spots;
                merged.append(&mut a.candidate.reasons);
                a.candidate.reasons = merged;
                a.candidate.into_candidate(false)
            }
        })
        .collect();

    let mut ordered = candidates;
    if input.preference == RankPreference::Score {
        ordered.sort_by(compare_candidates);
    }

    let sticky_pos = input
        .sticky
        .and_then(|s| ordered.iter().position(|c| c.identity == s.identity));
    let keep_sticky = sticky_pos.is_some_and(|idx| {
        let cand = &ordered[idx];
        cand.class == CandidateClass::Scored && cand.feasible
    });

    if let (Some(s), Some(idx)) = (input.sticky, sticky_pos)
        && keep_sticky
        && let Some(at_ms) = parse_iso_ms(&s.at)
    {
        let age_ms = input.now_ms - at_ms;
        let warm = age_ms <= PROMPT_CACHE_TTL_MS;
        if input.resuming || warm {
            let why = if warm {
                format!(
                    "used here {} ago, prompt cache still warm",
                    format_usage_age_ms(age_ms)
                )
            } else {
                "resuming a conversation started on this account".to_owned()
            };
            let mut moved = ordered.remove(idx);
            moved.reasons.insert(0, why);
            ordered.insert(0, moved);
        }
    }

    let moved_off = if let Some(s) = input.sticky
        && input.resuming
        && !keep_sticky
    {
        let reason = sticky_pos
            .and_then(|i| ordered[i].reasons.first().cloned())
            .unwrap_or_else(|| "no longer among the pool's members".to_owned());
        Some(MovedOff {
            identity: s.identity.clone(),
            reason,
        })
    } else {
        None
    };

    let pick = ordered
        .iter()
        .find(|c| c.class != CandidateClass::Ineligible)
        .cloned();
    let returns: Vec<PoolReturnTarget> = ordered
        .iter()
        .filter_map(|c| {
            c.blocked_until_ms.map(|at_ms| PoolReturnTarget {
                identity: c.identity.clone(),
                at_ms,
            })
        })
        .collect();
    let earliest_return = returns
        .iter()
        .min_by(|a, b| a.at_ms.total_cmp(&b.at_ms))
        .cloned();
    let hold_for_return = pick.as_ref().and_then(|p| {
        let dry_at = p.runs_dry_at_ms?;
        returns
            .iter()
            .filter(|entry| entry.at_ms < dry_at)
            .min_by(|a, b| a.at_ms.total_cmp(&b.at_ms))
            .cloned()
    });
    let plan_return = pick.as_ref().and_then(|p| {
        p.plan_returns_at_ms.map(|at_ms| PoolReturnTarget {
            identity: p.identity.clone(),
            at_ms,
        })
    });

    PoolRanking {
        candidates: ordered,
        moved_off: pick.as_ref().and(moved_off),
        earliest_return: if pick.is_none() {
            earliest_return
        } else {
            None
        },
        pick,
        plan_return,
        hold_for_return,
    }
}
