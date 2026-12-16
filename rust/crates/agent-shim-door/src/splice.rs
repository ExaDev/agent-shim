//! Byte-span editing for Messages request bodies (dropping schema-less server tools,
//! rewriting `tool_reference` blocks, resolving `"model": "auto"` with unknown-model retry)
//! matching `src/frontdoor/serverToolSplice.ts`, `src/frontdoor/toolReferenceSplice.ts`, and
//! `src/frontdoor/httpRequestEdits.ts`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::HeaderMap;
use http::header::CONTENT_LENGTH;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use agent_shim_net::http_client::{full_body, segments_body};

use crate::logged_text::quoted_for_log;
use crate::request_scan::{CappedBody, abandon_body, read_capped_body, scan_request_head};
use crate::route::{
    FrontDoorRoute, ModelChoice, RoutedRequest, RoutedResponse, declared_length,
    encoded_request_message, error_body, is_encoded, is_messages_request, without_content_length,
};
use crate::top_level_json::{
    Member, array_elements, model_fields_of, skip_whitespace, top_level_model,
    walk_top_level_members,
};

const AUTO_MODEL: &str = "auto";
/// Maximum number of dropped/rewritten tool names printed in one summary log line (`16`).
pub const MAX_LOGGED_TOOLS: usize = 16;
/// Maximum response error body bytes buffered for `"auto"` unknown-model retry inspection (`64 KiB`).
pub const HELD_ANSWER_LIMIT_BYTES: usize = 64 * 1024;
/// Replacement prefix written ahead of a deferred tool name when flattening `tool_reference` items.
pub const TOOL_REFERENCE_TEXT_PREFIX: &str = "Loaded deferred tool: ";
const UNNAMED_TOOL_REFERENCE_TEXT: &str = "Loaded a deferred tool";

/// Single half-open byte span `[start, end)` to remove or replace inside a JSON body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: Option<Bytes>,
}

/// Planned server-tool removal edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRemoval {
    Unchanged,
    Ambiguous {
        key: String,
    },
    Planned {
        edits: Vec<TextEdit>,
        dropped: Vec<String>,
    },
}

/// Planned `tool_reference` flattening edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReferenceRewrite {
    Unchanged,
    Ambiguous {
        where_at: String,
    },
    Planned {
        edits: Vec<TextEdit>,
        named: Vec<String>,
    },
}

fn parse_json_span(bytes: &[u8]) -> Result<Value, String> {
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        return Ok(v);
    }
    let latin1: String = bytes.iter().map(|&b| char::from(b)).collect();
    serde_json::from_str::<Value>(&latin1).map_err(|err| err.to_string())
}

fn label_of(tool: &Value) -> String {
    if let Some(obj) = tool.as_object() {
        if let Some(Value::String(name)) = obj.get("name") {
            return name.clone();
        }
        if let Some(Value::String(kind)) = obj.get("type") {
            return kind.clone();
        }
    }
    "unnamed".to_owned()
}

fn is_server_tool(tool: &Value) -> bool {
    matches!(tool, Value::Object(map) if !map.contains_key("input_schema"))
}

/// Whether `choice` explicitly names a tool present only at removed positions (`choiceNamesRemovedTool`).
#[must_use]
pub fn choice_names_removed_tool(
    choice: &Value,
    labels: &[String],
    removed: &HashSet<usize>,
) -> bool {
    let Some(named) = choice
        .as_object()
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let mut carrying = 0usize;
    let mut carrying_removed = 0usize;
    for (idx, label) in labels.iter().enumerate() {
        if label == named {
            carrying += 1;
            if removed.contains(&idx) {
                carrying_removed += 1;
            }
        }
    }
    carrying > 0 && carrying == carrying_removed
}

fn removal_spans(
    bytes: &[u8],
    items: &[(usize, usize)],
    removed: &HashSet<usize>,
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut at = 0usize;
    while at < items.len() {
        if !removed.contains(&at) {
            at += 1;
            continue;
        }
        let mut last = at;
        while last + 1 < items.len() && removed.contains(&(last + 1)) {
            last += 1;
        }
        let first = items[at];
        let final_item = items[last];
        if let Some(&next) = items.get(last + 1) {
            spans.push((first.0, next.0));
        } else if let Some(&before) = at.checked_sub(1).and_then(|i| items.get(i)) {
            spans.push((skip_whitespace(bytes, before.1), final_item.1));
        } else {
            spans.push((first.0, final_item.1));
        }
        at = last + 1;
    }
    spans
}

