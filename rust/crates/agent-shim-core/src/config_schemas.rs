//! The schemas the configuration files are published as, written from the json-shape types that read them, so what is read, what the published schema says and what the declarations say cannot differ.
//!
//! One list names them: [`SCHEMAS`]. A schema is a standalone JSON Schema document (draft 2020-12, with the definitions it refers to under `$defs`) and a TypeScript declaration of the type it reads.

use std::sync::OnceLock;

use trilean_json_shape::{
    Definitions, Draft, Kind, SchemaOptions, Shape, ShapeDef, Value, json_schema,
    typescript_declarations,
};

use crate::config_shapes::{
    CategoryClassification, CategoryClassificationOverlay, CategoryMap, ConfigProfile,
    DirectoryRule, DirectoryRules, EntryValue, GlobalConfig, Identity, IdentityCredential,
    PortableConfig, Provider, When,
};
use crate::runtime_shapes::{
    AgentTree, MergedAgentTree, PoolPickReport, ResetSchedule, RouteOverrides, UsageRecord,
    UsageSnapshot,
};
use crate::statusline_resolved::StatuslineResolved;

/// A schema the configuration is published as: the name it is published under, and the name of the type it reads.
pub struct Schema {
    /// The name the schema is published under (`Identity` for `schema/Identity.schema.json`).
    pub name: &'static str,
    /// The name of the type the schema reads, which the declarations name it as.
    pub type_name: &'static str,
}

/// Every schema the configuration is published as, in the order of their names.
pub const SCHEMAS: &[Schema] = &[
    Schema {
        name: "AgentTree",
        type_name: "AgentTree",
    },
    Schema {
        name: "CategoryClassification",
        type_name: "CategoryClassification",
    },
    Schema {
        name: "CategoryClassificationOverlay",
        type_name: "CategoryClassificationOverlay",
    },
    Schema {
        name: "CategoryMap",
        type_name: "CategoryMap",
    },
    Schema {
        name: "ConfigProfile",
        type_name: "ConfigProfile",
    },
    Schema {
        name: "Credential",
        type_name: "IdentityCredential",
    },
    Schema {
        name: "DirectoryRule",
        type_name: "DirectoryRule",
    },
    Schema {
        name: "DirectoryRules",
        type_name: "DirectoryRules",
    },
    Schema {
        name: "EntryValue",
        type_name: "EntryValue",
    },
    Schema {
        name: "GlobalConfig",
        type_name: "GlobalConfig",
    },
    Schema {
        name: "Identity",
        type_name: "Identity",
    },
    Schema {
        name: "MergedAgentTree",
        type_name: "MergedAgentTree",
    },
    Schema {
        name: "PoolPickReport",
        type_name: "PoolPickReport",
    },
    Schema {
        name: "PortableConfig",
        type_name: "PortableConfig",
    },
    Schema {
        name: "Provider",
        type_name: "Provider",
    },
    Schema {
        name: "ResetSchedule",
        type_name: "ResetSchedule",
    },
    Schema {
        name: "RouteOverrides",
        type_name: "RouteOverrides",
    },
    Schema {
        name: "StatuslineLayer",
        type_name: "StatuslineLayer",
    },
    Schema {
        name: "StatuslineResolved",
        type_name: "StatuslineResolved",
    },
    Schema {
        name: "UsageRecord",
        type_name: "UsageRecord",
    },
    Schema {
        name: "UsageSnapshot",
        type_name: "UsageSnapshot",
    },
    Schema {
        name: "WhenCondition",
        type_name: "When",
    },
];

