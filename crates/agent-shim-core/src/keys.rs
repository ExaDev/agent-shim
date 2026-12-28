//! The list of every statusline setting, as `statusline keys` prints it.

use std::sync::LazyLock;

use serde_json::Value;

use trilean_json_shape::Value as Schema;

use crate::config_schemas::json_schema_of;
use crate::statusline_settings::defaults;

/// One statusline setting, as the schema declares it.
#[derive(Debug)]
pub struct StatuslineKey {
    /// The dotted path of the setting inside `launch.statusline`.
    pub path: String,
    /// How the value is written: `integer`, `boolean`, `text`, `choice`, `list`, `groups`, `textList` or `colour`.
    pub kind: String,
    /// The allowed values of a `choice`, or of each member of a `list`.
    pub choices: Vec<String>,
    pub description: String,
    /// The value used when no layer sets the key, `None` for an optional key.
    pub default_value: Option<Value>,
    /// Whether the key may stay unset with no default value.
    pub optional: bool,
    /// Whether a layer may write null for the key.
    pub unsettable: bool,
}

/// The definition a property's schema refers to, or the schema itself when it is written inline.
fn resolve<'a>(document: &'a Schema, schema: &'a Schema) -> &'a Schema {
    schema
        .get("$ref")
        .and_then(Schema::as_str)
        .and_then(|target| target.strip_prefix("#/$defs/"))
        .and_then(|name| document.get("$defs")?.get(name))
        .unwrap_or(schema)
}

/// The values of a schema that is an enumeration of text.
fn enumeration(document: &Schema, schema: &Schema) -> Option<Vec<String>> {
    resolve(document, schema)
        .get("enum")?
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
}

/// Whether a schema is the one of a `null`.
fn is_null(schema: &Schema) -> bool {
    schema.get("type").and_then(Schema::as_str) == Some("null")
}

/// How a setting is written, and the choices it takes, from the schema of its value.
fn kind_of(document: &Schema, schema: &Schema) -> (String, Vec<String>) {
    let schema = resolve(document, schema);
    if let Some(choices) = enumeration(document, schema) {
        return ("choice".to_owned(), choices);
    }
    if let Some(alternatives) = schema.get("oneOf").and_then(Schema::as_array) {
        if let Some(names) = alternatives
            .iter()
            .find_map(|alternative| enumeration(document, alternative))
        {
            return ("colour".to_owned(), names);
        }
        if let Some(inner) = alternatives
            .iter()
            .find(|alternative| !is_null(alternative))
        {
            return kind_of(document, inner);
        }
    }
    match schema.get("type").and_then(Schema::as_str) {
        Some("integer") => ("integer".to_owned(), Vec::new()),
        Some("boolean") => ("boolean".to_owned(), Vec::new()),
        Some("string") => ("text".to_owned(), Vec::new()),
        Some("array") => {
            let nothing = Schema::Null;
            let items = resolve(document, schema.get("items").unwrap_or(&nothing));
            if let Some(choices) = enumeration(document, items) {
                return ("list".to_owned(), choices);
            }
            let inner = items
                .get("oneOf")
                .and_then(Schema::as_array)
                .and_then(<[Schema]>::first)
                .unwrap_or(items);
            match resolve(document, inner)
                .get("type")
                .and_then(Schema::as_str)
            {
                Some("array") => {
                    let rows = resolve(document, inner.get("items").unwrap_or(&nothing));
                    (
                        "groups".to_owned(),
                        enumeration(document, rows).unwrap_or_default(),
                    )
                }
                _ => ("textList".to_owned(), Vec::new()),
            }
        }
        _ => (String::new(), Vec::new()),
    }
}

/// Whether a layer may write null for the setting: its schema in the layer has a `null` alternative.
fn accepts_null(document: &Schema, schema: &Schema) -> bool {
    resolve(document, schema)
        .get("oneOf")
        .and_then(Schema::as_array)
        .is_some_and(|alternatives| alternatives.iter().any(is_null))
}

/// The properties of a group, in declaration order.
fn members<'a>(document: &'a Schema, schema: &'a Schema) -> &'a [(String, Schema)] {
    resolve(document, schema)
        .get("properties")
        .and_then(Schema::as_object)
        .unwrap_or_default()
}