/// Plans byte-span deletions removing tools lacking `input_schema` (and orphaned `tool_choice` /
/// empty `tools` members) from a body whose strict top-level members are `members`.
///
/// # Errors
///
/// Returns an error if an already strictly walked `tools` array or element fails JSON decoding.
pub fn planning_tool_removal(bytes: &[u8], members: &[Member]) -> Result<ToolRemoval, String> {
    for key in ["tools", "tool_choice"] {
        if members.iter().filter(|m| m.key == key).count() > 1 {
            return Ok(ToolRemoval::Ambiguous {
                key: key.to_owned(),
            });
        }
    }
    let Some((tools_idx, tools)) = members.iter().enumerate().find(|(_, m)| m.key == "tools")
    else {
        return Ok(ToolRemoval::Unchanged);
    };
    if bytes.get(tools.value_start) != Some(&b'[') {
        return Ok(ToolRemoval::Unchanged);
    }
    let elements = array_elements(bytes, tools.value_start, tools.value_end).ok_or_else(|| {
        "the strict walk accepted a tools array whose elements cannot be read".to_owned()
    })?;
    let mut parsed = Vec::with_capacity(elements.len());
    for &(s, e) in &elements {
        parsed.push(parse_json_span(&bytes[s..e])?);
    }
    let removed_at: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter_map(|(i, t)| is_server_tool(t).then_some(i))
        .collect();
    if removed_at.is_empty() {
        return Ok(ToolRemoval::Unchanged);
    }
    let labels: Vec<String> = parsed.iter().map(label_of).collect();
    let removed: HashSet<usize> = removed_at.iter().copied().collect();
    let dropped: Vec<String> = labels
        .iter()
        .enumerate()
        .filter(|(i, _)| removed.contains(i))
        .map(|(_, l)| l.clone())
        .collect();
    let all_gone = removed_at.len() == parsed.len();

    let choice_entry = members
        .iter()
        .enumerate()
        .find(|(_, m)| m.key == "tool_choice");
    let choice_goes = match choice_entry {
        Some((_, choice)) => {
            if all_gone {
                true
            } else {
                let val = parse_json_span(&bytes[choice.value_start..choice.value_end])?;
                choice_names_removed_tool(&val, &labels, &removed)
            }
        }
        None => false,
    };

    let mut spans = Vec::new();
    let member_spans: Vec<(usize, usize)> =
        members.iter().map(|m| (m.key_start, m.value_end)).collect();
    let mut removed_members = HashSet::new();
    if let Some((choice_idx, _)) = choice_entry
        && choice_goes
    {
        removed_members.insert(choice_idx);
    }
    if all_gone {
        removed_members.insert(tools_idx);
    } else {
        spans.extend(removal_spans(bytes, &elements, &removed));
    }
    spans.extend(removal_spans(bytes, &member_spans, &removed_members));

    Ok(ToolRemoval::Planned {
        edits: spans
            .into_iter()
            .map(|(start, end)| TextEdit {
                start,
                end,
                replacement: None,
            })
            .collect(),
        dropped,
    })
}

/// Applies disjoint `edits` as zero-copy sub-slices of `body` (`editedSegments`).
///
/// # Errors
///
/// Returns an error if any two edits overlap.
pub fn edited_segments(body: &Bytes, edits: &[TextEdit]) -> Result<Vec<Bytes>, String> {
    let mut ordered: Vec<&TextEdit> = edits.iter().collect();
    ordered.sort_by_key(|e| (e.start, e.end));
    let mut parts = Vec::with_capacity(ordered.len() * 2 + 1);
    let mut at = 0usize;
    for edit in ordered {
        if edit.start < at {
            return Err("two edits of one body overlap".to_owned());
        }
        if edit.start > at {
            parts.push(body.slice(at..edit.start));
        }
        if let Some(ref rep) = edit.replacement
            && !rep.is_empty()
        {
            parts.push(rep.clone());
        }
        at = edit.end;
    }
    if at < body.len() {
        parts.push(body.slice(at..body.len()));
    }
    Ok(parts)
}

/// Joins [`edited_segments`] into one contiguous [`Bytes`] buffer (`applyingEdits`).
///
/// # Errors
///
/// Returns an error if any two edits overlap.
pub fn applying_edits(body: &Bytes, edits: &[TextEdit]) -> Result<Bytes, String> {
    let parts = edited_segments(body, edits)?;
    let total: usize = parts.iter().map(Bytes::len).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        out.extend_from_slice(&p);
    }
    Ok(Bytes::from(out))
}

fn members_at(bytes: &[u8], start: usize, end: usize) -> Result<Vec<Member>, String> {
    let inner = walk_top_level_members(&bytes[start..end]).ok_or_else(|| {
        "the strict walk accepted an object whose members cannot be read".to_owned()
    })?;
    Ok(inner
        .into_iter()
        .map(|m| Member {
            key: m.key,
            key_start: m.key_start + start,
            value_start: m.value_start + start,
            value_end: m.value_end + start,
        })
        .collect())
}

fn repeated_key<'a>(members: &[Member], keys: &[&'a str]) -> Option<&'a str> {
    keys.iter()
        .copied()
        .find(|&k| members.iter().filter(|m| m.key == k).count() > 1)
}

