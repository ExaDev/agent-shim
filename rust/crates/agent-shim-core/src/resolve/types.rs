//! The shapes the resolver passes between its steps: the layers of a cascade and the diagnostics it raises.

use serde_json::{Map, Value};

/// Identifies a layer by its position in the cascade, base first.
pub type LayerId = i64;

/// Where a layer of the cascade comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    GlobalConfig,
    ConfigProfile,
    DirectoryRule,
    Portable,
    PortableLocal,
    CliOverride,
}

impl LayerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::GlobalConfig => "global-config",
            Self::ConfigProfile => "config-profile",
            Self::DirectoryRule => "directory-rule",
            Self::Portable => "portable",
            Self::PortableLocal => "portable-local",
            Self::CliOverride => "cli-override",
        }
    }
}

/// One layer of the cascade: the sharing rules and launch settings one configuration file contributes. The settings are kept as the JSON the file held, since the corpus and the cascade treat them as data.
#[derive(Debug, Clone)]
pub struct Layer {
    pub id: LayerId,
    pub kind: LayerKind,
    /// The file or name the layer was read from, for diagnostics.
    pub source: String,
    pub categories: Option<Value>,
    pub entries: Option<Value>,
    /// The order the entries keys were written in, which a JSON object read back may not keep.
    pub entry_order: Option<Vec<String>>,
    pub launch: Option<Value>,
    pub models: Option<Value>,
}

impl Layer {
    /// A layer from the JSON a corpus case gives, or None when it lacks an id, a kind or a source.
    pub fn from_json(value: &Value) -> Option<Self> {
        let kind = match value.get("kind")?.as_str()? {
            "global-config" => LayerKind::GlobalConfig,
            "config-profile" => LayerKind::ConfigProfile,
            "directory-rule" => LayerKind::DirectoryRule,
            "portable" => LayerKind::Portable,
            "portable-local" => LayerKind::PortableLocal,
            "cli-override" => LayerKind::CliOverride,
            _ => return None,
        };
        // A case gives members in a written order as `{ "$object": [[name, value], ...] }`, which a JSON object read back cannot keep.
        let (entries, written_order) = match value.get("entries") {
            Some(Value::Object(object)) if object.len() == 1 && object.contains_key("$object") => {
                let mut members = Map::new();
                let mut order = Vec::new();
                for pair in object["$object"].as_array()? {
                    let name = pair.get(0)?.as_str()?.to_owned();
                    members.insert(name.clone(), pair.get(1)?.clone());
                    order.push(name);
                }
                (Some(Value::Object(members)), Some(order))
            }
            other => (other.cloned(), None),
        };
        Some(Self {
            id: value.get("id")?.as_i64()?,
            kind,
            source: value.get("source")?.as_str()?.to_owned(),
            categories: value.get("categories").cloned(),
            entries,
            entry_order: value
                .get("entryOrder")
                .and_then(Value::as_array)
                .map(|order| {
                    order
                        .iter()
                        .filter_map(|key| key.as_str().map(str::to_owned))
                        .collect()
                })
                .or(written_order),
            launch: value.get("launch").cloned(),
            models: value.get("models").cloned(),
        })
    }

    /// The layer as the JSON a corpus case records: a field the layer lacks is left out.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("id".to_owned(), Value::from(self.id));
        object.insert("kind".to_owned(), Value::from(self.kind.name()));
        object.insert("source".to_owned(), Value::from(self.source.clone()));
        let optional = [
            ("categories", &self.categories),
            ("entries", &self.entries),
            ("launch", &self.launch),
            ("models", &self.models),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                object.insert(name.to_owned(), value.clone());
            }
        }
        if let Some(order) = &self.entry_order {
            object.insert("entryOrder".to_owned(), Value::from(order.clone()));
        }
        Value::Object(object)
    }
}

/// How serious a diagnostic is: an error means a layer asked for something the tool refused to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// One structured diagnostic, with a stable code so `check` and tests can assert on it.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    /// The config key, profile name or entry path the diagnostic concerns.
    pub subject: Option<String>,
    /// The layer that raised it, when it is attributable to one.
    pub layer: Option<LayerId>,
}

impl Diagnostic {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("code".to_owned(), Value::from(self.code));
        object.insert("severity".to_owned(), Value::from(self.severity.name()));
        object.insert("message".to_owned(), Value::from(self.message.clone()));
        if let Some(subject) = &self.subject {
            object.insert("subject".to_owned(), Value::from(subject.clone()));
        }
        if let Some(layer) = self.layer {
            object.insert("layer".to_owned(), Value::from(layer));
        }
        Value::Object(object)
    }
}
