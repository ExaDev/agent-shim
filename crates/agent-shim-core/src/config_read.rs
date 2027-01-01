//! Reading the exact text of a configuration file as `JSON.parse` reads it, keeping the order its members were written in, which a map cannot.

use serde_json::{Map, Value};

use crate::numbers::json_number;
use crate::sanitise::is_js_space;

/// What the text of a file holds.
#[derive(Debug, PartialEq)]
pub enum ConfigRead {
    /// Nothing: the text is blank, or its value is `null`.
    Absent,
    /// The text is not JSON.
    NotJson,
    /// The value, and the order the members of its `entries` object, and of the `entries` object of each of its `rules`, were written in as JavaScript enumerates them.
    Value {
        value: Value,
        entry_order: Vec<String>,
        rule_entry_orders: Vec<Vec<String>>,
    },
}

/// A JSON value with its objects as the member lists JavaScript would hold: a repeated name keeps the place of its first appearance and the value of its last.
pub(crate) enum Ordered {
    Plain(Value),
    /// A number, which may be past the range of a double, where JavaScript has infinity and JSON text writes null.
    Number(f64),
    Array(Vec<Ordered>),
    Object(Vec<(String, Ordered)>),
}

struct Parser<'a> {
    source: &'a str,
    text: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while matches!(self.text.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.text.get(self.at) == Some(&byte)).then(|| self.at += 1)
    }

    fn literal(&mut self, word: &str, value: Value) -> Option<Ordered> {
        self.text[self.at..].starts_with(word.as_bytes()).then(|| {
            self.at += word.len();
            Ordered::Plain(value)
        })
    }

    fn value(&mut self, depth: usize) -> Option<Ordered> {
        if depth > 5000 {
            return None;
        }
        self.skip_space();
        match *self.text.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut members: Vec<(String, Ordered)> = Vec::new();
                self.skip_space();
                if self.eat(b'}').is_some() {
                    return Some(Ordered::Object(members));
                }
                loop {
                    self.skip_space();
                    let name = self.string()?;
                    self.skip_space();
                    self.eat(b':')?;
                    let member = self.value(depth + 1)?;
                    match members.iter_mut().find(|(known, _)| *known == name) {
                        Some(slot) => slot.1 = member,
                        None => members.push((name, member)),
                    }
                    self.skip_space();
                    if self.eat(b',').is_some() {
                        continue;
                    }
                    self.eat(b'}')?;
                    return Some(Ordered::Object(members));
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.skip_space();
                if self.eat(b']').is_some() {
                    return Some(Ordered::Array(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.skip_space();
                    if self.eat(b',').is_some() {
                        continue;
                    }
                    self.eat(b']')?;
                    return Some(Ordered::Array(items));
                }
            }
            b'"' => Some(Ordered::Plain(Value::String(self.string()?))),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Null),
            _ => self.number(),
        }
    }

    fn digits(&mut self) -> Option<usize> {
        let start = self.at;
        while self.text.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        (self.at > start).then_some(self.at - start)
    }

    fn number(&mut self) -> Option<Ordered> {
        let start = self.at;
        self.eat(b'-');
        if self.eat(b'0').is_none() {
            let first = *self.text.get(self.at)?;
            if !(b'1'..=b'9').contains(&first) {
                return None;
            }
            self.digits()?;
        }
        if self.eat(b'.').is_some() {
            self.digits()?;
        }
        if matches!(self.text.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.text.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        let figure: f64 = std::str::from_utf8(&self.text[start..self.at])
            .ok()?
            .parse()
            .ok()?;
        Some(Ordered::Number(figure))
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        self.at += 4;
        digits.iter().try_fold(0_u32, |value, byte| {
            Some(value * 16 + char::from(*byte).to_digit(16)?)
        })
    }

    /// A string literal. An escape naming half of a surrogate pair with no other half is refused, since a Rust string cannot hold one.
    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        loop {
            let byte = *self.text.get(self.at)?;
            match byte {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.at += 1;
                    let escape = *self.text.get(self.at)?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&first) {
                                self.eat(b'\\')?;
                                self.eat(b'u')?;
                                let second = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&second) {
                                    return None;
                                }
                                0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                            } else {
                                first
                            };
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                0..=0x1f => return None,
                _ => {
                    let character = self.source[self.at..].chars().next()?;
                    out.push(character);
                    self.at += character.len_utf8();
                }
            }
        }
    }
}

