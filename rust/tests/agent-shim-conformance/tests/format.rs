//! Validates conformance corpus files, manifests, directory layout, canonical JSON formatting, and all fixture suites under `conformance/fixtures/`.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use agent_shim_core::numbers::js_number_string;
use serde_json::{Map, Value};

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
const MAX_SAFE_INTEGER_U64: u64 = 9_007_199_254_740_991;
const MAX_SAFE_INTEGER_I64: i64 = 9_007_199_254_740_991;

const NON_CASE_DIRECTORIES: &[&str] = &["fixtures", "schema", "runner"];
const ROOT_FILES: &[&str] = &[
    "README.md",
    "case.schema.json",
    "manifest.json",
    "manifest.schema.json",
    "scrub-allow.json",
];
const KINDS: &[&str] = &["function", "command", "cli", "wire", "e2e"];
const SPECIAL_NUMBER_VALUES: &[&str] = &["-0", "NaN", "Infinity", "-Infinity"];

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("conformance")
}

fn cmp_utf16(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn is_valid_name(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

fn is_valid_fn_name(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn is_valid_from(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix("recorded: ") {
        let Some((source, note)) = rest.split_once(" (") else {
            return false;
        };
        let Some(inner) = note.strip_suffix(')') else {
            return false;
        };
        return !source.is_empty()
            && source
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-'))
            && !inner.is_empty();
    }
    let Some((file, title)) = text.split_once(".test.ts: ") else {
        return false;
    };
    let Some((suite, case)) = title.split_once(" > ") else {
        return false;
    };
    !file.is_empty()
        && file
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-'))
        && !suite.is_empty()
        && !case.is_empty()
}

fn is_array_index_name(name: &str) -> bool {
    if name == "0" {
        return true;
    }
    let bytes = name.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() || bytes[0] == b'0' {
        return false;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return false;
    }
    name.parse::<u64>()
        .is_ok_and(|value| value < u64::from(u32::MAX))
}

fn is_valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
}

fn is_valid_base64(text: &str) -> bool {
    if !text.len().is_multiple_of(4) {
        return false;
    }
    let bytes = text.as_bytes();
    let pad = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let body = &bytes[..bytes.len() - pad];
    if !body
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
    {
        return false;
    }
    match pad {
        0 => true,
        1 => !body.is_empty() && b64_val(body[body.len() - 1]).is_some_and(|v| v & 0x03 == 0),
        2 => !body.is_empty() && b64_val(body[body.len() - 1]).is_some_and(|v| v & 0x0f == 0),
        _ => false,
    }
}

const fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn has_negative_zero_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            index += 1;
            continue;
        }
        if byte == b'-' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_digit()
                    || matches!(bytes[index], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                index += 1;
            }
            let token = &text[start + 1..index];
            let mantissa = token.split(['e', 'E']).next().unwrap_or("");
            if !mantissa.is_empty()
                && mantissa.contains('0')
                && mantissa.bytes().all(|ch| ch == b'0' || ch == b'.')
            {
                return true;
            }
            continue;
        }
        index += 1;
    }
    false
}

fn is_safe_integer_number(value: &Value) -> bool {
    let Some(number) = value.as_number() else {
        return false;
    };
    if let Some(signed) = number.as_i64() {
        return (-MAX_SAFE_INTEGER_I64..=MAX_SAFE_INTEGER_I64).contains(&signed);
    }
    if let Some(unsigned) = number.as_u64() {
        return unsigned <= MAX_SAFE_INTEGER_U64;
    }
    false
}

fn check_number_value(value: &Value, at: &str, problems: &mut Vec<String>) {
    let Some(number) = value.as_number() else {
        return;
    };
    if let Some(signed) = number.as_i64() {
        if !(-MAX_SAFE_INTEGER_I64..=MAX_SAFE_INTEGER_I64).contains(&signed) {
            problems.push(format!("{at}: integer exceeds Number.MAX_SAFE_INTEGER"));
        }
        return;
    }
    if let Some(unsigned) = number.as_u64() {
        if unsigned > MAX_SAFE_INTEGER_U64 {
            problems.push(format!("{at}: integer exceeds Number.MAX_SAFE_INTEGER"));
        }
        return;
    }
    if let Some(float) = number.as_f64() {
        if !float.is_finite() {
            problems.push(format!("{at}: non-finite number"));
        } else if float == float.trunc() && float.abs() > MAX_SAFE_INTEGER {
            problems.push(format!("{at}: integer exceeds Number.MAX_SAFE_INTEGER"));
        }
    }
}