/// A type that holds every type a schema is published for, so one registration reaches all their definitions.
#[derive(Shape)]
#[allow(
    dead_code,
    reason = "the type is only described, and no code reads its fields"
)]
struct Everything {
    agent_tree: AgentTree,
    category_map: CategoryMap,
    category_classification: CategoryClassification,
    category_classification_overlay: CategoryClassificationOverlay,
    config_profile: ConfigProfile,
    credential: IdentityCredential,
    directory_rule: DirectoryRule,
    directory_rules: DirectoryRules,
    entry_value: EntryValue,
    global_config: GlobalConfig,
    identity: Identity,
    merged_agent_tree: MergedAgentTree,
    pool_pick_report: PoolPickReport,
    portable_config: PortableConfig,
    provider: Provider,
    reset_schedule: ResetSchedule,
    route_overrides: RouteOverrides,
    statusline_resolved: StatuslineResolved,
    usage_record: UsageRecord,
    usage_snapshot: UsageSnapshot,
    when: When,
}

/// The definitions every schema is built from, each type once, whichever schemas refer to it.
fn definitions() -> &'static Definitions {
    static DEFINITIONS: OnceLock<Definitions> = OnceLock::new();
    DEFINITIONS.get_or_init(|| Definitions::of::<Everything>().without("Everything"))
}

/// Every definition `shape` refers to, by name, in the order they are first met.
fn references(shape: &ShapeDef, definitions: &Definitions, found: &mut Vec<String>) {
    let visit = |inner: &ShapeDef, found: &mut Vec<String>| references(inner, definitions, found);
    match &shape.kind {
        Kind::Ref(name) => {
            if !found.contains(name) {
                found.push(name.clone());
                if let Some(target) = definitions.get(name) {
                    references(target, definitions, found);
                }
            }
        }
        Kind::Array { prefix, items, .. } => {
            prefix.iter().for_each(|inner| visit(inner, found));
            visit(items, found);
        }
        Kind::Map { values, .. } => visit(values, found),
        Kind::Object(object) => {
            object
                .fields
                .iter()
                .for_each(|field| visit(&field.shape, found));
            if let Some(additional) = &object.additional {
                visit(additional, found);
            }
        }
        Kind::OneOf(shapes) | Kind::AllOf(shapes) => {
            shapes.iter().for_each(|inner| visit(inner, found))
        }
        Kind::Tagged { variants, .. } => variants.iter().for_each(|(_, inner)| visit(inner, found)),
        Kind::Not(inner) => visit(inner, found),
        Kind::Any
        | Kind::Null
        | Kind::Bool
        | Kind::ConstBool(_)
        | Kind::ConstString(_)
        | Kind::Enum(_)
        | Kind::String { .. }
        | Kind::Integer { .. }
        | Kind::Number { .. } => {}
    }
}

/// The definitions the schema of `type_name` needs, which are the ones its shape reaches and no others.
fn needed(type_name: &str) -> Definitions {
    let all = definitions();
    let mut found = vec![type_name.to_owned()];
    if let Some(root) = all.get(type_name) {
        references(root, all, &mut found);
    }
    let mut kept = all.clone();
    for (name, _) in all.iter() {
        if !found.iter().any(|reached| reached == name) {
            kept = kept.without(name);
        }
    }
    kept
}

/// The JSON Schema document of the schema called `name`, in the draft 2020-12 the published files use: the shape of the type written inline at the top, and the definitions it refers to under `$defs`. `None` when no schema is called `name`.
#[must_use]
pub fn json_schema_of(name: &str) -> Option<Value> {
    let schema = SCHEMAS.iter().find(|schema| schema.name == name)?;
    let kept = needed(schema.type_name);
    let root = kept.get(schema.type_name)?.clone();
    let document = json_schema(
        &root,
        schema.type_name,
        &kept,
        &SchemaOptions {
            draft: Draft::Draft2020_12,
            id: None,
            title: None,
        },
    );
    Some(document)
}

/// A type a reader returns where it differs from the one the schema describes: a reader fills in a default the file may leave out, so what it returns always has the field the declared type makes optional. Each entry is the schema, the name of the type it returns and that type's declaration.
pub const READ_TYPES: &[(&str, &str, &str)] = &[(
    "Identity",
    "ReadIdentity",
    "export type ReadIdentity = Identity & { allowAmbientCredential: boolean };",
)];

