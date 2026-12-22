//! What the door knows about a session, folded into the statusline's summary: the identity, the provider the session spends, its account and its quota windows.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::iso_time::{iso_of, parse_iso_ms};
use crate::json_read::number;
use crate::sanitise::is_js_space;

const FULL_PERCENT: f64 = 100.0;
const MS_PER_SECOND: f64 = 1000.0;

const GEMINI_5H_KEYS: &[&str] = &["gemini-5h", "gemini_5h", "gemini"];
const GEMINI_WEEKLY_KEYS: &[&str] = &["gemini-weekly", "gemini_weekly"];
const ARGON_WEEKLY_KEYS: &[&str] = &["gemini-argon-wtu-weekly"];
const THIRD_PARTY_5H_KEYS: &[&str] = &["3p-5h", "claude-5h", "3p_5h", "claude_5h", "claude"];
const THIRD_PARTY_WEEKLY_KEYS: &[&str] =
    &["3p-weekly", "claude-weekly", "3p_weekly", "claude_weekly"];

/// The quota windows an Antigravity account holds, in display order, each named for the model family it limits.
const QUOTA_FAMILY_WINDOWS: &[(&str, &[&str])] = &[
    ("Gem 5h", GEMINI_5H_KEYS),
    ("Gem Wk", GEMINI_WEEKLY_KEYS),
    ("3P 5h", THIRD_PARTY_5H_KEYS),
    ("3P Wk", THIRD_PARTY_WEEKLY_KEYS),
    ("Argon Wk", ARGON_WEEKLY_KEYS),
];

/// One bucket of an Antigravity quota map: the fraction of it left and the seconds to its reset, each when the map gives one.
#[derive(Clone, Copy)]
struct Bucket {
    remaining_fraction: Option<f64>,
    reset_in_seconds: Option<f64>,
}

type BucketMap = Vec<(String, Bucket)>;

fn find_bucket(map: &BucketMap, keys: &[&str]) -> Option<Bucket> {
    keys.iter().find_map(|key| {
        map.iter()
            .find(|(name, _)| name == key)
            .map(|(_, bucket)| *bucket)
    })
}

fn select_buckets(map: &BucketMap, model: Option<&str>) -> (Option<Bucket>, Option<Bucket>) {
    let lower = model.unwrap_or("").to_lowercase();
    if lower.contains("argon") {
        return (None, find_bucket(map, ARGON_WEEKLY_KEYS));
    }
    let gemini = lower.contains("gemini");
    (
        find_bucket(
            map,
            if gemini {
                GEMINI_5H_KEYS
            } else {
                THIRD_PARTY_5H_KEYS
            },
        ),
        find_bucket(
            map,
            if gemini {
                GEMINI_WEEKLY_KEYS
            } else {
                THIRD_PARTY_WEEKLY_KEYS
            },
        ),
    )
}

/// The Antigravity CLI's `quota` map from its statusline payload; None when the payload carries none.
fn quota_map_of(payload: &Value) -> Option<BucketMap> {
    let quota = payload.get("quota")?.as_object()?;
    Some(
        quota
            .iter()
            .filter_map(|(key, bucket)| {
                let bucket = bucket.as_object()?;
                let figure = |name: &str| bucket.get(name).and_then(Value::as_f64);
                Some((
                    key.clone(),
                    Bucket {
                        remaining_fraction: figure("remaining_fraction"),
                        reset_in_seconds: figure("reset_in_seconds"),
                    },
                ))
            })
            .collect(),
    )
}

