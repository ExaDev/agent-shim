//! Forward-only encoding of a real working directory into the single directory name Claude Code gives it under `~/.claude/projects/`.
//!
//! The encoding collapses every character other than an ASCII letter or digit to `-`, so it is many-to-one and never inverted: a pattern is encoded to match the names Claude Code wrote, and what could be ambiguous is reported.

use serde_json::{Value, json};

/// The wildcard tokens a pattern may contain, longest first so `**` is never read as two `*`.
const WILDCARD_TOKENS: [&str; 3] = ["**", "*", "?"];

/// Encodes one real, fully literal path into the directory name Claude Code would give it. A character outside the basic plane is two UTF-16 code units to the encoding Claude Code uses, so it becomes two hyphens.
pub fn encode_project_path(real_path: &str) -> String {
    let mut encoded = String::with_capacity(real_path.len());
    for character in real_path.chars() {
        if character.is_ascii_alphanumeric() {
            encoded.push(character);
        } else {
            encoded.extend(std::iter::repeat_n('-', character.len_utf16()));
        }
    }
    encoded
}

/// One piece of a pattern split on its wildcard tokens: a literal run to encode, or a wildcard to leave alone.
#[derive(Debug, PartialEq, Eq)]
pub enum PatternFragment {
    Literal(String),
    Wildcard(&'static str),
}

/// Splits a pattern into alternating literal runs and wildcard tokens, so encoding it never turns a glob into a literal.
pub fn split_on_wildcards(pattern: &str) -> Vec<PatternFragment> {
    let mut fragments = Vec::new();
    let mut literal = String::new();
    let mut rest = pattern;
    while let Some(first) = rest.chars().next() {
        match WILDCARD_TOKENS
            .iter()
            .find(|token| rest.starts_with(**token))
        {
            Some(token) => {
                if !literal.is_empty() {
                    fragments.push(PatternFragment::Literal(std::mem::take(&mut literal)));
                }
                fragments.push(PatternFragment::Wildcard(token));
                rest = &rest[token.len()..];
            }
            None => {
                literal.push(first);
                rest = &rest[first.len_utf8()..];
            }
        }
    }
    if !literal.is_empty() {
        fragments.push(PatternFragment::Literal(literal));
    }
    fragments
}

/// A `history/projects/` pattern's path fragment is neither `~`-rooted nor absolute, so there is no real path to encode.
#[derive(Debug, PartialEq, Eq)]
pub struct UnrootedProjectPath {
    pub fragment: String,
}

impl UnrootedProjectPath {
    pub fn message(&self) -> String {
        format!(
            "\"{}\" is not a rooted path. Everything written after the \"history/projects/\" prefix is a real absolute working directory (optionally globbed), so it must start with \"/\" or \"~/\" \u{2014} a bare relative path has nothing to encode against.",
            self.fragment
        )
    }
}

/// Expands a leading `~` to the given home directory. A `~` anywhere else is an ordinary character.
pub fn expand_home(fragment: &str, home: &str) -> String {
    if fragment == "~" {
        home.to_owned()
    } else if let Some(rest) = fragment.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        fragment.to_owned()
    }
}

/// Encodes a possibly globbed real path into a pattern that matches Claude Code's own directory names: `~` is expanded first, a path not rooted at `/` is refused, then each literal run is encoded and each wildcard left alone.
pub fn encode_project_pattern(fragment: &str, home: &str) -> Result<String, UnrootedProjectPath> {
    let expanded = expand_home(fragment, home);
    if !expanded.starts_with('/') {
        return Err(UnrootedProjectPath {
            fragment: fragment.to_owned(),
        });
    }
    Ok(split_on_wildcards(&expanded)
        .into_iter()
        .map(|piece| match piece {
            PatternFragment::Literal(text) => encode_project_path(&text),
            PatternFragment::Wildcard(token) => token.to_owned(),
        })
        .collect())
}

/// Why a pattern's encoded form might not identify the real path its author had in mind.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AmbiguityReason {
    /// The literal portion has a character other than `/` that encodes to `-`, so a sibling path differing only in it encodes identically.
    LossyCharacters,
    /// Two different patterns of one configuration encode to the identical form.
    CollidesWithSiblingPattern,
}

