//! Strict JSON reading.
//!
//! Every document that crosses a trust or process boundary in Dolly (frames,
//! package manifests, instance templates, deployment files, stored records) is
//! read by [`parse`]. General-purpose parsers silently accept inputs that two
//! implementations may interpret differently, so this one rejects them:
//!
//! * a repeated key anywhere in an object, compared after escape decoding;
//! * an unpaired surrogate escape or invalid UTF-8;
//! * an integer literal outside ±(2^53 − 1), the range every JSON
//!   implementation can hold exactly;
//! * a number that is not finite as a 64-bit float;
//! * nesting deeper than the caller's limit.
//!
//! Duplicate keys are detected while reading, before a map is built.
//!
//! [`canonical`] is the single encoding used for size limits and equality:
//! compact, keys in code point order, no unnecessary escapes.

use serde_json::{Map, Number, Value};
use std::fmt;

/// Largest integer that JSON implementations based on 64-bit floats hold exactly.
pub const MAX_INTEGER: i64 = (1 << 53) - 1;

/// Nesting limit for one frame and for stored records: at most this many
/// arrays and objects inside each other, counting the outermost one.
pub const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    /// Byte offset at which the problem was noticed.
    pub offset: usize,
    pub reason: &'static str,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON at byte {}: {}", self.offset, self.reason)
    }
}

impl std::error::Error for JsonError {}

/// Reads exactly one JSON value with the standard nesting limit.
pub fn parse(input: &[u8]) -> Result<Value, JsonError> {
    parse_with_depth(input, MAX_DEPTH)
}

/// Reads exactly one JSON value. `depth` bounds nested arrays and objects.
pub fn parse_with_depth(input: &[u8], depth: usize) -> Result<Value, JsonError> {
    let text = std::str::from_utf8(input)
        .map_err(|e| JsonError { offset: e.valid_up_to(), reason: "invalid UTF-8" })?;
    let mut reader = Reader { text, bytes: text.as_bytes(), at: 0 };
    reader.space();
    let value = reader.value(depth)?;
    reader.space();
    if reader.at != input.len() {
        return Err(reader.fail("trailing characters"));
    }
    Ok(value)
}

/// Compact encoding with sorted keys. Equal values have equal encodings.
pub fn canonical(value: &Value) -> String {
    // serde_json's default map is ordered by key bytes, which for UTF-8 is
    // code point order. `canonical_is_sorted` guards against the
    // `preserve_order` feature being switched on by another crate.
    serde_json::to_string(value).expect("a JSON value always serializes")
}

/// Number of nested arrays and objects in `value`; a scalar has depth 0.
pub fn depth(value: &Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(value, 1)];
    while let Some((v, level)) = stack.pop() {
        match v {
            Value::Array(a) => {
                deepest = deepest.max(level);
                stack.extend(a.iter().map(|x| (x, level + 1)));
            }
            Value::Object(o) => {
                deepest = deepest.max(level);
                stack.extend(o.values().map(|x| (x, level + 1)));
            }
            _ => {}
        }
    }
    deepest
}