fn write_js_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn write_canonical_value(value: &Value, indent: usize, out: &mut String) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => {
            if let Some(signed) = number.as_i64() {
                let _ = write!(out, "{signed}");
            } else if let Some(unsigned) = number.as_u64() {
                let _ = write!(out, "{unsigned}");
            } else if let Some(float) = number.as_f64() {
                if !float.is_finite() {
                    return Err("non-finite number cannot be serialized".to_owned());
                }
                out.push_str(&js_number_string(float));
            }
        }
        Value::String(text) => write_js_string(text, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return Ok(());
            }
            out.push_str("[\n");
            let child_indent = indent + 2;
            for (index, item) in items.iter().enumerate() {
                for _ in 0..child_indent {
                    out.push(' ');
                }
                write_canonical_value(item, child_indent, out)?;
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return Ok(());
            }
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(left, _), (right, _)| cmp_utf16(left, right));
            out.push_str("{\n");
            let child_indent = indent + 2;
            for (index, (key, member)) in entries.iter().enumerate() {
                for _ in 0..child_indent {
                    out.push(' ');
                }
                write_js_string(key, out);
                out.push_str(": ");
                write_canonical_value(member, child_indent, out)?;
                if index + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push('}');
        }
    }
    Ok(())
}

fn canonical(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical_value(value, 0, &mut out)?;
    out.push('\n');
    Ok(out)
}

#[derive(Debug, Eq, PartialEq)]
struct Selection {
    selected: Vec<String>,
    problems: Vec<String>,
}

fn select_files(root: &Path) -> Selection {
    let mut selected = Vec::new();
    let mut problems = Vec::new();

    let Ok(entries) = fs::read_dir(root) else {
        return Selection { selected, problems };
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if NON_CASE_DIRECTORIES.contains(&name.as_str()) {
                continue;
            }
            if !is_valid_name(&name) {
                problems.push(name);
                continue;
            }
            let Ok(sub_entries) = fs::read_dir(entry.path()) else {
                continue;
            };
            for sub in sub_entries.flatten() {
                let sub_name = sub.file_name().to_string_lossy().into_owned();
                if sub_name.starts_with('.') {
                    continue;
                }
                let Ok(sub_type) = sub.file_type() else {
                    continue;
                };
                let rel = format!("{name}/{sub_name}");
                if sub_type.is_dir() {
                    if !NON_CASE_DIRECTORIES.contains(&sub_name.as_str()) {
                        problems.push(rel);
                    }
                    continue;
                }
                let valid = sub_name.strip_suffix(".json").is_some_and(is_valid_name);
                if valid {
                    selected.push(rel);
                } else {
                    problems.push(rel);
                }
            }
        } else if !ROOT_FILES.contains(&name.as_str()) {
            problems.push(name);
        }
    }

    selected.sort_by(|left, right| cmp_utf16(left, right));
    problems.sort_by(|left, right| cmp_utf16(left, right));
    Selection { selected, problems }
}

fn validate_allowed_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
    at: &str,
    problems: &mut Vec<String>,
) {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            problems.push(format!("{at}: unexpected key {key:?}"));
        }
    }
}

