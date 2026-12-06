//! The wasm binding of `agent-shim-core`.
//!
//! The functions are the ones the TypeScript modules of the same names had, and a value crosses as a plain JavaScript value: a string as the UTF-16 code units it is (an unpaired surrogate reads as U+FFFD, which no rule of this crate tells apart from the surrogate), the layout as a plain object. What the host knows that Rust does not, whether a path is a directory, is passed in as a function.

use std::cell::RefCell;

use agent_shim_core::names::{is_file_name, is_stored_name};
use agent_shim_core::paths::{LayoutPaths, resolve_agent_shim_home};
use js_sys::{Function, JSON, Reflect};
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

/// Every path of the state root `root`, as a plain object under the names the TypeScript `LayoutPaths` gives them.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text the layout writes.
#[wasm_bindgen(js_name = buildLayoutPaths)]
pub fn build_layout_paths(root: &str) -> Result<JsValue, JsValue> {
    JSON::parse(&LayoutPaths::build(root).to_json().to_string())
}

/// The state root: `AGENT_SHIM_HOME` from `env` when set and not empty, else `.agent-shim` under `home`, else the older `.claude-use` when only that one is a directory.
///
/// `env` is an object whose own properties are the variables, `undefined` meaning unset, and `is_directory` is called with each candidate path and returns whether it is a directory. A value `is_directory` throws is thrown on from here.
///
/// # Errors
/// What `is_directory` or a getter on `env` throws.
#[wasm_bindgen(js_name = resolveAgentShimHome)]
pub fn resolve_agent_shim_home_js(
    env: &JsValue,
    home: &str,
    is_directory: &Function,
) -> Result<String, JsValue> {
    let failure: RefCell<Option<JsValue>> = RefCell::new(None);
    let record = |error: JsValue| {
        failure.borrow_mut().get_or_insert(error);
    };
    let read_env = |key: &str| match Reflect::get(env, &JsValue::from_str(key)) {
        Ok(value) => value.as_string(),
        Err(error) => {
            record(error);
            None
        }
    };
    let check_directory = |candidate: &str| match is_directory
        .call1(&JsValue::UNDEFINED, &JsValue::from_str(candidate))
    {
        Ok(answer) => answer.is_truthy(),
        Err(error) => {
            record(error);
            false
        }
    };
    let resolved = resolve_agent_shim_home(&read_env, home, &check_directory);
    match failure.into_inner() {
        Some(error) => Err(error),
        None => Ok(resolved),
    }
}
