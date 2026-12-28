//! Escape sequences in text: removing them, as the `strip-ansi` package does.

use std::borrow::Cow;

const ESC: char = '\u{1B}';
const CSI_8BIT: char = '\u{9B}';

/// The length in bytes of a string terminator at the start of `rest` (`BEL`, `ESC \` or the eight-bit one).
fn string_terminator(rest: &str) -> Option<usize> {
    if rest.starts_with('\u{7}') || rest.starts_with('\u{9C}') {
        return rest.chars().next().map(char::len_utf8);
    }
    rest.starts_with("\u{1B}\\").then_some(2)
}

/// An operating system command: `ESC ]`, text free of terminator characters, then a terminator. The length of the whole.
fn operating_system_command(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix("\u{1B}]")?;
    let end = body
        .find(['\u{7}', '\u{1B}', '\u{9C}'])
        .unwrap_or(body.len());
    string_terminator(&body[end..]).map(|terminator| 2 + end + terminator)
}

/// How many ASCII digits, at most `most`, start `bytes`.
fn digits(bytes: &[u8], most: usize) -> usize {
    bytes
        .iter()
        .take(most)
        .take_while(|byte| byte.is_ascii_digit())
        .count()
}

/// Whether `byte` can end a control sequence: a digit or one of the final characters `ansi-regex` lists.
fn is_final(byte: u8) -> bool {
    byte.is_ascii_digit()
        || matches!(byte, b'A'..=b'P' | b'R'..=b'T' | b'Z' | b'c' | b'f'..=b'n' | b'q'..=b'u' | b'y' | b'=' | b'>' | b'<' | b'~')
}

/// The groups `(?:[;:]\d{0,4})*` and then the final character, as a regular expression engine would try them: the longest repetition first, backing off to fewer. The end of the match.
fn groups_then_final(bytes: &[u8], at: usize) -> Option<usize> {
    if matches!(bytes.get(at), Some(b';' | b':')) {
        for taken in (0..=digits(&bytes[at + 1..], 4)).rev() {
            if let Some(end) = groups_then_final(bytes, at + 1 + taken) {
                return Some(end);
            }
        }
    }
    bytes
        .get(at)
        .copied()
        .filter(|&byte| is_final(byte))
        .map(|_| at + 1)
}

/// A control sequence: `ESC` or the eight-bit introducer, punctuation, an optional parameter list and a final character. The length of the whole.
fn control_sequence(rest: &str) -> Option<usize> {
    let introducer = rest
        .chars()
        .next()
        .filter(|&ch| ch == ESC || ch == CSI_8BIT)?;
    let bytes = rest.as_bytes();
    let mut at = introducer.len_utf8();
    while matches!(
        bytes.get(at),
        Some(b'[' | b']' | b'(' | b')' | b'#' | b';' | b'?')
    ) {
        at += 1;
    }
    // The punctuation is greedy but a regular expression engine backs off from it too, so the parameters are tried after each shorter run as well.
    let punctuation_end = at;
    let start = introducer.len_utf8();
    for from in (start..=punctuation_end).rev() {
        for lead in (1..=digits(&bytes[from..], 4)).rev() {
            if let Some(end) = groups_then_final(bytes, from + lead) {
                return Some(end);
            }
        }
        if bytes.get(from).copied().is_some_and(is_final) {
            return Some(from + 1);
        }
    }
    None
}

/// `text` without the escape sequences that `strip-ansi` removes.
pub fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains(ESC) && !text.contains(CSI_8BIT) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        if let Some(length) = operating_system_command(rest).or_else(|| control_sequence(rest)) {
            index += length;
        } else {
            let length = rest.chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..length]);
            index += length;
        }
    }
    Cow::Owned(out)
}
