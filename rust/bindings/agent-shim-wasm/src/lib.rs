//! The wasm binding of `agent-shim-core`.
//!
//! The functions are the ones the TypeScript modules of the same names had, and a value crosses as a plain JavaScript value: a string as the UTF-16 code units it is (an unpaired surrogate reads as U+FFFD, which no rule of this crate tells apart from the surrogate), the layout as a plain object. What the host knows that Rust does not, whether a path is a directory, is looked up by the host and passed in as the answer, and the host joins paths with its own separators.

use std::cell::RefCell;
use std::collections::BTreeMap;

use agent_shim_core::keys::KEYS;
use agent_shim_core::legacy::{alias_legacy_env, alias_legacy_wire_headers, is_invoked_as_claude};
use agent_shim_core::names::{is_file_name, is_stored_name};
use agent_shim_core::paths::{HOME_DIRNAME, LEGACY_HOME_DIRNAME, SEGMENTS, choose_agent_shim_home};
use agent_shim_core::resolve::conditions::{
    ConditionContext, HostRegExp, evaluate_when_with, is_duration, parse_duration, references_fact,
};
use agent_shim_core::resolve::extends::{ProfileLoader, ProfileSource};
use agent_shim_core::resolve::json::{
    assembled_cascade_json, cascade_input, classification_json, descend_policy_for,
    layers_from_json, linearised_profiles_json, profile_source, reconciliation_plan,
    resolve_decisions_state,
};
use agent_shim_core::resolve::matching::{
    EntryKeyReason, canonical_key_json, canonicalise_entry_key, is_exact_pattern,
    literal_prefix_of, match_branch, normalise_relative, pattern_could_reach_under,
};
use agent_shim_core::resolve::matching::{Matcher, compile_matcher};
use agent_shim_core::resolve::projects::{
    PatternFragment, detect_encoding_ambiguity, encode_project_path, encode_project_pattern,
    expand_home, split_on_wildcards,
};
use agent_shim_core::statusline_settings::SettingsError;
use js_sys::{JSON, Reflect};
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

/// Every statusline setting, in declaration order, as `statusline keys` lists them: `{ path, kind, choices, description, defaultValue, optional, unsettable }` each, `defaultValue` being `null` for a setting with no default.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text a table of settings writes.
#[wasm_bindgen(js_name = statuslineKeys)]
pub fn statusline_keys() -> Result<JsValue, JsValue> {
    let keys: Vec<Value> = KEYS
        .iter()
        .map(|key| {
            serde_json::json!({
                "path": key.path,
                "kind": key.kind,
                "choices": key.choices,
                "description": key.description,
                "defaultValue": key.default_value.clone().unwrap_or(Value::Null),
                "optional": key.optional,
                "unsettable": key.unsettable,
            })
        })
        .collect();
    JSON::parse(&Value::Array(keys).to_string())
}

/// A function of the selection engine called by name with its arguments as a list, answered as the JSON it writes (`selectMember`, `candidateOf`, `observationOf` and `blendedPricePerMTok`).
///
/// # Errors
/// An `Error` when `name` is not one of those functions, `args` is not a list of JSON values, or an argument is not of the shape the function reads.
#[wasm_bindgen(js_name = selectionCall)]
pub fn selection_call(name: &str, args: &JsValue) -> Result<JsValue, JsValue> {
    let Value::Array(args) = read_value(args)? else {
        return Err(js_sys::Error::new("the arguments are not a list").into());
    };
    let answer = agent_shim_core::selection_wire::call(name, &args).ok_or_else(|| {
        js_sys::Error::new(&format!(
            "{name} is not a selection function or was given arguments it cannot read"
        ))
    })?;
    JSON::parse(&answer.to_string())
}

