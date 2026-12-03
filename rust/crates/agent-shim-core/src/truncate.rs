//! Cutting text to a number of terminal columns without splitting what a person sees as one character, and keeping the escape sequences in it.

use crate::graphemes::graphemes_of;
use crate::width::string_width;

const ESC: char = '\u{1B}';

/// The length in bytes of the escape sequence at the start of `rest`, by the statusline's own pattern: a control sequence (`ESC [` parameters, intermediates, a final byte), an operating system command (`ESC ]` up to a bell or `ESC \`, or to the end of the text or the next escape when it has no terminator) or a lone two-byte escape.
fn escape_sequence(rest: &str) -> Option<usize> {
    let after = rest.strip_prefix(ESC)?;
    let bytes = after.as_bytes();
    match bytes.first()? {
        b'[' => {
            let mut at = 1;
            while bytes
                .get(at)
                .is_some_and(|byte| (b'0'..=b'?').contains(byte))
            {
                at += 1;
            }
            while bytes
                .get(at)
                .is_some_and(|byte| (b' '..=b'/').contains(byte))
            {
                at += 1;
            }
            bytes
                .get(at)
                .filter(|byte| (b'@'..=b'~').contains(byte))
                .map(|_| 1 + at + 1)
        }
        b']' => {
            let body = &after[1..];
            let end = body.find(['\u{7}', ESC]).unwrap_or(body.len());
            let terminator = if body[end..].starts_with('\u{7}') {
                1
            } else if body[end..].starts_with("\u{1B}\\") {
                2
            } else {
                0
            };
            Some(1 + 1 + end + terminator)
        }
        byte if (b'@'..=b'Z').contains(byte) || (b'\\'..=b'_').contains(byte) => Some(2),
        _ => None,
    }
}

/// `text` split into its plain parts and its escape sequences, alternating and starting with a plain part (which may be empty).
pub(crate) fn split_on_escapes(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut plain_start = 0;
    let mut index = 0;
    while index < text.len() {
        if text[index..].starts_with(ESC)
            && let Some(length) = escape_sequence(&text[index..])
        {
            parts.push(&text[plain_start..index]);
            parts.push(&text[index..index + length]);
            index += length;
            plain_start = index;
        } else {
            index += text[index..].chars().next().map_or(1, char::len_utf8);
        }
    }
    parts.push(&text[plain_start..]);
    parts
}

/// `text` cut to the most characters that take no more than `columns` terminal columns, between characters a person sees: a wide character that would cross the limit is left out whole and a joined emoji sequence is never split. Escape sequences are kept.
pub fn truncate_to_columns(text: &str, columns: usize) -> String {
    let mut used = 0;
    let mut kept = String::new();
    for (index, part) in split_on_escapes(text).into_iter().enumerate() {
        if index % 2 == 1 {
            kept.push_str(part);
            continue;
        }
        for grapheme in graphemes_of(part) {
            used += string_width(grapheme);
            if used > columns {
                break;
            }
            kept.push_str(grapheme);
        }
    }
    kept
}

/// `text` as it is when it fits `columns`, else cut so that it and `ellipsis` together take no more than `columns`, with `ellipsis` after the cut. A limit smaller than the ellipsis leaves the ellipsis alone.
pub fn truncate_with_ellipsis(text: &str, columns: usize, ellipsis: &str) -> String {
    if string_width(text) <= columns {
        return text.to_owned();
    }
    format!(
        "{}{ellipsis}",
        truncate_to_columns(text, columns.saturating_sub(string_width(ellipsis)))
    )
}