/// A bucket's use as a percentage and the instant it resets, as a window is drawn: a bucket whose reset has passed has refreshed and holds no use.
fn bucket_view(bucket: Option<Bucket>, now_ms: f64) -> (Option<f64>, Option<String>) {
    let reset_in = bucket
        .and_then(|bucket| bucket.reset_in_seconds)
        .filter(|seconds| seconds.is_finite());
    let remaining = bucket
        .and_then(|bucket| bucket.remaining_fraction)
        .filter(|fraction| fraction.is_finite());
    let expired = reset_in.is_some_and(|seconds| seconds <= 0.0);
    let used = remaining.map(|fraction| {
        if expired {
            0.0
        } else {
            (1.0 - fraction.clamp(0.0, 1.0)) * FULL_PERCENT
        }
    });
    (
        used,
        reset_in.and_then(|seconds| iso_of(now_ms + seconds * MS_PER_SECOND)),
    )
}

fn quota_families_of(map: &BucketMap, now_ms: f64) -> Vec<Value> {
    QUOTA_FAMILY_WINDOWS
        .iter()
        .filter_map(|(label, keys)| {
            let bucket = find_bucket(map, keys)?;
            let (used, reset_at) = bucket_view(Some(bucket), now_ms);
            let used = used?;
            let mut window = Map::new();
            window.insert("measures".to_owned(), json!(label));
            window.insert("utilization".to_owned(), json!(used / FULL_PERCENT));
            if let Some(reset_at) = reset_at {
                window.insert("resetsAt".to_owned(), json!(reset_at));
            }
            Some(Value::Object(window))
        })
        .collect()
}

/// The identity id this tool's launcher hands the session, inside its custom-header environment entry, or derived from the configuration directory the launch pinned.
pub fn identity_of(env: &BTreeMap<String, String>) -> Option<String> {
    if let Some(headers) = env.get("ANTHROPIC_CUSTOM_HEADERS") {
        let lowered = headers.to_ascii_lowercase();
        let marker = "x-agent-shim-identity:";
        let mut from = 0;
        while let Some(found) = lowered[from..].find(marker) {
            let start = from + found + marker.len();
            let rest = &headers[start..];
            let rest = rest.trim_start_matches(is_js_space);
            let id: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '@' | '.' | '_' | '-'))
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
            from = start;
        }
    }
    let config_dir = env.get("CLAUDE_CONFIG_DIR")?;
    let slash = config_dir.rfind('/')?;
    let name = &config_dir[slash + 1..];
    let parent = &config_dir[..slash];
    let parent_slash = parent.rfind('/')?;
    (&parent[parent_slash + 1..] == "identities" && !name.is_empty()).then(|| name.to_owned())
}

/// A window's whole percentage used, or None when it reports no figure or has already reset.
fn live_percent_of(window: Option<&Value>, now_ms: f64) -> Option<f64> {
    let window = window?;
    let utilization = window
        .get("utilization")
        .and_then(number)
        .filter(|figure| figure.is_finite())?;
    if let Some(reset) = window
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
        && reset <= now_ms
    {
        return None;
    }
    Some((utilization.clamp(0.0, 1.0) * FULL_PERCENT).round())
}

/// The binding windows of the provider whose window is furthest spent.
fn windows_of(states: &[&Value], now_ms: f64) -> [Option<Value>; 4] {
    let mut best: Option<f64> = None;
    let mut out: [Option<Value>; 4] = [None, None, None, None];
    for state in states {
        let Some(unified) = state
            .get("rateLimit")
            .and_then(|limit| limit.get("unified"))
        else {
            continue;
        };
        let five = live_percent_of(unified.get("fiveHour"), now_ms);
        let seven = live_percent_of(unified.get("sevenDay"), now_ms);
        let max = match (five, seven) {
            (Some(five), Some(seven)) => Some(five.max(seven)),
            (one, other) => one.or(other),
        };
        if let Some(max) = max
            && best.is_none_or(|bound| max > bound)
        {
            best = Some(max);
            let reset = |window: &str, used: Option<f64>| {
                used.and(unified.get(window)?.get("resetsAt").cloned())
            };
            out = [
                five.map(|used| json!(used)),
                reset("fiveHour", five),
                seven.map(|used| json!(used)),
                reset("sevenDay", seven),
            ];
        }
    }
    out
}