fn replacement_for(bytes: &[u8], span: (usize, usize)) -> Result<(TextEdit, String), String> {
    let parsed = parse_json_span(&bytes[span.0..span.1])?;
    let name = parsed
        .as_object()
        .and_then(|o| o.get("tool_name"))
        .and_then(Value::as_str);
    let text = match name {
        Some(n) => format!("{TOOL_REFERENCE_TEXT_PREFIX}{n}"),
        None => UNNAMED_TOOL_REFERENCE_TEXT.to_owned(),
    };
    let item = json!({ "type": "text", "text": text });
    Ok((
        TextEdit {
            start: span.0,
            end: span.1,
            replacement: Some(Bytes::from(item.to_string())),
        },
        name.unwrap_or("unnamed").to_owned(),
    ))
}

type TypedSpanMembers = (Option<String>, Vec<Member>);

fn type_of(bytes: &[u8], span: (usize, usize)) -> Result<Option<TypedSpanMembers>, String> {
    if bytes.get(span.0) != Some(&b'{') {
        return Ok(None);
    }
    let members = members_at(bytes, span.0, span.1)?;
    let declared = members.iter().find(|m| m.key == "type");
    let ty = match declared {
        Some(m) if bytes.get(m.value_start) == Some(&b'"') => {
            match parse_json_span(&bytes[m.value_start..m.value_end])? {
                Value::String(s) => Some(s),
                _ => None,
            }
        }
        _ => None,
    };
    Ok(Some((ty, members)))
}

fn elements_under(
    bytes: &[u8],
    members: &[Member],
    key: &str,
) -> Result<Option<Vec<(usize, usize)>>, String> {
    let Some(m) = members.iter().find(|c| c.key == key) else {
        return Ok(None);
    };
    if bytes.get(m.value_start) != Some(&b'[') {
        return Ok(None);
    }
    let elems = array_elements(bytes, m.value_start, m.value_end).ok_or_else(|| {
        "the strict walk accepted an array whose elements cannot be read".to_owned()
    })?;
    Ok(Some(elems))
}

/// Plans text-item replacements for every `tool_reference` item inside `messages[i].content` and
/// `messages[i].content[j].content` (`tool_result`) blocks (`planningReferenceRewrite`).
///
/// # Errors
///
/// Returns an error if an already strictly walked span fails internal re-walk or JSON parse.
pub fn planning_reference_rewrite(
    bytes: &[u8],
    members: &[Member],
) -> Result<ReferenceRewrite, String> {
    if repeated_key(members, &["messages"]).is_some() {
        return Ok(ReferenceRewrite::Ambiguous {
            where_at: "the top level: \"messages\"".to_owned(),
        });
    }
    let Some(messages) = elements_under(bytes, members, "messages")? else {
        return Ok(ReferenceRewrite::Unchanged);
    };
    let mut edits = Vec::new();
    let mut named = Vec::new();
    for (msg_idx, msg) in messages.into_iter().enumerate() {
        if bytes.get(msg.0) != Some(&b'{') {
            continue;
        }
        let msg_members = members_at(bytes, msg.0, msg.1)?;
        let msg_at = format!("messages[{msg_idx}]");
        if repeated_key(&msg_members, &["content"]).is_some() {
            return Ok(ReferenceRewrite::Ambiguous {
                where_at: format!("{msg_at}: \"content\""),
            });
        }
        for (block_idx, block) in elements_under(bytes, &msg_members, "content")?
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            let Some((ty, block_members)) = type_of(bytes, block)? else {
                continue;
            };
            let block_at = format!("{msg_at} content[{block_idx}]");
            if let Some(rep) = repeated_key(&block_members, &["type"]) {
                return Ok(ReferenceRewrite::Ambiguous {
                    where_at: format!("{block_at}: \"{rep}\""),
                });
            }
            if ty.as_deref() == Some("tool_reference") {
                let (edit, label) = replacement_for(bytes, block)?;
                edits.push(edit);
                named.push(label);
                continue;
            }
            if ty.as_deref() != Some("tool_result") {
                continue;
            }
            if repeated_key(&block_members, &["content"]).is_some() {
                return Ok(ReferenceRewrite::Ambiguous {
                    where_at: format!("{block_at}: \"content\""),
                });
            }
            for (item_idx, item) in elements_under(bytes, &block_members, "content")?
                .unwrap_or_default()
                .into_iter()
                .enumerate()
            {
                let Some((inner_ty, inner_members)) = type_of(bytes, item)? else {
                    continue;
                };
                if let Some(rep) = repeated_key(&inner_members, &["type"]) {
                    return Ok(ReferenceRewrite::Ambiguous {
                        where_at: format!("{block_at} content[{item_idx}]: \"{rep}\""),
                    });
                }
                if inner_ty.as_deref() == Some("tool_reference") {
                    let (edit, label) = replacement_for(bytes, item)?;
                    edits.push(edit);
                    named.push(label);
                }
            }
        }
    }
    if edits.is_empty() {
        Ok(ReferenceRewrite::Unchanged)
    } else {
        Ok(ReferenceRewrite::Planned { edits, named })
    }
}