/// A model-name function called by name with its arguments as a list, answered as the JSON it writes: the identity and relation of model names, the tier of a Claude name, and the families a catalogue's targets fall into.
///
/// # Errors
/// An `Error` when `name` is not one of those functions, `args` is not a list of JSON values, or an argument is not of the shape the function reads.
#[wasm_bindgen(js_name = modelsCall)]
pub fn models_call(name: &str, args: &JsValue) -> Result<JsValue, JsValue> {
    let Value::Array(args) = read_value(args)? else {
        return Err(js_sys::Error::new("the arguments are not a list").into());
    };
    let answer = agent_shim_core::models_wire::call(name, &args).ok_or_else(|| {
        js_sys::Error::new(&format!(
            "{name} is not a model-name function or was given arguments it cannot read"
        ))
    })?;
    JSON::parse(&answer.to_string())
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

/// An `Error` with a name, so a host can tell which of its own error classes to build from it.
fn named_error(name: &str, message: &str) -> js_sys::Error {
    let error = js_sys::Error::new(message);
    error.set_name(name);
    error
}

/// A member set on an error, for the host to read.
fn with_member(error: js_sys::Error, member: &str, value: &str) -> Result<JsValue, JsValue> {
    Reflect::set(
        &error,
        &JsValue::from_str(member),
        &JsValue::from_str(value),
    )?;
    Ok(error.into())
}

/// A duration literal such as `90d` or `500ms` in milliseconds.
///
/// # Errors
/// An `Error` naming the text and what a duration is, when it is none.
#[wasm_bindgen(js_name = parseDuration)]
pub fn parse_duration_js(value: &str) -> Result<f64, JsValue> {
    parse_duration(value).map_err(|message| js_sys::Error::new(&message).into())
}

/// Whether `value` is a duration literal: a count without a leading zero, then `ms`, `s`, `m`, `h`, `d` or `w`.
#[wasm_bindgen(js_name = isDuration)]
#[must_use]
pub fn is_duration_js(value: &str) -> bool {
    is_duration(value)
}

/// Whether `branch` matches the glob `pattern`; a detached head, an empty name or no branch never matches.
#[wasm_bindgen(js_name = matchBranch)]
#[must_use]
pub fn match_branch_js(pattern: &str, branch: Option<String>, detached: Option<bool>) -> bool {
    match_branch(pattern, branch.as_deref(), detached.unwrap_or(false))
}

/// A real working directory written the way Claude Code names its project directory: every character that is not a letter or digit becomes a dash.
#[wasm_bindgen(js_name = encodeProjectPath)]
#[must_use]
pub fn encode_project_path_js(real_path: &str) -> String {
    encode_project_path(real_path)
}

/// A leading `~` written as the home directory; a `~` anywhere else is an ordinary character.
#[wasm_bindgen(js_name = expandHome)]
#[must_use]
pub fn expand_home_js(fragment: &str, home: &str) -> String {
    expand_home(fragment, home)
}

/// A `history/projects/` path fragment, `~` expanded and the wildcards kept, as the directory name Claude Code uses.
///
/// # Errors
/// An `Error` named `UnrootedProjectPathError` with the `fragment`, when it is neither `~`-rooted nor absolute.
#[wasm_bindgen(js_name = encodeProjectPattern)]
pub fn encode_project_pattern_js(fragment: &str, home: &str) -> Result<String, JsValue> {
    encode_project_pattern(fragment, home).map_err(|error| {
        with_member(
            named_error("UnrootedProjectPathError", &error.message()),
            "fragment",
            &error.fragment,
        )
        .unwrap_or_else(|failure| failure)
    })
}

/// A pattern split into alternating literal runs and wildcard tokens: a list of `{ kind: "literal" | "wildcard", text }`.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text the pieces make.
#[wasm_bindgen(js_name = splitOnWildcards)]
pub fn split_on_wildcards_js(pattern: &str) -> Result<JsValue, JsValue> {
    let pieces: Vec<serde_json::Value> = split_on_wildcards(pattern)
        .into_iter()
        .map(|piece| match piece {
            PatternFragment::Literal(text) => {
                serde_json::json!({ "kind": "literal", "text": text })
            }
            PatternFragment::Wildcard(token) => {
                serde_json::json!({ "kind": "wildcard", "text": token })
            }
        })
        .collect();
    JSON::parse(&Value::Array(pieces).to_string())
}

/// A path fragment with its separators and dots normalised the way the resolver compares them.
#[wasm_bindgen(js_name = normaliseRelative)]
#[must_use]
pub fn normalise_relative_js(fragment: &str) -> String {
    normalise_relative(fragment)
}

/// Whether `pattern` has no wildcard, so it names exactly one path.
#[wasm_bindgen(js_name = isExactPattern)]
#[must_use]
pub fn is_exact_pattern_js(pattern: &str) -> bool {
    is_exact_pattern(pattern)
}

/// The literal path a pattern starts with, before its first wildcard.
#[wasm_bindgen(js_name = literalPrefixOf)]
#[must_use]
pub fn literal_prefix_of_js(pattern: &str) -> String {
    literal_prefix_of(pattern).to_owned()
}

/// Whether a path under `dir` could match `pattern`, so a walk knows whether to descend into it.
#[wasm_bindgen(js_name = patternCouldReachUnder)]
#[must_use]
pub fn pattern_could_reach_under_js(pattern: &str, dir: &str) -> bool {
    pattern_could_reach_under(pattern, dir)
}

/// An entries key as a pattern over paths relative to `~/.claude`: `{ declaredCategory, canonicalPattern, projectFragment? }`.
///
/// # Errors
/// An `Error` named `EntryKeyError` with the `key` and a `reason` of `malformed` or `unrooted-project-path`, when the key cannot be canonicalised.
#[wasm_bindgen(js_name = canonicaliseEntryKey)]
pub fn canonicalise_entry_key_js(key: &str, home: &str) -> Result<JsValue, JsValue> {
    match canonicalise_entry_key(key, home) {
        Ok(canonical) => JSON::parse(&canonical_key_json(&canonical).to_string()),
        Err(error) => {
            let reason = match error.reason {
                EntryKeyReason::UnrootedProjectPath => "unrooted-project-path",
                EntryKeyReason::Malformed => "malformed",
            };
            let named = named_error("EntryKeyError", &error.message);
            Reflect::set(
                &named,
                &JsValue::from_str("key"),
                &JsValue::from_str(&error.key),
            )?;
            Err(with_member(named, "reason", reason).unwrap_or_else(|failure| failure))
        }
    }
}

/// Each case where the encoded form of a `history/projects/` fragment could correspond to more than one real path: `{ fragment, encoded, reason, detail }` for a literal character the encoding collapses to a dash, and for two fragments that encode identically. When `existing_names` is given, the detail also says how many existing project directories a form matches.
///
/// # Errors
/// The error `JSON.parse` throws, which cannot happen for the text the records make.
#[wasm_bindgen(js_name = detectEncodingAmbiguity)]
pub fn detect_encoding_ambiguity_js(
    fragments: Vec<String>,
    home: &str,
    existing_names: Option<Vec<String>>,
) -> Result<JsValue, JsValue> {
    let found: Vec<Value> = detect_encoding_ambiguity(&fragments, home, existing_names.as_deref())
        .iter()
        .map(agent_shim_core::resolve::projects::EncodingAmbiguity::to_json)
        .collect();
    JSON::parse(&Value::Array(found).to_string())
}

/// Runs `run` over a loader for the profiles an `extends` chain visits, taken from `spec.profiles`, a map from a profile's name to `{ profile, entryOrder?, filepath? }`, or from `load_profile`, which is called with a profile's name once per profile visited and returns the same, or `undefined` when there is none.
///
/// # Errors
/// An `Error` when both sources are given or what `load_profile` returns is not JSON; the exception `load_profile` throws, unchanged, after `run` has finished.
fn with_profile_loader<R>(
    spec: &Value,
    load_profile: Option<&js_sys::Function>,
    run: impl FnOnce(ProfileLoader<'_>) -> R,
) -> Result<R, JsValue> {
    let held = spec.get("profiles");
    if load_profile.is_some() && held.is_some() {
        return Err(js_sys::Error::new(
            "give the profiles in spec.profiles or through loadProfile, not both",
        )
        .into());
    }
    let failure: RefCell<Option<JsValue>> = RefCell::new(None);
    let from_function = |load: &js_sys::Function, name: &str| -> Option<ProfileSource> {
        let loaded = load
            .call1(&JsValue::NULL, &JsValue::from_str(name))
            .and_then(|found| {
                if found.is_undefined() || found.is_null() {
                    return Ok(None);
                }
                Ok(profile_source(&json_of(&found)?))
            });
        match loaded {
            Ok(source) => source,
            Err(error) => {
                failure.borrow_mut().get_or_insert(error);
                None
            }
        }
    };
    let load = |name: &str| match (load_profile, held) {
        (Some(load), _) => from_function(load, name),
        (None, Some(held)) => held.get(name).and_then(profile_source),
        (None, None) => None,
    };
    let result = run(&load);
    match failure.into_inner() {
        Some(error) => Err(error),
        None => Ok(result),
    }
}

/// The ordered layers of a launch's configuration cascade, the diagnostics the walk raised and the identity and configuration profile it met: `{ layers, diagnostics, identityPin?, directoryConfigProfile? }`.
///
/// `spec` is `{ globalConfig?, baseConfigProfile?, levels?, cliOverride?, profiles? }`, each configuration source as `{ config, entryOrder?, filepath }` (a directory rule as `{ rule, entryOrder?, filepath }`); the profiles come from `spec.profiles` or `load_profile`, not both.
///
/// # Errors
/// An `Error` when `spec` is not JSON or both profile sources are given; the exception `load_profile` throws, unchanged.
#[wasm_bindgen(js_name = assembleCascade)]
pub fn assemble_cascade_js(
    spec: &JsValue,
    load_profile: Option<js_sys::Function>,
) -> Result<JsValue, JsValue> {
    let spec = json_of(spec)?;
    let assembled = with_profile_loader(&spec, load_profile.as_ref(), |load| {
        agent_shim_core::resolve::walk::assemble_cascade(&cascade_input(&spec, load))
    })?;
    JSON::parse(&assembled_cascade_json(&assembled).to_string())
}

/// The cascade's layers folded into what a launch reads: `{ categories, rules, launch, models?, diagnostics }`, the categories and the rules as lists of `[name, value]` pairs in the order they were first set, each rule without its matcher.
///
/// # Errors
/// An `Error` when `layers` is not a list of layers; the error named `ZodError` or `RangeError` the statusline settings raise when they are invalid or cannot be drawn together.
#[wasm_bindgen(js_name = flattenLayers)]
pub fn flatten_layers_js(layers: &JsValue, home: &str) -> Result<JsValue, JsValue> {
    let layers = layers_from_json(&json_of(layers)?)
        .ok_or_else(|| JsValue::from(js_sys::Error::new("layers is not a list of layers")))?;
    let flattened = agent_shim_core::resolve::flatten::flatten_layers(&layers, home)
        .map_err(|error| settings_error(&error))?;
    JSON::parse(&flattened.to_json().to_string())
}

/// Everything one launch needs resolved: `{ assembled, flattened, decisions, farm, diagnostics }`, with the decisions as `[relPath, decision]` pairs.
///
/// `spec` is the cascade as for `assembleCascade`, `facts` the entry facts with the `claudeHome` the farm links into, and `classification` the `{ defaults, overlay? }` the entries are classified against, the shipped map when absent.
///
/// # Errors
/// An `Error` when an argument is malformed or both profile sources are given; the exception `load_profile` throws, unchanged; the error named `ZodError` or `RangeError` the statusline settings raise.
#[wasm_bindgen(js_name = resolveDecisions)]
pub fn resolve_decisions_js(
    spec: &JsValue,
    facts: &JsValue,
    classification: Option<JsValue>,
    load_profile: Option<js_sys::Function>,
) -> Result<JsValue, JsValue> {
    let spec = json_of(spec)?;
    let facts = json_of(facts)?;
    let classification = classification
        .filter(|given| !given.is_undefined() && !given.is_null())
        .map(|given| json_of(&given))
        .transpose()?;
    let state = with_profile_loader(&spec, load_profile.as_ref(), |load| {
        resolve_decisions_state(&spec, &facts, classification.as_ref(), load)
    })?
    .ok_or_else(|| JsValue::from(js_sys::Error::new("spec or facts is malformed")))?
    .map_err(|error| settings_error(&error))?;
    JSON::parse(&state.to_json().to_string())
}

/// A canonical pattern compiled once, matching the pattern itself and everything beneath it, over paths relative to `~/.claude`.
#[wasm_bindgen]
pub struct PatternMatcher {
    matcher: Matcher,
}

#[wasm_bindgen]
impl PatternMatcher {
    /// Compiles `pattern`, a canonical pattern as `canonicaliseEntryKey` gives it.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(pattern: &str) -> PatternMatcher {
        PatternMatcher {
            matcher: compile_matcher(pattern),
        }
    }

    /// Whether `relative_path` is the pattern's or lies beneath what it matches.
    #[wasm_bindgen(js_name = matches)]
    #[must_use]
    pub fn matches(&self, relative_path: &str) -> bool {
        self.matcher.is_match(relative_path)
    }
}

/// The error the statusline settings raise, with the name the TypeScript raised for the same fault.
fn settings_error(error: &SettingsError) -> JsValue {
    match error {
        SettingsError::Range(message) => js_sys::RangeError::new(message).into(),
        SettingsError::Invalid(_) => named_error(error.name(), &error.message()).into(),
    }
}

/// A JavaScript value as the JSON value it stringifies to.
fn json_of(value: &JsValue) -> Result<Value, JsValue> {
    let text = JSON::stringify(value)?.as_string().unwrap_or_default();
    serde_json::from_str(&text).map_err(|error| js_sys::Error::new(&error.to_string()).into())
}

/// What the previous resync's farm holds that the new one must adopt, skip or report: `{ actions, diagnostics, conservative }`.
///
/// `given` is `{ manifest?, farmListing, canonicalListing }`, each listing a list of `{ rel, kind, contentHash? }`; only the manifest's `materialised` list is read, and an absent manifest means the previous resync's was missing or unusable.
///
/// # Errors
/// An `Error` when `given` is not JSON or a listing is malformed.
#[wasm_bindgen(js_name = planReconciliation)]
pub fn plan_reconciliation_js(given: &JsValue) -> Result<JsValue, JsValue> {
    let given = json_of(given)?;
    let plan = reconciliation_plan(&given)
        .ok_or_else(|| JsValue::from(js_sys::Error::new("a listing is malformed")))?;
    JSON::parse(&plan.to_json().to_string())
}

/// The `extends` chain of the profile `root`, base first: `{ order, diagnostics }`.
///
/// `profiles` is a map from a profile's name to `{ profile, entryOrder?, filepath? }`, or a function called with a profile's name once per profile visited, returning the same or `undefined` when there is none.
///
/// # Errors
/// An `Error` when `profiles` is neither of those or what the function returns is not JSON; the exception the function throws, unchanged.
#[wasm_bindgen(js_name = lineariseProfile)]
pub fn linearise_profile_js(root: &str, profiles: &JsValue) -> Result<JsValue, JsValue> {
    let function = profiles.dyn_ref::<js_sys::Function>();
    let spec = if function.is_some() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "profiles": json_of(profiles)? })
    };
    let linearised =
        with_profile_loader(&spec, function, |load| linearised_profiles_json(root, load))?;
    JSON::parse(&linearised.to_string())
}

