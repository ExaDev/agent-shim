//! Reading text as `JSON.parse` does, so that what it accepts is accepted here and a message the TypeScript passes on from the runtime reads the same. The order of the checks and the wording follow V8's `json-parser.cc`, which counts positions in UTF-16 code units.

use serde_json::Value;

/// Code units shown on each side of an unexpected token in a long text.
const CONTEXT: usize = 10;
/// The shortest text that is quoted in part instead of whole.
const SHORTEST_ABRIDGED: usize = CONTEXT * 2 + 1;
/// Texts `JSON.parse` quotes without naming a token, as the usual result of stringifying something that is not JSON.
const SPECIAL: [&str; 4] = ["[object Object]", "undefined", "Infinity", "NaN"];

/// The value `JSON.parse` reads from `text`, with half of a surrogate pair that has no other half, which a Rust string cannot hold, read as the replacement character that writing it out would give.
///
/// # Errors
///
/// Returns the message of the `SyntaxError` `JSON.parse` throws, or the parser's own for a number or a depth past what it can hold.
pub fn parse_as_javascript(text: &str) -> Result<Value, String> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let mut scan = Scan {
        units: &units,
        at: 0,
        unpaired: Vec::new(),
    };
    scan.document()?;
    for digits in scan.unpaired {
        for (unit, replacement) in units.iter_mut().skip(digits).zip("fffd".encode_utf16()) {
            *unit = replacement;
        }
    }
    serde_json::from_str(&String::from_utf16_lossy(&units)).map_err(|error| error.to_string())
}

/// The container a value is being read inside.
#[derive(Clone, Copy)]
enum Within {
    Object,
    Array,
}

struct Scan<'a> {
    units: &'a [u16],
    at: usize,
    /// Where the four digits of each `\u` escape naming an unpaired surrogate start.
    unpaired: Vec<usize>,
}

