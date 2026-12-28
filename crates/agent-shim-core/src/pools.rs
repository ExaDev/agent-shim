//! Pools: named lists of identities. The rules over a whole set of pools that only the store can see: which pool a member nests, the cycle a nesting would make, the settings a pool stores and the identity a rename touches.

use serde_json::{Map, Value};

/// The prefix a selector carries to name a pool instead of an identity.
const POOL_SELECTOR_PREFIX: &str = "pool:";

/// The identity a pool member names: the member itself when it is text, else its `identity`.
pub fn pool_member_identity(member: &Value) -> String {
    match member {
        Value::String(identity) => identity.clone(),
        other => other
            .get("identity")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// The pool a selector names, when it is `pool:<name>`.
pub fn pool_name_of(selector: &str) -> Option<&str> {
    selector.strip_prefix(POOL_SELECTOR_PREFIX)
}

fn members_of(pool: &Value) -> &[Value] {
    pool.get("identities")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn pool_named<'a>(pools: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    pools
        .iter()
        .find(|(known, _)| known == name)
        .map(|(_, pool)| pool)
}

/// The chain of pool names a cycle through `name` would follow in `pools`, or nothing when no nested member reaches back to it.
pub fn pool_cycle_of(pools: &[(String, Value)], name: &str) -> Option<Vec<String>> {
    fn walk(
        pools: &[(String, Value)],
        name: &str,
        current: &str,
        path: &[String],
    ) -> Option<Vec<String>> {
        for entry in pool_named(pools, current).map_or(&[][..], members_of) {
            let identity = pool_member_identity(entry);
            let Some(nested) = pool_name_of(&identity) else {
                continue;
            };
            // Reaching `name` again is the cycle being looked for; any other pool already on the path is a different cycle, which cannot reach `name` through itself.
            if nested == name {
                let mut found = path.to_vec();
                found.push(nested.to_owned());
                return Some(found);
            }
            if path.iter().any(|seen| seen == nested) {
                continue;
            }
            let mut deeper = path.to_vec();
            deeper.push(nested.to_owned());
            if let Some(found) = walk(pools, name, nested, &deeper) {
                return Some(found);
            }
        }
        None
    }
    walk(pools, name, name, &[name.to_owned()])
}

/// Refuses member entries only the store can see the problems with: a `pool:<name>` entry naming a pool that is not defined, and any nesting that would make the pool reach itself. The refusal is the text a person reads.
pub fn validate_members(
    pools: &[(String, Value)],
    name: &str,
    members: &[Value],
) -> Result<(), String> {
    for entry in members {
        let identity = pool_member_identity(entry);
        if let Some(nested) = pool_name_of(&identity)
            && nested != name
            && pool_named(pools, nested).is_none()
        {
            return Err(format!(
                "Member \"{identity}\" of pool \"{name}\" names a pool that is not defined. Run `agent-shim pool add {nested} --identity <name>...` first."
            ));
        }
    }
    let mut written: Vec<(String, Value)> = pools.to_vec();
    let replacement = serde_json::json!({ "identities": members });
    match written.iter_mut().find(|(known, _)| known == name) {
        Some(slot) => slot.1 = replacement,
        None => written.push((name.to_owned(), replacement)),
    }
    match pool_cycle_of(&written, name) {
        None => Ok(()),
        Some(cycle) => Err(format!(
            "Member \"pool:{}\" would make pool \"{name}\" reach itself: {}. A pool cannot nest itself, directly or through another pool.",
            cycle.get(1).map_or(name, String::as_str),
            cycle.join(" -> ")
        )),
    }
}

/// The policy fields `policy` actually sets, as the object a pool stores: a pool carries only what it changes, so an absent field is left out, and a switch that is off is the same as an absent one.
pub fn pool_policy_of(policy: &Value) -> Value {
    let mut stored = Map::new();
    let present = |name: &str| policy.get(name).filter(|value| !value.is_null());
    if let Some(preference) = present("preference") {
        stored.insert("preference".to_owned(), preference.clone());
    }
    for switch in ["resumeOnLimit", "compactBeforeLimit"] {
        if present(switch) == Some(&Value::Bool(true)) {
            stored.insert(switch.to_owned(), Value::Bool(true));
        }
    }
    if let Some(utilisation) = present("compactAtUtilisation") {
        stored.insert("compactAtUtilisation".to_owned(), utilisation.clone());
    }
    Value::Object(stored)
}

/// Whether `change` names anything to change: the member list or any policy field.
pub fn is_pool_change(change: &Value) -> bool {
    [
        "identities",
        "preference",
        "resumeOnLimit",
        "compactBeforeLimit",
        "compactAtUtilisation",
    ]
    .iter()
    .any(|field| change.get(*field).is_some_and(|value| !value.is_null()))
}

/// The pools after a rename, and the names of the pools that changed.
pub type Renamed = (Vec<(String, Value)>, Vec<String>);

/// The pools with every direct member `from` renamed `to`, and the names of the pools that changed. Nothing when no pool lists `from`. A `pool:<name>` member nests a pool and is never an identity, so it stays; a member in its object form keeps its `when`.
pub fn rename_identity_in_pools(
    pools: &[(String, Value)],
    from: &str,
    to: &str,
) -> Option<Renamed> {
    let renamed_in: Vec<String> = pools
        .iter()
        .filter(|(_, pool)| {
            members_of(pool)
                .iter()
                .any(|member| pool_member_identity(member) == from)
        })
        .map(|(name, _)| name.clone())
        .collect();
    if renamed_in.is_empty() {
        return None;
    }
    let rename = |member: &Value| -> Value {
        if pool_member_identity(member) != from {
            return member.clone();
        }
        match member {
            Value::String(_) => Value::String(to.to_owned()),
            other => {
                let mut object = other.as_object().cloned().unwrap_or_default();
                object.insert("identity".to_owned(), Value::String(to.to_owned()));
                Value::Object(object)
            }
        }
    };
    let renamed = pools
        .iter()
        .map(|(name, pool)| {
            let mut object = pool.as_object().cloned().unwrap_or_default();
            object.insert(
                "identities".to_owned(),
                Value::Array(members_of(pool).iter().map(rename).collect()),
            );
            (name.clone(), Value::Object(object))
        })
        .collect();
    Some((renamed, renamed_in))
}
