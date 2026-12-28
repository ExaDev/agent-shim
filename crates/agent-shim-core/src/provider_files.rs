//! Provider files: recognising a file written in the format before the credential block and building its exact replacement, and listing the providers a directory holds.

use serde_json::Value;

use crate::config_read::{Ordered, enumerated, parse_ordered};
use crate::config_store::pretty_text;

/// The provider fields the credential block replaced.
const LEGACY_PROVIDER_FIELDS: [&str; 3] = ["tokenEnv", "tokenCommand", "authScheme"];

/// The credential variables an old provider file could set in its `env` block, which the credential block now owns.
const LEGACY_ENV_CREDENTIAL_KEYS: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Written in a replacement in place of an old fixed `env.ANTHROPIC_AUTH_TOKEN` value, which is never printed.
pub const LEGACY_LITERAL_PLACEHOLDER: &str = "<the value of env.ANTHROPIC_AUTH_TOKEN>";

/// What converting one old-format provider file involves: the old fields it uses, and the whole file rewritten in the current format, as the text a person copies.
#[derive(Debug, PartialEq, Eq)]
pub struct LegacyConversion {
    pub fields: Vec<String>,
    pub replacement: String,
}

fn member<'a>(members: &'a [(String, Ordered)], name: &str) -> Option<&'a Ordered> {
    members
        .iter()
        .find(|(known, _)| known == name)
        .map(|(_, value)| value)
}

/// The members of an object in the order JavaScript lists them.
fn listed(members: &[(String, Ordered)]) -> Vec<&(String, Ordered)> {
    enumerated(members)
        .iter()
        .filter_map(|name| members.iter().find(|(known, _)| known == name))
        .collect()
}

fn text(value: &str) -> Ordered {
    Ordered::Plain(Value::String(value.to_owned()))
}

/// Recognises a provider file written in the format before the credential block (a `tokenEnv`, `tokenCommand` or `authScheme` field, or a credential variable in `env`, and no `credential`) and builds its exact replacement: `tokenEnv` becomes an `env` source, `tokenCommand` a `command` source, a non-empty fixed `env.ANTHROPIC_AUTH_TOKEN` a `literal` source (its value replaced by the placeholder, never printed), `authScheme` the `target`, and the credential variables leave `env`. Nothing for anything else, including a file that is merely invalid. The file is given as its text.
pub fn legacy_provider_conversion(file_text: &str) -> Option<LegacyConversion> {
    let Ordered::Object(raw) = parse_ordered(file_text)? else {
        return None;
    };
    if member(&raw, "credential").is_some() {
        return None;
    }
    let env: Option<&Vec<(String, Ordered)>> = match member(&raw, "env") {
        Some(Ordered::Object(env)) => Some(env),
        _ => None,
    };
    let legacy_env_keys: Vec<&str> = env.map_or_else(Vec::new, |env| {
        listed(env)
            .into_iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| LEGACY_ENV_CREDENTIAL_KEYS.contains(name))
            .collect()
    });
    let fields: Vec<String> = LEGACY_PROVIDER_FIELDS
        .iter()
        .filter(|field| member(&raw, field).is_some())
        .map(|field| (*field).to_owned())
        .chain(legacy_env_keys.iter().map(|key| format!("env.{key}")))
        .collect();
    if fields.is_empty() {
        return None;
    }
    let mut sources: Vec<Ordered> = Vec::new();
    if let Some(Ordered::Plain(Value::String(name))) = member(&raw, "tokenEnv") {
        sources.push(Ordered::Object(vec![("env".to_owned(), text(name))]));
    }
    if let Some(Ordered::Array(command)) = member(&raw, "tokenCommand") {
        sources.push(Ordered::Object(vec![(
            "command".to_owned(),
            Ordered::Array(command.iter().map(clone_ordered).collect()),
        )]));
    }
    let fixed_token = env.and_then(|env| member(env, "ANTHROPIC_AUTH_TOKEN"));
    if matches!(fixed_token, Some(Ordered::Plain(Value::String(token))) if !token.is_empty()) {
        sources.push(Ordered::Object(vec![(
            "literal".to_owned(),
            text(LEGACY_LITERAL_PLACEHOLDER),
        )]));
    }
    let remaining_env: Option<Vec<(String, Ordered)>> = env.map(|env| {
        listed(env)
            .into_iter()
            .filter(|(name, _)| !LEGACY_ENV_CREDENTIAL_KEYS.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), clone_ordered(value)))
            .collect()
    });
    let mut replacement: Vec<(String, Ordered)> = listed(&raw)
        .into_iter()
        .filter(|(name, _)| !LEGACY_PROVIDER_FIELDS.contains(&name.as_str()) && name != "env")
        .map(|(name, value)| (name.clone(), clone_ordered(value)))
        .collect();
    let mut credential = vec![("sources".to_owned(), Ordered::Array(sources))];
    if matches!(member(&raw, "authScheme"), Some(Ordered::Plain(Value::String(scheme))) if scheme == "apiKey")
    {
        credential.push(("target".to_owned(), text("apiKey")));
    }
    replacement.push(("credential".to_owned(), Ordered::Object(credential)));
    if let Some(remaining) = remaining_env.filter(|remaining| !remaining.is_empty()) {
        replacement.push(("env".to_owned(), Ordered::Object(remaining)));
    }
    let printed = pretty_text(&Ordered::Object(replacement));
    Some(LegacyConversion {
        fields,
        replacement: printed.trim_end_matches('\n').to_owned(),
    })
}

fn clone_ordered(value: &Ordered) -> Ordered {
    match value {
        Ordered::Plain(plain) => Ordered::Plain(plain.clone()),
        Ordered::Number(figure) => Ordered::Number(*figure),
        Ordered::Array(items) => Ordered::Array(items.iter().map(clone_ordered).collect()),
        Ordered::Object(members) => Ordered::Object(
            members
                .iter()
                .map(|(name, member)| (name.clone(), clone_ordered(member)))
                .collect(),
        ),
    }
}

/// The names of every provider definition among `entries`: each `.json` file's name without the suffix, sorted.
pub fn provider_names(entries: &[String]) -> Vec<String> {
    let mut names: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.strip_suffix(".json"))
        .map(str::to_owned)
        .collect();
    names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    names
}
