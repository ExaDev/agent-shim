//! Runtime route overrides store, matching, revision-cached reader, and consistency checks.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config_parse::Issue;
use crate::config_store::{
    ConfigFs, ConfigStoreError, config_fault_of, in_order_of, read_json_file,
    write_json_file_atomic,
};
use crate::families::{FAMILY_PREFIX, build_families, family_named};
use crate::models::{claude_name_tier, is_bare_claude_name, without_context_marker};
use crate::paths::LayoutPaths;
use crate::runtime_shapes::{repairable_route_overrides_result, route_overrides_result};
use crate::sanitise::is_js_space;
use crate::selectors::{
    Lookup, Parsed as SelectorParsed, SelectorPorts, Target, expand_selector_name,
    parse_selector_name,
};

use super::{ANTHROPIC_ROUTE_NAME, AUTO_MODEL};

/// Scope at which a route override entry is recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOverrideScope {
    Global,
    Provider(String),
    Identity(String),
    Session(String),
}

impl RouteOverrideScope {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Provider(_) => "provider",
            Self::Identity(_) => "identity",
            Self::Session(_) => "session",
        }
    }

    #[must_use]
    pub fn scope_label(&self) -> String {
        match self {
            Self::Global => "global".to_owned(),
            Self::Provider(name) => format!("provider:{name}"),
            Self::Identity(name) => format!("identity:{name}"),
            Self::Session(name) => format!("session:{name}"),
        }
    }
}

/// Request scope identifiers consulted during model routing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverrideScopeIds<'a> {
    pub session_id: Option<&'a str>,
    pub identity: Option<&'a str>,
    pub provider: Option<&'a str>,
}

/// Matching override entry returned by [`override_matches`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideMatch {
    pub scope: RouteOverrideScope,
    pub key: String,
    pub target: String,
    /// Whether the key is the model's exact name, and not its class.
    pub exact: bool,
}

/// Outranked scope summary reported by `check` and `model explain`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutrankedOverride {
    pub scope: String,
    pub target: String,
}

/// Active effective override summary with outranked entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyingOverride {
    pub model: String,
    pub target: String,
    pub scope: String,
    pub outranks: Vec<OutrankedOverride>,
}

/// Result of a revision-cached read for hot-path routing.
#[derive(Clone, Debug, PartialEq)]
pub enum RouteOverridesRead {
    Table(Value),
    Fault(String),
}

/// Severity of a route override doctor/check finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideFindingSeverity {
    Pass,
    Warn,
    Fail,
}

/// One diagnostic finding on `route-overrides.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideFinding {
    pub severity: OverrideFindingSeverity,
    pub message: String,
}

/// Empty `route-overrides.json` object (`{ "schemaVersion": 1 }`).
#[must_use]
pub fn no_route_overrides() -> Value {
    json!({ "schemaVersion": 1 })
}

