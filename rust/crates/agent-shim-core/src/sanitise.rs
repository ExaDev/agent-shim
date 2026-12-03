//! Making text read from the machine safe to draw.

use crate::truncate::split_on_escapes;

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
fn is_js_space(ch: char) -> bool {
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