struct Reader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn fail(&self, reason: &'static str) -> JsonError {
        JsonError { offset: self.at, reason }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8, reason: &'static str) -> Result<(), JsonError> {
        if self.peek() != Some(byte) {
            return Err(self.fail(reason));
        }
        self.at += 1;
        Ok(())
    }

    fn word(&mut self, word: &str, value: Value) -> Result<Value, JsonError> {
        if !self.bytes[self.at..].starts_with(word.as_bytes()) {
            return Err(self.fail("unknown literal"));
        }
        self.at += word.len();
        Ok(value)
    }

    fn value(&mut self, depth: usize) -> Result<Value, JsonError> {
        match self.peek() {
            None => Err(self.fail("unexpected end")),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Value::String),
            Some(b't') => self.word("true", Value::Bool(true)),
            Some(b'f') => self.word("false", Value::Bool(false)),
            Some(b'n') => self.word("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.fail("unexpected character")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth == 0 {
            return Err(self.fail("nesting too deep"));
        }
        self.at += 1;
        let mut map = Map::new();
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(self.fail("expected a string key"));
            }
            let start = self.at;
            let key = self.string()?;
            if map.contains_key(&key) {
                return Err(JsonError { offset: start, reason: "duplicate key" });
            }
            self.space();
            self.eat(b':', "expected ':'")?;
            self.space();
            let value = self.value(depth - 1)?;
            map.insert(key, value);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.fail("expected ',' or '}'")),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth == 0 {
            return Err(self.fail("nesting too deep"));
        }
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.space();
            items.push(self.value(depth - 1)?);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.fail("expected ',' or ']'")),
            }
        }
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while !matches!(self.peek(), None | Some(b'"' | b'\\' | 0..=0x1f)) {
                self.at += 1;
            }
            // The stop bytes are ASCII, so both ends are character boundaries.
            out.push_str(&self.text[start..self.at]);
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    out.push(self.escape()?);
                }
                Some(_) => return Err(self.fail("control character in string")),
                None => return Err(self.fail("unterminated string")),
            }
        }
    }

    fn escape(&mut self) -> Result<char, JsonError> {
        let kind = self.peek().ok_or_else(|| self.fail("unterminated string"))?;
        self.at += 1;
        Ok(match kind {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let high = self.hex4()?;
                let code = match high {
                    0xd800..=0xdbff => {
                        if self.bytes.get(self.at..self.at + 2) != Some(br"\u") {
                            return Err(self.fail("unpaired surrogate"));
                        }
                        self.at += 2;
                        let low = self.hex4()?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return Err(self.fail("unpaired surrogate"));
                        }
                        0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                    }
                    _ => high,
                };
                char::from_u32(code).ok_or_else(|| self.fail("unpaired surrogate"))?
            }
            _ => return Err(self.fail("unknown escape")),
        })
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let digits =
            self.bytes.get(self.at..self.at + 4).ok_or_else(|| self.fail("short \\u escape"))?;
        let mut code = 0;
        for &d in digits {
            let digit = (d as char).to_digit(16).ok_or_else(|| self.fail("bad \\u escape"))?;
            code = code * 16 + digit;
        }
        self.at += 4;
        Ok(code)
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Result<Value, JsonError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let first = self.peek();
        let count = self.digits();
        if count == 0 || (first == Some(b'0') && count > 1) {
            return Err(self.fail("malformed number"));
        }
        let mut integer = true;
        if self.peek() == Some(b'.') {
            integer = false;
            self.at += 1;
            if self.digits() == 0 {
                return Err(self.fail("malformed number"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            integer = false;
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                return Err(self.fail("malformed number"));
            }
        }
        let text = &self.text[start..self.at];
        let out_of_range = JsonError { offset: start, reason: "number out of range" };
        if integer {
            return match text.parse::<i64>() {
                Ok(n) if (-MAX_INTEGER..=MAX_INTEGER).contains(&n) => Ok(Value::Number(n.into())),
                _ => Err(out_of_range),
            };
        }
        let parsed: f64 = text.parse().map_err(|_| out_of_range.clone())?;
        Number::from_f64(parsed).map(Value::Number).ok_or(out_of_range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reason(input: &str) -> &'static str {
        parse(input.as_bytes()).unwrap_err().reason
    }

    #[test]
    fn accepts_ordinary_documents() {
        let v =
            parse(br#" {"a":[1,-2,3.5e1,true,null],"b":{"c":"x\u00e9\ud83d\ude00\n"}} "#).unwrap();
        assert_eq!(v, json!({"a":[1,-2,35.0,true,null],"b":{"c":"xé😀\n"}}));
    }

    #[test]
    fn rejects_duplicate_keys_after_decoding() {
        assert_eq!(reason(r#"{"a":1,"a":2}"#), "duplicate key");
        assert_eq!(reason(r#"{"a":{"x":1,"\u0078":2}}"#), "duplicate key");
        assert!(parse(br#"{"a":{"x":1},"b":{"x":1}}"#).is_ok());
    }

    #[test]
    fn integer_literals_are_exact_and_floats_finite() {
        assert_eq!(parse(b"9007199254740991").unwrap(), json!(MAX_INTEGER));
        for bad in ["9007199254740992", "-9007199254740992", "18446744073709551616", "1e999"] {
            assert_eq!(reason(bad), "number out of range", "{bad}");
        }
        // Same magnitude written as a float is a float, not an integer.
        assert!(parse(b"9007199254740992.0").unwrap().is_f64());
        assert_eq!(canonical(&parse(b"-0").unwrap()), "0");
        for bad in ["01", "1.", ".5", "-", "1e", "+1", "NaN", "Infinity", "0x1"] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_broken_text() {
        for bad in [r#""\ud800""#, r#""\ud800\u0041""#, r#""\udc00""#] {
            assert_eq!(reason(bad), "unpaired surrogate", "{bad}");
        }
        assert_eq!(parse(b"\"\xff\"").unwrap_err().reason, "invalid UTF-8");
        assert_eq!(reason("\u{feff}{}"), "unexpected character");
        for bad in
            ["", "{}{}", "{,}", "[1,]", "{\"a\"}", "\"a", "\"\t\"", "\"\\x\"", "\"\\u12\"", "tru"]
        {
            assert!(parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn nesting_limit_counts_every_container() {
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        let ok = parse(nested(32).as_bytes()).unwrap();
        assert_eq!(depth(&ok), 32);
        assert_eq!(reason(&nested(33)), "nesting too deep");
        assert_eq!(reason(&nested(200_000)), "nesting too deep");
    }

    #[test]
    fn canonical_is_sorted() {
        let v = parse(r#"{"b":1,"a":"é","Z":[ 1 , 2 ]}"#.as_bytes()).unwrap();
        assert_eq!(canonical(&v), r#"{"Z":[1,2],"a":"é","b":1}"#);
    }
}
