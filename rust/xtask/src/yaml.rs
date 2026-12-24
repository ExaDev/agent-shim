//! A strict reader of the part of YAML the workflows use: block and flow collections, plain, quoted and block scalars, and comments. The dependency allowlist has no YAML crate. Anything outside that part (anchors, aliases, tags, several documents) is an error, never a guess. Every scalar is a string.

use serde_json::{Map, Value};

struct Line<'a> {
    number: usize,
    indent: usize,
    text: &'a str,
}

struct Reader<'a> {
    lines: Vec<Line<'a>>,
    position: usize,
}

type Outcome = Result<Value, String>;

fn refused(line: usize, why: &str) -> String {
    format!("line {line}: {why}")
}

/// The text without a comment: a `#` at the start or after white space, outside quotation marks.
fn without_comment(text: &str) -> &str {
    let mut quote = None;
    let mut previous = ' ';
    for (index, character) in text.char_indices() {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None if matches!(character, '"' | '\'') && " [{,:-".contains(previous) => {
                quote = Some(character);
            }
            None if character == '#' && previous.is_whitespace() => {
                return text[..index].trim_end();
            }
            None => {}
        }
        previous = character;
    }
    text.trim_end()
}

fn unquoted(text: &str, line: usize) -> Result<String, String> {
    if let Some(inner) = text.strip_prefix('\'') {
        return inner
            .strip_suffix('\'')
            .map(|inner| inner.replace("''", "'"))
            .ok_or_else(|| refused(line, "unterminated quote"));
    }
    if let Some(inner) = text.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| refused(line, "unterminated quote"))?;
        let mut result = String::new();
        let mut characters = inner.chars();
        while let Some(character) = characters.next() {
            if character != '\\' {
                result.push(character);
                continue;
            }
            result.push(match characters.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(kept @ ('"' | '\\' | '/')) => kept,
                _ => return Err(refused(line, "an escape this reader does not know")),
            });
        }
        return Ok(result);
    }
    if text.starts_with(['&', '*', '!', '@', '`', '%']) {
        return Err(refused(line, "an anchor, alias, tag or reserved character"));
    }
    Ok(text.to_owned())
}

/// The items of a flow collection, split at the commas outside quotes and inner collections.
fn flow_items(inner: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let (mut depth, mut start, mut quote) = (0_usize, 0, None);
    for (index, character) in inner.char_indices() {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    items.push(inner[start..index].trim());
                    start = index + 1;
                }
                _ => {}
            },
        }
    }
    items.push(inner[start..].trim());
    items.retain(|item| !item.is_empty());
    items
}

fn inline(text: &str, line: usize) -> Outcome {
    if let Some(inner) = text.strip_prefix('[') {
        let inner = inner
            .strip_suffix(']')
            .ok_or_else(|| refused(line, "a flow sequence over several lines"))?;
        return flow_items(inner)
            .into_iter()
            .map(|item| inline(item, line))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array);
    }
    if let Some(inner) = text.strip_prefix('{') {
        let inner = inner
            .strip_suffix('}')
            .ok_or_else(|| refused(line, "a flow mapping over several lines"))?;
        let mut map = Map::new();
        for item in flow_items(inner) {
            let (key, value) = key_of(item).ok_or_else(|| refused(line, "a key with no value"))?;
            map.insert(unquoted(key, line)?, inline(value, line)?);
        }
        return Ok(Value::Object(map));
    }
    unquoted(text, line).map(Value::String)
}

/// How many flow collections `text` leaves open, brackets inside quotes not counted.
fn open_brackets(text: &str) -> usize {
    let (mut depth, mut quote) = (0_usize, None);
    for character in text.chars() {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            },
        }
    }
    depth
}

