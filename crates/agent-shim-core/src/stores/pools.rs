//! Identity pools store (`config.json` `pools` section).

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::config_schema::{TimeZoneCheck, is_pool_name};
use crate::config_store::{ConfigFs, ConfigStoreError};
use crate::paths::LayoutPaths;
use crate::pools as pools_core;

use super::{patch_global_config, read_global_config};

/// Prefix identifying nested pool members (`pool:<name>`).
pub const POOL_SELECTOR_PREFIX: &str = "pool:";

/// Policy fields that can be attached to a pool at creation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PoolPolicy {
    pub preference: Option<String>,
    pub resume_on_limit: Option<bool>,
    pub compact_before_limit: Option<bool>,
    pub compact_at_utilisation: Option<u64>,
}

/// Partial update to an existing pool (`Some(None)` clears an optional field).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PoolChange {
    pub identities: Option<Vec<Value>>,
    pub preference: Option<Option<String>>,
    pub resume_on_limit: Option<bool>,
    pub compact_before_limit: Option<bool>,
    pub compact_at_utilisation: Option<Option<u64>>,
}

impl PoolChange {
    #[must_use]
    pub fn is_non_empty(&self) -> bool {
        self.identities.is_some()
            || self.preference.is_some()
            || self.resume_on_limit.is_some()
            || self.compact_before_limit.is_some()
            || self.compact_at_utilisation.is_some()
    }
}

/// Reads all defined pools from `config.json`.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_pools(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Map<String, Value>, ConfigStoreError> {
    Ok(read_global_config(fs, paths, is_time_zone)?
        .and_then(|outcome| {
            outcome
                .value
                .get("pools")
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default())
}

/// Validates and writes the entire `pools` section of `config.json`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn write_pools(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    pools: &Map<String, Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let val = Value::Object(pools.clone());
    patch_global_config(
        fs,
        paths,
        &[("pools", Some(&val))],
        is_time_zone,
        pid,
        token,
    )?;
    Ok(())
}