impl Scan<'_> {
    fn peek(&self) -> Option<u8> {
        self.units
            .get(self.at)
            .map(|&unit| u8::try_from(unit).unwrap_or(u8::MAX))
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    /// Consumes `wanted` after any space, when it is next.
    fn take(&mut self, wanted: u8) -> bool {
        self.skip_space();
        let found = self.peek() == Some(wanted);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect(&mut self, wanted: u8, otherwise: &str) -> Result<(), String> {
        if self.take(wanted) {
            Ok(())
        } else {
            Err(self.located(otherwise))
        }
    }

    /// `what` followed by where the scan stands, as V8 words a fault it can name.
    fn located(&self, what: &str) -> String {
        let before = self.units.get(..self.at).unwrap_or(self.units);
        let mut line = 1;
        let mut line_start = 0;
        let mut index = 0;
        while let Some(&unit) = before.get(index) {
            // A carriage return and the line feed after it end one line between them.
            if unit == u16::from(b'\r') && before.get(index + 1) == Some(&u16::from(b'\n')) {
                index += 1;
            }
            if matches!(before.get(index), Some(&end) if end == u16::from(b'\r') || end == u16::from(b'\n'))
            {
                line += 1;
                line_start = index + 1;
            }
            index += 1;
        }
        format!(
            "{what} at position {} (line {line} column {})",
            self.at,
            index - line_start + 1
        )
    }

    /// The message for a character that cannot stand where it is.
    fn unexpected(&self) -> String {
        match self.peek() {
            None => "Unexpected end of JSON input".to_owned(),
            Some(b'"') => self.located("Unexpected string in JSON"),
            Some(b'-' | b'0'..=b'9') => self.located("Unexpected number in JSON"),
            Some(_) => self.unexpected_token(),
        }
    }

    fn unexpected_token(&self) -> String {
        let shown = |from: usize, to: usize| {
            String::from_utf16_lossy(self.units.get(from..to).unwrap_or_default())
        };
        let length = self.units.len();
        let whole = shown(0, length);
        if SPECIAL.contains(&whole.as_str()) {
            return format!("\"{whole}\" is not valid JSON");
        }
        let token = shown(self.at, self.at + 1);
        let quoted = if length < SHORTEST_ABRIDGED {
            format!("\"{whole}\"")
        } else if self.at < CONTEXT {
            format!("\"{}\"...", shown(0, self.at + CONTEXT))
        } else if self.at < length - CONTEXT {
            format!("...\"{}\"...", shown(self.at - CONTEXT, self.at + CONTEXT))
        } else {
            format!("...\"{}\"", shown(self.at - CONTEXT, length))
        };
        format!("Unexpected token '{token}', {quoted} is not valid JSON")
    }

    fn document(&mut self) -> Result<(), String> {
        // Held on the heap, so text nested however deeply cannot exhaust the stack.
        let mut within = Vec::new();
        loop {
            if self.value(&mut within)? {
                continue;
            }
            // A value is complete: read on until a container wants another, or closes them all.
            loop {
                match within.last() {
                    None => {
                        self.skip_space();
                        return if self.at == self.units.len() {
                            Ok(())
                        } else {
                            Err(self.located("Unexpected non-whitespace character after JSON"))
                        };
                    }
                    Some(Within::Object) => {
                        if self.take(b',') {
                            self.name("Expected double-quoted property name in JSON")?;
                            break;
                        }
                        self.expect(b'}', "Expected ',' or '}' after property value in JSON")?;
                    }
                    Some(Within::Array) => {
                        if self.take(b',') {
                            break;
                        }
                        self.expect(b']', "Expected ',' or ']' after array element in JSON")?;
                    }
                }
                within.pop();
            }
        }
    }

    /// Reads one value, or opens a container and returns true when its first value is still to be read.
    fn value(&mut self, within: &mut Vec<Within>) -> Result<bool, String> {
        self.skip_space();
        match self.peek() {
            Some(b'"') => self.string()?,
            Some(b'-' | b'0'..=b'9') => self.number()?,
            Some(b't') => self.literal(b"true")?,
            Some(b'f') => self.literal(b"false")?,
            Some(b'n') => self.literal(b"null")?,
            Some(b'{') => {
                self.at += 1;
                if !self.take(b'}') {
                    self.name("Expected property name or '}' in JSON")?;
                    within.push(Within::Object);
                    return Ok(true);
                }
            }
            Some(b'[') => {
                self.at += 1;
                if !self.take(b']') {
                    within.push(Within::Array);
                    return Ok(true);
                }
            }
            _ => return Err(self.unexpected()),
        }
        Ok(false)
    }

    /// A member's name and the colon after it.
    fn name(&mut self, otherwise: &str) -> Result<(), String> {
        self.skip_space();
        if self.peek() != Some(b'"') {
            return Err(self.located(otherwise));
        }
        self.string()?;
        self.expect(b':', "Expected ':' after property name in JSON")
    }

    /// A string, from its opening quote to past its closing one.
    fn string(&mut self) -> Result<(), String> {
        self.at += 1;
        // A leading surrogate waits for the escape directly after it.
        let mut leading = None;
        loop {
            let escaped = match self.units.get(self.at).copied() {
                None => return Err(self.located("Unterminated string in JSON")),
                Some(unit) if unit == u16::from(b'"') => {
                    self.at += 1;
                    self.unpaired.extend(leading);
                    return Ok(());
                }
                Some(unit) if unit == u16::from(b'\\') => self.escape()?,
                Some(unit) if unit < 0x20 => {
                    return Err(self.located("Bad control character in string literal in JSON"));
                }
                Some(_) => {
                    self.at += 1;
                    None
                }
            };
            match escaped {
                Some((digits, 0xd800..=0xdbff)) => self.unpaired.extend(leading.replace(digits)),
                Some((digits, 0xdc00..=0xdfff)) => {
                    if leading.take().is_none() {
                        self.unpaired.push(digits);
                    }
                }
                _ => self.unpaired.extend(leading.take()),
            }
        }
    }

    /// An escape, from its backslash to past its end: for a `\u` escape, where its digits start and the code unit they name.
    fn escape(&mut self) -> Result<Option<(usize, u16)>, String> {
        self.at += 1;
        match self.peek() {
            Some(b'"' | b'/' | b'\\' | b'b' | b't' | b'n' | b'f' | b'r') => {
                self.at += 1;
                Ok(None)
            }
            Some(b'u') => {
                let digits = self.at + 1;
                let mut named = 0_u16;
                for _ in 0..4 {
                    self.at += 1;
                    let digit = self
                        .peek()
                        .and_then(|digit| char::from(digit).to_digit(16))
                        .and_then(|digit| u16::try_from(digit).ok());
                    let Some(digit) = digit else {
                        return Err(self.located("Bad Unicode escape in JSON"));
                    };
                    named = named * 16 + digit;
                }
                self.at += 1;
                Ok(Some((digits, named)))
            }
            // A character past Latin-1 has no escape class, so V8 calls it an unexpected token.
            _ if self.units.get(self.at).is_none_or(|&next| next > 0xff) => Err(self.unexpected()),
            _ => Err(self.located("Bad escaped character in JSON")),
        }
    }

    fn digits(&mut self) -> bool {
        let start = self.at;
        while self.peek().is_some_and(|unit| unit.is_ascii_digit()) {
            self.at += 1;
        }
        self.at > start
    }

    fn number(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        if self.peek() == Some(b'0') {
            self.at += 1;
            if self.peek().is_some_and(|unit| unit.is_ascii_digit()) {
                return Err(self.unexpected());
            }
        } else if !self.digits() {
            return Err(self.located("No number after minus sign in JSON"));
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !self.digits() {
                return Err(self.located("Unterminated fractional number in JSON"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.digits() {
                return Err(self.located("Exponent part is missing a number in JSON"));
            }
        }
        Ok(())
    }

    fn literal(&mut self, word: &[u8]) -> Result<(), String> {
        for &wanted in word {
            if self.peek() != Some(wanted) {
                return Err(self.unexpected());
            }
            self.at += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::parse_as_javascript;

    /// Each row is a text and what Node's `JSON.parse` threw for it, or null where it parsed.
    const CASES: &str = include_str!("../tests/fixtures/json_parse_faults.json");

    #[test]
    fn says_what_node_says() {
        let rows: Vec<(String, Option<String>)> =
            serde_json::from_str(CASES).expect("the table parses");
        assert!(!rows.is_empty());
        for (text, fault) in rows {
            assert_eq!(parse_as_javascript(&text).err(), fault, "{text:?}");
        }
    }

    #[test]
    fn reads_a_surrogate_without_its_pair_as_the_replacement_character() {
        let text = r#"["\ud800", "\udc00x", "\ud83d\ude00", "\ud800\ud83d\ude00", "a\ud800"]"#;
        assert_eq!(
            parse_as_javascript(text),
            Ok::<Value, String>(json!([
                "\u{fffd}",
                "\u{fffd}x",
                "\u{1f600}",
                "\u{fffd}\u{1f600}",
                "a\u{fffd}"
            ]))
        );
    }

    #[test]
    fn scans_text_nested_past_any_stack() {
        let depth = 1_000_000;
        assert_eq!(
            parse_as_javascript(&"[".repeat(depth)),
            Err("Unexpected end of JSON input".to_owned())
        );
    }
}