/// The regular-expression engine of the host: `new RegExp(pattern)` with no flags, tested with `.test(text)`, as the TypeScript evaluator reads a `matches` pattern. It constructs and calls through `Reflect`, never through code built from a string, which a Cloudflare Worker forbids.
struct HostRegExpEngine;

impl HostRegExp for HostRegExpEngine {
    fn test(&self, pattern: &str, text: &str) -> Option<bool> {
        let constructor = Reflect::get(&js_sys::global(), &JsValue::from_str("RegExp")).ok()?;
        let constructor: js_sys::Function = constructor.dyn_into().ok()?;
        let arguments = js_sys::Array::of1(&JsValue::from_str(pattern));
        let expression = Reflect::construct(&constructor, &arguments).ok()?;
        let test: js_sys::Function = Reflect::get(&expression, &JsValue::from_str("test"))
            .ok()?
            .dyn_into()
            .ok()?;
        test.call1(&expression, &JsValue::from_str(text))
            .ok()?
            .as_bool()
    }
}

/// Whether a `when` holds against what is known: `{ status: "definite", passed, checked, failed }`, or `{ status: "indeterminate", reason, checked }` when a fact it needs is missing. A `matches` or `notMatches` pattern is tested with the host's own `RegExp`, so a pattern means here what it means to the TypeScript evaluator.
///
/// `when` is the object form or a predicate tree, or `undefined` for no condition. `context` is `{ nowMs, env, fact?, branch?, branchDetached?, pool?, request?, providerQuota? }`, `fact` carrying the entry's `latestMtimeMs` and `totalSizeBytes`.
///
/// # Errors
/// An `Error` when `when` or `context` is not JSON, or `context` lacks a numeric `nowMs` or an `env` object.
#[wasm_bindgen(js_name = evaluateWhen)]
pub fn evaluate_when_js(when: &JsValue, context: &JsValue) -> Result<JsValue, JsValue> {
    let when = optional_json(when)?;
    let context = ConditionContext::from_json(&json_of(context)?).ok_or_else(|| {
        JsValue::from(js_sys::Error::new(
            "context needs a numeric nowMs and an env object",
        ))
    })?;
    JSON::parse(
        &evaluate_when_with(when.as_ref(), &context, &HostRegExpEngine)
            .to_json()
            .to_string(),
    )
}

