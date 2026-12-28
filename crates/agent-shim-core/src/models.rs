//! Model identity and tiers: what makes two model names the same model, and which Claude tier a name selects. Pure: a name goes in, a canonical identity comes out, and two identities compare.

use crate::sanitise::is_js_space;

/// The context-window marker Claude Code appends to a model name; it never reaches a provider.
pub const CONTEXT_MARKER_1M: &str = "[1m]";

/// The name a provider expects on the wire: `model` without its trailing context marker, matched without regard to case.
pub fn without_context_marker(model: &str) -> String {
    if model.to_lowercase().ends_with(CONTEXT_MARKER_1M) {
        let keep = model
            .chars()
            .count()
            .saturating_sub(CONTEXT_MARKER_1M.len());
        model.chars().take(keep).collect()
    } else {
        model.to_owned()
    }
}

/// Whether `value` names a model once its context marker is taken off: not empty or whitespace.
pub fn names_a_model(value: &str) -> bool {
    !without_context_marker(value)
        .trim_matches(is_js_space)
        .is_empty()
}

/// Trailing tokens that change a model's behaviour without changing which model it is.
const KNOWN_VARIANTS: [&str; 13] = [
    "high",
    "medium",
    "low",
    "thinking",
    "xhigh",
    "max",
    "highspeed",
    "sol",
    "terra",
    "luna",
    "mini",
    "flash-lite",
    "turbo",
];

/// A name's vendor by the namespace it arrived in.
fn vendor_by_namespace(namespace: &str) -> Option<&'static str> {
    Some(match namespace {
        "anthropic" => "anthropic",
        "google" => "google",
        "openai" => "openai",
        "zai" | "z-ai" => "zai",
        "minimax" => "minimax",
        "qwen" => "qwen",
        "deepseek" => "deepseek",
        "moonshot" => "moonshot",
        "meta" => "meta",
        "mistral" => "mistral",
        _ => return None,
    })
}

/// The words a name carries that say who made it, in the order they are tried, with the vendor each names.
const VENDOR_BY_TOKEN: [(&str, &str); 12] = [
    ("claude", "anthropic"),
    ("gemini", "google"),
    ("antigravity", "google"),
    ("gpt", "openai"),
    ("glm", "zai"),
    ("minimax", "minimax"),
    ("qwen", "qwen"),
    ("deepseek", "deepseek"),
    ("kimi", "moonshot"),
    ("llama", "meta"),
    ("mistral", "mistral"),
    ("mixtral", "mistral"),
];

/// One model name's identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelIdentity {
    /// The vendor the name's own words name, or empty when none does.
    pub vendor: String,
    /// The family with every non-identity decoration removed, hyphen-separated.
    pub family: String,
    /// The version the family name carries (`5.5`), or empty when the name has none.
    pub version: String,
    /// The behaviour-changing variant the name asks for, or empty for the family's default.
    pub variant: String,
    /// True when the name's own words name one vendor and the namespace it arrived in names another.
    pub vendor_conflict: bool,
    /// The family with its version, the part two names must share to be the same model.
    pub family_and_version: String,
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `text` is `\d+(\.\d+)+`.
fn is_dotted(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() >= 2 && parts.iter().all(|part| all_digits(part))
}

