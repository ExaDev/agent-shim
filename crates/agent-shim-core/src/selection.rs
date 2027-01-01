//! How a virtual model chooses one member from its candidates: every mode is a pure function of the candidates and their signals plus a rotation seed, so a choice can be shown with the reasons it was made. The signals themselves (a candidate from quota windows, an observation from recent records, a blended price) are computed here too.

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};

use serde_json::{Map, Value};

use crate::numbers::{json_number, to_fixed};
use crate::usage::windows::{RequestOutcome, UsageRecord};

/// One candidate a virtual model may serve a request from, with the signals the modes read.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// The member's target ref.
    pub reference: String,
    /// The candidate's position in the member list: the preference order, and the tie-breaker of last resort.
    pub order: f64,
    /// Whether the candidate's quota lets it serve.
    pub available: bool,
    pub remaining_allowance: Option<f64>,
    pub hours_to_reset: Option<f64>,
    pub pressure: Option<f64>,
    /// Whether the candidate would not run dry, at the observed pace, before its window resets.
    pub feasible: bool,
    pub latency_ms: Option<f64>,
    pub success_rate: Option<f64>,
    pub price_per_m_tok: Option<f64>,
    /// Whether this candidate is the model the session is already on.
    pub is_current: bool,
}

/// What a candidate can accept, which the request may rule out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Capabilities {
    pub vision: bool,
    pub tools: bool,
    pub thinking: bool,
}

/// One candidate with what the request can rule out.
#[derive(Clone, Debug, PartialEq)]
pub struct Evaluated {
    pub candidate: Candidate,
    pub capabilities: Capabilities,
}

/// What the request being placed needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RequestNeeds {
    pub has_image: bool,
    pub has_tools: bool,
    pub thinking: bool,
    /// The size of the context the request re-sends, in tokens.
    pub context_tokens: f64,
}

/// The selection modes a virtual model can choose its member by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Ordered,
    MostAllowance,
    SoonestReset,
    Spread,
    Adaptive,
    LowestLatency,
    HighestSuccess,
    Cheapest,
}

impl Mode {
    /// The mode a name spells, or nothing.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "ordered" => Self::Ordered,
            "most-allowance" => Self::MostAllowance,
            "soonest-reset" => Self::SoonestReset,
            "spread" => Self::Spread,
            "adaptive" => Self::Adaptive,
            "lowest-latency" => Self::LowestLatency,
            "highest-success" => Self::HighestSuccess,
            "cheapest" => Self::Cheapest,
            _ => return None,
        })
    }
}

/// A mode's decision: the member chosen, and the reasons it picked what it did.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub reference: Option<String>,
    pub reasons: Vec<String>,
}

/// Below this observed success rate, `adaptive` treats a candidate as unhealthy and rules it out while others stand.
const ADAPTIVE_HEALTH_FLOOR: f64 = 0.5;

/// The largest context window of the models served here, in tokens.
const FULL_CONTEXT_TOKENS: f64 = 1_000_000.0;

/// Compares two numbers that may be absent: an absent value always loses, whichever way the better one lies.
fn compare_maybe(left: Option<f64>, right: Option<f64>, prefer_high: bool) -> f64 {
    match (left, right) {
        (None, None) => 0.0,
        (None, Some(_)) => 1.0,
        (Some(_), None) => -1.0,
        (Some(left), Some(right)) => {
            if prefer_high {
                right - left
            } else {
                left - right
            }
        }
    }
}

/// Orders by UTF-16 code units, as JavaScript's `<` on strings does.
fn compare_text(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn sign(difference: f64) -> Ordering {
    if difference < 0.0 {
        Ordering::Less
    } else if difference > 0.0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// Orders candidates by the comparator, with the member list's order and then the ref breaking ties.
fn by<'a>(
    comparator: &dyn Fn(&Candidate, &Candidate) -> f64,
    candidates: &[&'a Candidate],
) -> Vec<&'a Candidate> {
    let mut sorted = candidates.to_vec();
    sorted.sort_by(|left, right| {
        sign(comparator(left, right))
            .then_with(|| sign(left.order - right.order))
            .then_with(|| compare_text(&left.reference, &right.reference))
    });
    sorted
}

fn availability(candidate: &Candidate) -> &'static str {
    if candidate.available {
        ""
    } else {
        "quota spent"
    }
}

