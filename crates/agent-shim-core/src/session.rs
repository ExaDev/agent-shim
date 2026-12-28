//! What a session's transcript says about the session, folded one record at a time in file order.

use serde_json::{Map, Value, json};

use crate::json_read::{count, flag, number, optional, required, strict, text as json_text};
use crate::record::{content_blocks, record_time_ms, text};
use crate::sanitise::visible_display_text;

const FIVE_MINUTES: f64 = 300.0;
const ONE_HOUR: f64 = 3600.0;
const LOCAL_ONLY_USER_TEXT_PREFIXES: [&str; 4] = [
    "<command-name>",
    "<command-message>",
    "<local-command-",
    "[Request interrupted by user",
];

/// The prompt cache's clock while records are read in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheClock {
    pub previous_main_at_ms: Option<f64>,
    pub request_id: Option<String>,
    pub request_anchor_at_ms: Option<f64>,
    pub anchor_at_ms: Option<f64>,
    pub ttl_seconds: Option<f64>,
    pub pending_at_ms: Option<f64>,
}

/// A compaction the transcript records.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Compaction {
    pub at_ms: f64,
    pub post_tokens: Option<f64>,
}

/// The facts that are the newest value of something rather than a total.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LatestState {
    pub last_assistant_at_ms: Option<f64>,
    pub compaction: Option<Compaction>,
    pub custom_title: Option<String>,
    pub slug: Option<String>,
    pub ai_title: Option<String>,
    pub cache: CacheClock,
}

/// Everything the session facts are folded from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionState {
    pub started_at_ms: Option<f64>,
    /// True once the start of the transcript was read and held no timestamp, so a timestamp met later is not the session's start.
    pub start_unknown: bool,
    pub compactions: u32,
    pub latest: LatestState,
}

/// What the session's transcript says about its timing, as the statusline draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTiming {
    pub title: Option<String>,
    pub started_at_ms: Option<f64>,
    pub last_response_at_ms: Option<f64>,
    pub compactions: u32,
    pub last_compaction: Option<Compaction>,
    pub prompt_cache: Option<(f64, Option<f64>)>,
}

fn is_local_only(content: &str) -> bool {
    LOCAL_ONLY_USER_TEXT_PREFIXES
        .iter()
        .any(|prefix| content.starts_with(prefix))
}

/// Whether a user record opens a request rather than being a local note.
fn opens_request(record: &Value) -> bool {
    if let Some(content) = record
        .get("message")
        .and_then(|message| text(message, "content"))
    {
        return !is_local_only(content);
    }
    content_blocks(record).is_none_or(|blocks| {
        blocks
            .iter()
            .any(|block| text(block, "type") == Some("tool_result"))
            || !blocks.iter().any(|block| {
                text(block, "type") == Some("text")
                    && is_local_only(text(block, "text").unwrap_or(""))
            })
    })
}

/// The tier a request's cache writes used, from its per-tier write counters.
fn ttl_of(record: &Value) -> Option<f64> {
    let writes = record.get("message")?.get("usage")?.get("cache_creation")?;
    let written = |key: &str| writes.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    if written("ephemeral_5m_input_tokens") > 0.0 {
        Some(FIVE_MINUTES)
    } else if written("ephemeral_1h_input_tokens") > 0.0 {
        Some(ONE_HOUR)
    } else {
        None
    }
}

fn fold_prompt_cache(cache: &CacheClock, record: &Value, at_ms: Option<f64>) -> CacheClock {
    let Some(at_ms) = at_ms else {
        return cache.clone();
    };
    let mut next = cache.clone();
    let kind = text(record, "type");
    if kind == Some("assistant") {
        let request_id = text(record, "requestId");
        let starts_request = request_id.is_none() || request_id != cache.request_id.as_deref();
        let request_anchor = if starts_request {
            cache.previous_main_at_ms
        } else {
            cache.request_anchor_at_ms
        };
        next = CacheClock {
            request_id: if starts_request {
                request_id.map(str::to_owned)
            } else {
                cache.request_id.clone()
            },
            request_anchor_at_ms: request_anchor,
            anchor_at_ms: Some(
                request_anchor
                    .filter(|anchor| *anchor <= at_ms)
                    .unwrap_or(at_ms),
            ),
            ttl_seconds: ttl_of(record).or(cache.ttl_seconds),
            pending_at_ms: None,
            ..cache.clone()
        };
    }
    if kind == Some("user") && opens_request(record) {
        next.pending_at_ms = Some(at_ms);
    }
    next.previous_main_at_ms = Some(at_ms);
    next
}

fn later_compaction(held: Option<Compaction>, met: Option<Compaction>) -> Option<Compaction> {
    match (held, met) {
        (None, _) => met,
        (Some(_), Some(met)) if met.at_ms > held?.at_ms => Some(met),
        _ => held,
    }
}

fn is_compact_boundary(record: &Value) -> bool {
    text(record, "type") == Some("system") && text(record, "subtype") == Some("compact_boundary")
}