/// Reads one pool or returns `NotFound`.
///
/// # Errors
///
/// Returns `NotFound`, `NotJson`, `Validation`, or `Io`.
pub fn require_pool(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Value, ConfigStoreError> {
    read_pools(fs, paths, is_time_zone)?
        .get(name)
        .cloned()
        .ok_or_else(|| ConfigStoreError::NotFound {
            kind: "pool",
            name: name.to_owned(),
            detail: format!(
                "No pool named \"{name}\". Run `agent-shim pool add {name} --identity <name>...` first."
            ),
        })
}

fn pools_to_tuples(pools: &Map<String, Value>) -> Vec<(String, Value)> {
    pools.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn policy_json(policy: &PoolPolicy) -> Map<String, Value> {
    let mut map = Map::new();
    if let Some(pref) = &policy.preference {
        map.insert("preference".to_owned(), Value::String(pref.clone()));
    }
    // A switch that is off is left out, as one never set is.
    if policy.resume_on_limit == Some(true) {
        map.insert("resumeOnLimit".to_owned(), Value::Bool(true));
    }
    if policy.compact_before_limit == Some(true) {
        map.insert("compactBeforeLimit".to_owned(), Value::Bool(true));
    }
    if let Some(util) = policy.compact_at_utilisation {
        map.insert("compactAtUtilisation".to_owned(), Value::from(util));
    }
    map
}

/// Creates a new pool, checking naming rules, uniqueness, nested pool cycle safety, and policy consistency.
///
/// # Errors
///
/// Returns `UnsafeName`, `AlreadyExists`, `Usage`, `Validation`, `NotJson`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn add_pool(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    identities: &[Value],
    policy: &PoolPolicy,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    if !is_pool_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "pool",
            message: format!(
                "\"{name}\" is not a valid pool name: it must start with a letter or number and may then contain letters, numbers, dots, hyphens and underscores."
            ),
        });
    }
    let mut pools = read_pools(fs, paths, is_time_zone)?;
    if pools.contains_key(name) {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "pool",
            name: name.to_owned(),
            detail: format!(
                "A pool named \"{name}\" already exists. Use `agent-shim pool set {name}` to change its members."
            ),
        });
    }
    let tuples = pools_to_tuples(&pools);
    pools_core::validate_members(&tuples, name, identities).map_err(ConfigStoreError::Usage)?;
    let mut pool = Map::new();
    pool.insert("identities".to_owned(), Value::Array(identities.to_vec()));
    pool.extend(policy_json(policy));
    let pool_val = Value::Object(pool);
    pools.insert(name.to_owned(), pool_val);
    let patched = patch_global_config(
        fs,
        paths,
        &[("pools", Some(&Value::Object(pools)))],
        is_time_zone,
        pid,
        token,
    )?;
    Ok(patched
        .get("pools")
        .and_then(|p| p.get(name))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Updates an existing pool in place.
///
/// # Errors
///
/// Returns `NotFound`, `Usage`, `Validation`, `NotJson`, or `Io`.
pub fn change_pool(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    change: &PoolChange,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let mut pools = read_pools(fs, paths, is_time_zone)?;
    let existing = pools
        .get(name)
        .cloned()
        .ok_or_else(|| ConfigStoreError::NotFound {
            kind: "pool",
            name: name.to_owned(),
            detail: format!(
                "No pool named \"{name}\". Run `agent-shim pool add {name} --identity <name>...` first."
            ),
        })?;
    let identities: Vec<Value> = match &change.identities {
        Some(list) => list.clone(),
        None => existing
            .get("identities")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };
    let tuples = pools_to_tuples(&pools);
    pools_core::validate_members(&tuples, name, &identities).map_err(ConfigStoreError::Usage)?;

    let preference = match &change.preference {
        None => existing
            .get("preference")
            .and_then(Value::as_str)
            .map(str::to_owned),
        Some(None) => None,
        Some(Some(p)) => Some(p.clone()),
    };
    let resume_on_limit = change
        .resume_on_limit
        .or_else(|| existing.get("resumeOnLimit").and_then(Value::as_bool));
    let compact_before_limit = change
        .compact_before_limit
        .or_else(|| existing.get("compactBeforeLimit").and_then(Value::as_bool));
    let compact_at_utilisation = match change.compact_at_utilisation {
        None => existing.get("compactAtUtilisation").and_then(Value::as_u64),
        Some(None) => None,
        Some(Some(u)) => Some(u),
    };
    let policy = PoolPolicy {
        preference,
        resume_on_limit,
        compact_before_limit,
        compact_at_utilisation,
    };
    let mut next_pool = Map::new();
    next_pool.insert("identities".to_owned(), Value::Array(identities));
    next_pool.extend(policy_json(&policy));
    pools.insert(name.to_owned(), Value::Object(next_pool));

    let patched = patch_global_config(
        fs,
        paths,
        &[("pools", Some(&Value::Object(pools)))],
        is_time_zone,
        pid,
        token,
    )?;
    Ok(patched
        .get("pools")
        .and_then(|p| p.get(name))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Removes an existing pool from `config.json`.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn remove_pool(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut pools = read_pools(fs, paths, is_time_zone)?;
    if pools.shift_remove(name).is_none() {
        return Err(ConfigStoreError::NotFound {
            kind: "pool",
            name: name.to_owned(),
            detail: format!(
                "No pool named \"{name}\". Run `agent-shim pool add {name} --identity <name>...` first."
            ),
        });
    }
    write_pools(fs, paths, &pools, is_time_zone, pid, token)
}

/// Concrete identity names reachable through `pool_name`, flattening nested `pool:<name>` entries in declaration order.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` if any referenced pool is missing or forms a cycle.
pub fn pool_identities(
    pools: &Map<String, Value>,
    pool_name: &str,
) -> Result<Vec<String>, ConfigStoreError> {
    let tuples = pools_to_tuples(pools);
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = Vec::new();
    collect_pool_identities(&tuples, pool_name, &mut stack, &mut seen, &mut found)?;
    Ok(found)
}

fn collect_pool_identities(
    pools: &[(String, Value)],
    pool_name: &str,
    stack: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
    found: &mut Vec<String>,
) -> Result<(), ConfigStoreError> {
    let Some((_, pool)) = pools.iter().find(|(name, _)| name == pool_name) else {
        return Err(ConfigStoreError::Usage(format!(
            "No pool named \"{pool_name}\". Run `agent-shim pool add {pool_name} --identity <name>...` first."
        )));
    };
    stack.push(pool_name.to_owned());
    let members = pool
        .get("identities")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for entry in members {
        let member = pools_core::pool_member_identity(entry);
        if let Some(nested) = pools_core::pool_name_of(&member) {
            if let Some(cycle) = pools_core::pool_cycle_of(pools, pool_name) {
                return Err(ConfigStoreError::Usage(format!(
                    "Pool cycle detected: {}",
                    cycle.join(" -> ")
                )));
            }
            if !pools.iter().any(|(name, _)| name == nested) {
                return Err(ConfigStoreError::Usage(format!(
                    "Pool \"{pool_name}\" references nested pool \"{nested}\", which is not defined."
                )));
            }
            collect_pool_identities(pools, nested, stack, seen, found)?;
        } else if seen.insert(member.to_owned()) {
            found.push(member.to_owned());
        }
    }
    stack.pop();
    Ok(())
}