fn by_order(left: &Candidate, right: &Candidate) -> f64 {
    left.order - right.order
}

fn select_ordered(candidates: &[&Candidate]) -> Selection {
    let reasons: Vec<String> = candidates
        .iter()
        .map(|candidate| format!("{}{}", candidate.reference, availability(candidate)))
        .collect();
    let unspent: Vec<&Candidate> = candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.available)
        .collect();
    let with = |line: String| {
        let mut all = reasons.clone();
        all.push(line);
        all
    };
    if let Some(current) = unspent.iter().find(|candidate| candidate.is_current) {
        return Selection {
            reference: Some(current.reference.clone()),
            reasons: with(format!(
                "{} is the model this session is already on and still has quota",
                current.reference
            )),
        };
    }
    if let Some(first) = by(&by_order, candidates)
        .first()
        .filter(|first| first.available)
    {
        return Selection {
            reference: Some(first.reference.clone()),
            reasons: with(format!(
                "{} is the first member with quota",
                first.reference
            )),
        };
    }
    let by_pressure = by(
        &|left, right| compare_maybe(left.pressure, right.pressure, true),
        &unspent,
    );
    if let Some(top) = by_pressure.first() {
        return Selection {
            reference: Some(top.reference.clone()),
            reasons: with(format!(
                "{} carries the most allowance its reset would waste",
                top.reference
            )),
        };
    }
    let by_reset = by(
        &|left, right| compare_maybe(left.hours_to_reset, right.hours_to_reset, false),
        candidates,
    );
    Selection {
        reference: by_reset
            .first()
            .map(|candidate| candidate.reference.clone()),
        reasons: with(
            "every member is spent; serving from the one whose window lifts soonest".to_owned(),
        ),
    }
}

fn select_ranked(
    candidates: &[&Candidate],
    comparator: &dyn Fn(&Candidate, &Candidate) -> f64,
    what: &str,
    why: &str,
) -> Selection {
    let ordered = select_ordered(candidates);
    let available: Vec<&Candidate> = candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.available)
        .collect();
    if available.is_empty() {
        return ordered;
    }
    let ranked = by(comparator, &available);
    let Some(best) = ranked.first().copied() else {
        return ordered;
    };
    // A current member that ties the best is kept over it: the same choice, without re-sending the conversation.
    let current = available
        .iter()
        .find(|candidate| candidate.is_current)
        .copied();
    let chosen = match current {
        Some(current) if comparator(current, best) == 0.0 || best.is_current => current,
        _ => best,
    };
    let mut reasons = ordered.reasons;
    if chosen.is_current || current.is_none() {
        reasons.push(format!("{} {what}", chosen.reference));
        return Selection {
            reference: Some(chosen.reference.clone()),
            reasons,
        };
    }
    reasons.push(format!(
        "{} {what}; the switch from the current member is worth re-sending the conversation because {why}",
        best.reference
    ));
    Selection {
        reference: Some(best.reference.clone()),
        reasons,
    }
}

