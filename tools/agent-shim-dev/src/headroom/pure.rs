//! The pure half of the headroom measurement: recorded conversations turned into replayable Messages requests, how much of each request's prefix a provider prompt cache could still reuse after headroom rewrote it, that priced with the published cache multipliers, and per-variant aggregation.
//!
//! Why the cache is part of the metric: headroom's own stats report tokens removed, but an input token served from the provider's prefix cache costs a small fraction of an uncached one, so compression that rewrites earlier turns can lose more than it saves. A request is priced as reused-prefix tokens at the cache-read multiplier plus everything else at the cache-write multiplier.

use std::collections::{BTreeMap, BTreeSet};

use agent_shim::headroom::settings::{
    HeadroomCcr, HeadroomMode, HeadroomRolloutChannel, HeadroomSettings,
};
use agent_shim_core::config_schema::global_config_accepted;
use agent_shim_core::numbers::{js_number_string, to_fixed};
use serde_json::{Map, Value, json};

use crate::js;

/// Anthropic's published multipliers on the base input-token price (https://platform.claude.com/docs/en/build-with-claude/prompt-caching, Pricing): a 5-minute cache write costs 1.25 times base.
pub const CACHE_WRITE_RATIO: f64 = 1.25;
/// The published cache-read multiplier for most models; callers pass the ratio they mean, and this is the documented default.
pub const CACHE_READ_RATIO_DEFAULT: f64 = 0.1;
/// The published cache-read multiplier for Opus 5.5, the model most traffic on the measured machine used.
pub const CACHE_READ_RATIO_OPUS: f64 = 0.05;

/// Characters per token used only to size the placeholder system prompt and tool block, never to score anything: scoring uses the token counts headroom reports for each request.
const CHARS_PER_TOKEN_ESTIMATE: usize = 4;
/// What a replayed tool result carries when everything but text is stripped from it and nothing was left, so the call stays answered.
const OMITTED_TOOL_RESULT: &str = "(tool output omitted from the replay)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// The fields of one transcript line this reads; every other field is ignored.
#[derive(Debug)]
pub struct Entry {
    kind: String,
    uuid: Option<String>,
    parent: Option<String>,
    sidechain: bool,
    message: Option<(Role, Vec<Value>)>,
}

/// One conversation message as a Messages request carries it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: Vec<Value>,
}

impl ChatMessage {
    pub fn to_json(&self) -> Value {
        json!({"role": self.role.as_str(), "content": self.content})
    }
}

/// `None` when a field this reads is present with another type than the transcript writes.
fn entry(raw: &Value) -> Option<Entry> {
    let object = raw.as_object()?;
    let text = |name: &str| match object.get(name) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    };
    let message = match object.get("message") {
        None => None,
        Some(message) => {
            let role = match message.get("role")?.as_str()? {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => return None,
            };
            let content = match message.get("content")? {
                Value::String(text) if text.is_empty() => Vec::new(),
                Value::String(text) => vec![json!({"type": "text", "text": text})],
                Value::Array(blocks) if blocks.iter().all(Value::is_object) => blocks.clone(),
                _ => return None,
            };
            Some((role, content))
        }
    };
    let parent = match object.get("parentUuid") {
        Some(Value::Null) => None,
        _ => text("parentUuid")?,
    };
    let sidechain = match object.get("isSidechain") {
        None => false,
        Some(value) => value.as_bool()?,
    };
    Some(Entry {
        kind: text("type")??,
        uuid: text("uuid")?,
        parent,
        sidechain,
        message,
    })
}

/// Parses transcript lines, skipping any that are not valid JSON or do not match the fields read here: a transcript is append-only and may end in a partial line.
pub fn parse_transcript<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<Entry> {
    lines
        .into_iter()
        .filter_map(|line| entry(&serde_json::from_str(line).ok()?))
        .collect()
}

fn is_conversation(entry: &Entry) -> bool {
    entry.message.is_some()
        && !entry.sidechain
        && matches!(entry.kind.as_str(), "user" | "assistant")
}

