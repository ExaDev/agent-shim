//! The tokens a session has used, summed over every response its transcript records.

use serde_json::{Value, json};

use crate::json_read::{required, strict, whole_count};

/// The four counts the API reports for a response.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counts {
    pub input: f64,
    pub output: f64,
    pub cache_creation: f64,
    pub cache_read: f64,
}

impl Counts {
    fn zip(self, other: Self, join: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            input: join(self.input, other.input),
            output: join(self.output, other.output),
            cache_creation: join(self.cache_creation, other.cache_creation),
            cache_read: join(self.cache_read, other.cache_read),
        }
    }

    /// The sum of the four counts: everything the session has had processed.
    pub fn total(self) -> f64 {
        self.input + self.output + self.cache_creation + self.cache_read
    }

    /// The four counts as the cache and the corpus write them.
    pub fn totals_json(self) -> Value {
        json!({ "inputTokens": self.input, "outputTokens": self.output, "cacheCreationTokens": self.cache_creation, "cacheReadTokens": self.cache_read })
    }
}

/// What folding the records so far has found: the totals, and the response whose records were read last, because more of its records may follow.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenState {
    pub totals: Counts,
    pub open: Option<(String, Counts)>,
}

impl TokenState {
    /// The state as the cache and the corpus write it.
    pub fn to_json(&self) -> Value {
        let mut state = serde_json::Map::new();
        state.insert("totals".to_owned(), self.totals.totals_json());
        if let Some((key, usage)) = &self.open {
            state.insert(
                "open".to_owned(),
                json!({ "key": key, "usage": usage.totals_json() }),
            );
        }
        Value::Object(state)
    }
}

/// A count the client wrote: a negative or malformed one reads as absent.
fn written_count(usage: &Value, key: &str) -> Option<f64> {
    usage
        .get(key)
        .and_then(Value::as_f64)
        .filter(|count| *count >= 0.0)
}

/// `value` as JavaScript's `String` writes a number or an absent one.
fn js_string(value: Option<f64>) -> String {
    value.map_or_else(|| "undefined".to_owned(), |number| format!("{number}"))
}

/// The four counts of a record as the client wrote them, absent ones included, joined with bars: a response with no id is told from its neighbour by this key.
fn written_counts_key(usage: &Value) -> String {
    [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .map(|key| js_string(written_count(usage, key)))
    .collect::<Vec<_>>()
    .join("|")
}

/// `state` after one more transcript record (a JSON object), read in file order. The records of one response are one response: Claude Code writes one per content block and repeats the response's usage on each, so a response's counts only grow while it streams and each record adds its increase.
pub fn fold_tokens(state: &TokenState, record: &Value) -> TokenState {
    let usage = record
        .get("message")
        .and_then(|message| message.get("usage"))
        .filter(|usage| usage.is_object());
    let (true, Some(usage)) = (
        record.get("type").and_then(Value::as_str) == Some("assistant"),
        usage,
    ) else {
        return state.clone();
    };
    let counts = Counts {
        input: written_count(usage, "input_tokens").unwrap_or(0.0).trunc(),
        output: written_count(usage, "output_tokens").unwrap_or(0.0).trunc(),
        cache_creation: written_count(usage, "cache_creation_input_tokens")
            .unwrap_or(0.0)
            .trunc(),
        cache_read: written_count(usage, "cache_read_input_tokens")
            .unwrap_or(0.0)
            .trunc(),
    };
    let key = record
        .get("message")
        .and_then(|message| message.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map_or_else(|| written_counts_key(usage), str::to_owned);
    if let Some((open_key, open_usage)) = &state.open
        && *open_key == key
    {
        let increase = counts.zip(*open_usage, |to, from| (to - from).max(0.0));
        return TokenState {
            totals: state.totals.zip(increase, |left, right| left + right),
            open: Some((key, open_usage.zip(counts, f64::max))),
        };
    }
    TokenState {
        totals: state.totals.zip(counts, |left, right| left + right),
        open: Some((key, counts)),
    }
}

fn read_counts(value: &Value) -> Option<Counts> {
    let map = strict(
        value,
        &[
            "inputTokens",
            "outputTokens",
            "cacheCreationTokens",
            "cacheReadTokens",
        ],
    )?;
    Some(Counts {
        input: required(map, "inputTokens", whole_count)?,
        output: required(map, "outputTokens", whole_count)?,
        cache_creation: required(map, "cacheCreationTokens", whole_count)?,
        cache_read: required(map, "cacheReadTokens", whole_count)?,
    })
}

/// A summed count as the cache holds it: a whole number, or null for a sum that passed the largest number and was written as null.
fn read_total(value: &Value) -> Option<f64> {
    if value.is_null() {
        Some(f64::INFINITY)
    } else {
        whole_count(value)
    }
}

fn read_total_counts(value: &Value) -> Option<Counts> {
    let map = strict(
        value,
        &[
            "inputTokens",
            "outputTokens",
            "cacheCreationTokens",
            "cacheReadTokens",
        ],
    )?;
    Some(Counts {
        input: required(map, "inputTokens", read_total)?,
        output: required(map, "outputTokens", read_total)?,
        cache_creation: required(map, "cacheCreationTokens", read_total)?,
        cache_read: required(map, "cacheReadTokens", read_total)?,
    })
}

impl TokenState {
    /// The state a cache file holds, or `None` when the value is not what `to_json` writes.
    pub fn from_json(value: &Value) -> Option<Self> {
        let map = strict(value, &["totals", "open"])?;
        let open = match map.get("open") {
            None => None,
            Some(open) => {
                let open = strict(open, &["key", "usage"])?;
                Some((
                    required(open, "key", crate::json_read::text)?,
                    read_counts(open.get("usage")?)?,
                ))
            }
        };
        Some(Self {
            totals: read_total_counts(map.get("totals")?)?,
            open,
        })
    }
}