/// Chooses one member by `mode`. Every mode skips spent candidates and falls back to `ordered`'s spent-handling when none is available; `spread` needs the caller's rotation count.
pub fn select_member(
    mode: Mode,
    candidates: &[Evaluated],
    rotation: Option<f64>,
    needs: Option<RequestNeeds>,
) -> Selection {
    let plain: Vec<&Candidate> = candidates.iter().map(|entry| &entry.candidate).collect();
    match mode {
        Mode::Ordered => select_ordered(&plain),
        Mode::MostAllowance => select_ranked(
            &plain,
            &|left, right| compare_maybe(left.remaining_allowance, right.remaining_allowance, true),
            "holds the most remaining allowance",
            "its allowance is the largest",
        ),
        Mode::SoonestReset => select_ranked(
            &plain,
            &|left, right| compare_maybe(left.hours_to_reset, right.hours_to_reset, false),
            "resets soonest, so its allowance is the most use-it-or-lose-it",
            "its reset is the soonest",
        ),
        Mode::LowestLatency => select_ranked(
            &plain,
            &|left, right| compare_maybe(left.latency_ms, right.latency_ms, false),
            "has answered fastest of late",
            "its latency is the lowest observed",
        ),
        Mode::HighestSuccess => select_ranked(
            &plain,
            &|left, right| compare_maybe(left.success_rate, right.success_rate, true),
            "has succeeded most reliably of late",
            "its success rate is the highest observed",
        ),
        Mode::Cheapest => select_ranked(
            &plain,
            &|left, right| compare_maybe(left.price_per_m_tok, right.price_per_m_tok, false),
            "is the cheapest for the tokens this session sends",
            "its blended price is the lowest",
        ),
        Mode::Spread => {
            let ordered = select_ordered(&plain);
            let available: Vec<&Candidate> = plain
                .iter()
                .copied()
                .filter(|candidate| candidate.available)
                .collect();
            if available.is_empty() {
                return ordered;
            }
            let rotation = rotation.unwrap_or(0.0);
            let listed = by(&by_order, &available);
            let count = listed.len() as f64;
            let at = rotation % count;
            // `listed[rotation % length]` in JavaScript: a fractional or negative rotation names no member.
            let chosen = (at >= 0.0 && at.fract() == 0.0)
                .then(|| listed.get(at as usize))
                .flatten();
            match chosen {
                None => ordered,
                Some(chosen) => {
                    let mut reasons = ordered.reasons;
                    reasons.push(format!(
                        "{} is turn {} of the spread across the members with quota",
                        chosen.reference,
                        crate::numbers::js_number_string(at + 1.0)
                    ));
                    Selection {
                        reference: Some(chosen.reference.clone()),
                        reasons,
                    }
                }
            }
        }
        Mode::Adaptive => select_adaptive(candidates, needs),
    }
}

/// The reason the request or the signals rule `entry` out, if one does.
fn ruled_out(entry: &Evaluated, needs: Option<RequestNeeds>) -> Option<String> {
    let Evaluated {
        candidate,
        capabilities,
    } = entry;
    let reference = &candidate.reference;
    if needs.is_some_and(|needs| needs.has_image) && !capabilities.vision {
        return Some(format!("{reference} does not accept images"));
    }
    if needs.is_some_and(|needs| needs.has_tools) && !capabilities.tools {
        return Some(format!("{reference} does not accept tools"));
    }
    if needs.is_some_and(|needs| needs.thinking) && !capabilities.thinking {
        return Some(format!("{reference} does not think"));
    }
    if candidate.available && !candidate.feasible {
        return Some(format!(
            "{reference} would run dry before its window resets"
        ));
    }
    if candidate
        .success_rate
        .is_some_and(|rate| rate < ADAPTIVE_HEALTH_FLOOR)
    {
        return Some(format!("{reference} has been failing"));
    }
    None
}

