//! The context window frame the statusline's elements draw from: the payload's own, or the transcript's last good frame, or the percentage its newest compaction left, as claude-hud chooses the frame its whole payload carries.

use serde_json::{Map, Value, json};

use crate::cache_file::{cache_file_for, load_cache, save_cache};
use crate::json_read::{number, optional, required, strict};
use crate::ports::{EntryKind, Ports};
use crate::session::Compaction;

/// The kind of cache file the last good frame of a transcript is kept in.
const CACHE_KIND: &str = "context";
/// The shortest time between two writes of one transcript's record: the statusline refreshes in bursts while a response streams, and a good frame is not written while the last write is less than this before the clock, which a last write stamped ahead of the clock always is.
pub const CONTEXT_WRITE_INTERVAL_MS: f64 = 3_000.0;
/// How old a record may be and still be drawn: a record last written longer ago than this is read as absent.
pub const CONTEXT_RECORD_MAX_AGE_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;
/// The most records kept: each time a write is attempted for a transcript whose record path holds anything but a regular file, the records beyond this with the earliest file modification times are removed.
pub const MAX_CONTEXT_RECORDS: usize = 100;
const FULL_PERCENT: f64 = 100.0;
const USAGE_KEYS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
];

/// What is kept of a transcript's last good frame.
struct ContextRecord {
    /// When the record was last written, a restored frame written back included: the record's age is measured from it.
    saved_at_ms: f64,
    /// When the reading behind the frame the record keeps was taken.
    observed_at_ms: f64,
    used_percentage: f64,
    total_input_tokens: Option<f64>,
    window_tokens: Option<f64>,
    current_usage: Option<Map<String, Value>>,
}

impl ContextRecord {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("savedAtMs".to_owned(), json!(self.saved_at_ms));
        map.insert("observedAtMs".to_owned(), json!(self.observed_at_ms));
        map.insert("usedPercentage".to_owned(), json!(self.used_percentage));
        if let Some(tokens) = self.total_input_tokens {
            map.insert("totalInputTokens".to_owned(), json!(tokens));
        }
        if let Some(tokens) = self.window_tokens {
            map.insert("windowTokens".to_owned(), json!(tokens));
        }
        if let Some(usage) = &self.current_usage {
            map.insert("currentUsage".to_owned(), Value::Object(usage.clone()));
        }
        Value::Object(map)
    }

    fn from_json(value: &Value) -> Option<Self> {
        let map = strict(
            value,
            &[
                "savedAtMs",
                "observedAtMs",
                "usedPercentage",
                "totalInputTokens",
                "windowTokens",
                "currentUsage",
            ],
        )?;
        let current_usage = match map.get("currentUsage") {
            None => None,
            Some(usage) => {
                let members = strict(usage, &USAGE_KEYS)?;
                for key in USAGE_KEYS {
                    optional(members, key, number)?;
                }
                Some(members.clone())
            }
        };
        Some(Self {
            saved_at_ms: required(map, "savedAtMs", number)?,
            observed_at_ms: required(map, "observedAtMs", number)?,
            used_percentage: required(map, "usedPercentage", number)?,
            total_input_tokens: optional(map, "totalInputTokens", number)?,
            window_tokens: optional(map, "windowTokens", number)?,
            current_usage,
        })
    }
}

fn field(frame: &Value, key: &str) -> Option<f64> {
    frame.get(key).and_then(Value::as_f64)
}

/// Whether a figure is absent or 0, as claude-hud's `?? 0` comparisons judge one: a negative figure is something, not nothing.
fn is_nothing(value: Option<f64>) -> bool {
    value.is_none_or(|number| number == 0.0)
}

/// Whether a frame looks like the client's glitch rather than a reading: it reports no percentage or 0, and no `current_usage` or each of its four counters absent or 0.
pub(crate) fn is_suspicious_zero(frame: &Value) -> bool {
    let usage = frame.get("current_usage").filter(|usage| usage.is_object());
    let usage_empty =
        usage.is_none_or(|usage| USAGE_KEYS.iter().all(|key| is_nothing(field(usage, key))));
    is_nothing(field(frame, "used_percentage")) && usage_empty
}

/// The percentage of a frame worth keeping: a frame that reports a window above 0 and a percentage above 0.
fn good_percent_of(frame: &Value) -> Option<f64> {
    let window = field(frame, "context_window_size")?;
    let used = field(frame, "used_percentage")?;
    (window > 0.0 && used > 0.0).then_some(used)
}

/// The frame with the percentage the compaction left (its `postTokens` over the frame's own window), or the frame as it is when the compaction holds no count of 1 or more or the frame reports no window above 0.
fn after_compaction(frame: &Value, compaction: Compaction) -> Value {
    let window = field(frame, "context_window_size");
    match (compaction.post_tokens, window) {
        (Some(post), Some(window)) if post > 0.0 && window > 0.0 => {
            let mut drawn = frame.clone();
            drawn["used_percentage"] = json!(FULL_PERCENT.min((post / window) * FULL_PERCENT));
            drawn
        }
        _ => frame.clone(),
    }
}

/// The frame with the record's percentage, tokens and last request in place of its own, and the record's window where the frame reports no window at all.
fn restored(frame: &Value, record: &ContextRecord) -> Value {
    let mut drawn = frame.clone();
    let members = drawn.as_object_mut().expect("a frame is an object");
    members.insert("used_percentage".to_owned(), json!(record.used_percentage));
    match record.total_input_tokens {
        Some(tokens) => members.insert("total_input_tokens".to_owned(), json!(tokens)),
        None => members.shift_remove("total_input_tokens"),
    };
    match &record.current_usage {
        Some(usage) => members.insert("current_usage".to_owned(), Value::Object(usage.clone())),
        None => members.shift_remove("current_usage"),
    };
    match (field(frame, "context_window_size"), record.window_tokens) {
        (None, Some(window)) => members.insert("context_window_size".to_owned(), json!(window)),
        _ => None,
    };
    drawn
}

