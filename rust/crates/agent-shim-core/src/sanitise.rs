//! Making text read from the machine safe to draw.

use crate::graphemes::graphemes_of;
use crate::truncate::split_on_escapes;
use crate::unicode_tables::{FORMAT, INVISIBLE, SPACE_SEPARATOR};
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

/// What JavaScript's `trim` removes from either end and its `\s` matches: the white space and line terminator characters of the language, which are not the same set as Unicode's `White_Space` (the next-line control is not among them).
pub(crate) fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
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
        .take_while(|ch| (FIRST_TAG..=LAST_TAG_LETTER).contains(*ch))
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

/// Whether `ch` separates words in text from a program: the white space controls (tab, line feed, vertical tab, form feed, carriage return and the next-line control) and the line and paragraph separators.
fn is_word_separator(ch: char) -> bool {
    matches!(ch, '\u{9}'..='\u{d}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// Whether `text` holds a character that could show something: not a control, a format character, a space or separator, a nonspacing or enclosing mark, a default-ignorable character or the braille blank. A text that holds none always cleans to nothing.
pub fn could_show_something(text: &str) -> bool {
    text.chars().any(|ch| {
        let code = ch as u32;
        !in_ranges(INVISIBLE, code)
            && !in_ranges(SPACE_SEPARATOR, code)
            && !matches!(ch, '\u{2028}' | '\u{2029}' | '\u{2800}')
    })
}

/// What an extra command printed as the line it is drawn as: its escape sequences removed first, whole; the text split where white space controls or separators stand; each piece that could show something cleaned to what a person would see; the pieces that survive joined by a plain space; and the whole cut to `MAX_DISPLAY_TEXT_CHARS` as other display text from outside the statusline is. Reading stops once the words so far hold more than that many characters, since nothing after them can show.
pub fn bounded_visible_words(text: &str) -> String {
    let stripped = strip_escape_sequences(text);
    let mut words: Vec<String> = Vec::new();
    for piece in stripped
        .split(is_word_separator)
        .filter(|piece| !piece.is_empty())
    {
        if graphemes_of(&words.join(" ")).len() > MAX_DISPLAY_TEXT_CHARS {
            break;
        }
        if !could_show_something(piece) {
            continue;
        }
        let word = visible_display_text(piece);
        if !word.is_empty() {
            words.push(word);
        }
    }
    bounded_display_text(&words.join(" "))
}