/// The name of the type the reader of the schema called `name` returns: the type it describes unless [`READ_TYPES`] says it fills in defaults.
#[must_use]
pub fn read_type_of(name: &str) -> Option<&'static str> {
    READ_TYPES
        .iter()
        .find(|(schema, _, _)| *schema == name)
        .map(|(_, read, _)| *read)
        .or_else(|| {
            SCHEMAS
                .iter()
                .find(|schema| schema.name == name)
                .map(|schema| schema.type_name)
        })
}

/// A document read as the configuration schema called `name` reads it (the name the corpus uses, `Identity` followed by `Schema`): the value it parses to, or the places it is refused at. The time zone check and the URL parser are the host's own, which the schemas that need them take; `None` when no schema is called `name`.
#[must_use]
pub fn read(
    name: &str,
    value: &serde_json::Value,
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
    parse_url: crate::config_parse::UrlParser<'_>,
) -> Option<crate::config_parse::Parsed> {
    use crate::{config_parse as parse, config_shapes as shapes};
    Some(match name {
        "CategoryMapSchema" => shapes::category_map_result(value),
        "EntriesSchema" => shapes::entries_result(value),
        "CredentialSchema" => shapes::identity_credential_result(value),
        "DirectoryRuleSchema" => shapes::directory_rule_result(value),
        "EntryValueSchema" => shapes::entry_value_result(value),
        "StatuslineLayerSchema" => shapes::statusline_layer_result(value),
        "StatuslineResolvedSchema" => shapes::statusline_resolved_result(value),
        "WhenConditionSchema" => shapes::when_result(value),
        "CategoryClassificationSchema" => shapes::category_classification_result(value),
        "CategoryClassificationOverlaySchema" => {
            shapes::category_classification_overlay_result(value)
        }
        "ConfigProfileSchema" => parse::parse_config_profile(value),
        "DirectoryRulesSchema" => parse::parse_directory_rules(value),
        "PortableConfigSchema" => parse::parse_portable_config(value),
        "IdentitySchema" => parse::parse_identity(value, is_time_zone),
        "GlobalConfigSchema" => parse::parse_global_config(value, is_time_zone),
        "ProviderSchema" => parse::parse_provider(value, parse_url),
        _ => return None,
    })
}

/// Whether a document can be read as the schema of the list called `name`, which the modules of the packages decide on to give it a validator.
#[must_use]
pub fn is_readable(name: &str) -> bool {
    read(
        &format!("{name}Schema"),
        &serde_json::Value::Null,
        &|_| false,
        &|_| None,
    )
    .is_some()
}

/// The TypeScript declarations of every type the schemas read, as `export` declarations.
#[must_use]
pub fn typescript() -> String {
    typescript_declarations(definitions())
}

/// The text of the file a schema is published as: the document with the placeholder `$id` first (which the release rewrites to a version-pinned address), written with two-space indentation and a final line break.
///
/// # Panics
///
/// Never, in practice: a document of this module is plain data, which writes.
#[must_use]
pub fn published_text_for_tag(name: &str, tag: Option<&str>) -> Option<String> {
    let document = json_schema_of(name)?;
    let Value::Object(pairs) = document else {
        unreachable!("a standalone schema document is an object");
    };
    let id = match tag {
        Some(tag) => Value::String(format!(
            "https://github.com/ExaDev/agent-shim/releases/download/{tag}/{name}.schema.json"
        )),
        None => Value::String(format!(
            "https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/{name}.schema.json"
        )),
    };
    let with_id = Value::Object(
        std::iter::once(("$id".to_owned(), id))
            .chain(pairs)
            .collect(),
    );
    let mut text = serde_json::to_string_pretty(&with_id).expect("plain data writes");
    text.push('\n');
    Some(text)
}

