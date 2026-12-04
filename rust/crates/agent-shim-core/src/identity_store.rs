//! Reading the name and label of a stored identity, for the statusline to draw beside its id.

use serde_json::Value;

use crate::names::{MAX_NAME_BYTES, is_file_name, is_stored_name};
use crate::path_join::join_path;
use crate::ports::Ports;
use crate::sanitise::is_js_space;

/// What the identity file of an id holds that the statusline draws.
#[derive(Debug, PartialEq, Eq)]
pub enum IdentityRead {
    /// The file holds a valid identity: its name, and its label when it has one.
    Found { name: String, label: Option<String> },
    /// There is no file, it is not JSON or it is not a valid identity: what the statusline then draws is the id alone.
    Absent,
    /// The file holds settings this reader does not check (a credential, grants, tool logins or anchors), so whether it is valid is not known here.
    Unchecked,
}

/// Whether a label is acceptable: not empty, within the longest a name may be, no control, line or paragraph separator characters, and no whitespace around it.
fn is_identity_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= MAX_NAME_BYTES
        && label == label.trim_matches(is_js_space)
        && !label
            .chars()
            .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
}

/// Reads `identity.json` of the identity stored under `id`. A key this tool does not know is ignored, as the TypeScript ignores one in a stored file.
pub fn read_identity_name_and_label(
    ports: &dyn Ports,
    identities_dir: &str,
    id: &str,
) -> IdentityRead {
    if !is_stored_name(id) {
        return IdentityRead::Absent;
    }
    let Some(raw) = ports.read_text(&join_path(&join_path(identities_dir, id), "identity.json"))
    else {
        return IdentityRead::Absent;
    };
    let Ok(Value::Object(file)) = serde_json::from_str::<Value>(&raw) else {
        return IdentityRead::Absent;
    };
    if ["credential", "grants", "toolLogins", "anchors"]
        .iter()
        .any(|key| file.contains_key(*key))
    {
        return IdentityRead::Unchecked;
    }
    let text_is = |key: &str, accepts: &dyn Fn(&str) -> bool| {
        file.get(key)
            .is_none_or(|value| value.as_str().is_some_and(accepts))
    };
    let valid = file
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(is_file_name)
        && text_is("label", &is_identity_label)
        && text_is("defaultConfigProfile", &is_stored_name)
        && text_is("provider", &is_stored_name)
        && text_is("$schema", &|_| true)
        && text_is("agent", &|agent| matches!(agent, "claude" | "codex"))
        && file
            .get("allowAmbientCredential")
            .is_none_or(Value::is_boolean);
    if !valid {
        return IdentityRead::Absent;
    }
    IdentityRead::Found {
        name: file["name"].as_str().unwrap_or_default().to_owned(),
        label: file.get("label").and_then(Value::as_str).map(str::to_owned),
    }
}
