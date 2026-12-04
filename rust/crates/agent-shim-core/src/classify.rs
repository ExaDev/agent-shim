//! Classifying the top-level entries of `~/.claude` into the categories a configuration shares by.

use globset::{GlobBuilder, GlobMatcher};
use serde_json::Value;

use crate::resolve::matching::CATEGORY_NAMES;

/// The shipped classification of the names `~/.claude` holds, one list of patterns per category.
const SHIPPED: &str = include_str!("../../../../src/config/categories.default.json");

const GLOB_METACHARACTERS: [char; 9] = ['*', '?', '[', ']', '{', '}', '!', '(', ')'];

/// Where a classification pattern came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Default,
    Local,
}

/// The literal a pattern stands for when it has no glob metacharacter outside an escape, else None.
fn literal_of(pattern: &str) -> Option<String> {
    if !pattern.contains(GLOB_METACHARACTERS) {
        return Some(pattern.to_owned());
    }
    let characters: Vec<char> = pattern.chars().collect();
    let mut literal = String::new();
    let mut at = 0;
    while at < characters.len() {
        let character = characters[at];
        match characters.get(at + 1) {
            Some(next)
                if character == '\\' && (*next == '\\' || GLOB_METACHARACTERS.contains(next)) =>
            {
                literal.push(*next);
                at += 2;
            }
            _ if GLOB_METACHARACTERS.contains(&character) => return None,
            _ => {
                literal.push(character);
                at += 1;
            }
        }
    }
    Some(literal)
}

/// One pattern of the map, compiled.
struct Pattern {
    text: String,
    category: &'static str,
    source: Source,
    literal: Option<String>,
    matcher: GlobMatcher,
    ordinal: usize,
}

impl Pattern {
    fn matches(&self, name: &str) -> bool {
        self.literal
            .as_deref()
            .map_or_else(|| self.matcher.is_match(name), |literal| literal == name)
    }

    /// Whether this pattern outranks `other`: an exact literal beats a glob, a local pattern beats a shipped one of equal exactness, the longer pattern wins, and the later ordinal wins, so the order is total.
    fn outranks(&self, other: &Pattern) -> bool {
        let (exact, other_exact) = (self.literal.is_some(), other.literal.is_some());
        if exact != other_exact {
            return exact;
        }
        if self.source != other.source {
            return self.source == Source::Local;
        }
        let (length, other_length) = (
            self.text.encode_utf16().count(),
            other.text.encode_utf16().count(),
        );
        if length != other_length {
            return length > other_length;
        }
        self.ordinal > other.ordinal
    }
}

fn compile(text: &str, category: &'static str, source: Source, ordinal: usize) -> Option<Pattern> {
    let matcher = GlobBuilder::new(text)
        .literal_separator(true)
        .backslash_escape(true)
        .case_insensitive(false)
        .build()
        .ok()?
        .compile_matcher();
    Some(Pattern {
        text: text.to_owned(),
        category,
        source,
        literal: literal_of(text),
        matcher,
        ordinal,
    })
}

fn patterns_of(map: &Value, source: Source, first_ordinal: usize, out: &mut Vec<Pattern>) -> usize {
    let mut ordinal = first_ordinal;
    for category in CATEGORY_NAMES {
        for pattern in map
            .get(category)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if let Some(compiled) = compile(pattern, category, source, ordinal) {
                out.push(compiled);
            }
            ordinal += 1;
        }
    }
    ordinal
}

/// What classifying a list of names came to: each name with its category, or None for a name nothing recognises.
pub struct Classification {
    pub classification: Vec<(String, Option<&'static str>)>,
    pub unclassified: Vec<String>,
}

impl Classification {
    /// The category of `name`, or None when it is unclassified or not among those classified.
    pub fn category_of(&self, name: &str) -> Option<&'static str> {
        self.classification
            .iter()
            .find(|(known, _)| known == name)
            .and_then(|(_, category)| *category)
    }
}

/// The shipped category map.
pub fn shipped_map() -> Value {
    serde_json::from_str(SHIPPED).unwrap_or(Value::Null)
}

/// Classifies real top-level entry names against a category map and an optional local overlay. A name nothing recognises maps to None, which the resolver treats as not shared and reports.
pub fn classify_entries(
    names: &[String],
    defaults: &Value,
    overlay: Option<&Value>,
) -> Classification {
    let mut patterns = Vec::new();
    let next = patterns_of(defaults, Source::Default, 0, &mut patterns);
    if let Some(overlay) = overlay {
        patterns_of(overlay, Source::Local, next, &mut patterns);
    }
    let mut classification = Vec::new();
    let mut unclassified = Vec::new();
    for name in names {
        let winner = patterns
            .iter()
            .filter(|pattern| pattern.matches(name))
            .fold(None::<&Pattern>, |best, candidate| match best {
                Some(held) if !candidate.outranks(held) => Some(held),
                _ => Some(candidate),
            });
        match winner {
            Some(winner) => classification.push((name.clone(), Some(winner.category))),
            None => {
                classification.push((name.clone(), None));
                unclassified.push(name.clone());
            }
        }
    }
    Classification {
        classification,
        unclassified,
    }
}
