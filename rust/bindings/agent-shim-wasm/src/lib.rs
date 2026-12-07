//! The wasm binding of `agent-shim-core`.
//!
//! The functions are the ones the TypeScript modules of the same names had, and a value crosses as a plain JavaScript value: a string as the UTF-16 code units it is (an unpaired surrogate reads as U+FFFD, which no rule of this crate tells apart from the surrogate), the layout as a plain object. What the host knows that Rust does not, whether a path is a directory, is looked up by the host and passed in as the answer, and the host joins paths with its own separators.

use std::collections::BTreeMap;

use agent_shim_core::legacy::{alias_legacy_env, alias_legacy_wire_headers, is_invoked_as_claude};
use agent_shim_core::names::{is_file_name, is_stored_name};
use agent_shim_core::paths::{HOME_DIRNAME, LEGACY_HOME_DIRNAME, SEGMENTS, choose_agent_shim_home};
use js_sys::JSON;
use serde_json::Value;
use wasm_bindgen::prelude::*;

/// Whether `name` is a file name: it starts with a letter or digit, holds only letters, digits, dots, dashes, underscores and at signs, and is within the byte limit.
#[wasm_bindgen(js_name = isFileName)]
#[must_use]
pub fn is_file_name_js(name: &str) -> bool {
    is_file_name(name)
}

/// Whether `name` can be stored as a file's name: non-empty, within the byte limit, not `.` or `..`, and holding no path separator or NUL.
#[wasm_bindgen(js_name = isStoredName)]
#[must_use]
pub fn is_stored_name_js(name: &str) -> bool {
    is_stored_name(name)
}

/// Where each path of the layout sits under the state root, as an object from the name of the field to the list of path segments between the root and it. The host joins them with its own separators, so a path is written the way the platform writes it.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text the table writes.
#[wasm_bindgen(js_name = layoutSegments)]
pub fn layout_segments() -> Result<JsValue, JsValue> {
    let fields: Vec<String> = SEGMENTS
        .iter()
        .map(|(name, parts)| {
            let parts: Vec<String> = parts.iter().map(|part| format!("{part:?}")).collect();
            format!("{name:?}:[{}]", parts.join(","))
        })
        .collect();
    JSON::parse(&format!("{{{}}}", fields.join(",")))
}

/// The names of the two directories the state root can be, under the home directory: the current one first, then the older one a person who has only that one keeps using. The host joins each to the home directory with its own separators.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text the names make.
#[wasm_bindgen(js_name = homeDirnames)]
pub fn home_dirnames() -> Result<JsValue, JsValue> {
    JSON::parse(&format!("[{HOME_DIRNAME:?},{LEGACY_HOME_DIRNAME:?}]"))
}

/// Which state root applies: `from_env` (`AGENT_SHIM_HOME`) when set and not empty, else the older root when only that one exists as a directory, else the current one. The host passes the two candidate paths, joined with its own separators, and whether each is a directory.
#[wasm_bindgen(js_name = chooseAgentShimHome)]
#[must_use]
pub fn choose_agent_shim_home_js(
    from_env: Option<String>,
    current: &str,
    legacy: &str,
    current_is_directory: bool,
    legacy_is_directory: bool,
) -> String {
    choose_agent_shim_home(
        from_env.as_deref(),
        current,
        legacy,
        current_is_directory,
        legacy_is_directory,
    )
}

/// The text of a JavaScript value as JSON, or the error `JSON.stringify` throws. A member whose value is `undefined` is left out, as JSON leaves it.
fn json_text(value: &JsValue) -> Result<String, JsValue> {
    JSON::stringify(value)?
        .as_string()
        .ok_or_else(|| JsValue::from_str("the value has no JSON form"))
}

/// A JavaScript value read as a JSON value, or the `Error` of reading it.
fn read_value(value: &JsValue) -> Result<Value, JsValue> {
    serde_json::from_str(&json_text(value)?)
        .map_err(|_| js_sys::Error::new("the value is not JSON").into())
}

/// `CLAUDE_USE_*` variables copied to their `AGENT_SHIM_*` names where that name is not set, an empty value counting as set: `{ aliased, env }`, the legacy names that supplied a value in sorted order and the environment with the copies added. `env` is not changed; a member that is not a string, or is `undefined`, is read as absent.
///
/// # Errors
/// An `Error` when `env` is not an object of strings.
#[wasm_bindgen(js_name = aliasLegacyEnv)]
pub fn alias_legacy_env_js(env: &JsValue) -> Result<JsValue, JsValue> {
    let mut variables: BTreeMap<String, String> = serde_json::from_value(read_value(env)?)
        .map_err(|_| js_sys::Error::new("expected an object of strings"))?;
    let aliased = alias_legacy_env(&mut variables);
    let result = serde_json::json!({ "aliased": aliased, "env": variables });
    JSON::parse(&result.to_string())
}

/// The headers with each `x-claude-use-*` name written as its `x-agent-shim-*` name and no legacy name left; a header present under the current name wins over its legacy copy. A header whose value is `undefined` is left out.
///
/// # Errors
/// An `Error` when `headers` is not an object.
#[wasm_bindgen(js_name = aliasLegacyWireHeaders)]
pub fn alias_legacy_wire_headers_js(headers: &JsValue) -> Result<JsValue, JsValue> {
    let Value::Object(read) = read_value(headers)? else {
        return Err(js_sys::Error::new("expected an object").into());
    };
    JSON::parse(&Value::Object(alias_legacy_wire_headers(&read)).to_string())
}

/// Whether the name a binary was invoked under is one `shim enable` creates for the client's own command: `claude`, or `claude.exe` in any case.
#[wasm_bindgen(js_name = isInvokedAsClaude)]
#[must_use]
pub fn is_invoked_as_claude_js(invoked_name: &str) -> bool {
    is_invoked_as_claude(invoked_name)
}