/// A name as an array index: a whole number without a leading zero below 2^32 - 1, which JavaScript lists before every other name, in ascending order.
pub(crate) fn array_index(name: &str) -> Option<u64> {
    let index: u64 = if name == "0"
        || (!name.starts_with('0')
            && !name.is_empty()
            && name.bytes().all(|byte| byte.is_ascii_digit()))
    {
        name.parse().ok()?
    } else {
        return None;
    };
    (index < 4_294_967_295).then_some(index)
}

/// The names of an object in the order `Object.keys` lists them.
pub(crate) fn enumerated(members: &[(String, Ordered)]) -> Vec<String> {
    let mut indexed: Vec<(u64, &String)> = members
        .iter()
        .filter_map(|(name, _)| array_index(name).map(|index| (index, name)))
        .collect();
    indexed.sort_by_key(|(index, _)| *index);
    indexed
        .into_iter()
        .map(|(_, name)| name.clone())
        .chain(
            members
                .iter()
                .filter(|(name, _)| array_index(name).is_none())
                .map(|(name, _)| name.clone()),
        )
        .collect()
}

fn plain(value: &Ordered) -> Value {
    match value {
        Ordered::Plain(plain) => plain.clone(),
        Ordered::Number(figure) => json_number(*figure),
        Ordered::Array(items) => Value::Array(items.iter().map(plain).collect()),
        Ordered::Object(members) => Value::Object(
            members
                .iter()
                .map(|(name, member)| (name.clone(), plain(member)))
                .collect::<Map<_, _>>(),
        ),
    }
}

fn entries_order(value: &Ordered) -> Vec<String> {
    let Ordered::Object(members) = value else {
        return Vec::new();
    };
    match members.iter().find(|(name, _)| name == "entries") {
        Some((_, Ordered::Object(entries))) => enumerated(entries),
        _ => Vec::new(),
    }
}

/// The text of a file as ordered JSON, or nothing when it is not exactly JSON as `JSON.parse` reads it.
pub(crate) fn parse_ordered(contents: &str) -> Option<Ordered> {
    let mut parser = Parser {
        source: contents,
        text: contents.as_bytes(),
        at: 0,
    };
    let parsed = parser.value(0)?;
    parser.skip_space();
    (parser.at == contents.len()).then_some(parsed)
}

/// What the text of a JSON file holds.
pub struct JsonText {
    pub value: Value,
    /// The key order of the top-level `entries` object.
    pub entry_order: Vec<String>,
    /// The key order of each rule's `entries` object.
    pub rule_entry_orders: Vec<Vec<String>>,
}

/// Reads the text of a file of the store, or nothing when it is not exactly JSON as `JSON.parse` reads it. Blank text is not JSON, and `null` is a value like any other.
#[must_use]
pub fn read_json_text(contents: &str) -> Option<JsonText> {
    parse_ordered(contents).map(|parsed| json_text_of(&parsed))
}

fn json_text_of(parsed: &Ordered) -> JsonText {
    let rule_entry_orders = match parsed {
        Ordered::Object(members) => match members.iter().find(|(name, _)| name == "rules") {
            Some((_, Ordered::Array(rules))) => rules.iter().map(entries_order).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    JsonText {
        value: plain(parsed),
        entry_order: entries_order(parsed),
        rule_entry_orders,
    }
}

/// Reads the text of a configuration file a launch cascades over. Blank text, or text whose value is `null`, holds nothing; text that is not exactly JSON as `JSON.parse` reads it is refused, a byte order mark and comments and trailing commas included.
pub fn read_config_text(contents: &str) -> ConfigRead {
    if contents.trim_matches(is_js_space).is_empty() {
        return ConfigRead::Absent;
    }
    match parse_ordered(contents) {
        None => ConfigRead::NotJson,
        Some(Ordered::Plain(Value::Null)) => ConfigRead::Absent,
        Some(parsed) => {
            let JsonText {
                value,
                entry_order,
                rule_entry_orders,
            } = json_text_of(&parsed);
            ConfigRead::Value {
                value,
                entry_order,
                rule_entry_orders,
            }
        }
    }
}