fn dropped_record(labels: &[String]) -> String {
    let named: Vec<String> = labels
        .iter()
        .take(MAX_LOGGED_TOOLS)
        .map(|s| quoted_for_log(s))
        .collect();
    let more = labels.len().saturating_sub(named.len());
    if more > 0 {
        format!("{} and {more} more", named.join(", "))
    } else {
        named.join(", ")
    }
}

fn error_message_of(body: &str) -> String {
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = obj
            .get("error")
            .and_then(Value::as_object)
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            return msg.to_owned();
        }
        for key in ["message", "detail"] {
            if let Some(Value::String(s)) = obj.get(key) {
                return s.clone();
            }
        }
    }
    body.to_owned()
}

fn contains_word_boundary(hay: &str, needle: &str) -> Option<usize> {
    let mut from = 0usize;
    let hb = hay.as_bytes();
    while let Some(rel) = hay[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok =
            start == 0 || !(hb[start - 1].is_ascii_alphanumeric() || hb[start - 1] == b'_');
        let after_ok = end == hb.len() || !(hb[end].is_ascii_alphanumeric() || hb[end] == b'_');
        if before_ok && after_ok {
            return Some(start);
        }
        from = start + 1;
    }
    None
}

/// Exact matcher equivalent to `MODEL_MISSING` in `src/frontdoor/httpRequestEdits.ts`:
/// `\bmodel\b[^\n]{0,120}\b(?:does not exist|not found|is not supported|is not available)\b|\b(?:unknown|no such) model\b|\bmodel not found\b`.
#[must_use]
pub fn is_unknown_model_error(body: &str) -> bool {
    let msg = error_message_of(body).to_ascii_lowercase();
    if contains_word_boundary(&msg, "unknown model").is_some()
        || contains_word_boundary(&msg, "no such model").is_some()
        || contains_word_boundary(&msg, "model not found").is_some()
    {
        return true;
    }
    let mut from = 0usize;
    while let Some(rel) = contains_word_boundary(&msg[from..], "model") {
        let after_model = from + rel + "model".len();
        let tail = &msg[after_model..];
        let same_line_limit = tail.find('\n').unwrap_or(tail.len());
        let window_chars = tail[..same_line_limit]
            .char_indices()
            .nth(120)
            .map_or(same_line_limit, |(i, ch)| i + ch.len_utf8());
        let slice = &tail[..window_chars];
        for phrase in [
            "does not exist",
            "not found",
            "is not supported",
            "is not available",
        ] {
            if contains_word_boundary(slice, phrase).is_some() {
                return true;
            }
        }
        from = after_model;
    }
    false
}

/// Resolution result for an `"auto"` model request against a provider catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServedModelResolution {
    Ok { model: String },
    Failed { status: u16, message: String },
}

/// Async lookup interface resolving which model a provider serves for `"auto"`.
pub trait ServedModels: Send + Sync {
    fn resolve(
        &self,
        refresh: bool,
    ) -> Pin<Box<dyn Future<Output = ServedModelResolution> + Send + '_>>;
}

/// Bounded insertion-ordered log suppression cache tracking `<kind>\0<provider>\0<sessionId>`.
#[derive(Debug, Default)]
pub struct DroppedLogCache {
    order: VecDeque<String>,
    seen: HashSet<String>,
}

impl DroppedLogCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Configuration & dependencies wrapping a passthrough `http` provider route with byte-span
/// body editing (`HttpRequestEditDeps`).
pub type ServedModelCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct HttpRequestEditDeps {
    pub provider: String,
    pub server_tools_drop: bool,
    pub tool_references_text: bool,
    pub served: Option<Arc<dyn ServedModels>>,
    pub dropped_logged: Arc<Mutex<DroppedLogCache>>,
    pub dropped_logged_limit: usize,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub served_model_sent: Option<ServedModelCallback>,
    pub body_limit_bytes: usize,
}

impl std::fmt::Debug for HttpRequestEditDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequestEditDeps")
            .field("provider", &self.provider)
            .field("server_tools_drop", &self.server_tools_drop)
            .field("tool_references_text", &self.tool_references_text)
            .finish_non_exhaustive()
    }
}

struct HeldAnswer {
    status: u16,
    headers: BTreeMap<String, String>,
    chunks: Vec<Bytes>,
    held_bytes: usize,
}

struct HoldingModelRefusals {
    real: Arc<dyn RoutedResponse>,
    held: AsyncMutex<Option<HeldAnswer>>,
}

impl HoldingModelRefusals {
    fn new(real: Arc<dyn RoutedResponse>) -> Arc<Self> {
        Arc::new(Self {
            real,
            held: AsyncMutex::new(None),
        })
    }