/// Parses a configuration document as the named schema, as the Zod schema of the same name does: `{ ok: true, data }` with the value it returns, or `{ ok: false, paths }` with each distinct place it refuses the document at, its keys joined by dots.
///
/// `schema` is `CategoryMapSchema`, `EntriesSchema`, `ConfigProfileSchema`, `DirectoryRulesSchema`, `PortableConfigSchema`, `IdentitySchema`, `GlobalConfigSchema` or `ProviderSchema`. `is_time_zone` takes a text and answers whether it names an IANA time zone, which only the host's time zone data can say; `parse_url` takes a text and answers `{ protocol, port }` of the host's own `URL` for it, or nothing when it does not parse, so the answers are the ones the URL constructor gives. A schema that holds neither never calls them.
///
/// # Errors
/// An `Error` when `schema` names no configuration schema or `value` is not JSON.
#[wasm_bindgen(js_name = validateConfig)]
pub fn validate_config_js(
    schema: &str,
    value: &JsValue,
    is_time_zone: &js_sys::Function,
    parse_url: &js_sys::Function,
) -> Result<JsValue, JsValue> {
    let parsed = read_config(schema, value, is_time_zone, parse_url)?;
    JSON::parse(&agent_shim_core::config_parse::parse_result_json(parsed).to_string())
}

