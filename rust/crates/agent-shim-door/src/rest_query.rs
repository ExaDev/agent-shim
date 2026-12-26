//! The input a REST GET of the typed API carries in its query string, read as oRPC reads it: every value is text, and bracket notation (`a[b]`, `a[0]`, `a[]`) or a repeated name builds objects and arrays.

use serde_json::{Map, Value};

/// The most array slots one query may leave empty between the indexes it names.
const MOST_EMPTY_SLOTS: usize = 1_000;

/// The largest index a JavaScript array takes.
const LARGEST_INDEX: u64 = u32::MAX as u64 - 1;

enum Node {
    Text(String),
    /// An array, and whether its elements were appended with `[]`.
    List(Vec<Option<Node>>, bool),
    Object(Vec<(String, Node)>),
}

/// The names a path goes through: `a[b][0]` is `a`, `b`, `0`, and a name that does not end in a bracket is itself.
fn segments(path: &str) -> Vec<&str> {
    let Some(start) = path.find('[').filter(|_| path.ends_with(']')) else {
        return vec![path];
    };
    let inner = &path[start + 1..path.len() - 1];
    std::iter::once(&path[..start])
        .chain(inner.split("]["))
        .collect()
}

fn index_of(segment: &str) -> Option<usize> {
    let canonical = segment == "0" || !segment.starts_with('0');
    let index = segment
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| segment.parse::<u64>().ok())??;
    (canonical && index <= LARGEST_INDEX).then(|| usize::try_from(index).ok())?
}

/// The entry of `node` called `name`, taken out so it can be rebuilt and put back.
fn take(node: &mut Node, name: &str) -> Option<Node> {
    match node {
        Node::Object(members) => {
            let at = members.iter().position(|(known, _)| known == name)?;
            let (_, found) = &mut members[at];
            Some(std::mem::replace(found, Node::Text(String::new())))
        }
        Node::List(items, _) => items.get_mut(index_of(name)?)?.take(),
        Node::Text(_) => None,
    }
}

fn put(node: &mut Node, name: &str, value: Node) {
    match node {
        Node::Object(members) => match members.iter_mut().find(|(known, _)| known == name) {
            Some(slot) => slot.1 = value,
            None => members.push((name.to_owned(), value)),
        },
        Node::List(items, _) => {
            if let Some(index) = index_of(name) {
                if index >= items.len() {
                    items.resize_with(index + 1, || None);
                }
                items[index] = Some(value);
            }
        }
        Node::Text(_) => {}
    }
}

/// An array turned into an object, when a later name is no index of it.
fn keyed(items: Vec<Option<Node>>, appended: bool) -> Node {
    if appended {
        let mut items: Vec<Node> = items.into_iter().flatten().collect();
        let all = match items.pop() {
            Some(only) if items.is_empty() => only,
            last => Node::List(items.into_iter().chain(last).map(Some).collect(), false),
        };
        return Node::Object(vec![(String::new(), all)]);
    }
    Node::Object(
        items
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| Some((index.to_string(), item?)))
            .collect(),
    )
}

/// Puts `value` under `name` of `parent`, then through the names in `rest`.
fn place(parent: &mut Node, name: &str, rest: &[&str], value: String, empty: &mut usize) {
    let Some((&segment, rest)) = rest.split_first() else {
        if name.is_empty()
            && let Node::List(items, appended) = parent
        {
            *appended = true;
            items.push(Some(Node::Text(value)));
            return;
        }
        let next = match take(parent, name) {
            Some(Node::List(mut items, appended)) => {
                items.push(Some(Node::Text(value)));
                Node::List(items, appended)
            }
            Some(current) => Node::List(vec![Some(current), Some(Node::Text(value))], false),
            None => Node::Text(value),
        };
        put(parent, name, next);
        return;
    };
    let mut child = match take(parent, name) {
        Some(Node::Object(members)) => Node::Object(members),
        existing => {
            let (length, appended) = match &existing {
                Some(Node::List(items, appended)) => (items.len(), *appended),
                _ => (0, false),
            };
            let index = index_of(segment);
            let skipped = index.map_or(0, |index| index.saturating_sub(length));
            let fits = if segment.is_empty() {
                rest.is_empty() && (appended || length == 0)
            } else {
                index.is_some() && !(rest.is_empty() && appended) && skipped <= *empty
            };
            match existing {
                Some(Node::List(items, appended)) if fits => {
                    *empty -= skipped;
                    Node::List(items, appended)
                }
                _ if fits => {
                    *empty -= skipped;
                    Node::List(Vec::new(), false)
                }
                Some(Node::List(items, appended)) => keyed(items, appended),
                _ => Node::Object(Vec::new()),
            }
        }
    };
    place(&mut child, segment, rest, value, empty);
    put(parent, name, child);
}

/// An empty slot is written as null, which JSON has in place of JavaScript's `undefined`.
fn value_of(node: Node) -> Value {
    match node {
        Node::Text(text) => Value::String(text),
        Node::List(items, _) => Value::Array(
            items
                .into_iter()
                .map(|item| item.map_or(Value::Null, value_of))
                .collect(),
        ),
        Node::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, member)| (name, value_of(member)))
                .collect::<Map<_, _>>(),
        ),
    }
}

/// The input the decoded pairs of a query make, in the order the query gives them.
pub(crate) fn input_of(pairs: impl IntoIterator<Item = (String, String)>) -> Value {
    let mut root = Node::Object(Vec::new());
    let mut empty = MOST_EMPTY_SLOTS;
    for (path, value) in pairs {
        let names = segments(&path);
        if let Some((first, rest)) = names.split_first() {
            place(&mut root, first, rest, value, &mut empty);
        }
    }
    value_of(root)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::input_of;

    #[test]
    fn builds_what_the_typed_api_builds() {
        for (query, expected) in [
            ("", json!({})),
            ("sources=a", json!({ "sources": "a" })),
            ("path=rel&path=b", json!({ "path": ["rel", "b"] })),
            ("sources[0]=a&sources[1]=", json!({ "sources": ["a", ""] })),
            ("sources[]=a", json!({ "sources": ["a"] })),
            ("sources[]=a&sources[]=b", json!({ "sources": ["a", "b"] })),
            ("identity[a]=1", json!({ "identity": { "a": "1" } })),
            ("a[0]=x&a[k]=y", json!({ "a": { "0": "x", "k": "y" } })),
            ("a[]=x&a[k]=y", json!({ "a": { "": "x", "k": "y" } })),
            ("a[2]=x", json!({ "a": [null, null, "x"] })),
            ("a[5000]=x", json!({ "a": { "5000": "x" } })),
            ("a=1&a[b]=2", json!({ "a": { "b": "2" } })),
            ("a[b=1", json!({ "a[b": "1" })),
        ] {
            let pairs = query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (name.to_owned(), value.to_owned())
                });
            assert_eq!(input_of(pairs), expected, "{query}");
        }
    }
}