/// The text of the file a schema is published as: the document with the placeholder `$id` first (which the release rewrites to a version-pinned address), written with two-space indentation and a final line break.
#[must_use]
pub fn published_text(name: &str) -> Option<String> {
    published_text_for_tag(name, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `$ref` of a document, which the document must hold a definition for.
    fn references(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(pairs) => {
                for (key, member) in pairs {
                    if key == "$ref" {
                        if let Some(target) = member.as_str() {
                            found.push(target.to_owned());
                        }
                    } else {
                        references(member, found);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| references(item, found)),
            _ => {}
        }
    }

    #[test]
    fn a_document_can_be_read_as_the_schemas_that_have_a_reader_and_no_other() {
        let readable: Vec<&str> = SCHEMAS
            .iter()
            .map(|schema| schema.name)
            .filter(|name| is_readable(name))
            .collect();
        assert_eq!(
            readable,
            [
                "CategoryClassification",
                "CategoryClassificationOverlay",
                "CategoryMap",
                "ConfigProfile",
                "Credential",
                "DirectoryRule",
                "DirectoryRules",
                "EntryValue",
                "GlobalConfig",
                "Identity",
                "PortableConfig",
                "Provider",
                "StatuslineLayer",
                "StatuslineResolved",
                "WhenCondition",
            ]
        );
    }

    #[test]
    fn every_schema_is_written_and_every_reference_in_it_resolves() {
        for schema in SCHEMAS {
            let document = json_schema_of(schema.name).expect("a schema of the list is written");
            let mut found = Vec::new();
            references(&document, &mut found);
            for target in found {
                let name = target
                    .strip_prefix("#/$defs/")
                    .unwrap_or_else(|| panic!("{}: {target} is not under $defs", schema.name));
                assert!(
                    document
                        .get("$defs")
                        .and_then(|defs| defs.get(name))
                        .is_some(),
                    "{}: {target} has no definition",
                    schema.name
                );
            }
        }
    }

    #[test]
    fn the_names_are_in_order_and_each_type_is_declared() {
        let names: Vec<&str> = SCHEMAS.iter().map(|schema| schema.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        let declarations = typescript();
        for schema in SCHEMAS {
            assert!(
                declarations.contains(&format!("export type {} ", schema.type_name))
                    || declarations.contains(&format!("export interface {} ", schema.type_name)),
                "{} is not declared",
                schema.type_name
            );
        }
    }

    /// How many members named `description` a document holds, anywhere.
    fn descriptions(value: &Value) -> usize {
        match value {
            Value::Object(pairs) => pairs
                .iter()
                .map(|(key, inner)| usize::from(key == "description") + descriptions(inner))
                .sum(),
            Value::Array(items) => items.iter().map(descriptions).sum(),
            _ => 0,
        }
    }

    #[test]
    fn a_schema_with_a_launch_block_documents_every_statusline_key() {
        for name in [
            "ConfigProfile",
            "DirectoryRule",
            "DirectoryRules",
            "GlobalConfig",
            "PortableConfig",
        ] {
            let document = json_schema_of(name).expect("a schema of the list");
            let definitions = document
                .get("$defs")
                .and_then(Value::as_object)
                .expect("a schema with definitions");
            let mut groups = 0;
            for (title, definition) in definitions.iter() {
                if !title.starts_with("Statusline") {
                    continue;
                }
                groups += 1;
                let properties = definition
                    .get("properties")
                    .and_then(Value::as_object)
                    .expect("a statusline group has properties");
                for (key, property) in properties.iter() {
                    assert!(
                        descriptions(property) > 0,
                        "{name}: {title}.{key} is not documented"
                    );
                }
            }
            assert!(groups > 0, "{name}: no statusline definitions");
        }
    }

    #[test]
    fn an_unknown_name_is_no_schema() {
        assert!(json_schema_of("NoSuchSchema").is_none());
    }
}