impl AmbiguityReason {
    fn name(self) -> &'static str {
        match self {
            Self::LossyCharacters => "lossy-characters",
            Self::CollidesWithSiblingPattern => "collides-with-sibling-pattern",
        }
    }
}

/// One reported ambiguity in a `history/projects/` pattern.
#[derive(Debug, PartialEq, Eq)]
pub struct EncodingAmbiguity {
    pub fragment: String,
    pub encoded: String,
    pub reason: AmbiguityReason,
    pub detail: String,
}

impl EncodingAmbiguity {
    pub fn to_json(&self) -> Value {
        json!({ "fragment": self.fragment, "encoded": self.encoded, "reason": self.reason.name(), "detail": self.detail })
    }
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// The distinct characters, other than `/`, that a real path can contain and the encoding collapses to `-`, in the order they first appear.
fn lossy_characters(literal: &str) -> Vec<char> {
    let mut found: Vec<char> = Vec::new();
    for character in literal.chars() {
        if character != '/' && !character.is_ascii_alphanumeric() && !found.contains(&character) {
            found.push(character);
        }
    }
    found
}

/// Reports, for a set of `history/projects/` path fragments, each case where the encoded form could correspond to more than one real path: a literal character the encoding collapses, and two fragments that encode identically. With `existing_names`, a lossy report also says how many real project directories the encoded form matches now.
pub fn detect_encoding_ambiguity(
    fragments: &[String],
    home: &str,
    existing_names: Option<&[String]>,
) -> Vec<EncodingAmbiguity> {
    let mut ambiguities = Vec::new();
    let mut encoded_by_fragment: Vec<(String, String)> = Vec::new();
    for fragment in fragments {
        let Ok(encoded) = encode_project_pattern(fragment, home) else {
            continue;
        };
        match encoded_by_fragment
            .iter_mut()
            .find(|(known, _)| known == fragment)
        {
            Some(entry) => entry.1.clone_from(&encoded),
            None => encoded_by_fragment.push((fragment.clone(), encoded.clone())),
        }
        let literal_text: String = split_on_wildcards(&expand_home(fragment, home))
            .into_iter()
            .filter_map(|piece| match piece {
                PatternFragment::Literal(text) => Some(text),
                PatternFragment::Wildcard(_) => None,
            })
            .collect();
        let lossy = lossy_characters(&literal_text);
        if !lossy.is_empty() {
            let suffix = existing_names.map_or_else(String::new, |names| {
                format!(
                    " It currently matches {} existing project directory name(s).",
                    names.iter().filter(|name| **name == encoded).count()
                )
            });
            let listed: Vec<String> = lossy
                .iter()
                .map(|character| quoted(&character.to_string()))
                .collect();
            ambiguities.push(EncodingAmbiguity {
                fragment: fragment.clone(),
                encoded,
                reason: AmbiguityReason::LossyCharacters,
                detail: format!(
                    "The literal portion contains {}, which the encoding collapses to \"-\" exactly as it collapses \"/\". A different real path differing only in those characters would encode to the same name.{suffix}",
                    listed.join(", ")
                ),
            });
        }
    }
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (fragment, encoded) in &encoded_by_fragment {
        match groups.iter_mut().find(|(known, _)| known == encoded) {
            Some(group) => group.1.push(fragment.clone()),
            None => groups.push((encoded.clone(), vec![fragment.clone()])),
        }
    }
    for (encoded, group) in groups {
        if group.len() < 2 {
            continue;
        }
        for fragment in &group {
            let others: Vec<String> = group
                .iter()
                .filter(|other| *other != fragment)
                .map(|other| quoted(other))
                .collect();
            ambiguities.push(EncodingAmbiguity {
                fragment: fragment.clone(),
                encoded: encoded.clone(),
                reason: AmbiguityReason::CollidesWithSiblingPattern,
                detail: format!("Encodes identically to {}.", others.join(", ")),
            });
        }
    }
    ambiguities
}