fn decode_encoded_text(value: &Value, at: &str, problems: &mut Vec<String>) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_owned());
    }
    let Some(map) = value.as_object() else {
        problems.push(format!("{at}: expected string or codeUnits object"));
        return None;
    };
    validate_allowed_keys(map, &["codeUnits"], at, problems);
    let Some(units_val) = map.get("codeUnits") else {
        problems.push(format!("{at}: missing codeUnits"));
        return None;
    };
    let Some(units_arr) = units_val.as_array() else {
        problems.push(format!("{at}.codeUnits: expected array"));
        return None;
    };
    let mut units = Vec::with_capacity(units_arr.len());
    for (index, item) in units_arr.iter().enumerate() {
        let item_at = format!("{at}.codeUnits[{index}]");
        if !is_safe_integer_number(item) {
            problems.push(format!("{item_at}: code unit must be an integer"));
            return None;
        }
        let Some(code) = item.as_u64().and_then(|v| u16::try_from(v).ok()) else {
            problems.push(format!("{item_at}: code unit out of range 0..=65535"));
            return None;
        };
        units.push(code);
    }
    Some(String::from_utf16_lossy(&units))
}

fn encoded_text_is_empty(value: &Value) -> bool {
    if let Some(text) = value.as_str() {
        return text.is_empty();
    }
    value
        .as_object()
        .and_then(|map| map.get("codeUnits"))
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
}

fn validate_encoded_value(value: &Value, at: &str, problems: &mut Vec<String>) {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => {}
        Value::Number(_) => check_number_value(value, at, problems),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                validate_encoded_value(item, &format!("{at}[{index}]"), problems);
            }
        }
        Value::Object(map) => {
            if map.contains_key("$number") {
                validate_allowed_keys(map, &["$number"], at, problems);
                let valid = map
                    .get("$number")
                    .and_then(Value::as_str)
                    .is_some_and(|s| SPECIAL_NUMBER_VALUES.contains(&s));
                if !valid {
                    problems.push(format!("{at}.$number: invalid special number encoding"));
                }
                return;
            }
            if map.contains_key("$undefined") {
                validate_allowed_keys(map, &["$undefined"], at, problems);
                if map.get("$undefined").and_then(Value::as_bool) != Some(true) {
                    problems.push(format!("{at}.$undefined: must be true"));
                }
                return;
            }
            if map.contains_key("$object") {
                validate_allowed_keys(map, &["$object"], at, problems);
                let Some(pairs) = map.get("$object").and_then(Value::as_array) else {
                    problems.push(format!("{at}.$object: expected array of pairs"));
                    return;
                };
                let mut seen_keys = HashSet::new();
                for (index, pair) in pairs.iter().enumerate() {
                    let pair_at = format!("{at}.$object[{index}]");
                    let Some(items) = pair.as_array() else {
                        problems.push(format!("{pair_at}: expected 2-element pair"));
                        continue;
                    };
                    if items.len() != 2 {
                        problems.push(format!("{pair_at}: pair must have length 2"));
                        continue;
                    }
                    if let Some(key_name) =
                        decode_encoded_text(&items[0], &format!("{pair_at}[0]"), problems)
                    {
                        if is_array_index_name(&key_name) {
                            problems.push(format!(
                                "{pair_at}[0]: object member name {key_name:?} cannot be an array index"
                            ));
                        }
                        if !seen_keys.insert(key_name.clone()) {
                            problems.push(format!(
                                "{pair_at}[0]: repeated object member name {key_name:?}"
                            ));
                        }
                    }
                    validate_encoded_value(&items[1], &format!("{pair_at}[1]"), problems);
                }
                return;
            }
            if map.contains_key("codeUnits") {
                validate_allowed_keys(map, &["codeUnits"], at, problems);
                let _ = decode_encoded_text(value, at, problems);
                return;
            }
            for (key, member) in map {
                if key.starts_with('$') {
                    problems.push(format!("{at}: unknown special key {key:?}"));
                }
                validate_encoded_value(member, &format!("{at}.{key}"), problems);
            }
        }
    }
}

fn validate_files_entry(entry: &Value, at: &str, problems: &mut Vec<String>) {
    if entry.is_string() {
        return;
    }
    let Some(map) = entry.as_object() else {
        problems.push(format!("{at}: expected string or object"));
        return;
    };
    validate_allowed_keys(map, &["base64", "directory", "symlink"], at, problems);
    if map.len() != 1 {
        problems.push(format!("{at}: file object must specify exactly one form"));
        return;
    }
    if let Some(val) = map.get("base64") {
        let Some(text) = val.as_str() else {
            problems.push(format!("{at}.base64: expected string"));
            return;
        };
        if !is_valid_base64(text) {
            problems.push(format!("{at}.base64: invalid base64"));
        }
    } else if let Some(val) = map.get("directory") {
        if val.as_bool() != Some(true) {
            problems.push(format!("{at}.directory: must be true"));
        }
    } else if let Some(val) = map.get("symlink")
        && !val.as_str().is_some_and(|target| !target.is_empty())
    {
        problems.push(format!("{at}.symlink: must be a non-empty string"));
    }
}