fn select_adaptive(candidates: &[Evaluated], needs: Option<RequestNeeds>) -> Selection {
    let plain: Vec<&Candidate> = candidates.iter().map(|entry| &entry.candidate).collect();
    let mut reasons: Vec<String> = candidates
        .iter()
        .filter_map(|entry| ruled_out(entry, needs))
        .collect();
    // What stands is what is available and not ruled out; the one exception is an unavailable candidate, which `ruled_out` does not name but which never stands.
    let standing: Vec<&Evaluated> = candidates
        .iter()
        .filter(|entry| entry.candidate.available && ruled_out(entry, needs).is_none())
        .collect();
    if standing.is_empty() {
        let fallback = select_ordered(&plain);
        reasons.push("nothing stands: serving by order".to_owned());
        return Selection {
            reference: fallback.reference,
            reasons,
        };
    }
    let current = standing.iter().find(|entry| entry.candidate.is_current);
    let standing_plain: Vec<&Candidate> = standing.iter().map(|entry| &entry.candidate).collect();
    let ranked = by(
        &|left, right| {
            let first = compare_maybe(left.pressure, right.pressure, true);
            if first != 0.0 {
                return first;
            }
            let second = compare_maybe(left.hours_to_reset, right.hours_to_reset, false);
            if second != 0.0 {
                return second;
            }
            compare_maybe(left.success_rate, right.success_rate, true)
        },
        &standing_plain,
    );
    let best = ranked.first().copied();
    if let Some(current) = current {
        return stay_or_switch(&current.candidate, best, needs, reasons);
    }
    match best {
        None => Selection {
            reference: None,
            reasons,
        },
        Some(best) => {
            reasons.push(format!(
                "{} stands and carries the most allowance its reset would waste",
                best.reference
            ));
            Selection {
                reference: Some(best.reference.clone()),
                reasons,
            }
        }
    }
}

fn stay(current: &Candidate, mut reasons: Vec<String>, why: &str) -> Selection {
    reasons.push(format!(
        "{} stands and is the model this session is already on{why}",
        current.reference
    ));
    Selection {
        reference: Some(current.reference.clone()),
        reasons,
    }
}

fn stay_or_switch(
    current: &Candidate,
    best: Option<&Candidate>,
    needs: Option<RequestNeeds>,
    mut reasons: Vec<String>,
) -> Selection {
    let Some(best) = best.filter(|best| best.reference != current.reference) else {
        return stay(current, reasons, ", so the conversation is not re-sent");
    };
    let (Some(needs), Some(best_pressure), Some(current_pressure)) =
        (needs, best.pressure, current.pressure)
    else {
        return stay(
            current,
            reasons,
            ", and nothing says a move would pay for re-sending the conversation",
        );
    };
    if current_pressure <= 0.0 {
        return stay(
            current,
            reasons,
            ", and nothing says a move would pay for re-sending the conversation",
        );
    }
    let gain = best_pressure / current_pressure - 1.0;
    let cost = needs.context_tokens / FULL_CONTEXT_TOKENS;
    if gain > cost {
        reasons.push(format!(
            "{} carries {} more of the allowance its reset would waste, more than the {} of a full context that re-sending the conversation costs",
            best.reference,
            to_fixed(gain, 2),
            to_fixed(cost, 2)
        ));
        return Selection {
            reference: Some(best.reference.clone()),
            reasons,
        };
    }
    let why = format!(
        ", and {}'s gain of {} does not beat the {} of a full context that re-sending the conversation costs",
        best.reference,
        to_fixed(gain, 2),
        to_fixed(cost, 2)
    );
    stay(current, reasons, &why)
}

/// One quota window's facts: what is left of it and the hours until it resets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowFacts {
    pub remaining: f64,
    pub hours_until_reset: f64,
}

/// What recent requests to a target observed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Observation {
    pub latency_ms: Option<f64>,
    pub success_rate: Option<f64>,
    /// Input, output and cache-read tokens served.
    pub token_mix: Option<(f64, f64, f64)>,
}

/// One member's signals as the door holds them: the quota windows by name, what its recent requests observed, and its configured prices (input, output).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CandidateFacts {
    /// Windows by name, in any order: `fiveHour`, `sevenDay`, `extraUsage`.
    pub quota: Vec<(String, WindowFacts)>,
    pub observation: Option<Observation>,
    pub price: Option<(f64, f64)>,
}

/// The least share of a window's period that must have elapsed before its pace is projected forward.
const MIN_PROJECTION_ELAPSED_SHARE: f64 = 0.1;

/// The period a named window runs over, in hours.
fn window_period_hours(name: &str) -> Option<f64> {
    match name {
        "fiveHour" => Some(5.0),
        "sevenDay" | "extraUsage" => Some(168.0),
        _ => None,
    }
}