/// The keys a removal of `model` in `scope` takes, as they are stored: the lower-case key, and any a hand edit wrote in another case.
#[must_use]
pub fn stored_override_keys(
    overrides: &Value,
    scope: &RouteOverrideScope,
    model: &str,
) -> Vec<String> {
    let canonical = override_key_of(model);
    table_for_scope(overrides, scope)
        .map(|table| {
            table
                .keys()
                .filter(|existing| existing.to_lowercase() == canonical)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Canonical override key for a bare Claude name or tier (exact lowercased name).
#[must_use]
pub fn override_key_of(key: &str) -> String {
    key.to_lowercase()
}

/// Whether `key` is valid as a route override key: a bare Claude name or tier without `[1m]` context marker.
#[must_use]
pub fn is_override_key(key: &str) -> bool {
    is_bare_claude_name(key) && !key.to_lowercase().ends_with("[1m]")
}

/// Why `target` cannot be an override's target by its shape alone, or `None` when it can: the bare model `auto` names no provider, and a target the door would look up again is never looked up again, so only its shape is checked here (what it names is checked by the caller against the configuration).
#[must_use]
pub fn override_target_shape_problem(target: &str) -> Option<String> {
    if target.trim_matches(is_js_space).is_empty() {
        return Some("a target names a model".to_owned());
    }
    (without_context_marker(target) == AUTO_MODEL).then(|| {
        format!(
            "\"{AUTO_MODEL}\" alone names no provider: name the provider's live model as <provider>/{AUTO_MODEL}"
        )
    })
}

/// `text` as JSON writes a string, the quoting every message of the overrides commands uses for a name.
pub fn json_quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// Refuses a named scope whose name is empty: a new entry must name what it applies to.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` naming the scope's kind.
pub fn require_named_scope(scope: &RouteOverrideScope) -> Result<(), ConfigStoreError> {
    match scope {
        RouteOverrideScope::Global => Ok(()),
        RouteOverrideScope::Provider(name)
        | RouteOverrideScope::Identity(name)
        | RouteOverrideScope::Session(name)
            if name.is_empty() =>
        {
            Err(ConfigStoreError::Usage(format!(
                "An override's {} cannot be empty: name the {} it applies to.",
                scope.kind(),
                scope.kind()
            )))
        }
        _ => Ok(()),
    }
}

/// A scope as a message names it: `globally`, or `for <kind> "<name>"`.
#[must_use]
pub fn describe_scope(scope: &RouteOverrideScope) -> String {
    match scope {
        RouteOverrideScope::Global => "globally".to_owned(),
        RouteOverrideScope::Provider(name)
        | RouteOverrideScope::Identity(name)
        | RouteOverrideScope::Session(name) => {
            format!("for {} {}", scope.kind(), json_quoted(name))
        }
    }
}

fn table_for_scope<'a>(
    overrides: &'a Value,
    scope: &RouteOverrideScope,
) -> Option<&'a Map<String, Value>> {
    match scope {
        RouteOverrideScope::Global => overrides.get("global").and_then(Value::as_object),
        RouteOverrideScope::Provider(n) => overrides
            .get("providers")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
        RouteOverrideScope::Identity(n) => overrides
            .get("identities")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
        RouteOverrideScope::Session(n) => overrides
            .get("sessions")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
    }
}

/// Ordered list of scopes covering `ids`, highest precedence first.
#[must_use]
pub fn scopes_of(ids: &OverrideScopeIds<'_>) -> Vec<RouteOverrideScope> {
    let mut out = Vec::new();
    if let Some(session) = ids.session_id {
        out.push(RouteOverrideScope::Session(session.to_owned()));
    }
    if let Some(identity) = ids.identity {
        out.push(RouteOverrideScope::Identity(identity.to_owned()));
    }
    if let Some(provider) = ids.provider {
        out.push(RouteOverrideScope::Provider(provider.to_owned()));
    }
    out.push(RouteOverrideScope::Global);
    out
}

/// Lowercases keys per scope table and detects keys differing only in case within the same table.
///
/// # Errors
///
/// Returns `Err(description)` naming the first clashing pair.
pub fn canonical_overrides(overrides: &Value) -> Result<Value, String> {
    fn norm_table(table: &Value, label: &str) -> Result<Value, String> {
        let Some(obj) = table.as_object() else {
            return Ok(Value::Object(Map::new()));
        };
        let mut out = Map::new();
        for (raw_key, target) in obj {
            let lowered = raw_key.to_lowercase();
            if out.contains_key(&lowered) {
                return Err(format!(
                    "the {label} table has two keys that differ only in case ({})",
                    json_quoted(&lowered)
                ));
            }
            out.insert(lowered, target.clone());
        }
        Ok(Value::Object(out))
    }

    fn norm_scope_map(scopes: Option<&Value>, field: &str) -> Result<Option<Value>, String> {
        let Some(obj) = scopes.and_then(Value::as_object) else {
            return Ok(None);
        };
        let mut out = Map::new();
        for (name, table) in obj {
            out.insert(
                name.clone(),
                norm_table(table, &format!("{field} {}", json_quoted(name)))?,
            );
        }
        Ok((!out.is_empty()).then_some(Value::Object(out)))
    }

    let mut out = Map::new();
    if let Some(schema) = overrides.get("$schema") {
        out.insert("$schema".to_owned(), schema.clone());
    }
    out.insert("schemaVersion".to_owned(), json!(1));
    if let Some(global) = overrides.get("global") {
        out.insert("global".to_owned(), norm_table(global, "global")?);
    }
    if let Some(providers) = norm_scope_map(overrides.get("providers"), "providers")? {
        out.insert("providers".to_owned(), providers);
    }
    if let Some(identities) = norm_scope_map(overrides.get("identities"), "identities")? {
        out.insert("identities".to_owned(), identities);
    }
    if let Some(sessions) = norm_scope_map(overrides.get("sessions"), "sessions")? {
        out.insert("sessions".to_owned(), sessions);
    }
    Ok(Value::Object(out))
}

/// Whether an identity's override could decide a request for `model`: some identity's table covers it and the session's own table, which outranks every identity's, does not. Any identity's counts, since which one the session runs as is only known by the name this says whether to read.
#[must_use]
pub fn identity_scope_could_apply(
    overrides: &Value,
    session_id: Option<&str>,
    model: &str,
) -> bool {
    let covered_by = |ids: &OverrideScopeIds<'_>, wanted: &str| {
        override_matches(overrides, ids, model)
            .iter()
            .any(|found| found.scope.kind() == wanted)
    };
    let no_ids = OverrideScopeIds {
        session_id: None,
        identity: None,
        provider: None,
    };
    if session_id.is_some()
        && covered_by(
            &OverrideScopeIds {
                session_id,
                ..no_ids
            },
            "session",
        )
    {
        return false;
    }
    overrides
        .get("identities")
        .and_then(Value::as_object)
        .is_some_and(|identities| {
            identities.keys().any(|identity| {
                covered_by(
                    &OverrideScopeIds {
                        session_id: None,
                        identity: Some(identity),
                        provider: None,
                    },
                    "identity",
                )
            })
        })
}