/// The main conversation: from the last non-sidechain user or assistant entry, follow `parentUuid` back to the root and return the chain oldest first. Walking parents (rather than taking file order) drops abandoned branches and sidechains, which never reach the model as part of this conversation.
pub fn main_chain(entries: &[Entry]) -> Vec<&Entry> {
    let by_uuid: BTreeMap<&str, &Entry> = entries
        .iter()
        .filter_map(|entry| Some((entry.uuid.as_deref()?, entry)))
        .collect();
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cursor = entries.iter().rev().find(|entry| is_conversation(entry));
    while let Some(entry) = cursor {
        if entry.uuid.as_deref().is_some_and(|uuid| !seen.insert(uuid)) {
            break;
        }
        if is_conversation(entry) {
            chain.push(entry);
        }
        cursor = entry
            .parent
            .as_deref()
            .and_then(|parent| by_uuid.get(parent).copied());
    }
    chain.reverse();
    chain
}

fn kind_of(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// A tool result as the replay sends it: a string stays as it is, and a list keeps only its text items. `tool_reference` items name deferred tools that the placeholder tool block cannot define, which headroom would "repair" in a way a live request never triggers, and images are large base64 that no transform measured here touches.
pub fn replayable_tool_result(block: &Value) -> Value {
    let mut block = block.clone();
    if let Some(Value::Array(items)) = block.get("content") {
        let texts: Vec<Value> = items
            .iter()
            .filter(|item| kind_of(item) == Some("text"))
            .cloned()
            .collect();
        block["content"] = if texts.is_empty() {
            Value::from(OMITTED_TOOL_RESULT)
        } else {
            Value::Array(texts)
        };
    }
    block
}

/// The blocks a replayed request keeps. Thinking blocks carry signatures bound to the original request, and images are large base64 that no transform here touches, so both are dropped.
fn kept(content: &[Value]) -> Vec<Value> {
    content
        .iter()
        .filter(|block| matches!(kind_of(block), Some("text" | "tool_use" | "tool_result")))
        .map(|block| {
            if kind_of(block) == Some("tool_result") {
                replayable_tool_result(block)
            } else {
                block.clone()
            }
        })
        .collect()
}

/// Turns the main chain into alternating Messages-API messages. Claude Code writes one transcript line per content block of an assistant message and one per tool result, so consecutive same-role lines are merged into one message (the API needs every result of a parallel tool call in the single following user message). A tool result whose call is not in the previous assistant message is dropped, as is any message left empty by the block filter.
pub fn to_messages(chain: &[&Entry]) -> Vec<ChatMessage> {
    let mut merged: Vec<ChatMessage> = Vec::new();
    for (role, content) in chain.iter().filter_map(|entry| entry.message.as_ref()) {
        let blocks = kept(content);
        if blocks.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some(previous) if previous.role == *role => previous.content.extend(blocks),
            _ => merged.push(ChatMessage {
                role: *role,
                content: blocks,
            }),
        }
    }
    let mut result: Vec<ChatMessage> = Vec::new();
    for mut message in merged {
        if message.role == Role::User {
            let calls: BTreeSet<&str> = result
                .last()
                .filter(|before| before.role == Role::Assistant)
                .into_iter()
                .flat_map(|before| &before.content)
                .filter(|block| kind_of(block) == Some("tool_use"))
                .filter_map(|block| block.get("id").and_then(Value::as_str))
                .collect();
            message.content.retain(|block| {
                kind_of(block) != Some("tool_result")
                    || block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| calls.contains(id))
            });
        }
        if !message.content.is_empty() {
            result.push(message);
        }
    }
    let leading = result.iter().take_while(|m| m.role != Role::User).count();
    result.drain(..leading);
    result
}

/// The last `count` requests of a conversation (all of them for 0), oldest first. A request is made after every user-side message, and request k+1 always begins with exactly request k's messages, so replaying them in order gives headroom the same growing prefix a live session does. The window is contiguous because prefix reuse is only meaningful between consecutive requests.
pub fn build_requests(messages: &[ChatMessage], count: usize) -> Vec<&[ChatMessage]> {
    let requests: Vec<&[ChatMessage]> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::User)
        .map(|(index, _)| &messages[..=index])
        .collect();
    let skipped = if count == 0 {
        0
    } else {
        requests.len().saturating_sub(count)
    };
    requests[skipped..].to_vec()
}