    async fn take_held_text_if_any(&self) -> Option<(bool, Option<String>)> {
        let guard = self.held.lock().await;
        let held = guard.as_ref()?;
        let mut hmap = HeaderMap::new();
        for (k, v) in &held.headers {
            if let (Ok(hn), Ok(hv)) = (
                http::header::HeaderName::from_bytes(k.as_bytes()),
                http::HeaderValue::from_str(v),
            ) {
                hmap.append(hn, hv);
            }
        }
        let encoded = is_encoded(&hmap);
        let mut total = Vec::with_capacity(held.held_bytes);
        for c in &held.chunks {
            total.extend_from_slice(c);
        }
        Some((
            true,
            (!encoded).then(|| String::from_utf8_lossy(&total).into_owned()),
        ))
    }

    async fn release(&self) {
        let held = { self.held.lock().await.take() };
        if let Some(ans) = held {
            self.real.start(ans.status, ans.headers);
            self.real.flush();
            for c in ans.chunks {
                self.real.write(c).await;
            }
            self.real.end().await;
        }
    }
}

impl RoutedResponse for HoldingModelRefusals {
    fn headers_sent(&self) -> bool {
        self.held.try_lock().map_or_else(
            |_| self.real.headers_sent(),
            |g| g.is_none() && self.real.headers_sent(),
        )
    }

    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        if let Ok(mut g) = self.held.try_lock() {
            if status == 400 || status == 404 {
                *g = Some(HeldAnswer {
                    status,
                    headers,
                    chunks: Vec::new(),
                    held_bytes: 0,
                });
                return;
            }
            *g = None;
        }
        self.real.start(status, headers);
    }

    fn flush(&self) {
        if let Ok(g) = self.held.try_lock()
            && g.is_none()
        {
            self.real.flush();
        }
    }

    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        enum WriteAction {
            Held,
            Spill(HeldAnswer),
            Direct(Bytes),
        }
        Box::pin(async move {
            let action = {
                let mut g = self.held.lock().await;
                if let Some(ref mut ans) = *g {
                    ans.held_bytes = ans.held_bytes.saturating_add(chunk.len());
                    ans.chunks.push(chunk);
                    if ans.held_bytes > HELD_ANSWER_LIMIT_BYTES {
                        match g.take() {
                            Some(taken) => WriteAction::Spill(taken),
                            None => WriteAction::Held,
                        }
                    } else {
                        WriteAction::Held
                    }
                } else {
                    WriteAction::Direct(chunk)
                }
            };
            match action {
                WriteAction::Held => {}
                WriteAction::Spill(ans) => {
                    self.real.start(ans.status, ans.headers);
                    self.real.flush();
                    for c in ans.chunks {
                        self.real.write(c).await;
                    }
                }
                WriteAction::Direct(chunk) => {
                    self.real.write(chunk).await;
                }
            }
        })
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            if self.held.lock().await.is_none() {
                self.real.end().await;
            }
        })
    }

    fn destroy(&self) {
        self.real.destroy();
    }

    fn note_model_choice(&self, choice: ModelChoice) {
        self.real.note_model_choice(choice);
    }
}

async fn refuse(response: &Arc<dyn RoutedResponse>, status: u16, message: &str) {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    response.start(status, headers);
    response
        .write(Bytes::from(error_body(status, message)))
        .await;
    response.end().await;
}

/// Wraps an inner `http` provider route with Messages request body editing (`editingHttpRequest`).
pub struct EditedHttpRoute {
    inner: Arc<dyn FrontDoorRoute>,
    deps: HttpRequestEditDeps,
}

impl std::fmt::Debug for EditedHttpRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditedHttpRoute")
            .field("provider", &self.deps.provider)
            .finish_non_exhaustive()
    }
}

/// Constructs an edited HTTP provider route wrapper (`editingHttpRequest`).
#[must_use]
pub fn editing_http_request(
    route: Arc<dyn FrontDoorRoute>,
    deps: HttpRequestEditDeps,
) -> Arc<dyn FrontDoorRoute> {
    Arc::new(EditedHttpRoute { inner: route, deps })
}

impl FrontDoorRoute for EditedHttpRoute {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn headroom_eligible(&self) -> bool {
        self.inner.headroom_eligible()
    }

    fn headroom_upstream(&self) -> Option<&str> {
        self.inner.headroom_upstream()
    }

    fn observe_dispatch(&self, request: &RoutedRequest) -> Result<(), String> {
        self.inner.observe_dispatch(request)
    }

    #[allow(clippy::too_many_lines)]
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let pathname = request.url.split('?').next().unwrap_or(&request.url);
            if !is_messages_request(&request.method, pathname) {
                self.inner.serve(request, response).await;
                return;
            }
            if let Some(encoded_msg) =
                encoded_request_message(&request.headers, Some(&self.deps.provider))
            {
                refuse(&response, 415, &encoded_msg).await;
                abandon_body(request.body);
                return;
            }

            let drop_tools = self.deps.server_tools_drop;
            let rewrite_refs = self.deps.tool_references_text;
            let reads_whole = drop_tools || rewrite_refs;

