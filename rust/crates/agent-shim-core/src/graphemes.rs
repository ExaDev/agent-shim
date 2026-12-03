//! The user-perceived characters of a text.

use unicode_segmentation::UnicodeSegmentation;

/// The extended grapheme clusters of `text`, so that a cut never splits an emoji or a combined accent in two.
pub fn graphemes_of(text: &str) -> Vec<&str> {
    text.graphemes(true).collect()
}
