//! Zero-allocation JSON byte-span structural walkers for Messages request bodies.

use serde_json::Value;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Location and decoded value of a top-level `"model"` string field inside a JSON request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopLevelModel {
    pub decoded: String,
    pub start: usize,
    pub end: usize,
}

/// Result of a lenient top-level `"model"` walk over a buffer/head slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopLevelWalk {
    pub models: Vec<TopLevelModel>,
    pub keys: usize,
    pub walked: usize,
}

/// Strict top-level JSON object member span (`key_start..`, `value_start..value_end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub key: String,
    pub key_start: usize,
    pub value_start: usize,
    pub value_end: usize,
}

/// Extracted top-level `"model"` field whose value is a non-empty string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelField {
    pub decoded: String,
    pub start: usize,
    pub end: usize,
}

/// Error returned when a rewritten Messages request names more than one top-level `model` field.
pub const AMBIGUOUS_MODEL_MESSAGE: &str =
    "the request has more than one top-level model field, so which model it names is ambiguous";

#[must_use]
pub const fn is_json_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Returns the index after `from` where JSON whitespace ends.
#[must_use]
pub fn skip_whitespace(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && is_json_whitespace(bytes[at]) {
        at += 1;
    }
    at
}

/// Index where a JSON body starts after an optional UTF-8 BOM and whitespace.
#[must_use]
pub fn start_of_body(bytes: &[u8]) -> usize {
    let after_bom = if bytes.starts_with(&UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    skip_whitespace(bytes, after_bom)
}

/// Lenient scan for the closing quote of the JSON string opening at `from`.
#[must_use]
pub fn end_of_string(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from.checked_add(1)?;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at += 2;
        } else if bytes[at] == b'"' {
            return Some(at + 1);
        } else {
            at += 1;
        }
    }
    None
}

/// Decodes a quoted JSON string literal into its string value, handling UTF-8 or Latin-1 fallback
/// for invalid UTF-8 bytes outside escape sequences.
#[must_use]
pub fn decoded_literal(slice: &[u8]) -> Option<String> {
    if let Ok(Value::String(s)) = serde_json::from_slice::<Value>(slice) {
        return Some(s);
    }
    // Fallback for non-UTF-8 raw bytes inside a JSON string (matching Buffer.toString("latin1")).
    if !slice.is_empty() && !slice.is_ascii() && std::str::from_utf8(slice).is_err() {
        let mut expanded = String::with_capacity(slice.len());
        for &b in slice {
            expanded.push(char::from(b));
        }
        if let Ok(Value::String(s)) = serde_json::from_str::<Value>(&expanded) {
            return Some(s);
        }
    }
    None
}

fn walk_top_level_models(bytes: &[u8], first_only: bool) -> TopLevelWalk {
    let mut found = Vec::new();
    let mut keys = 0usize;
    let mut at = start_of_body(bytes);
    if bytes.get(at) != Some(&b'{') {
        return TopLevelWalk {
            models: found,
            keys,
            walked: at,
        };
    }
    let mut depth: isize = 0;
    while at < bytes.len() {
        let ch = bytes[at];
        if ch == b'"' {
            let Some(end) = end_of_string(bytes, at) else {
                return TopLevelWalk {
                    models: found,
                    keys,
                    walked: at,
                };
            };
            let after_key = skip_whitespace(bytes, end);
            if depth == 1
                && bytes.get(after_key) == Some(&b':')
                && decoded_literal(&bytes[at..end]).as_deref() == Some("model")
            {
                keys += 1;
                let value_start = skip_whitespace(bytes, after_key + 1);
                if bytes.get(value_start) == Some(&b'"') {
                    let Some(value_end) = end_of_string(bytes, value_start) else {
                        return TopLevelWalk {
                            models: found,
                            keys,
                            walked: at,
                        };
                    };
                    if let Some(decoded) = decoded_literal(&bytes[value_start..value_end])
                        && !decoded.is_empty()
                    {
                        found.push(TopLevelModel {
                            decoded,
                            start: value_start,
                            end: value_end,
                        });
                        if first_only {
                            return TopLevelWalk {
                                models: found,
                                keys,
                                walked: value_end,
                            };
                        }
                    }
                    at = value_end;
                    continue;
                }
            }
            at = end;
            continue;
        }
        if ch == b'{' || ch == b'[' {
            depth += 1;
        } else if ch == b'}' || ch == b']' {
            depth -= 1;
            if depth == 0 {
                return TopLevelWalk {
                    models: found,
                    keys,
                    walked: at,
                };
            }
        }
        at += 1;
    }
    TopLevelWalk {
        models: found,
        keys,
        walked: at,
    }
}