            let mut working = if !reads_whole {
                let head = scan_request_head(request, false, None, None).await;
                if head.model.as_deref().is_some_and(|m| m != AUTO_MODEL) {
                    self.inner.serve(head.replayed, response).await;
                    return;
                }
                head.replayed
            } else {
                request
            };

            let too_large = crate::route::body_too_large_message(
                self.deps.body_limit_bytes,
                Some(&self.deps.provider),
            );
            if declared_length(&working.headers).is_some_and(|n| n > self.deps.body_limit_bytes) {
                refuse(&response, 413, &too_large).await;
                abandon_body(working.body);
                return;
            }
            let body = std::mem::replace(&mut working.body, full_body(Bytes::new()));
            let buffer = match read_capped_body(body, self.deps.body_limit_bytes).await {
                Ok(CappedBody::Read(b)) => b,
                Ok(CappedBody::TooLarge) => {
                    refuse(&response, 413, &too_large).await;
                    return;
                }
                Err(_) => {
                    response.destroy();
                    return;
                }
            };

            let names_auto = top_level_model(&buffer).is_some_and(|m| m.decoded == AUTO_MODEL);
            let members = walk_top_level_members(&buffer);
            let model_fields = members
                .as_deref()
                .map_or_else(Vec::new, |m| model_fields_of(&buffer, m));
            let first_is_auto = model_fields
                .first()
                .is_some_and(|f| f.decoded == AUTO_MODEL);
            if first_is_auto
                && members
                    .as_deref()
                    .is_none_or(|m| m.iter().filter(|entry| entry.key == "model").count() != 1)
            {
                refuse(
                    &response,
                    400,
                    &format!(
                        "provider \"{}\": the request has more than one top-level model field and one is \"{AUTO_MODEL}\", so which model it names is ambiguous",
                        self.deps.provider
                    ),
                )
                .await;
                return;
            }

            let removal = if drop_tools && let Some(m) = members.as_deref() {
                match planning_tool_removal(&buffer, m) {
                    Ok(r) => r,
                    Err(err) => {
                        refuse(&response, 500, &err).await;
                        return;
                    }
                }
            } else {
                ToolRemoval::Unchanged
            };
            if let ToolRemoval::Ambiguous { key } = &removal {
                refuse(
                    &response,
                    400,
                    &format!(
                        "provider \"{}\": the request has more than one top-level \"{key}\" field, so which one the server reads is ambiguous",
                        self.deps.provider
                    ),
                )
                .await;
                return;
            }

            let references = if rewrite_refs && let Some(m) = members.as_deref() {
                match planning_reference_rewrite(&buffer, m) {
                    Ok(r) => r,
                    Err(err) => {
                        refuse(&response, 500, &err).await;
                        return;
                    }
                }
            } else {
                ReferenceRewrite::Unchanged
            };
            if let ReferenceRewrite::Ambiguous { where_at } = &references {
                refuse(
                    &response,
                    400,
                    &format!(
                        "provider \"{}\": the request is ambiguous at {where_at}, so which field the server reads differs between parsers",
                        self.deps.provider
                    ),
                )
                .await;
                return;
            }

            let mut tool_edits = Vec::new();
            let log_once = |kind: &str, line: String| {
                let key = format!(
                    "{kind}\0{}\0{}",
                    self.deps.provider,
                    working.session.session_id.as_deref().unwrap_or("")
                );
                if let Ok(mut cache) = self.deps.dropped_logged.lock() {
                    if !cache.seen.insert(key.clone()) {
                        return;
                    }
                    cache.order.push_back(key);
                    while cache.order.len() > self.deps.dropped_logged_limit {
                        if let Some(evicted) = cache.order.pop_front() {
                            cache.seen.remove(&evicted);
                        }
                    }
                }
                (self.deps.log)(&line);
            };
            if let ToolRemoval::Planned { edits, dropped } = removal {
                log_once(
                    "tools",
                    format!(
                        "provider {} drops tools with no input_schema that its server cannot take (serverTools is drop): {}",
                        self.deps.provider,
                        dropped_record(&dropped)
                    ),
                );
                tool_edits.extend(edits);
            }
            if let ReferenceRewrite::Planned { edits, named } = references {
                log_once(
                    "references",
                    format!(
                        "provider {} rewrites tool_reference items its server cannot take (toolReferences is text): {}",
                        self.deps.provider,
                        dropped_record(&named)
                    ),
                );
                tool_edits.extend(edits);
            }

            let first_model = model_fields.into_iter().next();
            if first_model.as_ref().is_none_or(|m| m.decoded != AUTO_MODEL) {
                if names_auto {
                    refuse(
                        &response,
                        400,
                        &format!(
                            "provider \"{}\": the request names the model \"{AUTO_MODEL}\" but its body is not a JSON object whose top-level model can be replaced",
                            self.deps.provider
                        ),
                    )
                    .await;
                    return;
                }
                let changed = !tool_edits.is_empty();
                let parts = if changed {
                    match edited_segments(&buffer, &tool_edits) {
                        Ok(p) => p,
                        Err(err) => {
                            refuse(&response, 500, &err).await;
                            return;
                        }
                    }
                } else {
                    vec![buffer]
                };
                let fwd_headers = if changed {
                    without_content_length(&working.headers)
                } else {
                    working.headers
                };
                let forwarded = RoutedRequest {
                    method: working.method,
                    url: working.url,
                    headers: fwd_headers,
                    body: segments_body(parts),
                    abort: working.abort,
                    session: working.session,
                    door_scoped: working.door_scoped,
                };
                self.inner.serve(forwarded, response).await;
                return;
            }