/// Parses a configuration document as `validateConfig` does and answers with every issue in full: `{ ok: true, data }`, or `{ ok: false, issues }` with each issue's `path` (a list of keys), `message` and `kind` (`unexpectedProperty` or `other`).
///
/// # Errors
/// An `Error` when `schema` names no configuration schema or `value` is not JSON.
#[wasm_bindgen(js_name = readConfig)]
pub fn read_config_js(
    schema: &str,
    value: &JsValue,
    is_time_zone: &js_sys::Function,
    parse_url: &js_sys::Function,
) -> Result<JsValue, JsValue> {
    let parsed = read_config(schema, value, is_time_zone, parse_url)?;
    JSON::parse(&agent_shim_core::config_parse::parse_issues_json(parsed).to_string())
}

/// The configuration schema `schema` reading `value`, with the host's own time zone and URL checks.
fn read_config(
    schema: &str,
    value: &JsValue,
    is_time_zone: &js_sys::Function,
    parse_url: &js_sys::Function,
) -> Result<agent_shim_core::config_parse::Parsed, JsValue> {
    use agent_shim_core::config_parse as parse;
    let value = json_of(value)?;
    let time_zone = |name: &str| {
        is_time_zone
            .call1(&JsValue::NULL, &JsValue::from_str(name))
            .ok()
            .and_then(|answer| answer.as_bool())
            .unwrap_or(false)
    };
    let url_parts = |text: &str| -> Option<parse::ParsedUrl> {
        let answer = parse_url
            .call1(&JsValue::NULL, &JsValue::from_str(text))
            .ok()?;
        if answer.is_null() || answer.is_undefined() {
            return None;
        }
        let protocol = js_sys::Reflect::get(&answer, &JsValue::from_str("protocol"))
            .ok()?
            .as_string()?;
        let port = js_sys::Reflect::get(&answer, &JsValue::from_str("port"))
            .ok()?
            .as_string()?;
        Some(parse::ParsedUrl {
            scheme: protocol.trim_end_matches(':').to_owned(),
            port,
        })
    };
    agent_shim_core::config_schemas::read(schema, &value, &time_zone, &url_parts).ok_or_else(|| {
        js_sys::Error::new(&format!("no configuration schema is called {schema}")).into()
    })
}