fn validate_throws_message(value: &Value, at: &str, problems: &mut Vec<String>) {
    if value.is_string()
        || value
            .as_object()
            .is_some_and(|m| m.contains_key("codeUnits"))
    {
        if encoded_text_is_empty(value) {
            problems.push(format!("{at}: throws message text must be non-empty"));
        } else {
            let _ = decode_encoded_text(value, at, problems);
        }
        return;
    }
    let Some(map) = value.as_object() else {
        problems.push(format!("{at}: invalid throws.message"));
        return;
    };
    validate_allowed_keys(map, &["contains", "startsWith"], at, problems);
    if map.is_empty() {
        problems.push(format!("{at}: throws.message object cannot be empty"));
        return;
    }
    if let Some(contains) = map.get("contains") {
        let Some(items) = contains.as_array() else {
            problems.push(format!("{at}.contains: expected array"));
            return;
        };
        if items.is_empty() {
            problems.push(format!("{at}.contains: must be non-empty"));
        }
        for (index, item) in items.iter().enumerate() {
            let item_at = format!("{at}.contains[{index}]");
            if encoded_text_is_empty(item) {
                problems.push(format!("{item_at}: must be non-empty"));
            } else {
                let _ = decode_encoded_text(item, &item_at, problems);
            }
        }
    }
    if let Some(starts_with) = map.get("startsWith") {
        let sw_at = format!("{at}.startsWith");
        if encoded_text_is_empty(starts_with) {
            problems.push(format!("{sw_at}: must be non-empty"));
        } else {
            let _ = decode_encoded_text(starts_with, &sw_at, problems);
        }
    }
}

fn validate_step(step: &Value, at: &str, problems: &mut Vec<String>) {
    let Some(map) = step.as_object() else {
        problems.push(format!("{at}: expected step object"));
        return;
    };
    validate_allowed_keys(map, &["args", "expect", "fn", "select"], at, problems);
    match map.get("fn").and_then(Value::as_str) {
        Some(fn_name) if is_valid_fn_name(fn_name) => {}
        _ => problems.push(format!("{at}.fn: missing or invalid function name")),
    }
    match map.get("args").and_then(Value::as_array) {
        Some(args) => {
            for (index, arg) in args.iter().enumerate() {
                validate_encoded_value(arg, &format!("{at}.args[{index}]"), problems);
            }
        }
        None => problems.push(format!("{at}.args: expected array")),
    }
    if let Some(select) = map.get("select") {
        let Some(items) = select.as_array() else {
            problems.push(format!("{at}.select: expected array"));
            return;
        };
        if items.is_empty() {
            problems.push(format!("{at}.select: must not be empty"));
        }
        for (index, item) in items.iter().enumerate() {
            if !item.as_str().is_some_and(|s| !s.is_empty()) {
                problems.push(format!("{at}.select[{index}]: must be a non-empty string"));
            }
        }
    }
    let Some(expect) = map.get("expect").and_then(Value::as_object) else {
        problems.push(format!("{at}.expect: expected object"));
        return;
    };
    validate_allowed_keys(
        expect,
        &["throws", "value"],
        &format!("{at}.expect"),
        problems,
    );
    match (expect.get("value"), expect.get("throws")) {
        (Some(val), None) => {
            validate_encoded_value(val, &format!("{at}.expect.value"), problems);
        }
        (None, Some(throws)) => {
            let Some(throws_map) = throws.as_object() else {
                problems.push(format!("{at}.expect.throws: expected object"));
                return;
            };
            validate_allowed_keys(
                throws_map,
                &["message", "name"],
                &format!("{at}.expect.throws"),
                problems,
            );
            if !throws_map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                problems.push(format!(
                    "{at}.expect.throws.name: must be a non-empty string"
                ));
            }
            if let Some(msg) = throws_map.get("message") {
                validate_throws_message(msg, &format!("{at}.expect.throws.message"), problems);
            }
        }
        _ => problems.push(format!(
            "{at}.expect: must specify exactly one of value or throws"
        )),
    }
}

