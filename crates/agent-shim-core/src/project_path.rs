//! How the statusline names the project and the directories added to a session.

use crate::sanitise::sanitise_display_text;

/// The most added directories the statusline names; the rest are counted.
pub const MAX_ADDED_DIRS_SHOWN: usize = 5;

/// The longest an added directory's name is drawn, in UTF-16 code units; a longer name ends in an ellipsis.
pub const MAX_ADDED_DIR_NAME_CHARS: usize = 24;

fn is_separator(ch: char) -> bool {
    ch == '/' || ch == '\\'
}

fn segments_of(text: &str) -> Vec<&str> {
    text.split(is_separator)
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn starts_with_separator(text: &str) -> bool {
    text.starts_with(is_separator)
}

fn starts_with_drive(text: &str) -> bool {
    let mut chars = text.chars();
    matches!((chars.next(), chars.next(), chars.next()), (Some(letter), Some(':'), Some(separator)) if letter.is_ascii_alphabetic() && is_separator(separator))
}

/// How many trailing directories of the working directory the project shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathLevels {
    Last(usize),
    Full,
}

/// A working directory as the statusline names the project: its last `levels` directories, or all of it for `Full`. Windows drive and UNC paths are normalised to forward slashes.
pub fn format_project_path(cwd: &str, levels: PathLevels) -> String {
    let safe = sanitise_display_text(cwd);
    let segments = segments_of(&safe);
    match levels {
        PathLevels::Last(count) => {
            let shown = segments[segments.len().saturating_sub(count)..].join("/");
            if !shown.is_empty() {
                shown
            } else if starts_with_separator(&safe) {
                "/".to_owned()
            } else {
                safe
            }
        }
        PathLevels::Full => {
            let mut leading = safe.chars();
            let is_unc = matches!((leading.next(), leading.next()), (Some(first), Some(second)) if is_separator(first) && is_separator(second));
            if is_unc {
                return if segments.is_empty() {
                    "//".to_owned()
                } else {
                    format!("//{}", segments.join("/"))
                };
            }
            if starts_with_drive(&safe) {
                let joined = segments.join("/");
                return if segments.len() == 1 {
                    format!("{joined}/")
                } else {
                    joined
                };
            }
            if starts_with_separator(&safe) {
                return if segments.is_empty() {
                    "/".to_owned()
                } else {
                    format!("/{}", segments.join("/"))
                };
            }
            let joined = segments.join("/");
            if joined.is_empty() { safe } else { joined }
        }
    }
}

fn basename_of(dir: &str) -> &str {
    segments_of(dir).last().copied().unwrap_or(dir)
}

/// `name` cut to `MAX_ADDED_DIR_NAME_CHARS` UTF-16 code units, ending in an ellipsis when it was cut. A cut inside a surrogate pair leaves a half, which the output writes as U+FFFD.
fn shortened(name: &str) -> String {
    let units: Vec<u16> = name.encode_utf16().collect();
    if units.len() <= MAX_ADDED_DIR_NAME_CHARS {
        return name.to_owned();
    }
    let mut cut = String::from_utf16_lossy(&units[..MAX_ADDED_DIR_NAME_CHARS - 1]);
    cut.push('…');
    cut
}

/// The names of the directories added to the session (the safe basename of each, truncated, for the first `MAX_ADDED_DIRS_SHOWN`) and how many more there are. A directory whose name is empty once sanitised is dropped.
pub fn added_dir_names(dirs: &[String]) -> (Vec<String>, usize) {
    let all: Vec<String> = dirs
        .iter()
        .map(|dir| sanitise_display_text(basename_of(dir)))
        .filter(|name| !name.is_empty())
        .collect();
    let names: Vec<String> = all
        .iter()
        .take(MAX_ADDED_DIRS_SHOWN)
        .map(|name| shortened(name))
        .collect();
    let more = all.len() - names.len();
    (names, more)
}