/// The key and the rest of a `key: value` or `key:` line.
fn key_of(text: &str) -> Option<(&str, &str)> {
    let search = match text.chars().next()? {
        quote @ ('"' | '\'') => text[1..].find(quote)? + 2,
        '[' | '{' => return None,
        _ => 0,
    };
    let colon = text[search..]
        .match_indices(':')
        .map(|(index, _)| search + index)
        .find(|&index| text[index + 1..].is_empty() || text[index + 1..].starts_with(' '))?;
    Some((text[..colon].trim_end(), text[colon + 1..].trim()))
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<&Line<'a>> {
        self.lines.get(self.position)
    }

    /// Moves past blank lines and comments, which only a block scalar keeps.
    fn skip(&mut self) {
        while self
            .peek()
            .is_some_and(|line| line.text.is_empty() || line.text.starts_with('#'))
        {
            self.position += 1;
        }
    }

    /// The `|` or `>` scalar under a line indented by `parent`.
    fn block(&mut self, header: &str, parent: usize, line: usize) -> Outcome {
        let folded = header.starts_with('>');
        let strip = match &header[1..] {
            "" => false,
            "-" => true,
            _ => return Err(refused(line, "a block header this reader does not know")),
        };
        let mut content: Vec<String> = Vec::new();
        let mut indent = None;
        while let Some(next) = self.peek() {
            if next.text.is_empty() {
                content.push(String::new());
            } else {
                let base = *indent.get_or_insert(next.indent);
                if next.indent <= parent {
                    break;
                }
                if next.indent < base {
                    return Err(refused(next.number, "indented less than its block"));
                }
                content.push(format!("{}{}", " ".repeat(next.indent - base), next.text));
            }
            self.position += 1;
        }
        while content.last().is_some_and(String::is_empty) {
            content.pop();
        }
        let mut text = if folded {
            content
                .split(|line| line.is_empty())
                .map(|paragraph| paragraph.join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            content.join("\n")
        };
        if !strip && !text.is_empty() {
            text.push('\n');
        }
        Ok(Value::String(text))
    }

    /// The flow collection that starts with `first`, which may close on a later line.
    fn flow(&mut self, first: &str, line: usize) -> Outcome {
        let mut text = first.to_owned();
        while open_brackets(&text) > 0 {
            self.skip();
            let next = self
                .peek()
                .ok_or_else(|| refused(line, "an unterminated flow collection"))?;
            let part = without_comment(next.text);
            text.push_str(part);
            self.position += 1;
        }
        inline(&text, line)
    }

    /// The value after `key:` or `-`, whose line is indented by `parent`.
    fn value(&mut self, rest: &str, parent: usize, line: usize) -> Outcome {
        let rest = without_comment(rest);
        if rest.starts_with(['|', '>']) {
            return self.block(rest, parent, line);
        }
        if rest.starts_with(['[', '{']) {
            return self.flow(rest, line);
        }
        if !rest.is_empty() {
            let value = inline(rest, line)?;
            self.skip();
            if self.peek().is_some_and(|next| next.indent > parent) {
                return Err(refused(line, "a scalar over several lines"));
            }
            return Ok(value);
        }
        self.skip();
        match self.peek() {
            Some(next) if next.indent > parent => self.node(),
            // A sequence may sit at its key's own indentation.
            Some(next) if next.indent == parent && next.text.starts_with("- ") => {
                self.sequence(parent)
            }
            _ => Ok(Value::Null),
        }
    }

    fn sequence(&mut self, indent: usize) -> Outcome {
        let mut items = Vec::new();
        loop {
            self.skip();
            let Some(line) = self.peek() else { break };
            if line.indent != indent || !(line.text == "-" || line.text.starts_with("- ")) {
                break;
            }
            let (number, text) = (line.number, line.text);
            let rest = text[1..].trim_start();
            if key_of(rest).is_some() || rest.starts_with("- ") {
                // The item is a block that starts on this line: read it as if the dash were indentation.
                let inner = indent + (text.len() - rest.len());
                let current = &mut self.lines[self.position];
                current.indent = inner;
                current.text = rest;
                items.push(self.node()?);
            } else {
                self.position += 1;
                items.push(self.value(rest, indent, number)?);
            }
        }
        Ok(Value::Array(items))
    }

    fn mapping(&mut self, indent: usize) -> Outcome {
        let mut map = Map::new();
        loop {
            self.skip();
            let Some(line) = self.peek() else { break };
            if line.indent < indent || (line.indent == indent && line.text.starts_with("- ")) {
                break;
            }
            let (number, text) = (line.number, line.text);
            if line.indent > indent {
                return Err(refused(number, "indented more than its block"));
            }
            let (key, rest) = key_of(text).ok_or_else(|| refused(number, "not a key"))?;
            self.position += 1;
            let value = self.value(rest, indent, number)?;
            if map.insert(unquoted(key, number)?, value).is_some() {
                return Err(refused(number, "a repeated key"));
            }
        }
        Ok(Value::Object(map))
    }

    fn node(&mut self) -> Outcome {
        self.skip();
        match self.peek() {
            Some(line) if line.text.starts_with(['[', '{']) => {
                let (first, number) = (without_comment(line.text), line.number);
                self.position += 1;
                self.flow(first, number)
            }
            Some(line) if line.text == "-" || line.text.starts_with("- ") => {
                self.sequence(line.indent)
            }
            Some(line) => self.mapping(line.indent),
            None => Ok(Value::Null),
        }
    }
}

pub fn read(text: &str) -> Outcome {
    let lines = text
        .lines()
        .enumerate()
        .map(|(index, raw)| {
            let content = raw.trim_start_matches(' ');
            Line {
                number: index + 1,
                indent: raw.len() - content.len(),
                text: content.trim_end(),
            }
        })
        .collect();
    let mut reader = Reader { lines, position: 0 };
    let value = reader.node()?;
    reader.skip();
    match reader.peek() {
        Some(line) => Err(refused(line.number, "text after the document")),
        None => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_parts_a_workflow_uses_read() {
        let text = "on:\n  push:\n    branches: [main] # why\n# a comment\njobs:\n  a:\n    name: 'It''s'\n    if: ${{ github.ref == 'x' }}\n    needs:\n    - b\n    steps:\n      - uses: \"x\"\n        with: { k: v }\n      - run: |\n          one\n            two # kept\n\n          three\n      - run: >-\n          folded\n          line\n";
        assert_eq!(
            read(text).unwrap(),
            json!({
                "on": { "push": { "branches": ["main"] } },
                "jobs": { "a": {
                    "name": "It's",
                    "if": "${{ github.ref == 'x' }}",
                    "needs": ["b"],
                    "steps": [
                        { "uses": "x", "with": { "k": "v" } },
                        { "run": "one\n  two # kept\n\nthree\n" },
                        { "run": "folded line" },
                    ],
                } },
            })
        );
    }

    #[test]
    fn a_flow_sequence_may_span_lines() {
        let text = "needs:\n  [\n    a, # why\n    b,\n  ]\nwith: { x: [1,\n  2] }\nz: 1\n";
        assert_eq!(
            read(text).unwrap(),
            json!({ "needs": ["a", "b"], "with": { "x": ["1", "2"] }, "z": "1" })
        );
    }

    #[test]
    fn what_it_does_not_know_is_refused() {
        for text in [
            "a: &x 1\n",
            "a: *x\n",
            "a: !t 1\n",
            "a: one\n  two\n",
            "a: 1\na: 2\n",
            "a: |+\n  x\n",
        ] {
            assert!(read(text).is_err(), "{text}");
        }
    }
}