/// Walks every top-level `model` field of a JSON body in order (`walkAllTopLevelModels`).
#[must_use]
pub fn walk_all_top_level_models(bytes: &[u8]) -> TopLevelWalk {
    walk_top_level_models(bytes, false)
}

/// Walks up to the first top-level `model` field of a JSON body (`walkFirstTopLevelModel`).
#[must_use]
pub fn walk_first_top_level_model(bytes: &[u8]) -> TopLevelWalk {
    walk_top_level_models(bytes, true)
}

/// All top-level non-empty string `model` fields in order.
#[must_use]
pub fn top_level_models(bytes: &[u8]) -> Vec<TopLevelModel> {
    walk_all_top_level_models(bytes).models
}

/// First top-level non-empty string `model` field, if any.
#[must_use]
pub fn top_level_model(bytes: &[u8]) -> Option<TopLevelModel> {
    walk_first_top_level_model(bytes).models.into_iter().next()
}

/// Returns `true` when the top-level object declares more than one `model` key regardless of
/// value type (`hasSeveralTopLevelModels`).
#[must_use]
pub fn has_several_top_level_models(bytes: &[u8]) -> bool {
    walk_all_top_level_models(bytes).keys > 1
}

fn end_of_strict_string(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from + 1;
    while at < bytes.len() {
        let ch = bytes[at];
        if ch == b'"' {
            return Some(at + 1);
        }
        if ch < b' ' {
            return None;
        }
        if ch == b'\\' {
            at += 1;
            let esc = *bytes.get(at)?;
            match esc {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => at += 1,
                b'u' => {
                    let hex = bytes.get(at + 1..at + 5)?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    at += 5;
                }
                _ => return None,
            }
        } else {
            at += 1;
        }
    }
    None
}

fn key_at(bytes: &[u8], from: usize) -> Option<(String, usize)> {
    if bytes.get(from) != Some(&b'"') {
        return None;
    }
    let key_end = end_of_strict_string(bytes, from)?;
    let key = decoded_literal(&bytes[from..key_end])?;
    let colon = skip_whitespace(bytes, key_end);
    if bytes.get(colon) == Some(&b':') {
        Some((key, skip_whitespace(bytes, colon + 1)))
    } else {
        None
    }
}

