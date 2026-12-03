//! The part of one transcript line the statusline reads, as the record schema reads it: every field is optional and a field of the wrong type reads as absent, so one malformed field neither discards the others nor the record.

use serde_json::{Map, Value};

use crate::iso_time::parse_iso_ms;

/// The text of `key` in `value`, or `None` when it is absent or not text.
pub(crate) fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// The record's timestamp in milliseconds since the epoch, or `None` when it has none or it is not a date.
pub(crate) fn record_time_ms(record: &Value) -> Option<f64> {
    parse_iso_ms(text(record, "timestamp")?)
}

/// The blocks of a message's array content, or `None` when the content is not an array of objects (the schema then reads the content as absent).
pub(crate) fn content_blocks(record: &Value) -> Option<&Vec<Value>> {
    record
        .get("message")?
        .get("content")?
        .as_array()
        .filter(|blocks| blocks.iter().all(Value::is_object))
}

/// A tool call's input: an object, never an array or null.
pub(crate) fn input_of(block: &Value) -> Option<&Map<String, Value>> {
    block.get("input")?.as_object()
}

/// A record's `message.id`: text with at least a character.
pub(crate) fn message_id(record: &Value) -> Option<&str> {
    text(record.get("message")?, "id").filter(|id| !id.is_empty())
}