/// A deterministic pseudo-random word stream (the linear congruential generator of ANSI C), so the placeholder prefix is identical on every run and carries no repetition for a compressor to exploit.
fn words(seed: u32, characters: usize) -> String {
    const VOCABULARY: [&str; 20] = [
        "session", "tool", "result", "file", "path", "project", "command", "output", "stream",
        "token", "branch", "commit", "review", "config", "schema", "daemon", "socket", "header",
        "request", "response",
    ];
    let mut state = seed;
    let mut text = String::new();
    // The joined length is the words plus one separator between each pair.
    while text.is_empty() || text.len() < characters {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(VOCABULARY[state as usize % VOCABULARY.len()]);
    }
    text
}

/// The fixed `system` and `tools` every replayed request carries, sized to stand in for Claude Code's own: they are the stable head of the prefix, which no transform here is expected to change.
pub fn placeholder_prefix(system_tokens: usize, tools_tokens: usize) -> (String, Vec<Value>) {
    let tool_count = 20;
    let per_tool = tools_tokens * CHARS_PER_TOKEN_ESTIMATE / tool_count;
    let tools = (0..tool_count)
        .zip(1..)
        .map(|(index, seed)| {
            json!({
                "name": format!("PlaceholderTool{index}"),
                "description": words(seed, per_tool),
                "input_schema": {"type": "object", "properties": {"input": {"type": "string", "description": "placeholder"}}, "required": ["input"]},
            })
        })
        .collect();
    (words(9001, system_tokens * CHARS_PER_TOKEN_ESTIMATE), tools)
}

/// Drops `cache_control` keys and orders object keys, so two renderings of the same content compare equal whatever their key order or breakpoint placement: a breakpoint moves every turn and does not change what a cache matches on.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(canonical).collect(),
        Value::Object(object) => {
            let mut keys: Vec<&String> = object
                .keys()
                .filter(|key| *key != "cache_control")
                .collect();
            keys.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), canonical(&object[key])))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// A request body split into the segments a prompt cache hashes in order: `tools`, then `system`, then each message. A change in one segment invalidates it and every later one, so comparing segment lists from the front finds exactly the reusable prefix.
pub fn segments_of(body: &Value) -> Vec<String> {
    let segment = |value: &Value| js::stringify(&canonical(value));
    let messages = body.get("messages").and_then(Value::as_array);
    [
        &body.get("tools").cloned().unwrap_or(Value::Null),
        &body.get("system").cloned().unwrap_or(Value::Null),
    ]
    .into_iter()
    .chain(messages.into_iter().flatten())
    .map(segment)
    .collect()
}

/// How much of a request a cache could reuse from the one before it: the length of the leading segments that are identical, and the request's total.
pub fn preserved_prefix(previous: Option<&[String]>, next: &[String]) -> (usize, usize) {
    let total = next.iter().map(|segment| js::length(segment)).sum();
    let preserved = previous.map_or(0, |previous| {
        next.iter()
            .zip(previous)
            .take_while(|(next, previous)| next == previous)
            .map(|(segment, _)| js::length(segment))
            .sum()
    });
    (preserved, total)
}

/// What headroom reported for one replayed request, from its `x-headroom-*` response headers, plus what the replay observed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub session: String,
    pub index: f64,
    pub status: f64,
    pub tokens_before: f64,
    pub tokens_after: f64,
    pub transforms: Vec<String>,
    /// Bytes of the segments identical to the previous request's, and the request's total bytes, as the upstream received them.
    pub preserved_bytes: f64,
    pub total_bytes: f64,
    /// The same two figures for the request as it was sent, before headroom touched it: what the unmodified conversation would have reused.
    pub baseline_preserved_bytes: f64,
    pub baseline_total_bytes: f64,
    /// Round trip through headroom and the same body sent straight to the upstream, in milliseconds.
    pub through_ms: f64,
    pub direct_ms: f64,
}

impl Record {
    pub fn to_json(&self) -> Value {
        json!({
            "session": self.session,
            "index": self.index,
            "status": self.status,
            "tokensBefore": self.tokens_before,
            "tokensAfter": self.tokens_after,
            "transforms": self.transforms,
            "preservedBytes": self.preserved_bytes,
            "totalBytes": self.total_bytes,
            "baselinePreservedBytes": self.baseline_preserved_bytes,
            "baselineTotalBytes": self.baseline_total_bytes,
            "throughMs": self.through_ms,
            "directMs": self.direct_ms,
        })
    }