fn validate_case(case_val: &Value, index: usize, problems: &mut Vec<String>) -> Option<String> {
    let at = format!("cases[{index}]");
    let Some(map) = case_val.as_object() else {
        problems.push(format!("{at}: expected case object"));
        return None;
    };
    validate_allowed_keys(
        map,
        &["files", "from", "id", "kind", "reason", "skip", "steps"],
        &at,
        problems,
    );
    let id = match map.get("id").and_then(Value::as_str) {
        Some(id) if is_valid_name(id) => Some(id.to_owned()),
        _ => {
            problems.push(format!("{at}.id: missing or invalid id"));
            None
        }
    };
    match map.get("kind").and_then(Value::as_str) {
        Some(kind) if KINDS.contains(&kind) => {}
        _ => problems.push(format!("{at}.kind: invalid or missing kind")),
    }
    match map.get("from").and_then(Value::as_str) {
        Some(from) if is_valid_from(from) => {}
        _ => problems.push(format!("{at}.from: invalid or missing from")),
    }
    match (map.get("skip"), map.get("reason")) {
        (None, None) => {}
        (Some(skip), Some(reason)) => {
            if !matches!(skip.as_str(), Some("ts" | "rust")) {
                problems.push(format!("{at}.skip: must be \"ts\" or \"rust\""));
            }
            if !reason.as_str().is_some_and(|s| !s.is_empty()) {
                problems.push(format!("{at}.reason: must be a non-empty string"));
            }
        }
        (Some(_), None) => problems.push(format!("{at}: skip requires reason")),
        (None, Some(_)) => problems.push(format!("{at}: reason requires skip")),
    }
    if let Some(files) = map.get("files") {
        match files.as_object() {
            Some(files_map) => {
                for (path, spec) in files_map {
                    if !is_valid_relative_path(path) {
                        problems.push(format!("{at}.files: invalid path {path:?}"));
                    }
                    validate_files_entry(spec, &format!("{at}.files[{path:?}]"), problems);
                }
            }
            None => problems.push(format!("{at}.files: expected object")),
        }
    }
    match map.get("steps").and_then(Value::as_array) {
        Some(steps) if !steps.is_empty() => {
            for (step_idx, step) in steps.iter().enumerate() {
                validate_step(step, &format!("{at}.steps[{step_idx}]"), problems);
            }
        }
        _ => problems.push(format!("{at}.steps: must be a non-empty array")),
    }
    id
}

fn file_problems(bytes: &[u8]) -> (Vec<String>, Option<Value>) {
    let mut problems = Vec::new();
    let Ok(text) = std::str::from_utf8(bytes) else {
        problems.push("file is not valid UTF-8".to_owned());
        return (problems, None);
    };
    if has_negative_zero_token(text) {
        problems.push("negative zero (-0) must use { \"$number\": \"-0\" }".to_owned());
    }
    let doc: Value = match serde_json::from_str(text) {
        Ok(val) => val,
        Err(err) => {
            problems.push(format!("invalid JSON: {err}"));
            return (problems, None);
        }
    };
    match canonical(&doc) {
        Ok(expected) if expected == text => {}
        Ok(_) => problems.push("JSON text is not in canonical form".to_owned()),
        Err(err) => problems.push(err),
    }

    let Some(root) = doc.as_object() else {
        problems.push("top-level value must be an object".to_owned());
        return (problems, None);
    };
    validate_allowed_keys(root, &["cases"], "(root)", &mut problems);
    let Some(cases) = root.get("cases").and_then(Value::as_array) else {
        problems.push("cases must be an array".to_owned());
        return (problems, None);
    };
    if cases.is_empty() {
        problems.push("cases must not be empty".to_owned());
    }
    let mut ids = HashSet::new();
    for (index, case_val) in cases.iter().enumerate() {
        if let Some(id) = validate_case(case_val, index, &mut problems)
            && !ids.insert(id.clone())
        {
            problems.push(format!("duplicate case id {id:?}"));
        }
    }
    (problems, Some(doc))
}

