//! The list of every statusline setting, as `statusline keys` prints it.

use std::sync::LazyLock;

use serde_json::Value;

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

/// Every setting in declaration order, read from a data file written from the schema.
pub static KEYS: LazyLock<Vec<StatuslineKey>> = LazyLock::new(|| {
    let data: Value =
        serde_json::from_str(include_str!("../data/statusline-keys.json")).unwrap_or(Value::Null);
    data.as_array()
        .map(|list| {
            list.iter()
                .map(|key| StatuslineKey {
                    path: key["path"].as_str().unwrap_or_default().to_owned(),
                    kind: key["kind"].as_str().unwrap_or_default().to_owned(),
                    choices: key["choices"]
                        .as_array()
                        .map(|choices| {
                            choices
                                .iter()
                                .filter_map(|choice| choice.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    description: key["description"].as_str().unwrap_or_default().to_owned(),
                    default_value: Some(key["defaultValue"].clone())
                        .filter(|value| !value.is_null()),
                    optional: key["optional"].as_bool().unwrap_or_default(),
                    unsettable: key["unsettable"].as_bool().unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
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