fn scan_scalar(bytes: &[u8], from: usize) -> Option<usize> {
    let rest = bytes.get(from..)?;
    if rest.starts_with(b"true") || rest.starts_with(b"null") {
        return Some(from + 4);
    }
    if rest.starts_with(b"false") {
        return Some(from + 5);
    }
    let mut i = from;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    let first = *bytes.get(i)?;
    if first == b'0' {
        i += 1;
    } else if matches!(first, b'1'..=b'9') {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    } else {
        return None;
    }
    if bytes.get(i) == Some(&b'.') {
        let frac_start = i + 1;
        if !bytes.get(frac_start).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        i = frac_start + 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    Some(i)
}

fn end_of_value(bytes: &[u8], from: usize) -> Option<usize> {
    let mut open: Vec<u8> = Vec::new();
    let mut at = from;
    loop {
        let first = *bytes.get(at)?;
        let mut descended = false;
        if first == b'{' || first == b'[' {
            let closer = if first == b'{' { b'}' } else { b']' };
            let inside = skip_whitespace(bytes, at + 1);
            if bytes.get(inside) == Some(&closer) {
                at = inside + 1;
            } else {
                open.push(first);
                at = if first == b'{' {
                    key_at(bytes, inside)?.1
                } else {
                    inside
                };
                descended = true;
            }
        } else if first == b'"' {
            at = end_of_strict_string(bytes, at)?;
        } else {
            at = scan_scalar(bytes, at)?;
        }
        if descended {
            continue;
        }
        loop {
            let Some(&container) = open.last() else {
                return Some(at);
            };
            at = skip_whitespace(bytes, at);
            let closer = if container == b'{' { b'}' } else { b']' };
            if bytes.get(at) == Some(&closer) {
                open.pop();
                at += 1;
                continue;
            }
            if bytes.get(at) != Some(&b',') {
                return None;
            }
            let after_comma = skip_whitespace(bytes, at + 1);
            at = if container == b'{' {
                key_at(bytes, after_comma)?.1
            } else {
                after_comma
            };
            break;
        }
    }
}

/// Strictly parses the top-level object members of `bytes` in order using an iterative stack.
#[must_use]
pub fn walk_top_level_members(bytes: &[u8]) -> Option<Vec<Member>> {
    let mut at = start_of_body(bytes);
    if bytes.get(at) != Some(&b'{') {
        return None;
    }
    let mut members = Vec::new();
    at = skip_whitespace(bytes, at + 1);
    if bytes.get(at) == Some(&b'}') {
        return (skip_whitespace(bytes, at + 1) == bytes.len()).then_some(members);
    }
    loop {
        let (key, value_start) = key_at(bytes, at)?;
        let value_end = end_of_value(bytes, value_start)?;
        members.push(Member {
            key,
            key_start: at,
            value_start,
            value_end,
        });
        let after = skip_whitespace(bytes, value_end);
        if bytes.get(after) == Some(&b'}') {
            return (skip_whitespace(bytes, after + 1) == bytes.len()).then_some(members);
        }
        if bytes.get(after) != Some(&b',') {
            return None;
        }
        at = skip_whitespace(bytes, after + 1);
    }
}

/// Returns `(start, end)` byte spans of all elements of the array at `from..to` (`arrayElements`).
#[must_use]
pub fn array_elements(bytes: &[u8], from: usize, to: usize) -> Option<Vec<(usize, usize)>> {
    let mut spans = Vec::new();
    let limit = to.saturating_sub(1);
    let mut at = skip_whitespace(bytes, from + 1);
    while at < limit {
        let end = end_of_value(bytes, at)?;
        spans.push((at, end));
        at = skip_whitespace(bytes, end);
        if at >= limit {
            break;
        }
        if bytes.get(at) != Some(&b',') {
            return None;
        }
        at = skip_whitespace(bytes, at + 1);
        if at >= limit {
            return None;
        }
    }
    Some(spans)
}

/// Filters `members` for top-level `"model"` fields with non-empty string values (`modelFieldsOf`).
#[must_use]
pub fn model_fields_of(bytes: &[u8], members: &[Member]) -> Vec<ModelField> {
    let mut out = Vec::new();
    for m in members {
        if m.key == "model"
            && let Some(decoded) = decoded_literal(&bytes[m.value_start..m.value_end])
            && !decoded.is_empty()
        {
            out.push(ModelField {
                decoded,
                start: m.value_start,
                end: m.value_end,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_bom_escapes_nested_models_and_strict_members() {
        let body = b"\xEF\xBB\xBF { \"messages\": [{\"model\":\"nested\"}], \"mod\\u0065l\": \"spark\\/auto\", \"model\": null }";
        let first = top_level_model(body).unwrap();
        assert_eq!(first.decoded, "spark/auto");
        assert_eq!(&body[first.start..first.end], br#""spark\/auto""#);
        assert!(has_several_top_level_models(body));

        let members = walk_top_level_members(body).unwrap();
        assert_eq!(members.len(), 3);
        let fields = model_fields_of(body, &members);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].decoded, "spark/auto");

        assert!(walk_top_level_members(br#"{"a": [1, 2,]}"#).is_none());
        assert!(walk_top_level_members(b"{\"a\": \"unterminated}").is_none());
    }

    #[test]
    fn a_value_nested_deeper_than_a_call_stack_holds_is_walked() {
        let depth = 1_000_000;
        let body = format!(
            r#"{{"a":{}{},"model":"m"}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        );
        assert_eq!(
            walk_top_level_members(body.as_bytes()).map(|members| members.len()),
            Some(2)
        );
        assert!(top_level_model(body.as_bytes()).is_some_and(|model| model.decoded == "m"));
    }
}
