//! The wasm binding of `agent-shim-core`.
//!
//! The functions are the ones the TypeScript modules of the same names had, and a value crosses as a plain JavaScript value: a string as the UTF-16 code units it is (an unpaired surrogate reads as U+FFFD, which no rule of this crate tells apart from the surrogate), the layout as a plain object. What the host knows that Rust does not, whether a path is a directory, is looked up by the host and passed in as the answer, and the host joins paths with its own separators.

use agent_shim_core::names::{is_file_name, is_stored_name};
use agent_shim_core::paths::{HOME_DIRNAME, LEGACY_HOME_DIRNAME, SEGMENTS, choose_agent_shim_home};
use js_sys::JSON;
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
