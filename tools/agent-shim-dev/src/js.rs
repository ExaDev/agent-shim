//! The few behaviours of JavaScript these tools' outputs depend on: how `JSON.stringify` writes a value, how long a string is, and the base64 of a `Buffer`.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::numbers::js_number_string;
use serde_json::{Map, Value};

/// The length of `text` as JavaScript's `.length` counts it: UTF-16 code units.
pub fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The start of `text` holding at most `units` UTF-16 code units, as `slice(0, units)` takes it. A character the cut would split is left out whole, since a lone surrogate has no UTF-8 form.
pub fn prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

/// Whether a key is an array index, which JavaScript orders before every other key of an object, by number.
fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || key.starts_with(|c: char| ('1'..='9').contains(&c));
    if !canonical || !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|&index| index < u32::MAX)
}

/// The members of `object` in the order JavaScript enumerates them: array indices by number, then every other key in the order it was written.
pub fn entries(object: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut indices: Vec<(u32, &String, &Value)> = object
        .iter()
        .filter_map(|(key, value)| array_index(key).map(|index| (index, key, value)))
        .collect();
    indices.sort_by_key(|entry| entry.0);
    let mut ordered: Vec<(&String, &Value)> = indices
        .into_iter()
        .map(|(_, key, value)| (key, value))
        .collect();
    ordered.extend(object.iter().filter(|(key, _)| array_index(key).is_none()));
    ordered
}

fn write_string(text: &str, out: &mut String) {
    // serde_json escapes a string exactly as JSON.stringify does: the two-character forms where there is one, \u00XX for the other control characters and nothing else.
    out.push_str(&Value::from(text).to_string());
}

fn write(value: &Value, indent: usize, depth: usize, out: &mut String) {
    let newline = |depth: usize, out: &mut String| {
        if indent > 0 {
            out.push('\n');
            let _ = write!(out, "{:width$}", "", width = indent * depth);
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => match number.as_f64() {
            Some(figure) if figure.is_finite() => out.push_str(&js_number_string(figure)),
            _ => out.push_str("null"),
        },
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                newline(depth + 1, out);
                write(item, indent, depth + 1, out);
            }
            if !items.is_empty() {
                newline(depth, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            for (at, (key, member)) in entries(object).into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                newline(depth + 1, out);
                write_string(key, out);
                out.push(':');
                if indent > 0 {
                    out.push(' ');
                }
                write(member, indent, depth + 1, out);
            }
            if !object.is_empty() {
                newline(depth, out);
            }
            out.push('}');
        }
    }
}

/// `value` as `JSON.stringify(value)` writes it.
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write(value, 0, 0, &mut out);
    out
}

/// `value` as `JSON.stringify(value, null, 2)` writes it.
pub fn stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    write(value, 2, 0, &mut out);
    out
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The padded standard base64 of `bytes`. [`agent_shim_net::x509::decode_base64url`] reads it back.
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut group = [0u8; 4];
        group[1..=chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes(group);
        for position in 0..4 {
            if position <= chunk.len() {
                let sextet = (bits >> (18 - 6 * position)) & 0x3f;
                out.push(char::from(BASE64[sextet as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Milliseconds since the Unix epoch, as `Date.now()`.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The current instant as `new Date().toISOString()` writes it.
pub fn now_iso() -> String {
    // A millisecond count of this century is exact in an f64 and always within the dates JavaScript can write.
    iso_of(now_ms() as f64).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn stringify_orders_index_keys_first_and_writes_numbers_as_javascript_does() {
        let value: Value =
            serde_json::from_str(r#"{"b":1.0,"10":2,"2":[],"01":{},"a":"x\u0007"}"#).unwrap();
        assert_eq!(
            stringify(&value),
            r#"{"2":[],"10":2,"b":1,"01":{},"a":"x\u0007"}"#
        );
        assert_eq!(
            stringify_pretty(&json!({"a": [1], "b": {}})),
            "{\n  \"a\": [\n    1\n  ],\n  \"b\": {}\n}"
        );
    }

    #[test]
    fn base64_is_padded_and_read_back() {
        for text in ["", "a", "ab", "abc", "abcd"] {
            let encoded = base64(text.as_bytes());
            assert_eq!(encoded.len() % 4, 0);
            assert_eq!(
                agent_shim_net::x509::decode_base64url(&encoded).unwrap(),
                text.as_bytes()
            );
        }
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn a_prefix_is_measured_in_utf16_units() {
        assert_eq!(length("a\u{1f600}"), 3);
        assert_eq!(prefix("ab\u{1f600}c", 3), "ab");
        assert_eq!(prefix("abc", 8), "abc");
    }
}
