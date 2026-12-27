//! The `OpenAPI` document of the door's typed API, written as the TypeScript's generator writes it, so a client and the MCP server's tool schemas read one contract from either door.

use agent_shim_core::door_api_shapes::door_api_schema_json;
use serde_json::{Map, Value, json};

use crate::control_api::{
    DOOR_API_PROCEDURES, ProcedureSpec, READ_ONLY_OPERATION_EXTENSION, RestMethod,
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
/// How the shape of a UTC timestamp starts its pattern.
const DATE_TIME_PATTERN_START: &str = "^(?:(?:[0-9][0-9][2468][048]";
/// Operations whose answer the document leaves undescribed.
const UNDESCRIBED_ANSWERS: &[&str] = &[
    "/rest/check",
    "/rest/config/identity/add",
    "/rest/config/identity/set",
    "/rest/config/pool/add",
    "/rest/config/pool/set",
    "/rest/config/profile/add",
    "/rest/config/profile/set",
    "/rest/config/provider/add",
    "/rest/config/provider/set",
    "/rest/config/rule/add",
    "/rest/config/rule/set",
    "/rest/launch/resolve",
];
/// Properties whose union, or whose items' union, is told apart by one member field, so it stays a `oneOf`.
const DISCRIMINATED_PROPERTIES: &[&str] = &["after", "before", "events", "serverState", "signIn"];
/// Operations whose own answer is such a union.
const DISCRIMINATED_ANSWERS: &[&str] = &["/rest/rc/session-events", "/rest/rc/session-events/page"];
/// Arrays the document marks read-only wherever they appear.
const READ_ONLY_PROPERTIES: &[&str] = &["sequenceNums", "warnings"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Request,
    Answer,
}

/// What the document says at one place that no general rule derives from the shape.
enum Patch {
    ReadOnly,
    /// The node admits anything.
    Open,
    Replace(Value),
    /// Members added to the node.
    Add(Value),
    Remove(&'static str),
}

fn patches(path: &str, part: Part) -> Vec<(String, Patch)> {
    let at = |pointer: &str, patch: Patch| (pointer.to_owned(), patch);
    let read_only = |pointers: &[&str]| {
        pointers
            .iter()
            .map(|pointer| at(pointer, Patch::ReadOnly))
            .collect::<Vec<_>>()
    };
    match (path, part) {
        ("/rest/launch/resolve", Part::Request) => read_only(&["/properties/argv"]),
        ("/rest/codex/status", Part::Answer) => read_only(&["/properties/codexProviders"]),
        ("/rest/doctor", Part::Answer) => read_only(&["/properties/findings"]),
        ("/rest/frontdoor/sessions" | "/rest/rc/sessions", Part::Answer) => {
            read_only(&["/properties/sessions"])
        }
        ("/rest/usage/live", Part::Answer) => read_only(&["/properties/sessions"]),
        ("/rest/usage/resets", Part::Answer) => read_only(&["/properties/resets"]),
        ("/rest/rc/session-events/page", Part::Answer) => {
            read_only(&["/oneOf/0/properties/events"])
        }
        ("/rest/rc/pending", Part::Answer) => read_only(&[
            "/properties/dropped",
            "/properties/pending",
            "/properties/pending/items/properties/questions",
            "/properties/pending/items/properties/questions/items/properties/options",
        ]),
        ("/rest/rc/status", Part::Answer) => read_only(&[
            "/properties/statuses",
            "/properties/statuses/items/properties/pending",
            "/properties/statuses/items/properties/pending/items/properties/questions",
            "/properties/statuses/items/properties/pending/items/properties/questions/items/properties/options",
        ]),
        ("/rest/frontdoor/status", Part::Answer) => {
            let mut all = read_only(&["/properties/draining", "/properties/sessions"]);
            all.push(at("/properties/draining/items", Patch::Remove("minimum")));
            all.push(at(
                "/properties/draining/items",
                Patch::Add(json!({ "exclusiveMinimum": 0 })),
            ));
            for port in [
                "port",
                "connectPort",
                "directPort",
                "lastPort",
                "lastConnectPort",
                "lastDirectPort",
            ] {
                all.push(at(
                    &format!("/properties/state/properties/{port}"),
                    Patch::Add(json!({ "maximum": MAX_SAFE_INTEGER })),
                ));
            }
            all
        }
        ("/rest/usage/snapshots", Part::Answer) => {
            let mut all = read_only(&["/properties/snapshots"]);
            all.push(at(
                "/properties/snapshots/items/properties/schemaVersion",
                Patch::Replace(json!({ "type": "number", "const": 1 })),
            ));
            all.push(at(
                "/properties/snapshots/items/properties/providers/additionalProperties/properties/quota/properties/windows/items/properties/periodMs",
                Patch::Remove("minimum"),
            ));
            all
        }
        ("/rest/config/identity/add", Part::Request) => vec![at(
            "/properties/keepKeychainLogin",
            Patch::Add(
                json!({ "description": "Create the identity even though the macOS Keychain already holds a Claude Code login filed for its directory (left by an identity stored there that was moved with `identity rename --move` or removed); the identity starts signed in as that account. If another identity holds that login, the two share it. Without it that login is refused and the command that deletes it is printed." }),
            ),
        )],
        ("/rest/config/identity/set", Part::Request) => vec![
            at("/properties/anchors/anyOf/1/items", Patch::Open),
            at(
                "/properties/credential/anyOf/1/properties/cache/anyOf/1",
                Patch::Open,
            ),
            at(
                "/properties/credential/anyOf/1/properties/sources/items",
                Patch::Open,
            ),
            at("/properties/label/anyOf/0", Patch::Open),
        ],
        ("/rest/config/provider/add" | "/rest/config/provider/set", Part::Request) => vec![
            at("/properties/codex", Patch::Open),
            at(
                "/properties/credential/properties/cache/anyOf/1",
                Patch::Open,
            ),
            at(
                "/properties/credential/properties/sources/items",
                Patch::Open,
            ),
        ],
        ("/rest/config/pool/add", Part::Request) => vec![at(
            "/properties/compactAtUtilisation",
            Patch::Replace(json!({ "type": "number" })),
        )],
        ("/rest/config/pool/set", Part::Request) => vec![at(
            "/properties/compactAtUtilisation/anyOf/0",
            Patch::Replace(json!({ "type": "number" })),
        )],
        ("/rest/rc/goal/set", Part::Request) => vec![at(
            "/properties/condition",
            Patch::Add(json!({ "maxLength": 4000, "pattern": "^[^\\r\\n]*$" })),
        )],
        ("/rest/rc/compact-with-instructions", Part::Request) => vec![at(
            "/properties/instructions",
            Patch::Add(json!({ "maxLength": 1_747_626 })),
        )],
        _ => Vec::new(),
    }
}

fn apply(schema: &mut Value, pointer: &str, patch: Patch) {
    let Some(node) = schema.pointer_mut(pointer) else {
        return;
    };
    match patch {
        Patch::ReadOnly => {
            if let Value::Object(map) = node {
                map.insert("readOnly".to_owned(), Value::Bool(true));
            }
        }
        Patch::Open => *node = json!({}),
        Patch::Replace(value) => *node = value,
        Patch::Add(members) => {
            if let (Value::Object(map), Value::Object(members)) = (node, members) {
                map.extend(members);
            }
        }
        Patch::Remove(key) => {
            if let Value::Object(map) = node {
                map.shift_remove(key);
            }
        }
    }
}

/// The type names of a union whose members say nothing but their type, which is written as one `type` list.
fn bare_types(members: &[Value]) -> Option<Vec<Value>> {
    members
        .iter()
        .map(|member| {
            member
                .as_object()
                .filter(|map| map.len() == 1)
                .and_then(|map| map.get("type"))
                .filter(|name| name.is_string())
                .cloned()
        })
        .collect()
}

/// Merges the only member of a one-member union into the node that holds it.
fn collapse_single_member(map: &mut Map<String, Value>) {
    let single = map
        .get("oneOf")
        .and_then(Value::as_array)
        .is_some_and(|members| members.len() == 1);
    if !single {
        return;
    }
    let Some(Value::Array(members)) = map.shift_remove("oneOf") else {
        return;
    };
    for member in members {
        if let Value::Object(mut member) = member {
            member.shift_remove("description");
            collapse_single_member(&mut member);
            map.extend(member);
        }
    }
}

/// Rewrites one schema node and those below it; `discriminated` keeps the `oneOf` of this node or of its items.
fn rewrite(schema: &mut Value, discriminated: bool) {
    let Value::Object(map) = schema else {
        return;
    };
    map.shift_remove("description");
    collapse_single_member(map);
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(members)) = map.get_mut(key) {
            for member in members {
                rewrite(member, false);
            }
        }
    }
    if let Some(Value::Array(members)) = map.get("oneOf") {
        if let Some(types) = bare_types(members) {
            map.shift_remove("oneOf");
            map.insert("type".to_owned(), Value::Array(types));
        } else if !discriminated && let Some(members) = map.shift_remove("oneOf") {
            map.insert("anyOf".to_owned(), members);
        }
    }
    if let Some(Value::Object(properties)) = map.get_mut("properties") {
        for (name, property) in properties {
            rewrite(property, DISCRIMINATED_PROPERTIES.contains(&name.as_str()));
            if READ_ONLY_PROPERTIES.contains(&name.as_str()) {
                apply(property, "", Patch::ReadOnly);
            }
        }
    }
    if let Some(items) = map.get_mut("items") {
        rewrite(items, discriminated);
    }
    for key in ["additionalProperties", "propertyNames"] {
        if let Some(below) = map.get_mut(key) {
            rewrite(below, false);
        }
    }
    if let Some(Value::Object(definitions)) = map.get_mut("$defs") {
        for definition in definitions.values_mut() {
            rewrite(definition, false);
        }
    }
    complete(map);
}

