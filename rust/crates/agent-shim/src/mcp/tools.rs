//! Derives MCP tool specifications directly from the serving front door's OpenAPI document
//! matching `src/mcp/tools.ts`.

use std::collections::HashSet;

use agent_shim_door::control_api::{
    RC_DIRECTIVE_TAG, READ_ONLY_OPERATION_EXTENSION, SESSION_HISTORY_TAG,
};
use serde_json::{Map, Value, json};

use super::permissions::McpPermissions;

/// OpenAPI tag identifying Remote Control write procedures (`REMOTE_CONTROL_TAG`).
pub const REMOTE_CONTROL_TAG: &str = "remote-control";

const HTTP_METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// One MCP tool projected from one non-streaming OpenAPI operation (`McpToolSpec`).
#[derive(Clone, Debug, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub procedure: Vec<String>,
    pub read_only: bool,
    pub tag: Option<String>,
}

struct ParsedParam<'a> {
    location: &'a str,
    name: &'a str,
    required: bool,
    schema: Option<&'a Value>,
    description: Option<&'a str>,
}

struct ParsedOperation<'a> {
    operation_id: &'a str,
    summary: Option<&'a str>,
    description: Option<&'a str>,
    tags: Vec<&'a str>,
    read_only_ext: Option<bool>,
    parameters: Vec<ParsedParam<'a>>,
    request_json_schema: Option<&'a Map<String, Value>>,
    is_stream: bool,
}

fn parse_operation<'a>(
    raw: &'a Value,
    route: &str,
    method: &str,
) -> Result<ParsedOperation<'a>, String> {
    let op = raw
        .as_object()
        .ok_or_else(|| format!("OpenAPI operation for {method} {route} must be a JSON object"))?;
    let operation_id = op
        .get("operationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("OpenAPI operation {method} {route} is missing non-empty operationId")
        })?;
    let summary = match op.get("summary") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| format!("OpenAPI {operation_id} summary must be a string"))?,
        ),
    };
    let description = match op.get("description") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| format!("OpenAPI {operation_id} description must be a string"))?,
        ),
    };
    let tags = match op.get("tags") {
        None => Vec::new(),
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("OpenAPI {operation_id} tags must be an array"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(item.as_str().ok_or_else(|| {
                    format!("OpenAPI {operation_id} tags entries must be strings")
                })?);
            }
            out
        }
    };
    let read_only_ext = match op.get(READ_ONLY_OPERATION_EXTENSION) {
        None => None,
        Some(v) => Some(v.as_bool().ok_or_else(|| {
            format!("OpenAPI {operation_id} {READ_ONLY_OPERATION_EXTENSION} must be boolean")
        })?),
    };

    let mut parameters = Vec::new();
    if let Some(params_val) = op.get("parameters") {
        let arr = params_val
            .as_array()
            .ok_or_else(|| format!("OpenAPI {operation_id} parameters must be an array"))?;
        for item in arr {
            let p = item
                .as_object()
                .ok_or_else(|| format!("OpenAPI {operation_id} parameter must be an object"))?;
            let location = p
                .get("in")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("OpenAPI {operation_id} parameter missing string `in`"))?;
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("OpenAPI {operation_id} parameter missing string `name`"))?;
            let required = match p.get("required") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    format!("OpenAPI {operation_id} parameter.required must be boolean")
                })?,
            };
            let p_desc = match p.get("description") {
                None => None,
                Some(v) => Some(v.as_str().ok_or_else(|| {
                    format!("OpenAPI {operation_id} parameter.description must be string")
                })?),
            };
            parameters.push(ParsedParam {
                location,
                name,
                required,
                schema: p.get("schema"),
                description: p_desc,
            });
        }
    }

    let mut request_json_schema = None;
    if let Some(rb_val) = op.get("requestBody") {
        let rb = rb_val
            .as_object()
            .ok_or_else(|| format!("OpenAPI {operation_id} requestBody must be an object"))?;
        let content = rb
            .get("content")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                format!("OpenAPI {operation_id} requestBody.content must be an object")
            })?;
        for (media_type, media_val) in content {
            let media_obj = media_val.as_object().ok_or_else(|| {
                format!(
                    "OpenAPI {operation_id} requestBody.content[{media_type}] must be an object"
                )
            })?;
            if let Some(schema_val) = media_obj.get("schema") {
                let schema_obj = schema_val.as_object().ok_or_else(|| {
                    format!(
                        "OpenAPI {operation_id} requestBody.content[{media_type}].schema must be an object"
                    )
                })?;
                if media_type == "application/json" {
                    request_json_schema = Some(schema_obj);
                }
            }
        }
    }

    let mut is_stream = false;
    if let Some(responses_val) = op.get("responses") {
        let responses = responses_val
            .as_object()
            .ok_or_else(|| format!("OpenAPI {operation_id} responses must be an object"))?;
        for (code, resp_val) in responses {
            let resp = resp_val.as_object().ok_or_else(|| {
                format!("OpenAPI {operation_id} responses[{code}] must be an object")
            })?;
            if let Some(content_val) = resp.get("content") {
                let content = content_val.as_object().ok_or_else(|| {
                    format!("OpenAPI {operation_id} responses[{code}].content must be an object")
                })?;
                if content.contains_key("text/event-stream") {
                    is_stream = true;
                }
            }
        }
    }

    Ok(ParsedOperation {
        operation_id,
        summary,
        description,
        tags,
        read_only_ext,
        parameters,
        request_json_schema,
        is_stream,
    })
}