/// The latest-state facts after one more transcript record (a JSON object), read in file order.
pub fn fold_latest(state: &LatestState, record: &Value) -> LatestState {
    let at_ms = record_time_ms(record);
    let mut next = state.clone();
    let kind = text(record, "type");
    if let (Some("custom-title"), Some(title)) = (kind, text(record, "customTitle")) {
        next.custom_title = Some(title.to_owned());
    } else if let (Some("ai-title"), Some(title)) = (kind, text(record, "aiTitle")) {
        next.ai_title = Some(title.to_owned());
    } else if let Some(slug) = text(record, "slug") {
        next.slug = Some(slug.to_owned());
    }
    if let (Some("assistant"), Some(at_ms)) = (kind, at_ms) {
        next.last_assistant_at_ms = Some(at_ms);
    }
    if let (true, Some(at_ms)) = (is_compact_boundary(record), at_ms) {
        let post_tokens = record
            .get("compactMetadata")
            .and_then(|meta| meta.get("postTokens"))
            .and_then(Value::as_f64)
            .filter(|tokens| *tokens >= 0.0)
            .map(f64::trunc);
        next.compaction =
            later_compaction(state.compaction, Some(Compaction { at_ms, post_tokens }));
    }
    if record.get("isSidechain").and_then(Value::as_bool) != Some(true) {
        next.cache = fold_prompt_cache(&state.cache, record, at_ms);
    }
    next
}

/// `state` after one more transcript record, read in file order.
pub fn fold_session(state: &SessionState, record: &Value) -> SessionState {
    let at_ms = record_time_ms(record);
    SessionState {
        started_at_ms: state
            .started_at_ms
            .or(if state.start_unknown { None } else { at_ms }),
        start_unknown: state.start_unknown,
        compactions: state.compactions + u32::from(is_compact_boundary(record) && at_ms.is_some()),
        latest: fold_latest(&state.latest, record),
    }
}

fn has_request(cache: &CacheClock) -> bool {
    cache.anchor_at_ms.is_some() || cache.pending_at_ms.is_some()
}

/// The timing facts a state holds; `newer`, when given, is the latest-state facts folded from the end of the transcript alone while the cumulative ones are still being caught up, each of whose set facts replaces the state's.
pub fn session_timing(state: &SessionState, newer: Option<&LatestState>) -> SessionTiming {
    let latest = newer.map_or_else(
        || state.latest.clone(),
        |newer| LatestState {
            last_assistant_at_ms: newer
                .last_assistant_at_ms
                .or(state.latest.last_assistant_at_ms),
            compaction: state.latest.compaction,
            custom_title: newer
                .custom_title
                .clone()
                .or_else(|| state.latest.custom_title.clone()),
            slug: newer.slug.clone().or_else(|| state.latest.slug.clone()),
            ai_title: newer
                .ai_title
                .clone()
                .or_else(|| state.latest.ai_title.clone()),
            cache: if has_request(&newer.cache) {
                CacheClock {
                    ttl_seconds: newer.cache.ttl_seconds.or(state.latest.cache.ttl_seconds),
                    ..newer.cache.clone()
                }
            } else {
                state.latest.cache.clone()
            },
        },
    );
    let cache = &latest.cache;
    let anchor = match (cache.pending_at_ms, cache.anchor_at_ms) {
        (Some(pending), Some(anchor)) if pending <= anchor => Some(anchor),
        (Some(pending), _) => Some(pending),
        (None, anchor) => anchor,
    };
    let title = [&latest.custom_title, &latest.slug, &latest.ai_title]
        .into_iter()
        .flatten()
        .map(|name| visible_display_text(name))
        .find(|name| !name.is_empty());
    SessionTiming {
        title,
        started_at_ms: state.started_at_ms,
        last_response_at_ms: latest.last_assistant_at_ms,
        compactions: state.compactions,
        last_compaction: later_compaction(
            state.latest.compaction,
            newer.and_then(|newer| newer.compaction),
        ),
        prompt_cache: anchor.map(|anchor| (anchor, cache.ttl_seconds)),
    }
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value);
    }
}

impl Compaction {
    fn to_json(self) -> Value {
        let mut map = Map::new();
        map.insert("atMs".to_owned(), json!(self.at_ms));
        put(
            &mut map,
            "postTokens",
            self.post_tokens.map(|tokens| json!(tokens)),
        );
        Value::Object(map)
    }
}

impl CacheClock {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        put(
            &mut map,
            "previousMainAtMs",
            self.previous_main_at_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "requestId",
            self.request_id.as_ref().map(|id| json!(id)),
        );
        put(
            &mut map,
            "requestAnchorAtMs",
            self.request_anchor_at_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "anchorAtMs",
            self.anchor_at_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "ttlSeconds",
            self.ttl_seconds.map(|ttl| json!(ttl)),
        );
        put(
            &mut map,
            "pendingAtMs",
            self.pending_at_ms.map(|at| json!(at)),
        );
        Value::Object(map)
    }
}

