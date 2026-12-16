//! Re-pointing `file` and `keychain` credential sources when a `--move`
//! relocates an identity directory and token file, and detecting unrewritable
//! path/service references inside `command`, `op`, or unreadable files.

use serde_json::Value;

use crate::path_join::{dirname, join_path, normalise};

/// A path moved from `from` to `to` during `identity rename --move`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedPlace {
    pub from: String,
    pub to: String,
}

/// Every filesystem path and Keychain service name moved by `--move`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedPaths {
    pub tokens: Vec<MovedPlace>,
    pub directories: Vec<MovedPlace>,
    pub from_service: String,
    pub to_service: String,
    pub home: String,
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, base)| base)
}

/// Returns `place` plus (if its parent resolves differently through a symlink)
/// the spelling with resolved parent directories.
#[must_use]
pub fn places_through_real_parent(
    place: &MovedPlace,
    realpath: &dyn Fn(&str) -> String,
) -> Vec<MovedPlace> {
    let real_from = join_path(&realpath(&dirname(&place.from)), basename(&place.from));
    let real_to = join_path(&realpath(&dirname(&place.to)), basename(&place.to));
    if real_from == place.from && real_to == place.to {
        vec![place.clone()]
    } else {
        vec![
            place.clone(),
            MovedPlace {
                from: real_from,
                to: real_to,
            },
        ]
    }
}

fn expand_home_path(raw: &str, home: &str) -> (String, bool) {
    if raw == "~" {
        (normalise(home), true)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        (join_path(&normalise(home), rest), true)
    } else {
        (normalise(raw), false)
    }
}

fn format_with_home_preference(abs: &str, had_tilde: bool, home: &str) -> String {
    if !had_tilde {
        return abs.to_owned();
    }
    let home_norm = normalise(home);
    if abs == home_norm {
        "~".to_owned()
    } else if let Some(rel) = abs.strip_prefix(&format!("{home_norm}/")) {
        format!("~/{rel}")
    } else {
        abs.to_owned()
    }
}

fn repoint_file_path(raw: &str, moved: &MovedPaths) -> Option<String> {
    let (expanded, had_tilde) = expand_home_path(raw, &moved.home);
    for tok in &moved.tokens {
        if expanded == normalise(&tok.from) {
            let formatted =
                format_with_home_preference(&normalise(&tok.to), had_tilde, &moved.home);
            return (formatted != raw).then_some(formatted);
        }
    }
    for dir in &moved.directories {
        let dir_from = normalise(&dir.from);
        let dir_to = normalise(&dir.to);
        if expanded == dir_from {
            let formatted = format_with_home_preference(&dir_to, had_tilde, &moved.home);
            return (formatted != raw).then_some(formatted);
        }
        if let Some(rest) = expanded.strip_prefix(&format!("{dir_from}/")) {
            let formatted =
                format_with_home_preference(&join_path(&dir_to, rest), had_tilde, &moved.home);
            return (formatted != raw).then_some(formatted);
        }
    }
    None
}

/// Rewrites `file` and `keychain` entries in `sources` referencing moved paths
/// or `from_service`; returns `None` when nothing in `sources` changed.
#[must_use]
pub fn repointed_sources(sources: &[Value], moved: &MovedPaths) -> Option<Vec<Value>> {
    let mut changed = false;
    let mut next = Vec::with_capacity(sources.len());

    for source in sources {
        let Some(obj) = source.as_object() else {
            next.push(source.clone());
            continue;
        };
        let mut updated = obj.clone();
        if let Some(file) = obj.get("file").and_then(Value::as_str)
            && let Some(new_file) = repoint_file_path(file, moved)
        {
            updated.insert("file".to_owned(), Value::String(new_file));
            changed = true;
        }
        if let Some(kc) = updated.get_mut("keychain").and_then(Value::as_object_mut)
            && kc.get("service").and_then(Value::as_str) == Some(moved.from_service.as_str())
        {
            kc.insert(
                "service".to_owned(),
                Value::String(moved.to_service.clone()),
            );
            changed = true;
        }
        next.push(Value::Object(updated));
    }

    changed.then_some(next)
}

fn is_name_boundary_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '@' | '-')
}

fn contains_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_name_boundary_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_name_boundary_char(c));
        if before_ok && after_ok {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Whether `text` names any moved token path, directory path (including `~`,
/// `$HOME`, `${HOME}` spellings), or the former Keychain service at word boundaries.
#[must_use]
pub fn names_moved_path(text: &str, moved: &MovedPaths) -> bool {
    if contains_bounded(text, &moved.from_service) {
        return true;
    }
    let home_norm = normalise(&moved.home);
    let home_prefix = format!("{home_norm}/");

    for place in moved.tokens.iter().chain(moved.directories.iter()) {
        if contains_bounded(text, &place.from) {
            return true;
        }
        let norm_from = normalise(&place.from);
        if norm_from != place.from && contains_bounded(text, &norm_from) {
            return true;
        }
        if let Some(rel) = norm_from.strip_prefix(&home_prefix) {
            for prefix in ["~", "$HOME", "${HOME}"] {
                let candidate = format!("{prefix}/{rel}");
                if contains_bounded(text, &candidate) {
                    return true;
                }
            }
        } else if norm_from == home_norm {
            for candidate in ["~", "$HOME", "${HOME}"] {
                if contains_bounded(text, candidate) {
                    return true;
                }
            }
        }
    }
    false
}