    /// A record an earlier run wrote, which a resumed run reads back.
    pub fn from_json(value: &Value) -> Option<Self> {
        let number = |name: &str| value.get(name).and_then(Value::as_f64);
        Some(Self {
            session: value.get("session")?.as_str()?.to_owned(),
            index: number("index")?,
            status: number("status")?,
            tokens_before: number("tokensBefore")?,
            tokens_after: number("tokensAfter")?,
            transforms: value
                .get("transforms")?
                .as_array()?
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            preserved_bytes: number("preservedBytes")?,
            total_bytes: number("totalBytes")?,
            baseline_preserved_bytes: number("baselinePreservedBytes")?,
            baseline_total_bytes: number("baselineTotalBytes")?,
            through_ms: number("throughMs")?,
            direct_ms: number("directMs")?,
        })
    }
}

/// Splits `x-headroom-transforms` (a comma-separated list such as `router:tool_result:smart_crusher,cache_mode:prefix_frozen`) into its names.
pub fn parse_transforms(header: Option<&str>) -> Vec<String> {
    header
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The p-th percentile (0 to 100) by nearest rank of the sorted values, or 0 for none.
pub fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() - 1.0;
    // A negative rank saturates to 0 in the conversion.
    sorted
        .get((rank as usize).min(sorted.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0)
}

/// One transform's frequency: the requests it appeared in and the tokens those requests saved (a request with several transforms counts toward each).
#[derive(Debug, PartialEq)]
pub struct Transform {
    pub name: String,
    pub requests: usize,
    pub tokens_saved: f64,
}

/// One variant's results over the whole workload.
#[derive(Debug)]
pub struct Summary {
    pub name: String,
    pub requests: usize,
    pub tokens_before: f64,
    pub tokens_after: f64,
    pub tokens_removed_percent: f64,
    pub compressed_percent: f64,
    /// Token-weighted share of each request that the previous request's prefix covers.
    pub prefix_preserved_percent: f64,
    /// Cache-weighted input cost relative to the same requests sent unmodified, one figure per read multiplier given.
    pub cost_versus_baseline_percent: Vec<(&'static str, f64)>,
    pub added_latency_p50_ms: f64,
    pub added_latency_p95_ms: f64,
    pub transforms: Vec<Transform>,
}

impl Summary {
    pub fn to_json(&self) -> Value {
        let costs: Map<String, Value> = self
            .cost_versus_baseline_percent
            .iter()
            .map(|&(label, cost)| (label.to_owned(), Value::from(cost)))
            .collect();
        let transforms: Vec<Value> = self
            .transforms
            .iter()
            .map(|t| json!({"name": t.name, "requests": t.requests, "tokensSaved": t.tokens_saved}))
            .collect();
        json!({
            "name": self.name,
            "requests": self.requests,
            "tokensBefore": self.tokens_before,
            "tokensAfter": self.tokens_after,
            "tokensRemovedPercent": self.tokens_removed_percent,
            "compressedPercent": self.compressed_percent,
            "prefixPreservedPercent": self.prefix_preserved_percent,
            "costVersusBaselinePercent": costs,
            "addedLatencyP50Ms": self.added_latency_p50_ms,
            "addedLatencyP95Ms": self.added_latency_p95_ms,
            "transforms": transforms,
        })
    }
}

/// The share of a request that the previous request covers: 0 when there is nothing to compare.
fn fraction(preserved: f64, total: f64) -> f64 {
    if total == 0.0 { 0.0 } else { preserved / total }
}

/// The relative cost of one request's input under prefix caching: reused tokens at the read multiplier, everything else at the write multiplier, in units of the base input-token price.
fn weighted(tokens: f64, preserved: f64, read_ratio: f64) -> f64 {
    tokens * preserved * read_ratio + tokens * (1.0 - preserved) * CACHE_WRITE_RATIO
}

/// Aggregates one variant's per-request records against the unmodified baseline for the same requests: each request's previous request is its prefix (the conversation only grows) and its newest messages are written fresh, so the reused share is that of the original bodies.
pub fn summarise(name: &str, records: &[Record], read_ratios: &[(&'static str, f64)]) -> Summary {
    let sum = |value: &dyn Fn(&Record) -> f64| records.iter().map(value).sum::<f64>();
    let tokens_before = sum(&|r| r.tokens_before);
    let tokens_after = sum(&|r| r.tokens_after);
    let compressed = records
        .iter()
        .filter(|r| r.tokens_after < r.tokens_before)
        .count();
    let preserved = sum(&|r| r.tokens_after * fraction(r.preserved_bytes, r.total_bytes));
    let cost = read_ratios
        .iter()
        .map(|&(label, ratio)| {
            let actual = sum(&|r| {
                weighted(
                    r.tokens_after,
                    fraction(r.preserved_bytes, r.total_bytes),
                    ratio,
                )
            });
            let baseline = sum(&|r| {
                let share = fraction(r.baseline_preserved_bytes, r.baseline_total_bytes);
                weighted(r.tokens_before, share, ratio)
            });
            let change = if baseline == 0.0 {
                0.0
            } else {
                (actual / baseline - 1.0) * 100.0
            };
            (label, change)
        })
        .collect();
    let added: Vec<f64> = records.iter().map(|r| r.through_ms - r.direct_ms).collect();
    let mut transforms: Vec<Transform> = Vec::new();
    for record in records {
        let mut counted = BTreeSet::new();
        for name in record
            .transforms
            .iter()
            .filter(|name| counted.insert(name.as_str()))
        {
            let at = transforms
                .iter()
                .position(|t| &t.name == name)
                .unwrap_or_else(|| {
                    transforms.push(Transform {
                        name: name.clone(),
                        requests: 0,
                        tokens_saved: 0.0,
                    });
                    transforms.len() - 1
                });
            transforms[at].requests += 1;
            transforms[at].tokens_saved += (record.tokens_before - record.tokens_after).max(0.0);
        }
    }
    transforms.sort_by(|a, b| b.tokens_saved.total_cmp(&a.tokens_saved));
    let percent = |part: f64, whole: f64| {
        if whole == 0.0 {
            0.0
        } else {
            part / whole * 100.0
        }
    };
    Summary {
        name: name.to_owned(),
        requests: records.len(),
        tokens_before,
        tokens_after,
        tokens_removed_percent: percent(tokens_before - tokens_after, tokens_before),
        compressed_percent: percent(compressed as f64, records.len() as f64),
        prefix_preserved_percent: percent(preserved, tokens_after),
        cost_versus_baseline_percent: cost,
        added_latency_p50_ms: percentile(&added, 50.0),
        added_latency_p95_ms: percentile(&added, 95.0),
        transforms,
    }
}

/// Summaries as a markdown table: one row per variant, with the cache-weighted cost shown for every read multiplier the summaries carry.
pub fn render_table(summaries: &[Summary]) -> String {
    let mut header: Vec<String> = [
        "variant",
        "requests",
        "tokens removed",
        "requests compressed",
        "prefix preserved",
    ]
    .map(str::to_owned)
    .to_vec();
    if let Some(first) = summaries.first() {
        header.extend(
            first
                .cost_versus_baseline_percent
                .iter()
                .map(|(label, _)| format!("input cost vs unmodified ({label})")),
        );
    }
    header.push("added latency p50 / p95".to_owned());
    let dashes = vec!["---".to_owned(); header.len()];
    let rows = summaries.iter().map(|summary| {
        let mut row = vec![
            summary.name.clone(),
            summary.requests.to_string(),
            format!("{}%", to_fixed(summary.tokens_removed_percent, 2)),
            format!("{}%", to_fixed(summary.compressed_percent, 1)),
            format!("{}%", to_fixed(summary.prefix_preserved_percent, 1)),
        ];
        row.extend(
            summary
                .cost_versus_baseline_percent
                .iter()
                .map(|&(_, cost)| format!("{}%", to_fixed(cost, 2))),
        );
        row.push(format!(
            "{} ms / {} ms",
            to_fixed(summary.added_latency_p50_ms, 0),
            to_fixed(summary.added_latency_p95_ms, 0)
        ));
        row
    });
    [header, dashes]
        .into_iter()
        .chain(rows)
        .map(|row| format!("| {} |", row.join(" | ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One variant's transform frequencies as a markdown table.
pub fn render_transforms(summary: &Summary) -> String {
    let mut lines = vec![
        "| transform | requests | tokens saved by those requests |".to_owned(),
        "| --- | --- | --- |".to_owned(),
    ];
    lines.extend(summary.transforms.iter().map(|t| {
        format!(
            "| {} | {} | {} |",
            t.name,
            t.requests,
            js_number_string(t.tokens_saved)
        )
    }));
    lines.join("\n")
}

/// One transcript file considered for the workload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub file: String,
    pub project: String,
    pub bytes: u64,
}

/// Picks up to `count` transcripts, largest first but at most one per project so the workload covers different kinds of work, ignoring any too small to hold a long conversation.
pub fn pick_transcripts(
    candidates: &[Candidate],
    count: usize,
    minimum_bytes: u64,
) -> Vec<&Candidate> {
    let mut sorted: Vec<&Candidate> = candidates.iter().collect();
    sorted.sort_by_key(|candidate| std::cmp::Reverse(candidate.bytes));
    let mut projects = BTreeSet::new();
    sorted
        .into_iter()
        .filter(|c| c.bytes >= minimum_bytes && projects.insert(c.project.as_str()))
        .take(count)
        .collect()
}

/// One headroom configuration to measure.
#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    pub settings: HeadroomSettings,
}

/// A readable name for one variant, built from the settings alone so the name and the settings cannot disagree. A setting left out is headroom's default, so naming the default explicitly would run the same daemon.
pub fn variant_name(settings: &HeadroomSettings) -> String {
    let default_mode = HeadroomMode::Cache.as_str();
    let mut parts = vec![
        settings
            .mode
            .map_or(default_mode, HeadroomMode::as_str)
            .to_owned(),
    ];
    let features: Vec<&str> = [
        (settings.intercept_tool_results, "tool-result interceptors"),
        (settings.read_maturation, "read maturation"),
    ]
    .into_iter()
    .filter(|(on, _)| *on == Some(true))
    .map(|(_, label)| label)
    .collect();
    if !features.is_empty() {
        let group = features.join(" and ");
        parts.push(match settings.rollout_channel {
            Some(channel) => format!("{group} ({})", channel.as_str()),
            None => group,
        });
    }
    match settings.ccr {
        Some(HeadroomCcr::Lossless) => parts.push("lossless".to_owned()),
        Some(HeadroomCcr::None) => parts.push("no retrieval".to_owned()),
        Some(HeadroomCcr::Default) | None => {}
    }
    if let Some(ratio) = settings.target_ratio {
        parts.push(format!("target ratio {}", js_number_string(ratio)));
    }
    if parts.len() == 1 && settings.mode.is_none() {
        format!("{default_mode} (default)")
    } else {
        parts.join(", ")
    }
}

/// Whether the configuration reader accepts these settings as a `headroom` block.
fn accepted(settings: &HeadroomSettings) -> bool {
    global_config_accepted(&json!({"headroom": settings.to_json()}), &|_| true)
}

/// Every combination of mode, keep-ratio, retrieval and experimental feature the configuration reader accepts, generated rather than listed, so a combination it refuses cannot appear and a rule added to it applies here with no edit. The rollout channel is derived: the first it accepts, which is unset when no feature is on. An explicit default is the omitted case of its setting.
pub fn variant_matrix() -> Vec<Variant> {
    // The keep-ratios measured besides leaving it unset: a moderate point and an aggressive one, enough to show the direction of the trade.
    let ratios = [None, Some(0.5), Some(0.3)];
    let channels = [
        None,
        Some(HeadroomRolloutChannel::Beta),
        Some(HeadroomRolloutChannel::Canary),
        Some(HeadroomRolloutChannel::Dev),
    ];
    let mut variants = Vec::new();
    for mode in [None, Some(HeadroomMode::Token)] {
        for target_ratio in ratios {
            for ccr in [None, Some(HeadroomCcr::Lossless), Some(HeadroomCcr::None)] {
                for read_maturation in [None, Some(true)] {
                    for intercept_tool_results in [None, Some(true)] {
                        let settings = channels.iter().map(|&rollout_channel| HeadroomSettings {
                            mode,
                            target_ratio,
                            ccr,
                            rollout_channel,
                            intercept_tool_results,
                            read_maturation,
                        });
                        if let Some(settings) = settings.into_iter().find(accepted) {
                            variants.push(Variant {
                                name: variant_name(&settings),
                                settings,
                            });
                        }
                    }
                }
            }
        }
    }
    variants
}

#[cfg(test)]
mod tests {
    use agent_shim::headroom::settings::hash_settings;

    use super::*;

    fn text(value: &str) -> Value {
        json!({"type": "text", "text": value})
    }

    fn line(uuid: &str, parent: Value, role: &str, content: Value) -> String {
        json!({"type": role, "uuid": uuid, "parentUuid": parent, "message": {"role": role, "content": content}}).to_string()
    }

    fn entries(lines: &[String]) -> Vec<Entry> {
        parse_transcript(lines.iter().map(String::as_str))
    }

    fn messages(lines: &[String]) -> Vec<ChatMessage> {
        let entries = entries(lines);
        to_messages(&main_chain(&entries))
    }

    #[test]
    fn partial_and_shapeless_lines_are_skipped_and_the_main_chain_follows_parents() {
        let mut side: Value =
            serde_json::from_str(&line("4", json!("3"), "user", json!("side"))).unwrap();
        side["isSidechain"] = json!(true);
        let lines = [
            line("1", Value::Null, "user", json!("start")),
            line("2", json!("1"), "assistant", json!([text("abandoned")])),
            line("3", json!("1"), "assistant", json!([text("kept")])),
            side.to_string(),
            String::new(),
            r#"{"type":"user","uuid":"b","message":{"role":"us"#.to_owned(),
            r#"{"nope":true}"#.to_owned(),
        ];
        let entries = entries(&lines);
        assert_eq!(entries.len(), 4);
        let chain: Vec<&str> = main_chain(&entries)
            .iter()
            .filter_map(|e| e.uuid.as_deref())
            .collect();
        assert_eq!(chain, ["1", "3"]);
        let cycle = [
            line("a", json!("b"), "user", json!("x")),
            line("b", json!("a"), "assistant", json!([text("y")])),
        ];
        assert_eq!(main_chain(&self::entries(&cycle)).len(), 2);
    }

    #[test]
    fn lines_merge_by_role_and_only_answerable_replayable_blocks_stay() {
        let call = json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {}});
        let result = json!({"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "tool_reference"}]});
        let ghost = json!({"type": "tool_result", "tool_use_id": "ghost", "content": "x"});
        let built = messages(&[
            line("0", Value::Null, "assistant", json!([text("leading")])),
            line("1", json!("0"), "user", json!("run it")),
            line(
                "2",
                json!("1"),
                "assistant",
                json!([{"type": "thinking", "thinking": "..."}]),
            ),
            line("3", json!("2"), "assistant", json!([text("ok")])),
            line("4", json!("3"), "assistant", json!([call])),
            line(
                "5",
                json!("4"),
                "user",
                json!([result, ghost, text("kept")]),
            ),
        ]);
        let roles: Vec<Role> = built.iter().map(|m| m.role).collect();
        assert_eq!(roles, [Role::User, Role::Assistant, Role::User]);
        assert_eq!(built[1].content.len(), 2);
        assert_eq!(
            built[2].content,
            vec![
                json!({"type": "tool_result", "tool_use_id": "t1", "content": OMITTED_TOOL_RESULT}),
                text("kept")
            ]
        );
        let mixed = json!({"type": "tool_result", "tool_use_id": "t", "content": [{"type": "tool_reference"}, text("kept"), {"type": "image"}]});
        assert_eq!(
            replayable_tool_result(&mixed)["content"],
            json!([text("kept")])
        );
        let plain = json!({"type": "tool_result", "content": "plain"});
        assert_eq!(replayable_tool_result(&plain), plain);
    }

    #[test]
    fn a_request_follows_every_user_message_and_the_window_is_the_last_ones() {
        let turn = |role| ChatMessage {
            role,
            content: vec![text("x")],
        };
        let conversation = [
            turn(Role::User),
            turn(Role::Assistant),
            turn(Role::User),
            turn(Role::Assistant),
            turn(Role::User),
        ];
        let lengths = |count| -> Vec<usize> {
            build_requests(&conversation, count)
                .iter()
                .map(|r| r.len())
                .collect()
        };
        assert_eq!(lengths(10), [1, 3, 5]);
        assert_eq!(lengths(2), [3, 5]);
        assert_eq!(lengths(0), [1, 3, 5]);
    }

    #[test]
    fn the_placeholder_prefix_is_deterministic_and_at_least_the_size_asked_for() {
        let (system, tools) = placeholder_prefix(1000, 800);
        assert_eq!(
            (system.clone(), tools.clone()),
            placeholder_prefix(1000, 800)
        );
        assert!(system.len() >= 4000);
        assert!(js::stringify(&Value::from(tools)).len() >= 3200);
    }

    #[test]
    fn the_reusable_prefix_ends_at_the_first_rewritten_segment_whatever_the_key_order() {
        let body = |messages: Value| json!({"tools": [{"name": "t"}], "system": "sys", "messages": messages});
        let one = segments_of(&body(
            json!([{"role": "user", "content": [{"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}}]}]),
        ));
        let same = segments_of(&body(
            json!([{"content": [{"text": "a", "type": "text"}], "role": "user"}, {"role": "assistant", "content": "b"}]),
        ));
        let total: usize = one.iter().map(String::len).sum();
        assert_eq!(preserved_prefix(None, &one).0, 0);
        assert_eq!(preserved_prefix(Some(&one), &same).0, total);
        assert!(preserved_prefix(Some(&one), &same).1 > total);
        let rewritten = segments_of(&body(json!([{"role": "user", "content": "z"}])));
        assert_eq!(
            preserved_prefix(Some(&one), &rewritten).0,
            one[0].len() + one[1].len()
        );
    }

    #[test]
    fn records_are_priced_against_the_unmodified_requests_and_read_back() {
        let record = Record {
            session: "s1".to_owned(),
            status: 200.0,
            tokens_before: 1000.0,
            tokens_after: 900.0,
            transforms: parse_transforms(Some(" a , b ,a,")),
            preserved_bytes: 0.0,
            total_bytes: 100.0,
            baseline_preserved_bytes: 80.0,
            baseline_total_bytes: 100.0,
            through_ms: 14.0,
            direct_ms: 4.0,
            ..Record::default()
        };
        assert_eq!(record.transforms, ["a", "b", "a"]);
        assert_eq!(Record::from_json(&record.to_json()), Some(record.clone()));
        assert_eq!(Record::from_json(&json!({"session": "s"})), None);
        let summary = summarise(
            "v",
            std::slice::from_ref(&record),
            &[("default", CACHE_READ_RATIO_DEFAULT)],
        );
        assert_eq!(summary.tokens_removed_percent, 10.0);
        assert_eq!(summary.compressed_percent, 100.0);
        assert_eq!(summary.added_latency_p95_ms, 10.0);
        let baseline = 800.0 * 0.1 + 200.0 * 1.25;
        let expected = (900.0 * 1.25 / baseline - 1.0) * 100.0;
        assert!((summary.cost_versus_baseline_percent[0].1 - expected).abs() < 1e-9);
        assert_eq!(summary.transforms.len(), 2);
        assert_eq!(summary.transforms[0].tokens_saved, 100.0);
        assert_eq!(render_table(&[summary]).lines().count(), 3);
        assert_eq!(percentile(&[5.0, 1.0, 4.0, 2.0, 3.0], 50.0), 3.0);
        assert_eq!(percentile(&[1.0, 2.0], 100.0), 2.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
    }

    #[test]
    fn the_largest_transcript_of_each_project_is_picked() {
        let candidate = |file: &str, project: &str, bytes| Candidate {
            file: file.to_owned(),
            project: project.to_owned(),
            bytes,
        };
        let candidates = [
            candidate("a", "p", 900),
            candidate("b", "p", 800),
            candidate("c", "q", 700),
            candidate("d", "r", 600),
            candidate("e", "s", 50),
        ];
        let picked: Vec<&str> = pick_transcripts(&candidates, 3, 100)
            .iter()
            .map(|c| c.file.as_str())
            .collect();
        assert_eq!(picked, ["a", "c", "d"]);
    }

    #[test]
    fn every_variant_is_accepted_distinct_and_named_for_its_settings() {
        let variants = variant_matrix();
        assert!(variants.iter().all(|v| accepted(&v.settings)));
        let names: BTreeSet<&str> = variants.iter().map(|v| v.name.as_str()).collect();
        let daemons: BTreeSet<String> = variants
            .iter()
            .map(|v| hash_settings(&v.settings))
            .collect();
        assert_eq!(
            (names.len(), daemons.len()),
            (variants.len(), variants.len())
        );
        assert_eq!(variants[0].name, "cache (default)");
        assert_eq!(variants[1].name, "cache, tool-result interceptors (canary)");
        assert!(names.contains("token, tool-result interceptors and read maturation (dev), no retrieval, target ratio 0.3"));
        assert_eq!(variants.len(), 2 * 3 * 3 * 4);
    }
}
