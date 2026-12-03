//! Making text read from the machine safe to draw.

use crate::graphemes::graphemes_of;
use crate::truncate::split_on_escapes;
use crate::unicode_tables::FORMAT;
use crate::width::{draws_nothing, in_ranges, is_blank_cell};

/// `text` with its escape sequences removed, each whole.
pub fn strip_escape_sequences(text: &str) -> String {
    split_on_escapes(text).into_iter().step_by(2).collect()
}

/// Whether `ch` is a control character, or one that reorders or isolates bidirectional text and so can make a path read as another.
fn is_control_or_bidi(ch: char) -> bool {
    matches!(ch, '\u{0}'..='\u{1F}' | '\u{7F}'..='\u{9F}' | '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{206A}'..='\u{206F}')
}

/// `text` with the escape sequences, control characters and bidirectional controls removed, so a name read from the machine cannot move the cursor, recolour the line or disguise itself in the statusline.
pub fn sanitise_display_text(text: &str) -> String {
    strip_escape_sequences(text)
        .chars()
        .filter(|&ch| !is_control_or_bidi(ch))
        .collect()
}

/// The most characters of text that comes from outside the statusline (a model name, an output style, an advisor): longer than any real identifier, and short enough not to crowd the header line.
pub const MAX_DISPLAY_TEXT_CHARS: usize = 80;

/// What JavaScript's `trim` removes from either end.
pub(crate) fn is_js_space(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

/// `text` made safe as `sanitise_display_text` does, trimmed, and cut to `MAX_DISPLAY_TEXT_CHARS` graphemes so a cut never splits one. Empty when nothing is left.
pub fn bounded_display_text(text: &str) -> String {
    let safe = sanitise_display_text(text);
    let cut: String =
        crate::graphemes::leading_graphemes(safe.trim_matches(is_js_space), MAX_DISPLAY_TEXT_CHARS)
            .concat();
    cut.trim_matches(is_js_space).to_owned()
}

const ZERO_WIDTH_NON_JOINER: char = '\u{200C}';
const ZERO_WIDTH_JOINER: char = '\u{200D}';
const BLACK_FLAG: char = '\u{1F3F4}';
const FIRST_TAG: char = '\u{E0020}';
const LAST_TAG_LETTER: char = '\u{E007E}';
const CANCEL_TAG: char = '\u{E007F}';

/// The Hangul jamo that make up a syllable, other than the two fillers: modern and archaic jamo, and their extension blocks.
fn is_hangul_jamo(ch: char) -> bool {
    matches!(ch, '\u{1100}'..='\u{115E}' | '\u{1161}'..='\u{11FF}' | '\u{A960}'..='\u{A97F}' | '\u{D7B0}'..='\u{D7FF}')
}

/// The length of the flag or region emoji drawn as a tag sequence that starts at `chars[0]`: a black flag, tag letters spelling the region and the tag that cancels them. Its tag characters are format characters, but they are what makes the flag a particular one.
fn tag_sequence_length(chars: &[char]) -> Option<usize> {
    if chars.first() != Some(&BLACK_FLAG) {
        return None;
    }
    let letters = chars[1..]
        .iter()
        .take_while(|ch| (FIRST_TAG..=LAST_TAG_LETTER).contains(ch))
        .count();
    (letters > 0 && chars.get(1 + letters) == Some(&CANCEL_TAG)).then_some(letters + 2)
}

/// `text` as a person would see it: `sanitise_display_text`, then invisible format characters and separators removed (a space of any width becomes a plain space, a line separator goes), edge spaces trimmed, and anything left that draws nothing dropped.
pub fn visible_display_text(text: &str) -> String {
    let without_separators: Vec<char> = sanitise_display_text(text)
        .chars()
        .filter(|ch| !matches!(ch, '\u{2028}' | '\u{2029}'))
        .collect();
    let blanks_as_spaces: Vec<char> = without_separators
        .iter()
        .map(|&ch| {
            if ch != ' ' && is_blank_cell(ch) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let fillers_as_spaces: Vec<char> = blanks_as_spaces
        .iter()
        .enumerate()
        .map(|(at, &ch)| {
            let standalone = matches!(ch, '\u{115F}' | '\u{1160}')
                && !at
                    .checked_sub(1)
                    .is_some_and(|before| is_hangul_jamo(blanks_as_spaces[before]))
                && !blanks_as_spaces
                    .get(at + 1)
                    .is_some_and(|&after| is_hangul_jamo(after));
            if standalone { ' ' } else { ch }
        })
        .collect();
    let mut cleaned = String::new();
    let mut at = 0;
    while at < fillers_as_spaces.len() {
        let ch = fillers_as_spaces[at];
        if let Some(length) = tag_sequence_length(&fillers_as_spaces[at..]) {
            cleaned.extend(&fillers_as_spaces[at..at + length]);
            at += length;
            continue;
        }
        if ch == ZERO_WIDTH_NON_JOINER || ch == ZERO_WIDTH_JOINER || !in_ranges(FORMAT, ch as u32) {
            cleaned.push(ch);
        }
        at += 1;
    }
    let mut kept = String::new();
    for grapheme in graphemes_of(&cleaned) {
        let body = grapheme.strip_prefix(' ').unwrap_or(grapheme);
        let space = if body.len() == grapheme.len() {
            ""
        } else {
            " "
        };
        let drawn = if draws_nothing(body) { space } else { grapheme };
        kept.push_str(drawn);
    }
    kept.trim_matches(is_js_space).to_owned()
}
