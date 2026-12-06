//! Model families: every target the catalogue holds that is one model, whichever provider or account offers it.

use serde_json::{Map, Value};

use crate::models::{IdentityAssertions, ModelRelation, model_identity, relate_models};

/// The prefix a member or a picker row's model name carries to name a whole family.
pub const FAMILY_PREFIX: &str = "family:";

/// Separates a family's key from one of its variants.
const VARIANT_SEPARATOR: &str = "+";

/// The model name part of a target ref: everything after the first slash.
fn model_of(reference: &str) -> &str {
    reference
        .split_once('/')
        .map_or(reference, |(_, model)| model)
}

/// The canonical family key of one raw model name: its family and version, then `+<variant>` when it carries one.
pub fn family_key_of(raw_model: &str) -> String {
    let identity = model_identity(raw_model);
    if identity.variant.is_empty() {
        identity.family_and_version
    } else {
        format!(
            "{}{VARIANT_SEPARATOR}{}",
            identity.family_and_version, identity.variant
        )
    }
}

/// A model family.
#[derive(Clone, Debug, PartialEq)]
pub struct Family {
    /// The canonical key.
    pub key: String,
    /// The targets that are this model, in the order the catalogue listed them.
    pub refs: Vec<String>,
    /// The family's own settings from the config, when it has any.
    pub settings: Value,
}

impl Family {
    /// The family as JSON.
    pub fn to_json(&self) -> Value {
        let mut members = Map::new();
        members.insert("key".to_owned(), Value::String(self.key.clone()));
        members.insert(
            "refs".to_owned(),
            Value::Array(self.refs.iter().cloned().map(Value::String).collect()),
        );
        members.insert("settings".to_owned(), self.settings.clone());
        Value::Object(members)
    }
}

fn same_model(left: &str, right: &str, assertions: &IdentityAssertions) -> bool {
    if assertions
        .distinct
        .iter()
        .any(|(a, b)| (a == left && b == right) || (a == right && b == left))
    {
        return false;
    }
    let group_of = |name: &str| {
        assertions
            .same
            .iter()
            .position(|group| group.iter().any(|member| member == name))
    };
    let (left_group, right_group) = (group_of(left), group_of(right));
    if left_group.is_some() && left_group == right_group {
        return true;
    }
    if left_group.is_some_and(|group| !assertions.same[group].iter().any(|name| name == right))
        || right_group.is_some_and(|group| !assertions.same[group].iter().any(|name| name == left))
    {
        return false;
    }
    relate_models(model_of(left), model_of(right)) == ModelRelation::Same
}

/// Whether a `names` entry pins `reference` into a family: the entry is either the full ref or just the model name.
fn pinned_to(settings: &Value, reference: &str) -> bool {
    settings
        .get("names")
        .and_then(Value::as_array)
        .is_some_and(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| name == reference || name == model_of(reference))
        })
}

/// Groups `refs` into families. A target joins the family of the first target it is the same model as, a `names` pin in the family settings overrides the names, and an account ref only appears in a family the user put it in. Order is the catalogue's. `family_settings` are the config's per-family settings in the order the file lists them.
pub fn build_families(
    refs: &[String],
    assertions: &IdentityAssertions,
    family_settings: &[(String, Value)],
) -> Vec<Family> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for reference in refs {
        let pinned_key = family_settings
            .iter()
            .find(|(_, settings)| pinned_to(settings, reference))
            .map(|(key, _)| key.as_str());
        let joined = groups.iter_mut().find(|(key, members)| match pinned_key {
            None => members
                .iter()
                .any(|first| same_model(first, reference, assertions)),
            Some(pinned) => key == pinned,
        });
        match joined {
            Some((_, members)) => members.push(reference.clone()),
            None => groups.push((
                pinned_key
                    .map(str::to_owned)
                    .unwrap_or_else(|| family_key_of(model_of(reference))),
                vec![reference.clone()],
            )),
        }
    }
    groups
        .into_iter()
        .map(|(key, refs)| {
            let settings = family_settings
                .iter()
                .find(|(known, _)| *known == key)
                .map_or_else(
                    || Value::Object(Map::new()),
                    |(_, settings)| settings.clone(),
                );
            Family {
                key,
                refs,
                settings,
            }
        })
        .collect()
}

/// The family a `family:<key>` member or row names, or nothing when the catalogue holds none by that key.
pub fn family_named<'a>(families: &'a [Family], member: &str) -> Option<&'a Family> {
    let key = member.strip_prefix(FAMILY_PREFIX)?;
    families.iter().find(|family| family.key == key)
}

/// What every target of a family can do, taken as supported unless the family's settings say otherwise: vision, tools, thinking.
pub fn family_capabilities(settings: &Value) -> (bool, bool, bool) {
    let flag = |name: &str| settings.get(name).and_then(Value::as_bool).unwrap_or(true);
    (flag("vision"), flag("tools"), flag("thinking"))
}

/// How a row that selects the whole family chooses among its targets.
pub fn family_mode(settings: &Value) -> String {
    settings
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("ordered")
        .to_owned()
}

/// The families offered by more than one target.
pub fn shared_families(families: &[Family]) -> Vec<&Family> {
    families
        .iter()
        .filter(|family| family.refs.len() > 1)
        .collect()
}

/// A member list with every `family:` member replaced by the targets of the family it names, in place and without repeating a ref the list already holds.
pub fn expand_family_members(members: &[String], families: &[Family]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    for member in members {
        let refs: Vec<String> = if member.starts_with(FAMILY_PREFIX) {
            family_named(families, member).map_or_else(Vec::new, |family| family.refs.clone())
        } else {
            vec![member.clone()]
        };
        for reference in refs {
            if !expanded.contains(&reference) {
                expanded.push(reference);
            }
        }
    }
    expanded
}

/// The family a target belongs to.
pub fn family_of_ref<'a>(families: &'a [Family], reference: &str) -> Option<&'a Family> {
    families
        .iter()
        .find(|family| family.refs.iter().any(|known| known == reference))
}

/// The account refs the user's assertions and family settings name: the only account targets a family can hold.
pub fn account_refs_of(same: &[Vec<String>], family_settings: &[(String, Value)]) -> Vec<String> {
    let mut named: Vec<String> = same.iter().flatten().cloned().collect();
    for (_, settings) in family_settings {
        named.extend(
            settings
                .get("names")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
    let mut unique: Vec<String> = Vec::new();
    for name in named.into_iter().filter(|name| name.starts_with("acct:")) {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}
