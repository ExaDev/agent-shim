//! The names this tool answered to before its rename, which a call may still arrive under.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

pub const ENV_PREFIX: &str = "AGENT_SHIM_";
pub const LEGACY_ENV_PREFIX: &str = "CLAUDE_USE_";
pub const LEGACY_FARM_MANIFEST_FILENAME: &str = ".claude-use-farm.json";
const WIRE_HEADER_PREFIX: &str = "x-agent-shim-";
const LEGACY_WIRE_HEADER_PREFIX: &str = "x-claude-use-";

/// Copies each `CLAUDE_USE_*` variable to its `AGENT_SHIM_*` name unless that is set, an empty value included, and returns the legacy names it copied, in the order a JavaScript sort puts them.
pub fn alias_legacy_env(env: &mut BTreeMap<String, String>) -> Vec<String> {
    let mut names: Vec<String> = env.keys().cloned().collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut aliased = Vec::new();
    for name in names {
        let Some(rest) = name.strip_prefix(LEGACY_ENV_PREFIX) else {
            continue;
        };
        let current = format!("{ENV_PREFIX}{rest}");
        if env.contains_key(&current) {
            continue;
        }
        let value = env[&name].clone();
        env.insert(current, value);
        aliased.push(name);
    }
    aliased
}

/// The headers with each legacy name written as its current name and no legacy name left; a header that is present under the current name wins over its legacy copy, and a repeated header keeps its values.
pub fn alias_legacy_wire_headers(headers: &Map<String, Value>) -> Map<String, Value> {
    let mut result: Map<String, Value> = headers
        .iter()
        .filter(|(name, _)| !name.starts_with(LEGACY_WIRE_HEADER_PREFIX))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    for (name, value) in headers {
        if let Some(rest) = name.strip_prefix(LEGACY_WIRE_HEADER_PREFIX) {
            result
                .entry(format!("{WIRE_HEADER_PREFIX}{rest}"))
                .or_insert_with(|| value.clone());
        }
    }
    result
}

/// Whether the name a binary was invoked under is one `shim enable` creates for the client's own command: `claude`, or `claude.exe` in any case.
pub fn is_invoked_as_claude(invoked_name: &str) -> bool {
    invoked_name == "claude" || invoked_name.to_lowercase() == "claude.exe"
}