fn payload_window(rate_limits: &Value, key: &str) -> Option<(f64, Option<String>)> {
    let window = rate_limits.get(key)?;
    let used = window
        .get("used_percentage")
        .and_then(Value::as_f64)
        .filter(|figure| figure.is_finite())?;
    let reset = window
        .get("resets_at")
        .and_then(Value::as_f64)
        .filter(|figure| figure.is_finite())
        .and_then(|seconds| iso_of(seconds * MS_PER_SECOND));
    Some((used.clamp(0.0, FULL_PERCENT), reset))
}

/// The four window fields of a summary: five-hour use and reset, seven-day use and reset, each when it is known.
type Windows = [Option<Value>; 4];

fn windows_of_payload(payload: &Value) -> Windows {
    let limits = payload
        .get("rate_limits")
        .filter(|limits| limits.is_object());
    let window = |key: &str| limits.and_then(|limits| payload_window(limits, key));
    let (five, seven) = (window("five_hour"), window("seven_day"));
    [
        five.as_ref().map(|(used, _)| json!(used)),
        five.and_then(|(_, reset)| reset).map(Value::from),
        seven.as_ref().map(|(used, _)| json!(used)),
        seven.and_then(|(_, reset)| reset).map(Value::from),
    ]
}

fn windows_of_antigravity(payload: &Value, now_ms: f64) -> Windows {
    let Some(map) = quota_map_of(payload) else {
        return [None, None, None, None];
    };
    let model = payload
        .get("model")
        .and_then(|model| model.get("id"))
        .and_then(Value::as_str);
    let (five_hour, weekly) = select_buckets(&map, model);
    let (five_used, five_reset) = bucket_view(five_hour, now_ms);
    let (seven_used, seven_reset) = bucket_view(weekly, now_ms);
    [
        five_used.map(Value::from),
        five_reset.map(Value::from),
        seven_used.map(Value::from),
        seven_reset.map(Value::from),
    ]
}

const WINDOW_KEYS: [&str; 4] = [
    "fiveHourUsed",
    "fiveHourResetAt",
    "sevenDayUsed",
    "sevenDayResetAt",
];

fn prefix_before_slash(value: Option<&str>) -> Option<String> {
    let value = value?;
    let slash = value.find('/').filter(|at| *at > 0)?;
    let prefix = value[..slash].trim_matches(is_js_space);
    let rest = value[slash + 1..].trim_matches(is_js_space);
    (!prefix.is_empty() && !rest.is_empty()).then(|| prefix.to_owned())
}

/// The selected provider from the client's qualified model name, or from the last request's model choice or routed target.
fn routed_provider_of(
    payload: &Value,
    model_choice: Option<&Value>,
    routed_target: Option<&str>,
) -> Option<String> {
    let model = payload.get("model").filter(|model| model.is_object());
    let text = |key: &str| {
        model
            .and_then(|model| model.get(key))
            .and_then(Value::as_str)
    };
    prefix_before_slash(text("id"))
        .or_else(|| prefix_before_slash(text("display_name")))
        .or_else(|| {
            model_choice
                .and_then(|choice| choice.get("provider"))
                .and_then(Value::as_str)
                .filter(|provider| !provider.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| prefix_before_slash(routed_target))
}

/// The snapshot's provider entry for the session's launch-selected provider: the registered name, or the one the display name matches without regard to case.
fn provider_scoped_state(
    providers: &Map<String, Value>,
    name: Option<&str>,
    display_name: Option<&str>,
) -> Option<String> {
    if let Some(name) = name.filter(|name| providers.contains_key(*name)) {
        return Some(name.to_owned());
    }
    let wanted = display_name
        .filter(|display| !display.is_empty())?
        .to_lowercase();
    providers
        .keys()
        .find(|key| key.to_lowercase() == wanted)
        .cloned()
}

/// What an enrichment takes, in the JSON shape the corpus records: the client's payload, the environment and the facts read for the session.
pub struct EnrichParams<'a> {
    pub payload: &'a Value,
    pub env: &'a BTreeMap<String, String>,
    pub snapshot: Option<&'a Value>,
    pub identity_name: Option<&'a str>,
    pub identity_label: Option<&'a str>,
    pub account: Option<&'a Value>,
    pub provider_name: Option<&'a str>,
    pub now_ms: f64,
    pub headroom: Option<&'a Value>,
    pub routed_target: Option<&'a str>,
    pub model_choice: Option<&'a Value>,
    pub door_cost_usd: Option<f64>,
}

fn set(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    match value {
        Some(value) => {
            map.insert(key.to_owned(), value);
        }
        None => {
            map.shift_remove(key);
        }
    }
}

fn non_empty<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value?.get(key)?.as_str().filter(|text| !text.is_empty())
}