/// Adds what the TypeScript's generator states and the shape's renderer leaves implied.
fn complete(map: &mut Map<String, Value>) {
    if !map.contains_key("type") {
        let name = match map.get("const") {
            Some(Value::Bool(_)) => Some("boolean"),
            Some(Value::String(_)) => Some("string"),
            Some(Value::Number(_)) => Some("integer"),
            _ => map.contains_key("enum").then_some("string"),
        };
        if let Some(name) = name {
            map.insert("type".to_owned(), Value::String(name.to_owned()));
        }
    }
    match map.get("type").and_then(Value::as_str) {
        Some("integer") if map.get("minimum").and_then(Value::as_u64) == Some(1) => {
            map.shift_remove("minimum");
            map.insert("exclusiveMinimum".to_owned(), json!(0));
            map.entry("maximum".to_owned())
                .or_insert_with(|| json!(MAX_SAFE_INTEGER));
        }
        Some("object") if map.contains_key("properties") => {
            map.entry("additionalProperties".to_owned())
                .or_insert_with(|| json!({}));
        }
        Some("object")
            if map
                .get("additionalProperties")
                .is_some_and(Value::is_object) =>
        {
            map.insert("propertyNames".to_owned(), json!({ "type": "string" }));
        }
        _ => {}
    }
    if let Some(Value::String(pattern)) = map.get("pattern")
        && pattern.starts_with(DATE_TIME_PATTERN_START)
    {
        let pattern = pattern.replace("[0-9]", "\\d");
        map.insert("pattern".to_owned(), Value::String(pattern));
        map.insert("format".to_owned(), Value::String("date-time".to_owned()));
    }
    // The fields every session event shares are listed before its own `kind`.
    if let Some(Value::Array(required)) = map.get_mut("required")
        && required.len() > 2
        && required[..3] == [json!("kind"), json!("cursor"), json!("sequence")]
    {
        required[..3].rotate_left(1);
    }
}