            let Some(model_span) = first_model else {
                return;
            };
            let Some(ref served_lookup) = self.deps.served else {
                refuse(
                    &response,
                    400,
                    &format!(
                        "provider \"{}\": the model \"{AUTO_MODEL}\" needs the provider's model list, which this front door cannot read",
                        self.deps.provider
                    ),
                )
                .await;
                return;
            };

            let resolved_model = match served_lookup.resolve(false).await {
                ServedModelResolution::Ok { model } => model,
                ServedModelResolution::Failed { status, message } => {
                    refuse(&response, status, &message).await;
                    return;
                }
            };
            if let Some(ref notify) = self.deps.served_model_sent {
                notify(&resolved_model);
            }

            let attempt = |model_name: &str| {
                let mut edits = tool_edits.clone();
                let rep_bytes =
                    serde_json::to_string(model_name).unwrap_or_else(|_| "\"\"".to_owned());
                edits.push(TextEdit {
                    start: model_span.start,
                    end: model_span.end,
                    replacement: Some(Bytes::from(rep_bytes)),
                });
                let parts = edited_segments(&buffer, &edits);
                let mut hdrs = without_content_length(&working.headers);
                hdrs.remove(CONTENT_LENGTH);
                let holding = HoldingModelRefusals::new(Arc::clone(&response));
                let inner_ref = Arc::clone(&self.inner);
                let method = working.method.clone();
                let url = working.url.clone();
                let abort = working.abort.clone();
                let session = working.session.clone();
                let door_scoped = working.door_scoped;
                async move {
                    let parts = parts?;
                    let req = RoutedRequest {
                        method,
                        url,
                        headers: hdrs,
                        body: segments_body(parts),
                        abort,
                        session,
                        door_scoped,
                    };
                    inner_ref
                        .serve(req, Arc::clone(&holding) as Arc<dyn RoutedResponse>)
                        .await;
                    let refused = matches!(
                        holding.take_held_text_if_any().await,
                        Some((true, Some(txt))) if is_unknown_model_error(&txt)
                    );
                    Ok::<_, String>((holding, refused))
                }
            };