impl LatestState {
    /// The state as the cache and the corpus write it.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        put(
            &mut map,
            "lastAssistantAtMs",
            self.last_assistant_at_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "compaction",
            self.compaction.map(Compaction::to_json),
        );
        put(
            &mut map,
            "customTitle",
            self.custom_title.as_ref().map(|title| json!(title)),
        );
        put(&mut map, "slug", self.slug.as_ref().map(|slug| json!(slug)));
        put(
            &mut map,
            "aiTitle",
            self.ai_title.as_ref().map(|title| json!(title)),
        );
        map.insert("cache".to_owned(), self.cache.to_json());
        Value::Object(map)
    }
}

impl SessionState {
    /// The state as the cache and the corpus write it.
    pub fn to_json(&self) -> Value {
        let mut cumulative = Map::new();
        put(
            &mut cumulative,
            "startedAtMs",
            self.started_at_ms.map(|at| json!(at)),
        );
        if self.start_unknown {
            cumulative.insert("startUnknown".to_owned(), json!(true));
        }
        cumulative.insert("compactions".to_owned(), json!(self.compactions));
        json!({ "cumulative": Value::Object(cumulative), "latest": self.latest.to_json() })
    }
}

impl SessionTiming {
    /// The facts as the corpus writes them.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        put(
            &mut map,
            "startedAtMs",
            self.started_at_ms.map(|at| json!(at)),
        );
        put(
            &mut map,
            "lastResponseAtMs",
            self.last_response_at_ms.map(|at| json!(at)),
        );
        map.insert("compactions".to_owned(), json!(self.compactions));
        put(
            &mut map,
            "lastCompaction",
            self.last_compaction.map(Compaction::to_json),
        );
        put(
            &mut map,
            "promptCache",
            self.prompt_cache.map(|(anchor, ttl)| {
                let mut cache = Map::new();
                cache.insert("anchorAtMs".to_owned(), json!(anchor));
                put(&mut cache, "ttlSeconds", ttl.map(|ttl| json!(ttl)));
                Value::Object(cache)
            }),
        );
        Value::Object(map)
    }
}

const PROMPT_CACHE_KEYS: [&str; 6] = [
    "previousMainAtMs",
    "requestId",
    "requestAnchorAtMs",
    "anchorAtMs",
    "ttlSeconds",
    "pendingAtMs",
];
const LATEST_KEYS: [&str; 6] = [
    "lastAssistantAtMs",
    "compaction",
    "customTitle",
    "slug",
    "aiTitle",
    "cache",
];

fn read_ttl(value: &Value) -> Option<f64> {
    number(value).filter(|ttl| *ttl == FIVE_MINUTES || *ttl == ONE_HOUR)
}

fn read_compaction(value: &Value) -> Option<Compaction> {
    let map = strict(value, &["atMs", "postTokens"])?;
    Some(Compaction {
        at_ms: required(map, "atMs", number)?,
        post_tokens: optional(map, "postTokens", count)?,
    })
}

fn read_cache_clock(value: &Value) -> Option<CacheClock> {
    let map = strict(value, &PROMPT_CACHE_KEYS)?;
    Some(CacheClock {
        previous_main_at_ms: optional(map, "previousMainAtMs", number)?,
        request_id: optional(map, "requestId", json_text)?,
        request_anchor_at_ms: optional(map, "requestAnchorAtMs", number)?,
        anchor_at_ms: optional(map, "anchorAtMs", number)?,
        ttl_seconds: optional(map, "ttlSeconds", read_ttl)?,
        pending_at_ms: optional(map, "pendingAtMs", number)?,
    })
}

impl LatestState {
    /// The state a cache file holds, or `None` when the value is not what `to_json` writes.
    pub fn from_json(value: &Value) -> Option<Self> {
        let map = strict(value, &LATEST_KEYS)?;
        Some(Self {
            last_assistant_at_ms: optional(map, "lastAssistantAtMs", number)?,
            compaction: optional(map, "compaction", read_compaction)?,
            custom_title: optional(map, "customTitle", json_text)?,
            slug: optional(map, "slug", json_text)?,
            ai_title: optional(map, "aiTitle", json_text)?,
            cache: read_cache_clock(map.get("cache")?)?,
        })
    }
}

impl SessionState {
    /// The state a cache file holds, or `None` when the value is not what `to_json` writes.
    pub fn from_json(value: &Value) -> Option<Self> {
        let map = strict(value, &["cumulative", "latest"])?;
        let cumulative = strict(
            map.get("cumulative")?,
            &["startedAtMs", "startUnknown", "compactions"],
        )?;
        let compactions = required(cumulative, "compactions", count)?;
        Some(Self {
            started_at_ms: optional(cumulative, "startedAtMs", number)?,
            start_unknown: flag(cumulative, "startUnknown")?,
            compactions: u32::try_from(compactions as u64).ok()?,
            latest: LatestState::from_json(map.get("latest")?)?,
        })
    }
}