/// The record of a good frame drawn from a reading taken at `observed_at_ms`: the last request's four counters are kept by name, since the payload's object may carry fields the record does not.
fn record_of(
    frame: &Value,
    used_percentage: f64,
    observed_at_ms: f64,
    now_ms: f64,
) -> ContextRecord {
    let usage = frame
        .get("current_usage")
        .filter(|usage| usage.is_object())
        .map(|usage| {
            let mut kept = Map::new();
            for key in USAGE_KEYS {
                if let Some(count) = field(usage, key) {
                    kept.insert(key.to_owned(), json!(count));
                }
            }
            kept
        });
    ContextRecord {
        saved_at_ms: now_ms,
        observed_at_ms,
        used_percentage,
        total_input_tokens: field(frame, "total_input_tokens"),
        window_tokens: field(frame, "context_window_size"),
        current_usage: usage,
    }
}

/// Removes the context records beyond `MAX_CONTEXT_RECORDS` with the earliest file modification times from `directory`, records whose times tie taken in the order the directory lists them.
fn cap_records(ports: &dyn Ports, directory: &str) {
    let Some(names) = ports.list_directory(directory) else {
        return;
    };
    let mut records: Vec<(String, f64)> = names
        .into_iter()
        .filter(|name| name.starts_with(&format!("{CACHE_KIND}-")) && name.ends_with(".json"))
        .filter_map(|name| {
            let file = format!("{directory}/{name}");
            let modified = if ports.entry_kind(&file) == Some(EntryKind::File) {
                ports.modified_at_ms(&file)?
            } else {
                return None;
            };
            Some((file, modified))
        })
        .collect();
    records.sort_by(|left, right| {
        left.1
            .partial_cmp(&right.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let excess = records.len().saturating_sub(MAX_CONTEXT_RECORDS);
    for (file, _) in &records[..excess] {
        ports.remove_path(file);
    }
}

/// Keeps a good frame, drawn from a reading taken at `observed_at_ms`, as the transcript's record, unless the record's last write is less than `CONTEXT_WRITE_INTERVAL_MS` before `now_ms`, which one stamped after `now_ms` always is.
fn remember(
    ports: &dyn Ports,
    file: &str,
    frame: &Value,
    used_percentage: f64,
    observed_at_ms: f64,
    now_ms: f64,
) {
    if ports
        .modified_at_ms(file)
        .is_some_and(|modified| now_ms - modified < CONTEXT_WRITE_INTERVAL_MS)
    {
        return;
    }
    if save_cache(
        ports,
        file,
        &record_of(frame, used_percentage, observed_at_ms, now_ms).to_json(),
        now_ms,
    ) {
        cap_records(
            ports,
            file.rsplit_once('/').map_or("", |(directory, _)| directory),
        );
    }
}

/// The path the statusline keeps a transcript's context record and speed sample by, as claude-hud keys its own: the transcript path with the white space around it removed, resolved against the directory the statusline runs in; `None` for a blank path.
pub fn transcript_key_of(ports: &dyn Ports, transcript_path: &str) -> Option<String> {
    let trimmed = transcript_path.trim_matches(crate::sanitise::is_js_space);
    if trimmed.is_empty() {
        None
    } else {
        Some(ports.absolute_path(trimmed))
    }
}

/// The context window frame the statusline's elements draw from. A frame that is a suspicious zero and whose percentage the context row does not draw (`draws_percent` false) is replaced by the percentage the newest compaction left or by the transcript's last good frame, whichever is newer; a good frame is kept as that record.
pub fn context_frame_of(
    ports: &dyn Ports,
    transcript_path: Option<&str>,
    frame: Option<&Value>,
    draws_percent: bool,
    now_ms: f64,
    compaction: impl FnOnce() -> Option<Compaction>,
) -> Option<Value> {
    let key = transcript_path.and_then(|path| transcript_key_of(ports, path));
    let (Some(frame), Some(key)) = (frame, key) else {
        return frame.cloned();
    };
    let file = cache_file_for(ports, CACHE_KIND, &key);
    let mut drawn = frame.clone();
    let mut observed_at_ms = now_ms;
    if is_suspicious_zero(frame) && !draws_percent {
        let loaded = load_cache(ports, &file, ContextRecord::from_json);
        let record =
            loaded.filter(|loaded| now_ms - loaded.saved_at_ms <= CONTEXT_RECORD_MAX_AGE_MS);
        let newest = compaction();
        match (newest, &record) {
            (Some(compaction), None) => {
                drawn = after_compaction(frame, compaction);
                observed_at_ms = compaction.at_ms;
            }
            (Some(compaction), Some(record)) if compaction.at_ms > record.observed_at_ms => {
                drawn = after_compaction(frame, compaction);
                observed_at_ms = compaction.at_ms;
            }
            (_, Some(record)) => {
                drawn = restored(frame, record);
                observed_at_ms = record.observed_at_ms;
            }
            (None, None) => {}
        }
    }
    if let Some(good) = good_percent_of(&drawn) {
        remember(ports, &file, &drawn, good, observed_at_ms, now_ms);
    }
    Some(drawn)
}
