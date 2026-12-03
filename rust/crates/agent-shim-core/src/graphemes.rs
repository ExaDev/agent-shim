//! The user-perceived characters of a text.

use unicode_segmentation::UnicodeSegmentation;

/// The extended grapheme clusters of `text`, so that a cut never splits an emoji or a combined accent in two.
pub fn graphemes_of(text: &str) -> Vec<&str> {
    text.graphemes(true).collect()
}

/// The first `count` extended grapheme clusters of `text` (all of them when it has fewer), read no further than that.
pub fn leading_graphemes(text: &str, count: usize) -> Vec<&str> {
    text.graphemes(true).take(count).collect()
}
