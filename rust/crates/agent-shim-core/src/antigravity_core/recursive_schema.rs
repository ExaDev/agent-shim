//! Recursive `$defs.*` tool-schema relaxation on Cloud Code / Gemini 400 loop rejections.

use std::collections::BTreeSet;

use serde_json::{Value, json};

const ERROR_MARKER: &str = "ref loop of required fields was found at ";
const TRUNCATED_DESCRIPTION: &str =
    "Recursive value: the original tool schema validates this value.";
const REQUIRED_SUFFIX: &str = "This property is required by the original tool schema.";

fn is_path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '$' | '-')
}

fn rejected_path(body: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let msg = value
        .get("error")
        .and_then(Value::as_object)
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)?;
    let trimmed = msg.trim_end();
    let idx = trimmed.find(ERROR_MARKER)?;
    let tail = &trimmed[idx + ERROR_MARKER.len()..];
    let defs_path = tail.strip_prefix("$defs.")?;
    if defs_path.is_empty() || !tail.chars().all(is_path_char) {
        return None;
    }
    Some(
        std::iter::once("$defs".to_owned())
            .chain(defs_path.split('.').map(str::to_owned))
            .collect(),
    )
}

#[derive(Clone, Debug)]
enum PathStep {
    Key(String),
    Index(usize),
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn descend_direct<'a>(value: &'a Value, key: &str) -> Option<(PathStep, &'a Value)> {
    match value {
        Value::Array(arr) if is_digits(key) => {
            let idx = key.parse::<usize>().ok()?;
            arr.get(idx).map(|v| (PathStep::Index(idx), v))
        }
        Value::Object(map) => map.get(key).map(|v| (PathStep::Key(key.to_owned()), v)),
        _ => None,
    }
}

fn parse_pointer_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.peek() {
                Some('1') => {
                    chars.next();
                    out.push('/');
                    continue;
                }
                Some('0') => {
                    chars.next();
                    out.push('~');
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

fn resolve_local_ref<'a>(root: &'a Value, ref_str: &str) -> Option<(Vec<PathStep>, &'a Value)> {
    let rest = ref_str.strip_prefix("#/")?;
    let mut steps = Vec::new();
    let mut current = root;
    for raw_part in rest.split('/') {
        let part = parse_pointer_segment(raw_part);
        let (step, next) = descend_direct(current, &part)?;
        steps.push(step);
        current = next;
    }
    Some((steps, current))
}

fn descend_expanded_path<'a>(
    root: &'a Value,
    start: &'a Value,
    start_steps: &[PathStep],
    path: &[String],
) -> Option<(Vec<PathStep>, &'a Value)> {
    let mut current = start;
    let mut steps = start_steps.to_vec();
    for part in path {
        let mut seen = BTreeSet::new();
        loop {
            if let Some((step, child)) = descend_direct(current, part) {
                steps.push(step);
                current = child;
                break;
            }
            let obj = current.as_object()?;
            let ref_str = obj.get("$ref")?.as_str()?;
            if !ref_str.starts_with("#/") || !seen.insert(ref_str.to_owned()) {
                return None;
            }
            let (ref_steps, target) = resolve_local_ref(root, ref_str)?;
            steps = ref_steps;
            current = target;
        }
    }
    Some((steps, current))
}

fn at_steps_mut<'a>(mut root: &'a mut Value, steps: &[PathStep]) -> Option<&'a mut Value> {
    for step in steps {
        root = match step {
            PathStep::Key(k) => root.as_object_mut()?.get_mut(k)?,
            PathStep::Index(i) => root.as_array_mut()?.get_mut(*i)?,
        };
    }
    Some(root)
}

