//! CLI handler for `agent-shim statusline keys` matching `src/statusline/commands.ts` and `src/statusline/keys.ts`.

use agent_shim_core::keys::{KEYS, StatuslineKey, format_statusline_keys};
use serde_json::{Map, Value};

use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};

/// One setting as the typed table hands it to `--json`: its default is left out when it has none.
fn key_json(key: &StatuslineKey) -> Value {
    let mut object = Map::new();
    object.insert("path".to_owned(), Value::String(key.path.clone()));
    object.insert("kind".to_owned(), Value::String(key.kind.clone()));
    object.insert(
        "choices".to_owned(),
        Value::Array(key.choices.iter().cloned().map(Value::String).collect()),
    );
    object.insert(
        "description".to_owned(),
        Value::String(key.description.clone()),
    );
    if let Some(default) = key.default_value.as_ref().filter(|value| !value.is_null()) {
        object.insert("defaultValue".to_owned(), default.clone());
    }
    object.insert("optional".to_owned(), Value::Bool(key.optional));
    object.insert("unsettable".to_owned(), Value::Bool(key.unsettable));
    Value::Object(object)
}

/// Runs `agent-shim statusline keys [--json]`. Returns `Ok(false)` for any other `statusline` command, which renders from standard input or is handed over.
///
/// # Errors
///
/// Never fails: the table is a constant of the binary.
pub fn handle_statusline(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    if parsed.path.get(2).copied() != Some("keys") {
        return Ok(false);
    }
    if parsed.flag("json") {
        let keys: Vec<Value> = KEYS.iter().map(key_json).collect();
        print_json(&mut ctx.io, &Value::Array(keys));
    } else {
        let keys: Vec<&StatuslineKey> = KEYS.iter().collect();
        ctx.io.out_line(&format_statusline_keys(&keys));
    }
    Ok(true)
}
