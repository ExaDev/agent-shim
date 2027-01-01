//! Matching `~/.claude` paths against the patterns of a configuration's entries, and ranking two rules that match the same path.

use std::cmp::Ordering;

use globset::{Glob, GlobBuilder, GlobMatcher};
use serde_json::Value;

use super::projects::{UnrootedProjectPath, encode_project_pattern};

/// The categories an entries key may start with.
pub const CATEGORY_NAMES: [&str; 5] = ["secret", "runtime", "history", "knowledge", "settings"];

const GLOB_METACHARACTERS: [char; 9] = ['*', '?', '[', ']', '{', '}', '!', '(', ')'];

/// True when `pattern` contains no glob metacharacter, so it can only ever match one literal path.
pub fn is_exact_pattern(pattern: &str) -> bool {
    !pattern.contains(GLOB_METACHARACTERS)
}

/// The pattern's leading run of characters before the first glob metacharacter: the part that is definitely literal.
pub fn literal_prefix_of(pattern: &str) -> &str {
    pattern
        .find(GLOB_METACHARACTERS)
        .map_or(pattern, |at| &pattern[..at])
}

/// Normalises a relative path fragment: collapses repeated slashes, drops `./` segments and a trailing slash. Case-preserving.
pub fn normalise_relative(fragment: &str) -> String {
    fragment
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// The literal prefix every `history` entries key that names a project directory must carry.
const PROJECTS_PREFIX: &str = "projects/";

/// The outcome of canonicalising one entries key.
#[derive(Debug, PartialEq, Eq)]
pub struct CanonicalKey {
    pub declared_category: &'static str,
    /// The pattern with its category prefix stripped, relative to `~/.claude`, with any project path fragment already encoded.
    pub canonical_pattern: String,
    /// The project path fragment as written, before encoding, kept so ambiguity reporting can name what the author typed.
    pub project_fragment: Option<String>,
}

/// Why an entries key cannot be canonicalised.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum EntryKeyReason {
    UnrootedProjectPath,
    Malformed,
}

/// An entries key that cannot be canonicalised, with the key and what is wrong with it.
#[derive(Debug, PartialEq, Eq)]
pub struct EntryKeyError {
    pub key: String,
    pub message: String,
    pub reason: EntryKeyReason,
}

/// Canonicalises one entries key into a pattern over paths relative to `~/.claude`. Every key is `<category>/<real-relative-path>`, so the category prefix is stripped and the remainder kept as written, except that what follows `history/projects/` is a real working directory and is encoded as Claude Code names its project directories.
pub fn canonicalise_entry_key(key: &str, home: &str) -> Result<CanonicalKey, EntryKeyError> {
    let malformed = |message: String| EntryKeyError {
        key: key.to_owned(),
        message,
        reason: EntryKeyReason::Malformed,
    };
    let Some(separator) = key.find('/').filter(|at| *at > 0) else {
        return Err(malformed(format!(
            "Entry key \"{key}\" has no \"<category>/\" prefix."
        )));
    };
    let category_text = &key[..separator];
    let Some(category) = CATEGORY_NAMES.iter().find(|name| **name == category_text) else {
        return Err(malformed(format!(
            "Entry key \"{key}\" starts with \"{category_text}\", which is not a category name."
        )));
    };
    let rest = &key[separator + 1..];
    if rest.is_empty() {
        return Err(malformed(format!(
            "Entry key \"{key}\" names a category with no path after it."
        )));
    }
    if *category == "history"
        && let Some(fragment) = rest.strip_prefix(PROJECTS_PREFIX)
    {
        return match encode_project_pattern(fragment, home) {
            Ok(encoded) => Ok(CanonicalKey {
                declared_category: category,
                canonical_pattern: format!("{PROJECTS_PREFIX}{encoded}"),
                project_fragment: Some(fragment.to_owned()),
            }),
            Err(UnrootedProjectPath { fragment }) => {
                let message = UnrootedProjectPath { fragment }.message();
                Err(EntryKeyError {
                    key: key.to_owned(),
                    message,
                    reason: EntryKeyReason::UnrootedProjectPath,
                })
            }
        };
    }
    Ok(CanonicalKey {
        declared_category: category,
        canonical_pattern: normalise_relative(rest),
        project_fragment: None,
    })
}

/// A glob over `/`-separated paths as picomatch reads one with `dot: true` and `nocase: false`: `*` and `?` stop at a separator, dot files are matched, and case matters.
pub(crate) fn glob_matcher(pattern: &str) -> GlobMatcher {
    let build = |text: &str| {
        GlobBuilder::new(text)
            .literal_separator(true)
            .case_insensitive(false)
            .backslash_escape(true)
            .build()
    };
    // A pattern the glob syntax cannot express is matched as the literal text it is written as, which is how picomatch reads one it cannot parse.
    build(pattern)
        .or_else(|_| Glob::new(&escaped(pattern)))
        .map_or_else(|_| never_matcher(), |glob| glob.compile_matcher())
}

fn escaped(pattern: &str) -> String {
    pattern
        .chars()
        .flat_map(|character| {
            if "*?[]{}\\".contains(character) {
                vec!['\\', character]
            } else {
                vec![character]
            }
        })
        .collect()
}