/// Every matching entry across covering scopes in precedence order (`session -> identity -> provider -> global`, exact key before tier class).
#[must_use]
pub fn override_matches(
    overrides: &Value,
    ids: &OverrideScopeIds<'_>,
    model: &str,
) -> Vec<OverrideMatch> {
    // Keys are lower case, and a Claude name in any case names the same model.
    let bare = without_context_marker(model).to_lowercase();
    if bare.contains('/') {
        return Vec::new();
    }
    let Some(tier) = claude_name_tier(&bare) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for scope in scopes_of(ids) {
        let Some(table) = table_for_scope(overrides, &scope) else {
            continue;
        };
        if bare != tier
            && let Some(target) = table.get(&bare).and_then(Value::as_str)
        {
            matches.push(OverrideMatch {
                scope: scope.clone(),
                key: bare.clone(),
                target: target.to_owned(),
                exact: true,
            });
        }
        if let Some(target) = table.get(tier).and_then(Value::as_str) {
            matches.push(OverrideMatch {
                scope,
                key: tier.to_owned(),
                target: target.to_owned(),
                exact: false,
            });
        }
    }
    matches
}

/// Sets (`target: Some`) or removes (`target: None`) an entry in `overrides` immutably.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` on invalid key, empty named scope, unroutable target shape, or missing key on removal.
pub fn with_route_override(
    overrides: &Value,
    scope: &RouteOverrideScope,
    key: &str,
    target: Option<&str>,
) -> Result<Value, ConfigStoreError> {
    if !is_override_key(key) {
        return Err(ConfigStoreError::Usage(format!(
            "An override's model must be a bare Claude name or class (opus, sonnet, haiku, fable, or a name such as claude-opus-5-5, with no [1m] marker), not {}.",
            json_quoted(key)
        )));
    }
    if target.is_some() {
        require_named_scope(scope)?;
    }
    let table = table_for_scope(overrides, scope);
    let canonical = override_key_of(key);
    let exists_any_case = table.is_some_and(|t| t.keys().any(|k| k.to_lowercase() == canonical));
    if target.is_none() && !exists_any_case {
        return Err(ConfigStoreError::Usage(format!(
            "No override of {} is set {}.",
            json_quoted(key),
            describe_scope(scope)
        )));
    }
    if let Some(t) = target
        && let Some(problem) = override_target_shape_problem(t)
    {
        return Err(ConfigStoreError::Usage(format!(
            "An override cannot route {} to {}: {problem}.",
            json_quoted(key),
            json_quoted(t)
        )));
    }

    let mut next_table = Map::new();
    if let Some(t) = table {
        for (existing_k, existing_v) in t {
            if existing_k.to_lowercase() != canonical {
                next_table.insert(existing_k.clone(), existing_v.clone());
            }
        }
    }
    if let Some(t) = target {
        next_table.insert(canonical, Value::String(t.to_owned()));
    }

    let mut out = Map::new();
    if let Some(schema) = overrides.get("$schema") {
        out.insert("$schema".to_owned(), schema.clone());
    }
    out.insert("schemaVersion".to_owned(), json!(1));

    let set_optional = |dst: &mut Map<String, Value>, field: &str, val: Option<Value>| {
        if let Some(v) = val {
            dst.insert(field.to_owned(), v);
        }
    };

    match scope {
        RouteOverrideScope::Global => {
            if !next_table.is_empty() {
                out.insert("global".to_owned(), Value::Object(next_table));
            }
            for field in ["providers", "identities", "sessions"] {
                set_optional(&mut out, field, overrides.get(field).cloned());
            }
        }
        RouteOverrideScope::Provider(scope_name)
        | RouteOverrideScope::Identity(scope_name)
        | RouteOverrideScope::Session(scope_name) => {
            let target_field = match scope {
                RouteOverrideScope::Provider(_) => "providers",
                RouteOverrideScope::Identity(_) => "identities",
                RouteOverrideScope::Session(_) => "sessions",
                RouteOverrideScope::Global => unreachable!(),
            };
            if let Some(global) = overrides.get("global") {
                out.insert("global".to_owned(), global.clone());
            }
            for field in ["providers", "identities", "sessions"] {
                if field != target_field {
                    set_optional(&mut out, field, overrides.get(field).cloned());
                } else {
                    let mut tables = Map::new();
                    if let Some(existing_map) = overrides.get(field).and_then(Value::as_object) {
                        for (k, v) in existing_map {
                            if k != scope_name {
                                tables.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    if !next_table.is_empty() {
                        tables.insert(scope_name.clone(), Value::Object(next_table.clone()));
                    }
                    if !tables.is_empty() {
                        out.insert(field.to_owned(), Value::Object(tables));
                    }
                }
            }
        }
    }

    Ok(Value::Object(out))
}

/// Reads `route-overrides.json` as written, returning `{ "schemaVersion": 1 }` when absent (`readRouteOverrides`): what the commands that edit or list the file read, so a key a hand edit wrote in another case is seen as written.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_route_overrides(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Value, ConfigStoreError> {
    Ok(
        read_json_file(fs, Path::new(&paths.route_overrides_file), &|value| {
            route_overrides_result(value).map_err(reworded)
        })?
        .map_or_else(no_route_overrides, |outcome| outcome.value),
    )
}

/// Reads `route-overrides.json` as the door reads it: every table's keys in lower case, and two keys of one table that differ only in case refused as a clash (`canonicalOverrides`).
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, `Usage` (on a case clash), or `Io`.
pub fn read_canonical_route_overrides(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Value, ConfigStoreError> {
    canonical_overrides(&read_route_overrides(fs, paths)?).map_err(ConfigStoreError::Usage)
}

/// Reads `route-overrides.json` with relaxed empty-key/empty-target checks for repair removal.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_route_overrides_for_repair(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Value, ConfigStoreError> {
    Ok(read_json_file(
        fs,
        Path::new(&paths.route_overrides_file),
        &repairable_route_overrides_result,
    )?
    .map_or_else(no_route_overrides, |o| o.value))
}

/// `issues` worded as the schema of the overrides file words them: a name or a target shorter than one character is "Too small", and a scope or table named by the empty string is an invalid key of its record.
fn reworded(issues: Vec<Issue>) -> Vec<Issue> {
    issues
        .into_iter()
        .map(|mut issue| {
            if issue.message.starts_with("the key must match") {
                issue.message = "Invalid key in record".to_owned();
            } else if let Some(least) = issue
                .message
                .strip_prefix("expected at least ")
                .and_then(|rest| rest.strip_suffix(" characters"))
            {
                issue.message = format!("Too small: expected string to have >={least} characters");
            }
            issue
        })
        .collect()
}

/// Validates and atomically writes `route-overrides.json`.
///
/// # Errors
///
/// Returns `Validation` or `Io`.
pub fn write_route_overrides(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    overrides: &Value,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let path = Path::new(&paths.route_overrides_file);
    // Checked against the schema the readers use, so no write leaves a file the door refuses every request over.
    let checked = route_overrides_result(overrides).map_err(|issues| {
        let found: Vec<String> = reworded(issues)
            .iter()
            .map(|issue| {
                let place = if issue.path.is_empty() {
                    "(top level)".to_owned()
                } else {
                    issue.path.join(".")
                };
                format!("{place}: {}", issue.message)
            })
            .collect();
        ConfigStoreError::Usage(format!(
            "The route overrides would not be readable after this change: it is not the overrides file this release writes ({}). Nothing was written; `agent-shim doctor` names what is wrong with the file.",
            found.join("; ")
        ))
    })?;
    let checked = in_order_of(overrides, checked);
    write_json_file_atomic(fs, path, &checked, pid, token)
}

/// Why `route-overrides.json` cannot be used, in the words the front door logs and `check` reports: a class or code or a validation summary, never the file's path or contents.
#[must_use]
pub fn route_overrides_fault(error: &ConfigStoreError) -> String {
    match error {
        ConfigStoreError::NotJson { .. } => "the route overrides file is not JSON".to_owned(),
        ConfigStoreError::Validation { issues, .. } => {
            let found = issues
                .iter()
                .map(|issue| {
                    let at = if issue.path.is_empty() {
                        "(top level)".to_owned()
                    } else {
                        issue.path.join(".")
                    };
                    format!("{at}: {}", issue.message)
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "the route overrides file cannot be used: it is not the overrides file this release writes ({found})"
            )
        }
        ConfigStoreError::Usage(clash) => {
            format!("the route overrides file cannot be used: {clash}")
        }
        other => format!(
            "the route overrides file cannot be read ({})",
            config_fault_of(other)
        ),
    }
}

/// Revision-cached reader for `route-overrides.json` used on hot request paths.
pub struct RouteOverridesCache {
    kept: Option<(String, RouteOverridesRead)>,
    logged_for: Option<String>,
}

impl Default for RouteOverridesCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteOverridesCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            kept: None,
            logged_for: None,
        }
    }

    /// The overrides as they stand, or why the file cannot be used.
    ///
    /// # Errors
    ///
    /// Returns the read's own error when it failed for a reason of the moment, which is no fault of the file and is never kept under its revision.
    pub fn read(
        &mut self,
        fs: &dyn ConfigFs,
        file: &Path,
        log: &mut dyn FnMut(&str),
    ) -> Result<RouteOverridesRead, ConfigStoreError> {
        let rev_of = || match fs.file_revision(file) {
            Ok(Some(r)) => Some(Some(r)),
            Ok(None) => Some(None), // absent if stat confirms
            Err(_) => None,
        };
        let stat_absent = matches!(fs.stat_kind(file), Ok(None));
        if stat_absent {
            self.kept = None;
            return Ok(RouteOverridesRead::Table(no_route_overrides()));
        }
        let before = rev_of().flatten();
        if let Some(rev) = &before
            && let Some((kept_rev, cached)) = &self.kept
            && kept_rev == rev
        {
            return Ok(cached.clone());
        }
        let outcome = match read_json_file(fs, file, &route_overrides_result) {
            Ok(None) => RouteOverridesRead::Table(no_route_overrides()),
            Ok(Some(res)) => match canonical_overrides(&res.value) {
                Ok(table) => RouteOverridesRead::Table(table),
                Err(clash) => RouteOverridesRead::Fault(route_overrides_fault(
                    &ConfigStoreError::Usage(clash),
                )),
            },
            Err(err) if ConfigStoreError::is_transient_io_code(err.io_code()) => return Err(err),
            Err(err) => RouteOverridesRead::Fault(route_overrides_fault(&err)),
        };
        if let RouteOverridesRead::Fault(msg) = &outcome {
            let tag = before.clone().unwrap_or_default();
            if self.logged_for.as_deref() != Some(tag.as_str()) {
                self.logged_for = Some(tag);
                log(&format!(
                    "front door: {msg}; requests that would consult it are refused until it is fixed (agent-shim doctor)"
                ));
            }
        }
        if let Some(rev) = before
            && rev_of().flatten().as_deref() == Some(rev.as_str())
        {
            self.kept = Some((rev, outcome.clone()));
        }
        Ok(outcome)
    }
}

