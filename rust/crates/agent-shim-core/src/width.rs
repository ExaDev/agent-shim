//! How many terminal columns a text takes, by the rules of the `string-width` package: escape sequences draw nothing, a wide character takes two columns, a combining mark or a joined emoji sequence takes the cells of the character it joins.

use crate::ansi::strip_ansi;
use crate::graphemes::graphemes_of;
use crate::unicode_tables::{
    EXTENDED_PICTOGRAPHIC, INVISIBLE, RGI_EMOJI, SPACE_SEPARATOR, SPACING_MARK, WIDE,
};

/// Whether `code` lies in one of the sorted, disjoint inclusive `ranges`.
pub(crate) fn in_ranges(ranges: &[(u32, u32)], code: u32) -> bool {
    ranges
        .binary_search_by(|&(low, high)| {
            if code < low {
                std::cmp::Ordering::Greater
            } else if code > high {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Whether `ch` takes a cell of its own: not a control, format, default-ignorable or non-spacing mark.
fn is_visible(ch: char) -> bool {
    !in_ranges(INVISIBLE, ch as u32)
}

/// The columns of one code point: two for a wide or fullwidth character, one for anything else.
fn east_asian_width(code: u32) -> usize {
    if in_ranges(WIDE, code) { 2 } else { 1 }
}

fn is_hangul_leading(code: u32) -> bool {
    matches!(code, 0x1100..=0x115F | 0xA960..=0xA97C)
}

fn is_hangul_vowel(code: u32) -> bool {
    matches!(code, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6)
}

fn is_hangul_trailing(code: u32) -> bool {
    matches!(code, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB)
}

fn is_hangul_jamo(code: u32) -> bool {
    is_hangul_leading(code) || is_hangul_vowel(code) || is_hangul_trailing(code)
}

/// Whether `segment` is a keycap or a joined sequence of two or more pictographs that a terminal draws double width although it is not in the RGI list.
fn is_double_width_non_rgi_sequence(segment: &str) -> bool {
    if segment.encode_utf16().count() > 50 {
        return false;
    }
    let mut chars = segment.chars();
    if let (Some(first), Some('\u{20E3}'), None) = (chars.next(), chars.next(), chars.next())
        && (first.is_ascii_digit() || first == '#' || first == '*')
    {
        return true;
    }
    segment.contains('\u{200D}')
        && segment
            .chars()
            .filter(|&ch| in_ranges(EXTENDED_PICTOGRAPHIC, ch as u32))
            .count()
            >= 2
}

/// The width of a cluster made of Hangul jamo, or `None` when the cluster is not made of them.
fn hangul_cluster_width(visible: &str) -> Option<usize> {
    let codes: Vec<u32> = visible
        .chars()
        .filter(|&ch| is_visible(ch))
        .map(|ch| ch as u32)
        .collect();
    if codes.is_empty() {
        return None;
    }
    let mut width = 0;
    let mut index = 0;
    while index < codes.len() {
        let code = codes[index];
        if !is_hangul_jamo(code) {
            if width == 0 {
                return None;
            }
            return Some(
                width
                    + codes[index..]
                        .iter()
                        .map(|&rest| east_asian_width(rest))
                        .sum::<usize>(),
            );
        }
        if is_hangul_leading(code)
            && codes
                .get(index + 1)
                .is_some_and(|&next| is_hangul_vowel(next))
        {
            width += 2;
            index += if codes
                .get(index + 2)
                .is_some_and(|&next| is_hangul_trailing(next))
            {
                3
            } else {
                2
            };
            continue;
        }
        width += east_asian_width(code);
        index += 1;
    }
    Some(width)
}

/// The width a cluster adds for a spacing mark or a halfwidth or fullwidth form after its first visible character.
fn trailing_width(visible: &str) -> usize {
    visible
        .chars()
        .skip(1)
        .filter(|&ch| in_ranges(SPACING_MARK, ch as u32) || ('\u{FF00}'..='\u{FFEF}').contains(&ch))
        .map(|ch| east_asian_width(ch as u32))
        .sum()
}

/// The columns `text` takes on a terminal.
pub fn string_width(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let stripped = strip_ansi(text);
    let text = stripped.as_ref();
    if text.bytes().all(|byte| (0x20..=0x7E).contains(&byte)) {
        return text.len();
    }
    let mut width = 0;
    for segment in graphemes_of(text) {
        let Some(start) = segment
            .char_indices()
            .find(|&(_, ch)| is_visible(ch))
            .map(|(index, _)| index)
        else {
            continue;
        };
        let visible = &segment[start..];
        if RGI_EMOJI.binary_search(&segment).is_ok() || is_double_width_non_rgi_sequence(segment) {
            width += 2;
            continue;
        }
        if let Some(hangul) = hangul_cluster_width(visible) {
            width += hangul;
            continue;
        }
        let first = visible.chars().next().map_or(0, |ch| ch as u32);
        width += east_asian_width(first) + trailing_width(visible);
    }
    width
}

/// Whether `ch` draws an empty cell the width of a letter: a space of any width, the Braille blank or a Hangul blank.
pub(crate) fn is_blank_cell(ch: char) -> bool {
    in_ranges(SPACE_SEPARATOR, ch as u32) || matches!(ch, '\u{2800}' | '\u{3164}' | '\u{FFA0}')
}

/// Whether `text` shows nothing a person can see: it is empty, or once its blank cells are taken out it takes no terminal column.
pub fn draws_nothing(text: &str) -> bool {
    let without_blanks: String = text.chars().filter(|&ch| !is_blank_cell(ch)).collect();
    string_width(&without_blanks) == 0
}
