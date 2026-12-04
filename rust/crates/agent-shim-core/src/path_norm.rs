//! Writing the paths of directory rules the way the directory they name is written, so a rule is compared with a real directory.

use crate::path_join::{join_path, normalise, resolve_absolute};

/// Expands a leading `~` against `home`. Only a `~` alone or followed by a separator is expanded: `~other` is a literal name, not another user's home directory.
pub fn expand_tilde(value: &str, home: &str) -> String {
    if value == "~" {
        home.to_owned()
    } else if let Some(rest) = value.strip_prefix("~/") {
        // `path.join` skips an empty argument, so a bare `~/` is the home directory itself.
        if rest.is_empty() {
            normalise(home)
        } else {
            join_path(home, rest)
        }
    } else {
        value.to_owned()
    }
}

/// A directory rule's `path` as an absolute filesystem path, for comparison with a real directory: a trailing slash or a `..` segment would otherwise make a rule fail to match without a word.
pub fn normalise_rule_path(rule_path: &str, home: &str) -> String {
    resolve_absolute(&expand_tilde(rule_path, home))
}

/// True when `ancestor` is `descendant` itself or one of its parent directories. Both are expected to be normalised already.
pub fn is_ancestor_or_self(ancestor: &str, descendant: &str) -> bool {
    if ancestor == descendant {
        return true;
    }
    let with_separator = if ancestor.ends_with('/') {
        ancestor.to_owned()
    } else {
        format!("{ancestor}/")
    };
    descendant.starts_with(&with_separator)
}