fn renamed_target(target: &str, kind: &str, from: &str, to: &str) -> String {
    if let SelectorParsed::Selector(selector) = parse_selector_name(target) {
        let matches_kind = selector.kind.is_none_or(|k| k.word() == kind);
        if selector.name != from || !matches_kind {
            return target.to_owned();
        }
        let prefix = match selector.kind {
            None => "auto/".to_owned(),
            Some(k) => format!("auto/{}:", k.word()),
        };
        if let Some(rest) = target.strip_prefix(&prefix)
            && let Some(tail) = rest.strip_prefix(from)
        {
            return format!("{prefix}{to}{tail}");
        }
    }
    if kind == "identity" {
        if let Some(rest) = target.strip_prefix(&format!("acct:{from}/")) {
            return format!("acct:{to}/{rest}");
        }
        return target.to_owned();
    }
    if let Some(rest) = target.strip_prefix(&format!("{from}/")) {
        return format!("{to}/{rest}");
    }
    if target == from {
        to.to_owned()
    } else {
        target.to_owned()
    }
}

/// Rewrites `route-overrides.json` after identity or provider `from` becomes `to`. Returns `(next_overrides, changes)` or `None`.
#[must_use]
pub fn route_overrides_renamed(
    overrides: &Value,
    kind: &str,
    from: &str,
    to: &str,
) -> Option<(Value, Vec<String>)> {
    let mut changes = Vec::new();
    let rename_table = |table: &Map<String, Value>,
                        where_label: &str,
                        changes: &mut Vec<String>|
     -> Map<String, Value> {
        let mut next = Map::with_capacity(table.len());
        let mut changed = false;
        for (k, v) in table {
            if let Some(target) = v.as_str() {
                let updated = renamed_target(target, kind, from, to);
                if updated != target {
                    changed = true;
                }
                next.insert(k.clone(), Value::String(updated));
            } else {
                next.insert(k.clone(), v.clone());
            }
        }
        if changed {
            changes.push(where_label.to_owned());
        }
        next
    };

    let target_scope_field = match kind {
        "identity" => "identities",
        "provider" => "providers",
        _ => "",
    };

    let rename_tables = |tables: Option<&Map<String, Value>>,
                         field: &str,
                         changes: &mut Vec<String>|
     -> Option<Value> {
        let tables = tables?;
        let mut renamed = Map::new();
        for (name, table_val) in tables {
            if let Some(table_map) = table_val.as_object() {
                let next_table = rename_table(table_map, &format!("{field} {name}"), changes);
                renamed.insert(name.clone(), Value::Object(next_table));
            }
        }
        if field == target_scope_field
            && let Some(moved) = renamed.shift_remove(from)
        {
            changes.push(format!("{field} {from} -> {to}"));
            let mut merged_to = renamed
                .get(to)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(moved_map) = moved.as_object() {
                for (k, v) in moved_map {
                    merged_to.insert(k.clone(), v.clone());
                }
            }
            renamed.insert(to.to_owned(), Value::Object(merged_to));
        }
        Some(Value::Object(renamed))
    };

    let global = overrides
        .get("global")
        .and_then(Value::as_object)
        .map(|g| Value::Object(rename_table(g, "global", &mut changes)));
    let providers = rename_tables(
        overrides.get("providers").and_then(Value::as_object),
        "providers",
        &mut changes,
    );
    let identities = rename_tables(
        overrides.get("identities").and_then(Value::as_object),
        "identities",
        &mut changes,
    );
    let sessions = rename_tables(
        overrides.get("sessions").and_then(Value::as_object),
        "sessions",
        &mut changes,
    );

    if changes.is_empty() {
        return None;
    }

    let mut out = Map::new();
    if let Some(schema) = overrides.get("$schema") {
        out.insert("$schema".to_owned(), schema.clone());
    }
    out.insert("schemaVersion".to_owned(), json!(1));
    if let Some(g) = global {
        out.insert("global".to_owned(), g);
    }
    if let Some(p) = providers {
        out.insert("providers".to_owned(), p);
    }
    if let Some(i) = identities {
        out.insert("identities".to_owned(), i);
    }
    if let Some(s) = sessions {
        out.insert("sessions".to_owned(), s);
    }
    Some((Value::Object(out), changes))
}