fn input_schema_of(op: &ParsedOperation<'_>) -> Value {
    if let Some(body_schema) = op.request_json_schema {
        let mut out = body_schema.clone();
        out.insert("type".to_owned(), Value::String("object".to_owned()));
        return Value::Object(out);
    }

    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in &op.parameters {
        if param.location != "query" {
            continue;
        }
        let prop_schema = match param.description {
            None => param.schema.cloned().unwrap_or_else(|| json!({})),
            Some(desc) => {
                let mut m = param
                    .schema
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                m.insert("description".to_owned(), Value::String(desc.to_owned()));
                Value::Object(m)
            }
        };
        properties.insert(param.name.to_owned(), prop_schema);
        if param.required {
            required.push(Value::String(param.name.to_owned()));
        }
    }

    let mut root = Map::new();
    root.insert("type".to_owned(), Value::String("object".to_owned()));
    root.insert("properties".to_owned(), Value::Object(properties));
    if !required.is_empty() {
        root.insert("required".to_owned(), Value::Array(required));
    }
    root.insert("additionalProperties".to_owned(), Value::Bool(false));
    Value::Object(root)
}

const fn permitted(tag: Option<&str>, read_only: bool, permissions: McpPermissions) -> bool {
    if let Some(t) = tag {
        if str_eq(t, SESSION_HISTORY_TAG) {
            return permissions.history;
        }
        if str_eq(t, RC_DIRECTIVE_TAG) {
            // A narrowing of the Remote Control grant, never a grant on its own: alone it would let an agent set a goal it could neither read nor clear.
            return permissions.remote_control && permissions.directives;
        }
    }
    if read_only {
        return true;
    }
    match tag {
        Some(t) if str_eq(t, REMOTE_CONTROL_TAG) => permissions.remote_control,
        _ => permissions.writes,
    }
}

const fn str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut i = 0;
    while i < ab.len() {
        if ab[i] != bb[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Validates an OpenAPI `3.2.0` document and derives the filtered list of [`McpToolSpec`]s for
/// `permissions` (`toolsFromOpenApiDocument`).
///
/// # Errors
///
/// Returns a descriptive error string when the document lacks OpenAPI `paths` shape, an operation
/// violates schema invariants, or two operations collide on the same MCP tool name.
pub fn tools_from_openapi_document(
    document: &Value,
    permissions: McpPermissions,
) -> Result<Vec<McpToolSpec>, String> {
    let root = document
        .as_object()
        .ok_or_else(|| "OpenAPI document must be a JSON object".to_owned())?;
    let paths = root
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| "OpenAPI document missing `paths` object".to_owned())?;

    let mut tools = Vec::new();
    let mut seen = HashSet::new();

    for (route, by_method_val) in paths {
        let by_method = by_method_val
            .as_object()
            .ok_or_else(|| format!("OpenAPI paths[{route}] must be an object"))?;
        for method in HTTP_METHODS {
            let Some(raw) = by_method.get(method) else {
                continue;
            };
            let op = parse_operation(raw, route, method)?;
            if op.is_stream {
                continue;
            }
            let read_only = method == "get" || op.read_only_ext == Some(true);
            let tag = op.tags.first().copied();
            if !permitted(tag, read_only, permissions) {
                continue;
            }
            let name = op.operation_id.replace('.', "_");
            if !seen.insert(name.clone()) {
                return Err(format!(
                    "two operations of the door's OpenAPI document map to the MCP tool name {name} ({route})"
                ));
            }
            let description = [op.summary, op.description]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(". ");
            tools.push(McpToolSpec {
                name,
                description,
                input_schema: input_schema_of(&op),
                procedure: op.operation_id.split('.').map(str::to_owned).collect(),
                read_only,
                tag: tag.map(str::to_owned),
            });
        }
    }
    Ok(tools)
}