/// Takes the brackets and what they hold out of `text`: each `[`, up to the next `]`.
fn without_brackets(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        match rest[open..].find(']') {
            Some(close) => {
                out.push_str(&rest[..open]);
                rest = &rest[open + close + 1..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// Puts a hyphen between a letter and a dotted version glued to it (`xing4.0` to `xing-4.0`).
fn split_glued_versions(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < characters.len() {
        let character = characters[at];
        if character.is_ascii_lowercase() {
            let digits_from = at + 1;
            let mut end = digits_from;
            while characters.get(end).is_some_and(char::is_ascii_digit) {
                end += 1;
            }
            let mut groups = 0;
            let mut scan = end;
            if end > digits_from {
                while characters.get(scan) == Some(&'.')
                    && characters.get(scan + 1).is_some_and(char::is_ascii_digit)
                {
                    scan += 1;
                    while characters.get(scan).is_some_and(char::is_ascii_digit) {
                        scan += 1;
                    }
                    groups += 1;
                }
            }
            if groups > 0 {
                out.push(character);
                out.push('-');
                out.extend(&characters[digits_from..scan]);
                at = scan;
                continue;
            }
        }
        out.push(character);
        at += 1;
    }
    out
}

/// The punctuation and case differences names carry that are not identity: separators become one hyphen.
fn canonical_text(name: &str) -> String {
    let lowered = name.trim_matches(is_js_space).to_lowercase();
    let unbracketed = without_brackets(&lowered);
    let mut spaced = String::new();
    let mut in_separator = false;
    for character in unbracketed.chars() {
        if is_js_space(character) || character == '_' {
            if !in_separator {
                spaced.push('-');
            }
            in_separator = true;
        } else {
            spaced.push(character);
            in_separator = false;
        }
    }
    let glued = split_glued_versions(&spaced);
    let mut collapsed = String::new();
    for character in glued.chars() {
        if character == '-' && collapsed.ends_with('-') {
            continue;
        }
        collapsed.push(character);
    }
    let without_start = collapsed.strip_prefix('-').unwrap_or(&collapsed);
    without_start
        .strip_suffix('-')
        .unwrap_or(without_start)
        .to_owned()
}

/// Takes a trailing `-yyyymmdd` date stamp off `text`.
fn without_date_stamp(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes.len() < 9 {
        return text;
    }
    let (head, stamp) = bytes.split_at(bytes.len() - 8);
    if head.last() != Some(&b'-') || !stamp.iter().all(u8::is_ascii_digit) {
        return text;
    }
    let pair = |at: usize| u32::from(stamp[at] - b'0') * 10 + u32::from(stamp[at + 1] - b'0');
    let shaped =
        matches!(pair(0), 19 | 20) && (1..=12).contains(&pair(4)) && (1..=31).contains(&pair(6));
    if shaped {
        &text[..text.len() - 9]
    } else {
        text
    }
}

/// The first version-shaped run in `tokens` (`5-5`, `3-8`), as dotted digits, or empty when the name has none.
fn version_of(tokens: &[&str]) -> String {
    for (index, token) in tokens.iter().enumerate() {
        if let Some(next) = tokens.get(index + 1)
            && all_digits(token)
            && all_digits(next)
        {
            return format!("{token}.{next}");
        }
        if is_dotted(token) {
            return (*token).to_owned();
        }
    }
    String::new()
}

/// A model name's identity. Everything that is not identity is removed: namespaces (everything up to the last `/`), route suffixes after a `:`, bracketed markers, date stamps, case and separator differences. The trailing behaviour-changing variant is split off.
pub fn model_identity(raw_name: &str) -> ModelIdentity {
    let lowered = raw_name.trim_matches(is_js_space).to_lowercase();
    let segments: Vec<&str> = lowered.split('/').collect();
    let last = segments.last().copied().unwrap_or("");
    let canonical = canonical_text(last);
    let stripped = canonical.split(':').next().unwrap_or("");
    let without_date = without_date_stamp(stripped);
    let tokens: Vec<&str> = without_date
        .split('-')
        .filter(|token| !token.is_empty())
        .collect();
    let mut end = tokens.len();
    while end > 0 && KNOWN_VARIANTS.contains(&tokens[end - 1]) {
        end -= 1;
    }
    let family_tokens = &tokens[..end];
    let variants = &tokens[end..];
    let version = version_of(family_tokens);
    let versionless: Vec<&str> = family_tokens
        .iter()
        .enumerate()
        .filter(|(index, token)| {
            if version.is_empty() {
                return true;
            }
            let neighbour_is_number = |at: Option<usize>| {
                at.and_then(|at| family_tokens.get(at))
                    .is_some_and(|neighbour| all_digits(neighbour))
            };
            let inside_run = is_dotted(token)
                || (all_digits(token)
                    && (neighbour_is_number(index.checked_sub(1))
                        || neighbour_is_number(Some(index + 1))));
            !inside_run
        })
        .map(|(_, token)| *token)
        .collect();
    let family = versionless.join("-");
    let token_vendor = family_tokens
        .iter()
        .find_map(|token| {
            VENDOR_BY_TOKEN
                .iter()
                .find(|(key, _)| *token == *key || token.starts_with(key))
        })
        .map_or("", |(_, vendor)| *vendor);
    let namespace = if segments.len() >= 2 {
        segments[0].rsplit(':').next().unwrap_or("")
    } else {
        ""
    };
    let namespace_vendor = vendor_by_namespace(namespace).unwrap_or("");
    ModelIdentity {
        vendor: if token_vendor.is_empty() {
            namespace_vendor
        } else {
            token_vendor
        }
        .to_owned(),
        vendor_conflict: !token_vendor.is_empty()
            && !namespace_vendor.is_empty()
            && token_vendor != namespace_vendor,
        family_and_version: if version.is_empty() {
            family.clone()
        } else {
            format!("{family}-{}", version.replace('.', "-"))
        },
        family,
        version,
        variant: variants.join("-"),
    }
}

/// How two model names stand relative to each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelRelation {
    Same,
    Similar,
    Distinct,
}

impl ModelRelation {
    /// The word the corpus and the config use.
    pub fn word(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Similar => "similar",
            Self::Distinct => "distinct",
        }
    }
}

/// Compares two model names' identities. Same is an automatic match; similar is proposed and never merged without a decision; distinct is neither.
pub fn relate_models(left: &str, right: &str) -> ModelRelation {
    let a = model_identity(left);
    let b = model_identity(right);
    if a.family_and_version != b.family_and_version {
        return if same_family_other_version(&a, &b) {
            ModelRelation::Similar
        } else {
            ModelRelation::Distinct
        };
    }
    if a.variant != b.variant
        || a.vendor_conflict
        || b.vendor_conflict
        || (!a.vendor.is_empty() && !b.vendor.is_empty() && a.vendor != b.vendor)
    {
        return ModelRelation::Similar;
    }
    ModelRelation::Same
}

fn same_family_other_version(a: &ModelIdentity, b: &ModelIdentity) -> bool {
    a.family == b.family && (a.vendor.is_empty() || b.vendor.is_empty() || a.vendor == b.vendor)
}

/// A user's assertion about model identity: each `same` group is one model under several names, and each `distinct` pair is two models however alike the names look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdentityAssertions {
    pub same: Vec<Vec<String>>,
    pub distinct: Vec<(String, String)>,
}

/// Compares two names with the user's assertions applied on top.
pub fn relate_with_assertions(
    left: &str,
    right: &str,
    assertions: &IdentityAssertions,
) -> ModelRelation {
    if assertions
        .distinct
        .iter()
        .any(|(a, b)| (a == left && b == right) || (a == right && b == left))
    {
        return ModelRelation::Distinct;
    }
    let left_group = assertions
        .same
        .iter()
        .position(|group| group.iter().any(|name| name == left));
    let right_group = assertions
        .same
        .iter()
        .position(|group| group.iter().any(|name| name == right));
    if left_group.is_some() && left_group == right_group && left != right {
        return ModelRelation::Same;
    }
    let heuristic = relate_models(left, right);
    let pinned_elsewhere = left_group
        .is_some_and(|group| !assertions.same[group].iter().any(|name| name == right))
        || right_group.is_some_and(|group| !assertions.same[group].iter().any(|name| name == left));
    if heuristic == ModelRelation::Same && pinned_elsewhere {
        return ModelRelation::Similar;
    }
    heuristic
}

/// The Claude tiers, in the order they are tried: `fable` precedes `opus` because a fable name is the more specific match.
pub const CLAUDE_TIERS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// The Claude tier a model name selects: the first tier whose name appears in it, case-insensitively.
pub fn claude_tier_of(model: &str) -> Option<&'static str> {
    let lower = model.to_lowercase();
    CLAUDE_TIERS.into_iter().find(|tier| lower.contains(tier))
}