/// Whether a predicate-tree `when` names the reference `key`; the object form and no condition name none.
///
/// # Errors
/// An `Error` when `when` is not JSON.
#[wasm_bindgen(js_name = referencesFact)]
pub fn references_fact_js(when: &JsValue, key: &str) -> Result<bool, JsValue> {
    Ok(references_fact(optional_json(when)?.as_ref(), key))
}

/// The JSON value a JavaScript value stringifies to, or None for `undefined`.
fn optional_json(value: &JsValue) -> Result<Option<Value>, JsValue> {
    if value.is_undefined() {
        return Ok(None);
    }
    json_of(value).map(Some)
}

/// Which directories of `~/.claude` the walk that builds the entry facts must enter, for one cascade. The rules live in the wasm module, so a query is one call that carries a directory name and nothing else.
#[wasm_bindgen]
pub struct DescendPolicy {
    policy: agent_shim_core::resolve::walk_policy::DescendPolicy,
}

#[wasm_bindgen]
impl DescendPolicy {
    /// Whether the walk must enter the directory at `dir_rel`, relative to `~/.claude`.
    #[wasm_bindgen(js_name = enters)]
    #[must_use]
    pub fn enters(&self, dir_rel: &str) -> bool {
        self.policy.enters(dir_rel)
    }
}