/// On a required-reference-loop 400 error body, relaxes the nearest required property along the
/// reported `$defs.*` path in a cloned copy of `request`, or truncates only the reported back-ref.
#[must_use]
pub fn relax_rejected_recursive_property(request: &Value, body: &str) -> Option<Value> {
    let path = rejected_path(body)?;
    let property_indices: Vec<usize> = path
        .iter()
        .enumerate()
        .filter(|(idx, part)| *part == "properties" && path.get(*idx + 1).is_some())
        .map(|(idx, _)| idx)
        .rev()
        .collect();
    if property_indices.is_empty() {
        return None;
    }

    let mut copy = request.clone();
    let mut changed = false;

    let tools = copy.get_mut("tools").and_then(Value::as_array_mut)?;
    for tool in tools {
        let Some(decls) = tool
            .as_object_mut()
            .and_then(|t| t.get_mut("functionDeclarations"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for decl in decls {
            let Some(schema) = decl
                .as_object_mut()
                .and_then(|d| d.get_mut("parametersJsonSchema"))
            else {
                continue;
            };

            let mut relax_steps: Option<(Vec<PathStep>, String)> = None;
            let mut truncate_parent: Option<(Vec<PathStep>, String)> = None;
            {
                let Some((_, leaf)) = descend_expanded_path(schema, schema, &[], &path) else {
                    continue;
                };
                if !leaf
                    .as_object()
                    .and_then(|o| o.get("$ref"))
                    .is_some_and(Value::is_string)
                {
                    continue;
                }

                for &prop_idx in &property_indices {
                    let Some(name) = path.get(prop_idx + 1) else {
                        continue;
                    };
                    let Some((owner_steps, owner)) =
                        descend_expanded_path(schema, schema, &[], &path[..prop_idx])
                    else {
                        continue;
                    };
                    let Some(owner_obj) = owner.as_object() else {
                        continue;
                    };
                    let has_required = owner_obj
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(name)));
                    let has_prop = owner_obj
                        .get("properties")
                        .and_then(Value::as_object)
                        .and_then(|props| props.get(name))
                        .is_some_and(Value::is_object);
                    if has_required && has_prop {
                        relax_steps = Some((owner_steps, name.clone()));
                        break;
                    }
                }

                if relax_steps.is_none()
                    && let Some(last_key) = path.last()
                    && let Some((parent_steps, _)) =
                        descend_expanded_path(schema, schema, &[], &path[..path.len() - 1])
                {
                    truncate_parent = Some((parent_steps, last_key.clone()));
                }
            }

            if let Some((owner_steps, name)) = relax_steps {
                if let Some(owner_obj) =
                    at_steps_mut(schema, &owner_steps).and_then(Value::as_object_mut)
                {
                    if let Some(req) = owner_obj.get_mut("required").and_then(Value::as_array_mut) {
                        req.retain(|item| item.as_str() != Some(&name));
                    }
                    if let Some(prop_obj) = owner_obj
                        .get_mut("properties")
                        .and_then(Value::as_object_mut)
                        .and_then(|p| p.get_mut(&name))
                        .and_then(Value::as_object_mut)
                    {
                        let prefix = prop_obj
                            .get("description")
                            .and_then(Value::as_str)
                            .map_or_else(String::new, |s| format!("{s}\n"));
                        prop_obj.insert(
                            "description".to_owned(),
                            Value::String(format!("{prefix}{REQUIRED_SUFFIX}")),
                        );
                        changed = true;
                    }
                }
            } else if let Some((parent_steps, last_key)) = truncate_parent
                && let Some(parent) = at_steps_mut(schema, &parent_steps)
            {
                let truncated = json!({ "description": TRUNCATED_DESCRIPTION });
                match parent {
                    Value::Object(map) if map.contains_key(&last_key) => {
                        map.insert(last_key, truncated);
                        changed = true;
                    }
                    Value::Array(arr) if is_digits(&last_key) => {
                        if let Ok(idx) = last_key.parse::<usize>()
                            && idx < arr.len()
                        {
                            arr[idx] = truncated;
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    changed.then_some(copy)
}