/// The tier of a Claude model name as Claude Code sends one: `claude-` followed by hyphen-separated parts one of which is a tier, or a tier alone, either with the context marker.
pub fn claude_name_tier(model: &str) -> Option<&'static str> {
    let lower = model.to_lowercase();
    let name = lower.strip_suffix(CONTEXT_MARKER_1M).unwrap_or(&lower);
    let parts: Vec<&str> = name.split('-').collect();
    if parts[0] == "claude" {
        CLAUDE_TIERS.into_iter().find(|tier| parts.contains(tier))
    } else {
        CLAUDE_TIERS.into_iter().find(|tier| name == *tier)
    }
}

/// The environment variable an `http` provider's own `env` block uses to name the model a tier reaches.
pub fn tier_env_variable(tier: &str) -> Option<&'static str> {
    Some(match tier {
        "fable" => "ANTHROPIC_DEFAULT_FABLE_MODEL",
        "opus" => "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "sonnet" => "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "haiku" => "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        _ => return None,
    })
}

/// Whether a model name is a bare Claude name: one that selects a tier and names no provider.
pub fn is_bare_claude_name(model: &str) -> bool {
    !model.contains('/') && claude_name_tier(model).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_the_date_stamp_the_variant_and_the_version_off_a_name() {
        let identity = model_identity("anthropic/claude-opus-5-5-high-20260101");
        assert_eq!(identity.family, "claude-opus");
        assert_eq!(identity.version, "5.5");
        assert_eq!(identity.variant, "high");
        assert_eq!(identity.family_and_version, "claude-opus-5-5");
    }
}