            let (first_holding, first_refused) = match attempt(&resolved_model).await {
                Ok(v) => v,
                Err(err) => {
                    refuse(&response, 500, &err).await;
                    return;
                }
            };
            if !first_refused {
                first_holding.release().await;
                return;
            }
            match served_lookup.resolve(true).await {
                ServedModelResolution::Ok { model: refreshed } if refreshed != resolved_model => {
                    (self.deps.log)(&format!(
                        "provider {} answered {} as an unknown model; its server now serves {}, serving the request again under it",
                        self.deps.provider,
                        quoted_for_log(&resolved_model),
                        quoted_for_log(&refreshed)
                    ));
                    if let Some(ref notify) = self.deps.served_model_sent {
                        notify(&refreshed);
                    }
                    match attempt(&refreshed).await {
                        Ok((second_holding, _)) => second_holding.release().await,
                        Err(_) => response.destroy(),
                    }
                }
                _ => {
                    first_holding.release().await;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::SessionIdentity;
    use http::{HeaderMap, Method};
    use http_body_util::BodyExt;
    use tokio::sync::watch;

    struct RecordingResponse {
        status: Mutex<u16>,
        body: Mutex<Vec<u8>>,
        notify: tokio::sync::Notify,
    }

    impl RecordingResponse {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                status: Mutex::new(0),
                body: Mutex::new(Vec::new()),
                notify: tokio::sync::Notify::new(),
            })
        }
    }

    impl RoutedResponse for RecordingResponse {
        fn headers_sent(&self) -> bool {
            *self.status.lock().unwrap() != 0
        }
        fn start(&self, status: u16, _headers: BTreeMap<String, String>) {
            *self.status.lock().unwrap() = status;
        }
        fn flush(&self) {}
        fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.body.lock().unwrap().extend_from_slice(&chunk);
            Box::pin(async {})
        }
        fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.notify.notify_one();
            Box::pin(async {})
        }
        fn destroy(&self) {}
    }

    struct StubRoute {
        fail_first_with: Mutex<Vec<String>>,
        seen_bodies: Arc<Mutex<Vec<String>>>,
    }

    impl FrontDoorRoute for StubRoute {
        fn name(&self) -> &str {
            "stub"
        }
        fn headroom_eligible(&self) -> bool {
            true
        }
        fn headroom_upstream(&self) -> Option<&str> {
            None
        }
        fn serve<'a>(
            &'a self,
            request: RoutedRequest,
            response: Arc<dyn RoutedResponse>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async move {
                let bytes = request.body.collect().await.unwrap().to_bytes();
                self.seen_bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&bytes).into_owned());
                let next_err = {
                    let mut g = self.fail_first_with.lock().unwrap();
                    if g.is_empty() {
                        None
                    } else {
                        Some(g.remove(0))
                    }
                };
                if let Some(msg) = next_err {
                    response.start(400, BTreeMap::new());
                    response
                        .write(Bytes::from(format!(r#"{{"error":{{"message":"{msg}"}}}}"#)))
                        .await;
                    response.end().await;
                } else {
                    response.start(200, BTreeMap::new());
                    response.write(Bytes::from_static(b"ok")).await;
                    response.end().await;
                }
            })
        }
    }

    struct FlipServed(Mutex<u32>);
    impl ServedModels for FlipServed {
        fn resolve(
            &self,
            refresh: bool,
        ) -> Pin<Box<dyn Future<Output = ServedModelResolution> + Send + '_>> {
            Box::pin(async move {
                let mut g = self.0.lock().unwrap();
                if refresh {
                    *g += 1;
                }
                ServedModelResolution::Ok {
                    model: if *g == 0 {
                        "old-model".to_owned()
                    } else {
                        "new-model".to_owned()
                    },
                }
            })
        }
    }

    #[test]
    fn splicers_preserve_exact_bytes_for_server_tools_and_tool_references() {
        let raw = br#"{"model":"x","max":1e400,"tools":[{"type":"web_search_20250305"},{"name":"calc","input_schema":{"type":"object"}}],"tool_choice":{"type":"tool","name":"web_search_20250305"},"messages":[{"role":"user","content":[{"type":"tool_reference","tool_name":"Read"},{"type":"tool_result","content":[{"type":"tool_reference","tool_name":"Grep"}]}]}]}"#;
        let members = walk_top_level_members(raw).unwrap();
        let ToolRemoval::Planned {
            edits: t_edits,
            dropped,
        } = planning_tool_removal(raw, &members).unwrap()
        else {
            panic!("expected planned tool removal");
        };
        assert_eq!(dropped, vec!["web_search_20250305"]);

        let ReferenceRewrite::Planned {
            edits: r_edits,
            named,
        } = planning_reference_rewrite(raw, &members).unwrap()
        else {
            panic!("expected planned reference rewrite");
        };
        assert_eq!(named, vec!["Read", "Grep"]);

        let mut all = t_edits;
        all.extend(r_edits);
        let edited = applying_edits(&Bytes::from_static(raw), &all).unwrap();
        let text = std::str::from_utf8(&edited).unwrap();
        assert!(text.contains(r#""max":1e400"#), "numeric literal untouched");
        assert!(!text.contains("web_search_20250305"));
        assert!(!text.contains("tool_choice"));
        assert!(text.contains("Loaded deferred tool: Read"));
        assert!(text.contains("Loaded deferred tool: Grep"));
    }

    #[tokio::test]
    async fn editing_http_request_retries_auto_model_once_on_400_unknown_model() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(StubRoute {
            fail_first_with: Mutex::new(vec!["The model old-model does not exist".to_owned()]),
            seen_bodies: Arc::clone(&seen),
        });
        let sent_models = Arc::new(Mutex::new(Vec::new()));
        let sm = Arc::clone(&sent_models);
        let route = editing_http_request(
            inner,
            HttpRequestEditDeps {
                provider: "local".to_owned(),
                server_tools_drop: true,
                tool_references_text: false,
                served: Some(Arc::new(FlipServed(Mutex::new(0)))),
                dropped_logged: Arc::new(Mutex::new(DroppedLogCache::new())),
                dropped_logged_limit: 8,
                log: Arc::new(|_| {}),
                served_model_sent: Some(Arc::new(move |m| sm.lock().unwrap().push(m.to_owned()))),
                body_limit_bytes: 1024 * 1024,
            },
        );
        let (_tx, abort) = watch::channel(false);
        let req = RoutedRequest {
            method: Method::POST,
            url: "/providers/local/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(Bytes::from_static(
                br#"{"model":"auto","tools":[{"type":"web_search_20250305"}],"messages":[]}"#,
            )),
            abort,
            session: SessionIdentity::default(),
            door_scoped: false,
        };
        let resp = RecordingResponse::new();
        route
            .serve(req, Arc::clone(&resp) as Arc<dyn RoutedResponse>)
            .await;

        assert_eq!(*resp.status.lock().unwrap(), 200);
        assert_eq!(resp.body.lock().unwrap().as_slice(), b"ok");
        assert_eq!(*sent_models.lock().unwrap(), vec!["old-model", "new-model"]);
        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], r#"{"model":"old-model","messages":[]}"#);
        assert_eq!(bodies[1], r#"{"model":"new-model","messages":[]}"#);
    }
}