/// The property of a group by name.
fn member<'a>(document: &'a Schema, schema: &'a Schema, name: &str) -> &'a Schema {
    members(document, schema)
        .iter()
        .find(|(key, _)| key == name)
        .map_or(&Schema::Null, |(_, member)| member)
}

/// Every setting in declaration order, derived from the schemas the statusline settings are written to: the resolved shape gives each setting's kind, choices, description and whether it has a default, and a layer's gives whether a layer may write null for it.
pub static KEYS: LazyLock<Vec<StatuslineKey>> = LazyLock::new(|| {
    let (Some(resolved), Some(layer)) = (
        json_schema_of("StatuslineResolved"),
        json_schema_of("StatuslineLayer"),
    ) else {
        return Vec::new();
    };
    let defaults = defaults();
    let mut keys = Vec::new();
    let mut add = |path: &[&str], schema: &Schema, layer_schema: &Schema| {
        let default_value = path
            .iter()
            .try_fold(defaults, |at, key| at.get(*key))
            .cloned();
        let (kind, choices) = kind_of(&resolved, schema);
        keys.push(StatuslineKey {
            path: path.join("."),
            kind,
            choices,
            description: schema
                .get("description")
                .and_then(Schema::as_str)
                .unwrap_or_default()
                .to_owned(),
            optional: default_value.is_none(),
            default_value,
            unsettable: accepts_null(&layer, layer_schema),
        });
    };
    for (name, schema) in members(&resolved, &resolved) {
        let layer_schema = member(&layer, &layer, name);
        if resolve(&resolved, schema).get("properties").is_none() {
            add(&[name], schema, layer_schema);
            continue;
        }
        for (key, inner) in members(&resolved, schema) {
            add(&[name, key], inner, member(&layer, layer_schema, key));
        }
    }
    keys
});

/// What the listing says of a setting's default: that it has none, and that `none` unsets it, or its value, and, where a layer may write null for it, that `none` returns it to that value.
fn default_text(key: &StatuslineKey) -> String {
    if key.optional {
        return "no default; none unsets it over shallower layers".to_owned();
    }
    let value = format!(
        "default {}",
        key.default_value
            .as_ref()
            .map_or_else(|| "null".to_owned(), Value::to_string)
    );
    if key.unsettable {
        format!("{value}; none returns it to the default over shallower layers")
    } else {
        value
    }
}

/// The listing `statusline keys` prints: each setting's path, then its kind with the choices it takes and its default (or that it has none, being optional), then what it does.
pub fn format_statusline_keys(keys: &[&StatuslineKey]) -> String {
    keys.iter()
        .map(|key| {
            let takes = if matches!(key.kind.as_str(), "choice" | "list" | "groups" | "colour") {
                format!("{} of {}", key.kind, key.choices.join(", "))
            } else {
                key.kind.clone()
            };
            format!(
                "{}  ({takes}; {})\n    {}",
                key.path,
                default_text(key),
                key.description
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_of_a_resolved_statusline_is_listed_once_with_its_kind_and_description() {
        let mut seen = std::collections::BTreeSet::new();
        assert!(!KEYS.is_empty(), "the table is derived from the schemas");
        for key in KEYS.iter() {
            assert!(
                seen.insert(key.path.clone()),
                "{} is listed twice",
                key.path
            );
            assert!(!key.kind.is_empty(), "{} has no kind", key.path);
            assert!(
                !key.description.is_empty(),
                "{} has no description",
                key.path
            );
            assert_eq!(
                key.optional,
                key.default_value.is_none(),
                "{}: only a setting with no default is optional",
                key.path
            );
        }
    }

    #[test]
    fn a_setting_a_layer_may_write_null_for_is_one_the_layer_schema_accepts_null_for() {
        let unsettable: Vec<&str> = KEYS
            .iter()
            .filter(|key| key.unsettable)
            .map(|key| key.path.as_str())
            .collect();
        assert_eq!(
            unsettable,
            [
                "context.warnAt",
                "context.criticalAt",
                "context.breakdownAt",
                "context.autoCompactWindow"
            ]
        );
    }
}