/// Adds what the door knows to the client's statusline payload under `agent_shim`, and returns it with the summary: the identity, the selected or routed provider, its account and its usage windows. A selected or routed provider scopes the windows to that provider alone; a session with neither takes the windows of the provider furthest spent, and the client's own windows replace each one they carry.
pub fn enrich_statusline_payload(params: &EnrichParams<'_>) -> (Value, Value) {
    let identity = identity_of(params.env);
    let payload = params.payload;
    let client_email = non_empty(Some(payload).filter(|payload| payload.is_object()), "email");
    let client_plan = client_email.and_then(|_| non_empty(Some(payload), "plan_tier"));
    let account = if client_email.is_none() {
        params.account
    } else {
        None
    };
    let routed_provider = routed_provider_of(payload, params.model_choice, params.routed_target);
    let launch_provider = params.env.get("AGENT_SHIM_PROVIDER").map(String::as_str);
    let provider_name = params.provider_name;
    let provider = match launch_provider {
        None | Some("") => routed_provider.clone(),
        Some(launch) => match &routed_provider {
            Some(routed)
                if routed.to_lowercase() != provider_name.unwrap_or(launch).to_lowercase() =>
            {
                Some(routed.clone())
            }
            _ => Some(launch.to_owned()),
        },
    };
    let account_text = |key: &str| {
        account
            .and_then(|account| account.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut summary = Map::new();
    set(
        &mut summary,
        "identity",
        params
            .identity_name
            .map(str::to_owned)
            .or(identity)
            .map(Value::from),
    );
    set(
        &mut summary,
        "identityLabel",
        params.identity_label.map(Value::from),
    );
    set(&mut summary, "provider", provider.clone().map(Value::from));
    set(
        &mut summary,
        "loginAccountEmail",
        client_email
            .map(str::to_owned)
            .or_else(|| account_text("emailAddress"))
            .map(Value::from),
    );
    set(&mut summary, "loginPlan", client_plan.map(Value::from));
    set(
        &mut summary,
        "loginRateLimitTier",
        account_text("userRateLimitTier")
            .or_else(|| account_text("organizationRateLimitTier"))
            .map(Value::from),
    );
    set(
        &mut summary,
        "loginOrganizationName",
        account_text("organizationName").map(Value::from),
    );
    set(
        &mut summary,
        "loginOrganizationType",
        account_text("organizationType").map(Value::from),
    );
    set(
        &mut summary,
        "loginSeatTier",
        account_text("seatTier")
            .filter(|tier| tier != "none")
            .map(Value::from),
    );
    summary.insert("providerQuotaWindows".to_owned(), json!([]));
    summary.insert("quotaFamilies".to_owned(), json!([]));
    set(&mut summary, "headroom", params.headroom.cloned());
    set(
        &mut summary,
        "routedTarget",
        params.routed_target.map(Value::from),
    );
    set(&mut summary, "modelChoice", params.model_choice.cloned());
    set(
        &mut summary,
        "doorCostUsd",
        params.door_cost_usd.map(Value::from),
    );
    let mut scoped_name: Option<String> = None;
    if let Some(snapshot) = params.snapshot {
        let empty = Map::new();
        let providers = snapshot
            .get("providers")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        scoped_name = match &routed_provider {
            None => provider_scoped_state(providers, provider_name, launch_provider),
            Some(routed) => provider_scoped_state(providers, Some(routed), Some(routed)),
        };
        let scoped_state = scoped_name.as_ref().and_then(|name| providers.get(name));
        let states: Vec<&Value> =
            if provider.is_none() && routed_provider.is_none() && scoped_state.is_none() {
                providers.values().collect()
            } else {
                scoped_state.into_iter().collect()
            };
        let first = |pick: &dyn Fn(&Value) -> Option<&Value>| {
            states.iter().find_map(|state| {
                pick(state)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
        };
        let email = first(&|state| state.get("quota")?.get("account")?.get("email"));
        let sub = first(&|state| state.get("quota")?.get("account")?.get("accountId"));
        let plan = first(&|state| state.get("quota")?.get("level"));
        let mut windows: Vec<&Value> = scoped_state
            .and_then(|state| state.get("quota")?.get("windows")?.as_array())
            .map(|list| list.iter().collect())
            .unwrap_or_default();
        windows.sort_by(|a, b| {
            let period = |window: &Value| {
                window
                    .get("periodMs")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::INFINITY)
            };
            period(a).total_cmp(&period(b))
        });
        let views: Vec<Value> = windows
            .iter()
            .map(|window| {
                let mut view = Map::new();
                for key in ["measures", "utilization", "resetsAt", "periodMs"] {
                    if let Some(value) = window.get(key) {
                        view.insert(key.to_owned(), value.clone());
                    }
                }
                Value::Object(view)
            })
            .collect();
        let buckets: BucketMap = scoped_state
            .and_then(|state| state.get("quota")?.get("windows")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|window| {
                let utilization = window.get("utilization").and_then(Value::as_f64)?;
                let reset = window.get("resetsAt").and_then(Value::as_str).map(|at| {
                    (parse_iso_ms(at).unwrap_or(f64::NAN) - params.now_ms) / MS_PER_SECOND
                });
                Some((
                    window.get("measures")?.as_str()?.to_owned(),
                    Bucket {
                        remaining_fraction: Some(1.0 - utilization),
                        reset_in_seconds: reset,
                    },
                ))
            })
            .collect();
        set(&mut summary, "providerAccountEmail", email.map(Value::from));
        set(&mut summary, "providerAccountSub", sub.map(Value::from));
        set(&mut summary, "providerPlan", plan.map(Value::from));
        summary.insert("providerQuotaWindows".to_owned(), Value::Array(views));
        summary.insert(
            "quotaFamilies".to_owned(),
            Value::Array(quota_families_of(&buckets, params.now_ms)),
        );
        for (key, value) in WINDOW_KEYS.iter().zip(windows_of(&states, params.now_ms)) {
            set(&mut summary, key, value);
        }
    }
    if provider.is_none() && routed_provider.is_none() && scoped_name.is_none() {
        if let Some(map) = quota_map_of(payload) {
            summary.insert(
                "quotaFamilies".to_owned(),
                Value::Array(quota_families_of(&map, params.now_ms)),
            );
        }
        for own in [
            windows_of_antigravity(payload, params.now_ms),
            windows_of_payload(payload),
        ] {
            for (pair, keys) in own.chunks(2).zip(WINDOW_KEYS.chunks(2)) {
                if pair[0].is_some() {
                    set(&mut summary, keys[0], pair[0].clone());
                    set(&mut summary, keys[1], pair[1].clone());
                }
            }
        }
    }
    let summary = Value::Object(summary);
    let Some(original) = payload.as_object() else {
        return (payload.clone(), summary);
    };
    let mut enriched = Map::new();
    enriched.insert("agent_shim".to_owned(), summary.clone());
    for (key, value) in original {
        enriched.insert(key.clone(), value.clone());
    }
    (Value::Object(enriched), summary)
}