/// The walk policy of the cascade `spec` describes, with `home` the real home directory: the cascade is assembled and flattened inside the module and its rules go straight to the policy.
///
/// `spec` is `{ globalConfig?, baseConfigProfile?, levels?, cliOverride?, profiles? }` as for `assembleCascade`; the profiles come from `spec.profiles` or `load_profile`, not both.
///
/// # Errors
/// An `Error` when `spec` is not JSON or both profile sources are given; the exception `load_profile` throws, unchanged; the error named `ZodError` or `RangeError` the statusline settings raise.
#[wasm_bindgen(js_name = descendPolicyFor)]
pub fn descend_policy_for_js(
    spec: &JsValue,
    home: &str,
    load_profile: Option<js_sys::Function>,
) -> Result<DescendPolicy, JsValue> {
    let spec = json_of(spec)?;
    let policy = with_profile_loader(&spec, load_profile.as_ref(), |load| {
        descend_policy_for(&spec, home, load)
    })?
    .map_err(|error| settings_error(&error))?;
    Ok(DescendPolicy { policy })
}

/// The category of each top-level `~/.claude` entry name: `{ classification, unclassified }`, the classification as `[name, category or null]` pairs in the order the names were given, a name nothing recognises being `null` and listed in `unclassified`.
///
/// `options` is `{ defaults?, overlay? }`: the category map the names are classified against, the shipped one when absent, and a local overlay of the user's own answers.
///
/// # Errors
/// An `Error` when `options` is not JSON.
#[wasm_bindgen(js_name = classifyEntries)]
pub fn classify_entries_js(names: Vec<String>, options: &JsValue) -> Result<JsValue, JsValue> {
    let options = optional_json(options)?.unwrap_or(Value::Null);
    JSON::parse(&classification_json(&names, &options).to_string())
}