fn never_matcher() -> GlobMatcher {
    GlobBuilder::new("\u{0}")
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .unwrap_or_else(|_| unreachable!("a literal NUL is a valid glob"))
}

/// A matcher that covers a pattern and everything beneath it, so a rule written as `skills` decides `skills/commit/SKILL.md` too.
pub struct Matcher {
    itself: GlobMatcher,
    subtree: GlobMatcher,
}

impl Matcher {
    pub fn is_match(&self, relative_path: &str) -> bool {
        self.itself.is_match(relative_path) || self.subtree.is_match(relative_path)
    }
}

/// Compiles a canonical pattern into a matcher over paths relative to `~/.claude`, matching case-sensitively whatever the host filesystem does.
pub fn compile_matcher(canonical_pattern: &str) -> Matcher {
    Matcher {
        itself: glob_matcher(canonical_pattern),
        subtree: glob_matcher(&format!("{canonical_pattern}/**")),
    }
}

/// True when `branch` matches `pattern`, which is glob-capable (`client/*`); a detached HEAD, an empty branch or no repository never matches.
pub fn match_branch(pattern: &str, branch: Option<&str>, detached: bool) -> bool {
    match branch {
        Some(branch) if !branch.is_empty() && !detached => glob_matcher(pattern).is_match(branch),
        _ => false,
    }
}

/// True when some path underneath `dir` could match `canonical_pattern`, whether or not such a path exists today: what makes a conditional rule force materialisation of a directory Claude Code writes new children into.
pub fn pattern_could_reach_under(canonical_pattern: &str, dir: &str) -> bool {
    let pattern: Vec<&str> = canonical_pattern
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let directory: Vec<&str> = dir
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    could_reach(&pattern, &directory)
}

fn could_reach(pattern: &[&str], directory: &[&str]) -> bool {
    let (Some((head, rest_pattern)), Some((dir_head, rest_directory))) =
        (pattern.split_first(), directory.split_first())
    else {
        // Either every remaining pattern segment is free to match beneath this directory, or the pattern matched a proper ancestor and its subtree covers it.
        return true;
    };
    if *head == "**" {
        return true;
    }
    glob_matcher(head).is_match(dir_head) && could_reach(rest_pattern, rest_directory)
}

/// A rule as the ranking sees it: where it came from and how specific its pattern is.
pub struct RankedRule<'a> {
    pub canonical_pattern: &'a str,
    pub layer: i64,
    pub ordinal: i64,
    pub is_exact: bool,
    pub literal_prefix: &'a str,
    pub segment_count: usize,
}

impl<'a> RankedRule<'a> {
    /// The ranking facts of a pattern in a layer at an ordinal.
    pub fn of(canonical_pattern: &'a str, layer: i64, ordinal: i64) -> Self {
        Self {
            canonical_pattern,
            layer,
            ordinal,
            is_exact: is_exact_pattern(canonical_pattern),
            literal_prefix: literal_prefix_of(canonical_pattern),
            segment_count: canonical_pattern
                .split('/')
                .filter(|segment| !segment.is_empty())
                .count(),
        }
    }
}

fn utf16_length(text: &str) -> i64 {
    i64::try_from(text.encode_utf16().count()).unwrap_or(i64::MAX)
}

/// Ranks two rules that both match the same path; positive means `a` wins. A later layer wins outright; within a layer an exact literal beats a glob, then the longer literal prefix, then more path segments, then the later ordinal, then the canonical pattern compared as text so the order is total.
pub fn compare_specificity(a: &RankedRule<'_>, b: &RankedRule<'_>) -> i64 {
    if a.layer != b.layer {
        return a.layer - b.layer;
    }
    if a.is_exact != b.is_exact {
        return if a.is_exact { 1 } else { -1 };
    }
    let (a_prefix, b_prefix) = (
        utf16_length(a.literal_prefix),
        utf16_length(b.literal_prefix),
    );
    if a_prefix != b_prefix {
        return a_prefix - b_prefix;
    }
    if a.segment_count != b.segment_count {
        return i64::try_from(a.segment_count).unwrap_or(i64::MAX)
            - i64::try_from(b.segment_count).unwrap_or(i64::MAX);
    }
    if a.ordinal != b.ordinal {
        return a.ordinal - b.ordinal;
    }
    match a
        .canonical_pattern
        .encode_utf16()
        .cmp(b.canonical_pattern.encode_utf16())
    {
        Ordering::Equal => 0,
        Ordering::Less => -1,
        Ordering::Greater => 1,
    }
}

/// The result of a canonicalisation as the JSON a corpus case records.
pub fn canonical_key_json(key: &CanonicalKey) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "declaredCategory".to_owned(),
        Value::from(key.declared_category),
    );
    object.insert(
        "canonicalPattern".to_owned(),
        Value::from(key.canonical_pattern.clone()),
    );
    if let Some(fragment) = &key.project_fragment {
        object.insert("projectFragment".to_owned(), Value::from(fragment.clone()));
    }
    Value::Object(object)
}