/// Every key active across `ids`, showing winning target/scope and outranked entries.
#[must_use]
pub fn applying_overrides(overrides: &Value, ids: &OverrideScopeIds<'_>) -> Vec<ApplyingOverride> {
    let mut keys = BTreeSet::new();
    for scope in scopes_of(ids) {
        if let Some(table) = table_for_scope(overrides, &scope) {
            for k in table.keys() {
                keys.insert(k.clone());
            }
        }
    }
    keys.into_iter()
        .filter_map(|model| {
            let matches = override_matches(overrides, ids, &model);
            let mut iter = matches.into_iter();
            let winner = iter.next()?;
            Some(ApplyingOverride {
                model,
                target: winner.target,
                scope: winner.scope.scope_label(),
                outranks: iter
                    .map(|m| OutrankedOverride {
                        scope: m.scope.scope_label(),
                        target: m.target,
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Defined configuration names checked by [`route_override_findings`].
pub struct OverrideNames<'a> {
    pub providers: BTreeSet<String>,
    pub identities: BTreeSet<String>,
    pub profiles: BTreeSet<String>,
    pub pools: BTreeSet<String>,
    pub virtual_models: BTreeSet<String>,
    pub family: &'a dyn Fn(&str) -> bool,
}

struct NamesSelectorPorts<'a>(&'a OverrideNames<'a>);

impl SelectorPorts for NamesSelectorPorts<'_> {
    fn profile(&self, name: &str) -> Lookup<Option<String>> {
        if self.0.profiles.contains(name) {
            Lookup::Found(None)
        } else {
            Lookup::Absent
        }
    }
    fn identity(&self, name: &str) -> Lookup<Option<String>> {
        if self.0.identities.contains(name) {
            Lookup::Found(None)
        } else {
            Lookup::Absent
        }
    }
    fn pool(&self, name: &str) -> Lookup<()> {
        if self.0.pools.contains(name) {
            Lookup::Found(())
        } else {
            Lookup::Absent
        }
    }
    fn pool_pick(&self, name: &str) -> Result<String, String> {
        self.0
            .identities
            .iter()
            .next()
            .cloned()
            .ok_or_else(|| format!("pool \"{name}\" has no identity to pick"))
    }
    fn provider(&self, name: &str) -> Lookup<()> {
        if self.0.providers.contains(name) {
            Lookup::Found(())
        } else {
            Lookup::Absent
        }
    }
    fn provider_target(&self, provider: &str, target: &Target) -> Result<String, String> {
        let model = match target {
            Target::None => "default",
            Target::Class(tier) => tier,
            Target::Model(m) => m.as_str(),
        };
        Ok(format!("{provider}/{model}"))
    }
    fn family(&self, key: &str) -> bool {
        (self.0.family)(key)
    }
    fn same_login(&self, _first: &str, _second: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn claude_name_of(&self, tier: &str) -> Option<String> {
        Some(format!("claude-{tier}"))
    }
    fn route_provider(&self) -> Option<String> {
        None
    }
}

/// Explains why `target` cannot be routed under `names` and `ports`, or `None` when routable.
#[must_use]
pub fn override_target_problem(
    target: &str,
    names: &OverrideNames<'_>,
    ports: Option<&dyn SelectorPorts>,
) -> Option<String> {
    if let Some(shape) = override_target_shape_problem(target) {
        return Some(shape);
    }
    let default_ports = NamesSelectorPorts(names);
    let ports = ports.unwrap_or(&default_ports);
    let routed = match expand_selector_name(target, ports, None) {
        crate::selectors::Expansion::NotSelector => target.to_owned(),
        crate::selectors::Expansion::Refusal(msg) => return Some(msg),
        crate::selectors::Expansion::Expanded { name, .. } => name,
    };
    if let Some(rest) = routed.strip_prefix("acct:") {
        let Some((identity, _)) = rest.split_once('/').filter(|(_, model)| !model.is_empty())
        else {
            return Some("an account target is acct:<identity>/<model>".to_owned());
        };
        return (!names.identities.contains(identity))
            .then(|| format!("no identity \"{identity}\" is defined"));
    }
    if let Some(family_key) = routed.strip_prefix(FAMILY_PREFIX) {
        return (!(names.family)(family_key))
            .then(|| format!("no target the providers offer belongs to {routed}"));
    }
    if let Some((provider, model)) = routed.split_once('/') {
        if model.is_empty() {
            return Some(format!(
                "{} names no model after the provider: write {provider}/<model>",
                json_quoted(&routed)
            ));
        }
        return (!(names.providers.contains(provider) || provider == ANTHROPIC_ROUTE_NAME))
            .then(|| format!("no provider \"{provider}\" is defined"));
    }
    let bare = without_context_marker(&routed);
    if names.virtual_models.contains(&bare)
        || names.providers.contains(&bare)
        || is_bare_claude_name(&bare)
    {
        None
    } else {
        Some(format!(
            "{} names no provider, virtual model, family or Claude model",
            json_quoted(target)
        ))
    }
}

/// Checks whether a scope itself refers to a defined provider or identity.
#[must_use]
pub fn override_scope_problem(
    scope: &RouteOverrideScope,
    names: &OverrideNames<'_>,
) -> Option<String> {
    match scope {
        RouteOverrideScope::Identity(name) if !names.identities.contains(name) => {
            Some(format!("no identity \"{name}\" is defined"))
        }
        RouteOverrideScope::Provider(name) if !names.providers.contains(name) => {
            Some(format!("no provider \"{name}\" is defined"))
        }
        _ => None,
    }
}

/// Runs consistency checks over `overrides` against defined `names`, detecting dead scopes, bad keys, unroutable targets, cycles (`Fail`), and chained targets (`Warn`).
#[must_use]
pub fn route_override_findings(
    overrides: &Value,
    names: &OverrideNames<'_>,
) -> Vec<OverrideFinding> {
    route_override_findings_with_ports(overrides, names, &|_| None)
}

/// Same as [`route_override_findings`], allowing per-scope custom [`SelectorPorts`] overrides.
pub fn route_override_findings_with_ports(
    overrides: &Value,
    names: &OverrideNames<'_>,
    ports_for: &dyn Fn(&RouteOverrideScope) -> Option<Box<dyn SelectorPorts>>,
) -> Vec<OverrideFinding> {
    let mut scopes = Vec::new();
    for (field, ctor) in [
        (
            "sessions",
            RouteOverrideScope::Session as fn(String) -> RouteOverrideScope,
        ),
        (
            "identities",
            RouteOverrideScope::Identity as fn(String) -> RouteOverrideScope,
        ),
        (
            "providers",
            RouteOverrideScope::Provider as fn(String) -> RouteOverrideScope,
        ),
    ] {
        if let Some(map) = overrides.get(field).and_then(Value::as_object) {
            for k in map.keys() {
                scopes.push(ctor(k.clone()));
            }
        }
    }
    if overrides.get("global").is_some() {
        scopes.push(RouteOverrideScope::Global);
    }

    let mut findings = Vec::new();
    for scope in scopes {
        let label = match &scope {
            RouteOverrideScope::Global => "the global table".to_owned(),
            RouteOverrideScope::Session(n)
            | RouteOverrideScope::Identity(n)
            | RouteOverrideScope::Provider(n) => format!("the {} table for {n:?}", scope.kind()),
        };
        if let Some(problem) = override_scope_problem(&scope, names) {
            findings.push(OverrideFinding {
                severity: OverrideFindingSeverity::Fail,
                message: format!(
                    "Route overrides: {label} applies to nothing: {problem}. Remove its entries with `agent-shim route remove`."
                ),
            });
        }
        let Some(table) = table_for_scope(overrides, &scope) else {
            continue;
        };
        let ids = match &scope {
            RouteOverrideScope::Global => OverrideScopeIds::default(),
            RouteOverrideScope::Session(n) => OverrideScopeIds {
                session_id: Some(n.as_str()),
                ..Default::default()
            },
            RouteOverrideScope::Identity(n) => OverrideScopeIds {
                identity: Some(n.as_str()),
                ..Default::default()
            },
            RouteOverrideScope::Provider(n) => OverrideScopeIds {
                provider: Some(n.as_str()),
                ..Default::default()
            },
        };
        let custom_ports = ports_for(&scope);
        let entries: Vec<(&String, &Value)> = table.iter().collect();
        let mut seen_keys = BTreeSet::new();
        for &(key, target_val) in &entries {
            let Some(target) = target_val.as_str() else {
                continue;
            };
            let lowered = key.to_lowercase();
            if key != &lowered {
                let clash = entries
                    .iter()
                    .any(|(other, _)| *other != key && other.to_lowercase() == lowered);
                findings.push(OverrideFinding {
                    severity: OverrideFindingSeverity::Fail,
                    message: format!(
                        "Route overrides: {label} has the key {key:?}, which is not written in lower case as `route set` writes keys. Write it as {lowered:?}{}",
                        if clash {
                            "; the table also has another key differing only in case, so the front door refuses the file until one is removed"
                        } else {
                            ""
                        }
                    ),
                });
                seen_keys.insert(lowered);
                continue;
            }
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            if !is_override_key(key) {
                findings.push(OverrideFinding {
                    severity: OverrideFindingSeverity::Fail,
                    message: format!(
                        "Route overrides: {label} has the key {key:?}, which is no bare Claude name or class, so no request is ever routed by it."
                    ),
                });
                continue;
            }
            if let Some(problem) = override_target_problem(target, names, custom_ports.as_deref()) {
                findings.push(OverrideFinding {
                    severity: OverrideFindingSeverity::Fail,
                    message: format!(
                        "Route overrides: {label} routes {key:?} to {target:?}, which cannot be routed: {problem}."
                    ),
                });
                continue;
            }
            if !is_bare_claude_name(target) {
                continue;
            }
            let mut chain = vec![key.clone()];
            let mut next = override_matches(overrides, &ids, target).into_iter().next();
            if next.as_ref().is_some_and(|m| &m.key == key) {
                continue;
            }
            while let Some(m) = next.as_ref() {
                if chain.contains(&m.key) {
                    break;
                }
                chain.push(m.key.clone());
                next = if is_bare_claude_name(&m.target) {
                    override_matches(overrides, &ids, &m.target)
                        .into_iter()
                        .next()
                } else {
                    None
                };
            }
            if let Some(m) = next
                && chain.contains(&m.key)
            {
                let mut loop_chain = chain;
                loop_chain.push(m.key);
                findings.push(OverrideFinding {
                    severity: OverrideFindingSeverity::Fail,
                    message: format!(
                        "Route overrides: {label} routes {key:?} to {target:?}, and the overrides come back round ({}): each is applied once, so a request for {key:?} is sent as {target:?} and no further. Remove one of them.",
                        loop_chain.join(" -> ")
                    ),
                });
            } else if chain.len() > 1 {
                findings.push(OverrideFinding {
                    severity: OverrideFindingSeverity::Warn,
                    message: format!(
                        "Route overrides: {label} routes {key:?} to {target:?}, which another override routes on ({}): an override is applied once, so a request for {key:?} is sent as {target:?} and no further.",
                        chain.join(" -> ")
                    ),
                });
            }
        }
    }
    findings
}

/// Top-level doctor findings for `route-overrides.json`, reporting absence, file errors, or consistency results.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn route_override_doctor_findings(
    file: &str,
    validated: Option<&Result<Value, String>>,
    providers: &[String],
    identities: &[String],
    profiles: &[String],
    pools: &[String],
    models: Option<&Value>,
    targets: &[String],
) -> Vec<OverrideFinding> {
    route_override_doctor_findings_with_ports(
        file,
        validated,
        providers,
        identities,
        profiles,
        pools,
        models,
        targets,
        &|_| None,
    )
}

/// Top-level doctor findings for `route-overrides.json`, allowing per-scope custom [`SelectorPorts`] overrides.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn route_override_doctor_findings_with_ports(
    file: &str,
    validated: Option<&Result<Value, String>>,
    providers: &[String],
    identities: &[String],
    profiles: &[String],
    pools: &[String],
    models: Option<&Value>,
    targets: &[String],
    ports_for: &dyn Fn(&RouteOverrideScope) -> Option<Box<dyn SelectorPorts>>,
) -> Vec<OverrideFinding> {
    let Some(res) = validated else {
        return vec![OverrideFinding {
            severity: OverrideFindingSeverity::Pass,
            message: "No route overrides are set.".to_owned(),
        }];
    };
    let overrides = match res {
        Ok(data) => data,
        Err(msg) => {
            return vec![OverrideFinding {
                severity: OverrideFindingSeverity::Fail,
                message: format!(
                    "{msg} The front door refuses every main-loop request for a Claude name until it is fixed."
                ),
            }];
        }
    };
    let same: Vec<Vec<String>> = models
        .and_then(|m| m.get("same"))
        .and_then(Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|g| {
                    g.as_array().map(|items| {
                        items
                            .iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let distinct: Vec<(String, String)> = models
        .and_then(|m| m.get("distinct"))
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|p| {
                    let arr = p.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let assertions = crate::models::IdentityAssertions { same, distinct };
    let settings: Vec<(String, Value)> = models
        .and_then(|m| m.get("families"))
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let built_families = build_families(targets, &assertions, &settings);
    let family_fn =
        |key: &str| family_named(&built_families, &format!("{FAMILY_PREFIX}{key}")).is_some();
    let virtual_models: BTreeSet<String> = models
        .and_then(|m| m.get("virtual"))
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let names = OverrideNames {
        providers: providers.iter().cloned().collect(),
        identities: identities.iter().cloned().collect(),
        profiles: profiles.iter().cloned().collect(),
        pools: pools.iter().cloned().collect(),
        virtual_models,
        family: &family_fn,
    };
    let findings = route_override_findings_with_ports(overrides, &names, ports_for);
    if findings.is_empty() {
        vec![OverrideFinding {
            severity: OverrideFindingSeverity::Pass,
            message: format!("{file} is consistent."),
        }]
    } else {
        findings
    }
}