/// Blends a target's input and output prices into the per-million-token figure the `cheapest` mode ranks by, weighted by the observed token mix.
pub fn blended_price_per_m_tok(prices: (f64, f64), mix: (f64, f64, f64)) -> Option<f64> {
    let total = mix.0 + mix.1 + mix.2;
    (total != 0.0).then(|| (prices.0 * mix.0 + prices.1 * mix.1) / total)
}

/// Builds one candidate from its member ref, its position, its signals and whether it is what the session already uses.
pub fn candidate_of(
    reference: &str,
    order: f64,
    facts: &CandidateFacts,
    is_current: bool,
) -> Candidate {
    let present = &facts.quota;
    let available = present.iter().all(|(_, window)| window.remaining > 0.0);
    let fold = |pick: &dyn Fn(&WindowFacts) -> f64| {
        present
            .iter()
            .map(|(_, window)| pick(window))
            .reduce(f64::min)
    };
    let remaining_allowance = fold(&|window| window.remaining);
    let hours_to_reset = fold(&|window| window.hours_until_reset);
    let pressure = (!present.is_empty()).then(|| {
        present
            .iter()
            .map(|(name, window)| {
                let period = window_period_hours(name).unwrap_or(f64::NAN);
                if period > 0.0 && window.hours_until_reset > 0.0 {
                    window.remaining / (window.hours_until_reset / period)
                } else {
                    f64::NAN
                }
            })
            // `Math.max` is NaN as soon as one is.
            .fold(f64::NEG_INFINITY, |most, next| {
                if most.is_nan() || next.is_nan() {
                    f64::NAN
                } else {
                    most.max(next)
                }
            })
    });
    let runs_dry = present.iter().any(|(name, window)| {
        let period = window_period_hours(name).unwrap_or(f64::NAN);
        let elapsed = period - window.hours_until_reset;
        if elapsed.is_nan()
            || elapsed < period * MIN_PROJECTION_ELAPSED_SHARE
            || window.hours_until_reset <= 0.0
        {
            return false;
        }
        let pace = (1.0 - window.remaining) / elapsed;
        pace > 0.0 && window.remaining / pace < window.hours_until_reset
    });
    let observation = facts.observation;
    Candidate {
        reference: reference.to_owned(),
        order,
        available,
        remaining_allowance,
        hours_to_reset,
        pressure: pressure.filter(|pressure| !pressure.is_nan()),
        feasible: available && !runs_dry,
        latency_ms: observation.and_then(|seen| seen.latency_ms),
        success_rate: observation.and_then(|seen| seen.success_rate),
        price_per_m_tok: match (facts.price, observation.and_then(|seen| seen.token_mix)) {
            (Some(price), Some(mix)) => blended_price_per_m_tok(price, mix),
            _ => None,
        },
        is_current,
    }
}

/// One finished record as an observation reads it: whether it completed, its latency and the tokens it carried (input, output, cache read).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ObservedRecord {
    pub completed: bool,
    pub latency_ms: f64,
    pub tokens: Option<(f64, f64, f64)>,
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        Some((sorted[middle] + sorted[middle - 1]) / 2.0)
    } else {
        Some(sorted[middle])
    }
}

/// The observation a target's recent records give: its median latency, its success rate and the tokens it has served.
pub fn observation_of(records: &[ObservedRecord]) -> Observation {
    let latencies: Vec<f64> = records
        .iter()
        .filter(|record| record.completed)
        .map(|record| record.latency_ms)
        .collect();
    let (input, output, cache_read) = records
        .iter()
        .filter_map(|record| record.tokens)
        .fold((0.0, 0.0, 0.0), |sum, tokens| {
            (sum.0 + tokens.0, sum.1 + tokens.1, sum.2 + tokens.2)
        });
    Observation {
        latency_ms: median(&latencies),
        success_rate: (!records.is_empty()).then(|| latencies.len() as f64 / records.len() as f64),
        token_mix: (input + output + cache_read != 0.0).then_some((input, output, cache_read)),
    }
}