fn schema_of(spec: &ProcedureSpec, part: Part, mut schema: Value) -> Value {
    let discriminated = part == Part::Answer && DISCRIMINATED_ANSWERS.contains(&spec.rest_path);
    rewrite(&mut schema, discriminated);
    for (pointer, patch) in patches(spec.rest_path, part) {
        apply(&mut schema, &pointer, patch);
    }
    schema
}

/// Moves a schema's recursive definitions to the document's components, under the names the TypeScript's generator gives them.
fn lift_definitions(schema: &mut Value, components: &mut Map<String, Value>) {
    let Some(Value::Object(definitions)) = schema
        .as_object_mut()
        .and_then(|map| map.shift_remove("$defs"))
    else {
        return;
    };
    for (name, mut definition) in definitions {
        let lifted = format!("__schema{}", components.len());
        let from = format!("#/$defs/{name}");
        let to = format!("#/components/schemas/{lifted}");
        rename_references(schema, &from, &to);
        rename_references(&mut definition, &from, &to);
        components.insert(lifted, definition);
    }
}

fn rename_references(schema: &mut Value, from: &str, to: &str) {
    match schema {
        Value::Object(map) => {
            for (key, below) in map {
                if key == "$ref" && below.as_str() == Some(from) {
                    *below = Value::String(to.to_owned());
                } else {
                    rename_references(below, from, to);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rename_references(item, from, to);
            }
        }
        _ => {}
    }
}

/// The schema of an event stream's frames: a `message` carrying `data`, then the `close` and `error` frames that end it.
fn event_stream_schema(data: &Value) -> Value {
    let frame = |event: &str, data: &Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": {
                "event": { "const": event },
                "data": data,
                "id": { "type": "string" },
                "retry": { "type": "number" },
            },
            "required": required,
        })
    };
    let open = json!({});
    json!({
        "oneOf": [
            frame("message", data, &["event", "data"]),
            frame("close", &open, &["event"]),
            frame("error", &open, &["event"]),
        ]
    })
}