fn manifest_problems(bytes: &[u8]) -> (Vec<String>, Option<Value>) {
    let mut problems = Vec::new();
    let Ok(text) = std::str::from_utf8(bytes) else {
        problems.push("manifest is not valid UTF-8".to_owned());
        return (problems, None);
    };
    if has_negative_zero_token(text) {
        problems.push("manifest contains -0".to_owned());
    }
    let doc: Value = match serde_json::from_str(text) {
        Ok(val) => val,
        Err(err) => {
            problems.push(format!("invalid JSON: {err}"));
            return (problems, None);
        }
    };
    match canonical(&doc) {
        Ok(expected) if expected == text => {}
        Ok(_) => problems.push("manifest JSON is not in canonical form".to_owned()),
        Err(err) => problems.push(err),
    }
    let Some(root) = doc.as_object() else {
        problems.push("manifest top-level must be an object".to_owned());
        return (problems, None);
    };
    validate_allowed_keys(root, &["files"], "(root)", &mut problems);
    let Some(files) = root.get("files").and_then(Value::as_object) else {
        problems.push("manifest.files must be an object".to_owned());
        return (problems, None);
    };
    if files.is_empty() {
        problems.push("manifest.files must not be empty".to_owned());
    }
    for (rel, entry) in files {
        let Some((kind, file_part)) = rel.split_once('/') else {
            problems.push(format!("manifest path {rel:?} must be <kind>/<name>.json"));
            continue;
        };
        if !KINDS.contains(&kind)
            || file_part.contains('/')
            || !file_part.strip_suffix(".json").is_some_and(is_valid_name)
        {
            problems.push(format!(
                "manifest path {rel:?} has invalid kind or filename"
            ));
        }
        let at = format!("files[{rel:?}]");
        let Some(entry_map) = entry.as_object() else {
            problems.push(format!("{at}: expected object"));
            continue;
        };
        validate_allowed_keys(entry_map, &["cases", "skip"], &at, &mut problems);
        let Some(cases_val) = entry_map.get("cases") else {
            problems.push(format!("{at}.cases: missing"));
            continue;
        };
        if !is_safe_integer_number(cases_val) || cases_val.as_i64().is_none_or(|count| count < 1) {
            problems.push(format!("{at}.cases: must be a positive safe integer"));
        }
        let Some(skip_map) = entry_map.get("skip").and_then(Value::as_object) else {
            problems.push(format!("{at}.skip: expected object"));
            continue;
        };
        validate_allowed_keys(
            skip_map,
            &["rust", "ts"],
            &format!("{at}.skip"),
            &mut problems,
        );
        for impl_name in ["rust", "ts"] {
            let Some(arr) = skip_map.get(impl_name).and_then(Value::as_array) else {
                problems.push(format!("{at}.skip.{impl_name}: missing array"));
                continue;
            };
            let mut prev: Option<&str> = None;
            for item in arr {
                let Some(id) = item.as_str() else {
                    problems.push(format!("{at}.skip.{impl_name}: id must be string"));
                    continue;
                };
                if !is_valid_name(id) {
                    problems.push(format!("{at}.skip.{impl_name}: malformed id {id:?}"));
                }
                if let Some(previous) = prev
                    && cmp_utf16(previous, id) != std::cmp::Ordering::Less
                {
                    problems.push(format!(
                        "{at}.skip.{impl_name}: ids must be strictly ascending ({previous:?}, {id:?})"
                    ));
                }
                prev = Some(id);
            }
        }
    }
    (problems, Some(doc))
}