/// How many recent records a target's observation is taken from: enough to be stable, few enough that one bad minute ages out.
pub const OBSERVATION_WINDOW: usize = 20;

/// What has been seen of each target (`provider/model`): the last [`OBSERVATION_WINDOW`] finished records of each.
#[derive(Clone, Debug, Default)]
pub struct TargetObservations(BTreeMap<String, VecDeque<ObservedRecord>>);

impl TargetObservations {
    /// Folds in one finished record. One that names no model says nothing about a target and changes nothing.
    pub fn observe(&mut self, record: &UsageRecord) {
        let Some(model) = record.model.as_deref() else {
            return;
        };
        let seen = self
            .0
            .entry(format!("{}/{model}", record.provider))
            .or_default();
        if seen.len() == OBSERVATION_WINDOW {
            seen.pop_front();
        }
        seen.push_back(ObservedRecord {
            completed: record.outcome == RequestOutcome::Completed,
            latency_ms: record.latency_ms as f64,
            tokens: record.usage.as_ref().map(|usage| {
                (
                    usage.input_tokens.unwrap_or(0) as f64,
                    usage.output_tokens.unwrap_or(0) as f64,
                    usage.cache_read_input_tokens.unwrap_or(0) as f64,
                )
            }),
        });
    }

    /// The observation `target` has earned, or none when nothing of it has been seen.
    #[must_use]
    pub fn observation(&self, target: &str) -> Option<Observation> {
        let seen: Vec<ObservedRecord> = self.0.get(target)?.iter().copied().collect();
        Some(observation_of(&seen))
    }
}

impl Selection {
    /// The selection as JSON: a member left undefined is absent.
    pub fn to_json(&self) -> Value {
        let mut members = Map::new();
        if let Some(reference) = &self.reference {
            members.insert("ref".to_owned(), Value::String(reference.clone()));
        }
        members.insert(
            "reasons".to_owned(),
            Value::Array(self.reasons.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(members)
    }
}

impl Candidate {
    /// The candidate as JSON: an absent signal is absent.
    pub fn to_json(&self) -> Value {
        let mut members = Map::new();
        members.insert("ref".to_owned(), Value::String(self.reference.clone()));
        members.insert("order".to_owned(), json_number(self.order));
        members.insert("available".to_owned(), Value::Bool(self.available));
        for (name, value) in [
            ("remainingAllowance", self.remaining_allowance),
            ("hoursToReset", self.hours_to_reset),
            ("pressure", self.pressure),
        ] {
            if let Some(value) = value {
                members.insert(name.to_owned(), json_number(value));
            }
        }
        members.insert("feasible".to_owned(), Value::Bool(self.feasible));
        for (name, value) in [
            ("latencyMs", self.latency_ms),
            ("successRate", self.success_rate),
            ("pricePerMTok", self.price_per_m_tok),
        ] {
            if let Some(value) = value {
                members.insert(name.to_owned(), json_number(value));
            }
        }
        members.insert("isCurrent".to_owned(), Value::Bool(self.is_current));
        Value::Object(members)
    }
}

impl Observation {
    /// The observation as JSON: an absent signal is absent.
    pub fn to_json(&self) -> Value {
        let mut members = Map::new();
        if let Some(value) = self.latency_ms {
            members.insert("latencyMs".to_owned(), json_number(value));
        }
        if let Some(value) = self.success_rate {
            members.insert("successRate".to_owned(), json_number(value));
        }
        if let Some((input, output, cache_read)) = self.token_mix {
            let mut mix = Map::new();
            mix.insert("input".to_owned(), json_number(input));
            mix.insert("output".to_owned(), json_number(output));
            mix.insert("cacheRead".to_owned(), json_number(cache_read));
            members.insert("tokenMix".to_owned(), Value::Object(mix));
        }
        Value::Object(members)
    }
}