fn query_parameters(schema: &Value) -> Vec<Value> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required = schema.get("required").and_then(Value::as_array);
    properties
        .iter()
        .map(|(name, property)| {
            let mut parameter = json!({
                "in": "query",
                "name": name,
                "schema": property,
                "allowEmptyValue": true,
                "allowReserved": true,
            });
            if required.is_some_and(|names| names.iter().any(|n| n.as_str() == Some(name))) {
                parameter["required"] = Value::Bool(true);
            }
            if property.get("type").and_then(Value::as_str) == Some("array") {
                parameter["explode"] = Value::Bool(true);
                parameter["style"] = Value::String("deepObject".to_owned());
            }
            parameter
        })
        .collect()
}

/// Generates the `OpenAPI` `3.2.0` document over [`DOOR_API_PROCEDURES`].
#[must_use]
pub fn build_openapi_document(version: &str) -> Value {
    let mut paths = Map::new();
    let mut components = Map::new();
    for spec in DOOR_API_PROCEDURES {
        let mut operation = Map::new();
        operation.insert("operationId".to_owned(), json!(spec.operation_id));
        operation.insert("summary".to_owned(), json!(spec.summary));
        if let Some(description) = spec.description {
            operation.insert("description".to_owned(), json!(description));
        }
        operation.insert("tags".to_owned(), json!([spec.tag]));
        if spec.read_only_post {
            operation.insert(READ_ONLY_OPERATION_EXTENSION.to_owned(), Value::Bool(true));
        }
        if let Some(id) = spec.input_shape {
            let input = schema_of(spec, Part::Request, door_api_schema_json(id));
            match spec.rest_method {
                RestMethod::Get => {
                    let parameters = query_parameters(&input);
                    if !parameters.is_empty() {
                        operation.insert("parameters".to_owned(), Value::Array(parameters));
                    }
                }
                RestMethod::Post => {
                    operation.insert(
                        "requestBody".to_owned(),
                        json!({ "required": true, "content": { "application/json": { "schema": input } } }),
                    );
                }
            }
        }
        let content = if UNDESCRIBED_ANSWERS.contains(&spec.rest_path) {
            json!({})
        } else {
            let mut answer = schema_of(spec, Part::Answer, door_api_schema_json(spec.output_shape));
            lift_definitions(&mut answer, &mut components);
            if spec.sse {
                json!({ "text/event-stream": { "schema": event_stream_schema(&answer) } })
            } else {
                json!({ "application/json": { "schema": answer } })
            }
        };
        operation.insert(
            "responses".to_owned(),
            json!({ "200": { "description": "OK", "content": content } }),
        );
        let path = paths
            .entry(spec.rest_path.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(methods) = path {
            methods.insert(
                spec.rest_method.as_str().to_owned(),
                Value::Object(operation),
            );
        }
    }
    json!({
        "openapi": "3.2.0",
        "info": { "title": "agent-shim front door API", "version": version },
        "paths": paths,
        "components": { "schemas": components },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::build_openapi_document;

    /// The document the TypeScript door served, under the version `0.0.0`.
    const TYPESCRIPT: &str = include_str!("../tests/fixtures/openapi.json");

    fn differences(native: &Value, typescript: &Value, at: &str, found: &mut Vec<String>) {
        match (native, typescript) {
            _ if native == typescript => {}
            (Value::Object(left), Value::Object(right)) => {
                for key in left
                    .keys()
                    .chain(right.keys().filter(|k| !left.contains_key(*k)))
                {
                    let next = format!("{at}/{key}");
                    match (left.get(key), right.get(key)) {
                        (Some(a), Some(b)) => differences(a, b, &next, found),
                        (a, b) => {
                            found.push(format!("{next}\n  native     {a:?}\n  TypeScript {b:?}"))
                        }
                    }
                }
            }
            (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
                for (index, (a, b)) in left.iter().zip(right).enumerate() {
                    differences(a, b, &format!("{at}/{index}"), found);
                }
            }
            (a, b) => found.push(format!("{at}\n  native     {a}\n  TypeScript {b}")),
        }
    }

    #[test]
    fn the_document_is_the_typescript_doors() {
        let typescript: Value = serde_json::from_str(TYPESCRIPT).expect("the fixture parses");
        let mut found = Vec::new();
        differences(
            &build_openapi_document("0.0.0"),
            &typescript,
            "",
            &mut found,
        );
        assert!(
            found.is_empty(),
            "{} differences:\n{}",
            found.len(),
            found
                .iter()
                .take(30)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
