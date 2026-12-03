//! Every piece of text the statusline writes in words, by stable id and language.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::Value;

/// The catalogues, one object of texts by id for each language.
static CATALOGUES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/statusline-messages.json")).unwrap_or(Value::Null)
});

/// Stands in for a value while a message is written, so the words either side of it can be painted and the value left as it is.
pub const VALUE_MARK: char = '\u{1}';

/// Why a message could not be written: the TypeScript raises a `TypeError` for each.
#[derive(Debug, PartialEq, Eq)]
pub struct MessageError(pub String);

/// The text of the message `id` in `language`, or `None` when there is no such message.
pub fn pattern(language: &str, id: &str) -> Option<&'static str> {
    CATALOGUES.get(language)?.get(id)?.as_str()
}

/// `pattern` with each `{name}` replaced by its value. A placeholder with no value is a defect in the caller or the catalogue, and fails loudly rather than drawing a gap.
pub fn fill_placeholders(
    pattern: &str,
    values: &BTreeMap<String, String>,
) -> Result<String, MessageError> {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let name_length = after
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            .count();
        if name_length > 0 && after[name_length..].starts_with('}') {
            let name = &after[..name_length];
            let value = values.get(name).ok_or_else(|| {
                MessageError(format!(
                    "message \"{pattern}\" needs a value for {{{name}}}"
                ))
            })?;
            out.push_str(&rest[..open]);
            out.push_str(value);
            rest = &after[name_length + 1..];
        } else {
            out.push_str(&rest[..=open]);
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// The message `id` in `language`, with the values for its placeholders.
pub fn translate(
    language: &str,
    id: &str,
    values: &BTreeMap<String, String>,
) -> Result<String, MessageError> {
    let message = pattern(language, id).ok_or_else(|| MessageError(format!("no message {id}")))?;
    fill_placeholders(message, values)
}

/// `text` passed through `paint` without the spaces at either end, which are left unpainted, so that a colour never runs into the space that separates a label from its value; nothing at all is painted when only spaces are left.
pub fn paint_core(text: &str, paint: &dyn Fn(&str) -> String) -> String {
    let core = text.trim();
    if core.is_empty() {
        return text.to_owned();
    }
    let start = text.find(core).unwrap_or(0);
    format!(
        "{}{}{}",
        &text[..start],
        paint(core),
        &text[start + core.len()..]
    )
}

/// `message`, which holds `VALUE_MARK` exactly once where the value goes, with `value` in its place and the words before and after it painted (see `paint_core`).
pub fn around_value(
    message: &str,
    value: &str,
    paint: &dyn Fn(&str) -> String,
) -> Result<String, MessageError> {
    let sides: Vec<&str> = message.split(VALUE_MARK).collect();
    let [before, after] = sides.as_slice() else {
        return Err(MessageError(format!(
            "message \"{message}\" must hold the value mark exactly once, and holds it {} times",
            sides.len() - 1
        )));
    };
    Ok(format!(
        "{}{value}{}",
        paint_core(before, paint),
        paint_core(after, paint)
    ))
}

/// The messages whose words are painted around a value that keeps its own colour, each with the placeholder its value fills and whether it also names a count.
const AROUND_MESSAGES: [(&str, &str, bool); 5] = [
    ("sessionTime.started", "time", false),
    ("sessionTime.lastReply", "ago", false),
    ("addedDirs.label", "dirs", false),
    ("skills.label", "names", true),
    ("mcp.label", "names", true),
];

/// The message `id` with `value` where its value goes and its words painted by `paint`; a message that names a count takes it as `count`, which is a defect in the caller when it is missing.
pub fn write_around(
    language: &str,
    id: &str,
    value: &str,
    paint: &dyn Fn(&str) -> String,
    count: Option<&str>,
) -> Result<String, MessageError> {
    let Some((_, placeholder, counted)) = AROUND_MESSAGES.iter().find(|(known, _, _)| *known == id)
    else {
        return Err(MessageError(format!("no around-value message {id}")));
    };
    if *counted && count.is_none() {
        return Err(MessageError(format!(
            "message \"{id}\" names a count, and none was given"
        )));
    }
    let mut values = BTreeMap::from([((*placeholder).to_owned(), VALUE_MARK.to_string())]);
    if *counted {
        values.insert("count".to_owned(), count.unwrap_or_default().to_owned());
    }
    around_value(&translate(language, id, &values)?, value, paint)
}