fn load_corpus(root: &Path) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let selection = select_files(root);
    for problem in selection.problems {
        problems.push(format!("unexpected entry: {problem}"));
    }
    let manifest_bytes = match fs::read(root.join("manifest.json")) {
        Ok(bytes) => bytes,
        Err(err) => {
            problems.push(format!("cannot read manifest.json: {err}"));
            return Err(problems);
        }
    };
    let (manifest_errs, manifest_doc) = manifest_problems(&manifest_bytes);
    problems.extend(manifest_errs);

    let mut seen_ids = HashSet::new();
    let mut actual_summary: Map<String, Value> = Map::new();

    for rel in &selection.selected {
        let Some((dir_kind, _)) = rel.split_once('/') else {
            problems.push(format!("{rel}: missing kind directory"));
            continue;
        };
        if !KINDS.contains(&dir_kind) {
            problems.push(format!("{rel}: unknown kind directory {dir_kind:?}"));
        }
        let Ok(bytes) = fs::read(root.join(rel)) else {
            problems.push(format!("{rel}: cannot read"));
            continue;
        };
        let (file_errs, doc_opt) = file_problems(&bytes);
        for err in file_errs {
            problems.push(format!("{rel}: {err}"));
        }
        let Some(doc) = doc_opt else {
            continue;
        };
        let Some(cases) = doc.get("cases").and_then(Value::as_array) else {
            continue;
        };
        let mut ts_skips = Vec::new();
        let mut rust_skips = Vec::new();
        for case_val in cases {
            if let Some(id) = case_val.get("id").and_then(Value::as_str)
                && !seen_ids.insert(id.to_owned())
            {
                problems.push(format!("{rel}: duplicate case id across corpus: {id:?}"));
            }
            if case_val.get("kind").and_then(Value::as_str) != Some(dir_kind) {
                problems.push(format!(
                    "{rel}: case kind does not match directory {dir_kind:?}"
                ));
            }
            match case_val.get("skip").and_then(Value::as_str) {
                Some("ts") => {
                    if let Some(id) = case_val.get("id").and_then(Value::as_str) {
                        ts_skips.push(id.to_owned());
                    }
                }
                Some("rust") => {
                    if let Some(id) = case_val.get("id").and_then(Value::as_str) {
                        rust_skips.push(id.to_owned());
                    }
                }
                _ => {}
            }
        }
        ts_skips.sort_by(|left, right| cmp_utf16(left, right));
        rust_skips.sort_by(|left, right| cmp_utf16(left, right));
        let mut summary = Map::new();
        summary.insert("cases".to_owned(), Value::from(cases.len() as u64));
        let mut skip_obj = Map::new();
        skip_obj.insert(
            "rust".to_owned(),
            Value::Array(rust_skips.into_iter().map(Value::String).collect()),
        );
        skip_obj.insert(
            "ts".to_owned(),
            Value::Array(ts_skips.into_iter().map(Value::String).collect()),
        );
        summary.insert("skip".to_owned(), Value::Object(skip_obj));
        actual_summary.insert(rel.clone(), Value::Object(summary));
    }

    if let Some(manifest) = manifest_doc
        && let Some(manifest_files) = manifest.get("files").and_then(Value::as_object)
    {
        let manifest_keys: BTreeSet<&String> = manifest_files.keys().collect();
        let actual_keys: BTreeSet<&String> = actual_summary.keys().collect();
        for missing in actual_keys.difference(&manifest_keys) {
            problems.push(format!("manifest omits file {missing}"));
        }
        for absent in manifest_keys.difference(&actual_keys) {
            problems.push(format!("manifest lists absent file {absent}"));
        }
        for (rel, expected_entry) in &actual_summary {
            if let Some(found_entry) = manifest_files.get(rel)
                && found_entry != expected_entry
            {
                problems.push(format!("manifest entry for {rel} differs from file"));
            }
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    paths.sort();
    paths
}

#[test]
fn invalid_case_fixtures_are_refused() {
    let paths = sorted_entries(&corpus_root().join("fixtures").join("invalid-cases"));
    assert_eq!(paths.len(), 58);
    for path in paths {
        let bytes = fs::read(&path).expect("read fixture");
        let (problems, _) = file_problems(&bytes);
        assert!(
            !problems.is_empty(),
            "expected problems for invalid fixture {}",
            path.display()
        );
    }
}

#[test]
fn repaired_and_valid_case_fixtures_pass() {
    let repaired = sorted_entries(&corpus_root().join("fixtures").join("repaired-cases"));
    assert_eq!(repaired.len(), 58);
    let valid = sorted_entries(&corpus_root().join("fixtures").join("valid-cases"));
    assert_eq!(valid.len(), 4);
    for path in repaired.into_iter().chain(valid) {
        let bytes = fs::read(&path).expect("read fixture");
        let (problems, _) = file_problems(&bytes);
        assert!(
            problems.is_empty(),
            "unexpected problems for {}: {problems:?}",
            path.display()
        );
    }
}

#[test]
fn manifest_fixtures_agree_with_validation() {
    let manifests = corpus_root().join("fixtures").join("manifests");
    let invalid = sorted_entries(&manifests.join("invalid"));
    assert_eq!(invalid.len(), 14);
    for path in invalid {
        let bytes = fs::read(&path).expect("read invalid manifest");
        let (problems, _) = manifest_problems(&bytes);
        assert!(
            !problems.is_empty(),
            "expected problems for invalid manifest {}",
            path.display()
        );
    }
    let repaired = sorted_entries(&manifests.join("repaired"));
    assert_eq!(repaired.len(), 14);
    let valid = sorted_entries(&manifests.join("valid"));
    assert_eq!(valid.len(), 2);
    for path in repaired.into_iter().chain(valid) {
        let bytes = fs::read(&path).expect("read valid manifest");
        let (problems, _) = manifest_problems(&bytes);
        assert!(
            problems.is_empty(),
            "unexpected problems for {}: {problems:?}",
            path.display()
        );
    }
}

#[test]
fn corpus_fixtures_load_only_when_repaired() {
    let corpora = corpus_root().join("fixtures").join("corpora");
    let invalid = sorted_entries(&corpora.join("invalid"));
    assert_eq!(invalid.len(), 8);
    for dir in invalid {
        assert!(
            load_corpus(&dir).is_err(),
            "expected load_corpus error for {}",
            dir.display()
        );
    }
    let repaired = sorted_entries(&corpora.join("repaired"));
    assert_eq!(repaired.len(), 8);
    for dir in repaired {
        load_corpus(&dir)
            .unwrap_or_else(|errs| panic!("expected repaired {} to load: {errs:?}", dir.display()));
    }
}

#[test]
fn loader_selection_matches_expected_output() {
    let base = corpus_root().join("fixtures").join("loader-selection");
    let got = select_files(&base.join("tree"));
    let expected: Value = serde_json::from_str(
        &fs::read_to_string(base.join("expected.json")).expect("read expected.json"),
    )
    .expect("parse expected.json");
    let expected_selected: Vec<String> = expected["selected"]
        .as_array()
        .expect("selected array")
        .iter()
        .map(|val| val.as_str().expect("str").to_owned())
        .collect();
    let expected_problems: Vec<String> = expected["problems"]
        .as_array()
        .expect("problems array")
        .iter()
        .map(|val| val.as_str().expect("str").to_owned())
        .collect();
    assert_eq!(got.selected, expected_selected);
    assert_eq!(got.problems, expected_problems);
}

#[test]
fn text_forms_pairs_match_utf16_code_units() {
    let pairs_path = corpus_root()
        .join("fixtures")
        .join("text-forms")
        .join("pairs.json");
    let raw = fs::read_to_string(pairs_path).expect("read pairs.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse pairs.json");
    assert_eq!(canonical(&doc).expect("canonical pairs"), raw);
    let pairs = doc["pairs"].as_array().expect("pairs array");
    assert_eq!(pairs.len(), 6);
    for pair in pairs {
        let text = pair["text"].as_str().expect("text");
        let units: Vec<u16> = pair["codeUnits"]
            .as_array()
            .expect("codeUnits")
            .iter()
            .map(|item| u16::try_from(item.as_u64().expect("u64")).expect("u16"))
            .collect();
        let encoded: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(encoded, units);
    }
}

#[test]
fn real_conformance_corpus_is_valid_and_matches_manifest() {
    load_corpus(&corpus_root())
        .unwrap_or_else(|errs| panic!("conformance corpus validation failed: {errs:?}"));
}
