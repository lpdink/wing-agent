//! Fault-tolerant partial JSON parser for LLM streaming tool args.
//!
//! Parses potentially incomplete JSON (unterminated strings, unclosed
//! brackets, invalid escapes, raw control characters) in a single O(n)
//! pass, returning the best-effort result. Used by the TUI to render
//! tool call cards while the model is still generating arguments —
//! the backend forwards raw args fragments and never parses them.

use memchr::memchr2;
use serde_json::Value;

// ── Parser ─────────────────────────────────────────────────────

/// Maximum nesting depth to prevent stack overflow on adversarial input.
const MAX_DEPTH: usize = 128;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.bytes.get(self.pos).copied();
        if b.is_some() {
            self.pos += 1;
        }
        b
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Parse any JSON value. Returns None only if input is exhausted
    /// before any meaningful token starts.
    fn parse_value(&mut self) -> Option<Value> {
        self.skip_whitespace();
        match self.peek()? {
            b'"' => Some(Value::String(self.parse_string())),
            b'{' => Some(self.parse_object()),
            b'[' => Some(self.parse_array()),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'n' => self.parse_literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => Some(self.parse_number()),
            _ => None,
        }
    }

    /// Parse a JSON string. Handles:
    /// - standard escapes (\", \\, \/, \b, \f, \n, \r, \t, \uXXXX)
    /// - invalid escapes (kept as literal backslash + char)
    /// - raw control characters (kept as-is in the Rust String)
    /// - unterminated strings at EOF (returns what we have)
    fn parse_string(&mut self) -> String {
        // Eight bytes kept dense-escape prefixes near baseline in the Write measurements.
        const NEAR_SCAN_BYTES: usize = 8;

        self.pos += 1; // skip opening '"'
        let mut out: Vec<u8> = Vec::new();

        loop {
            let rest = &self.bytes[self.pos..];
            let (near, far) = rest.split_at(rest.len().min(NEAR_SCAN_BYTES));
            let delimiter = near
                .iter()
                .position(|&b| matches!(b, b'"' | b'\\'))
                .or_else(|| memchr2(b'"', b'\\', far).map(|offset| near.len() + offset));
            let Some(offset) = delimiter else {
                out.extend_from_slice(rest);
                self.pos = self.bytes.len();
                break;
            };
            out.extend_from_slice(&rest[..offset]);
            self.pos += offset + 1;
            if rest[offset] == b'"' {
                break;
            }

            let Some(esc) = self.advance() else {
                break; // trailing backslash at EOF
            };
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    if let Some(cp) = self.try_parse_hex4() {
                        // Handle UTF-16 surrogate pairs (e.g. \uD83D\uDE00 → 😀)
                        let codepoint = if (0xD800..=0xDBFF).contains(&cp) {
                            // High surrogate — try to read \uDC00-\uDFFF
                            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                self.pos += 2;
                                if let Some(low) = self.try_parse_hex4() {
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00)
                                    } else {
                                        // Not a low surrogate — emit replacement for both
                                        out.extend_from_slice("\u{FFFD}".as_bytes());
                                        low
                                    }
                                } else {
                                    break; // EOF mid low surrogate
                                }
                            } else {
                                cp // lone high surrogate
                            }
                        } else {
                            cp
                        };
                        let mut buf = [0u8; 4];
                        let s = char::from_u32(codepoint)
                            .unwrap_or('\u{FFFD}')
                            .encode_utf8(&mut buf);
                        out.extend_from_slice(s.as_bytes());
                    } else {
                        // Incomplete \uXXXX at EOF — stop
                        break;
                    }
                }
                _ => {
                    // Invalid escape: keep backslash + char
                    out.push(b'\\');
                    out.push(esc);
                }
            }
        }

        String::from_utf8(out)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }

    /// Try to parse exactly 4 hex digits after \u. Returns None if
    /// fewer than 4 digits remain (EOF mid-escape).
    fn try_parse_hex4(&mut self) -> Option<u32> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let hex = &self.bytes[self.pos..self.pos + 4];
        let mut val: u32 = 0;
        for &b in hex {
            let d = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            val = val * 16 + d as u32;
        }
        self.pos += 4;
        Some(val)
    }

    fn parse_object(&mut self) -> Value {
        self.pos += 1; // skip '{'
        self.depth += 1;
        let mut map = serde_json::Map::new();
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Value::Object(map);
        }

        loop {
            self.skip_whitespace();
            match self.peek() {
                None => break, // EOF → return partial
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                Some(b',') => {
                    self.pos += 1;
                    continue;
                }
                Some(b'"') => {}
                _ => break, // malformed → return partial
            }

            let key = self.parse_string();
            self.skip_whitespace();

            // Expect ':'
            match self.peek() {
                Some(b':') => {
                    self.pos += 1;
                }
                _ => {
                    // EOF or malformed after key — insert with null
                    map.insert(key, Value::Null);
                    break;
                }
            }

            // Parse value
            self.skip_whitespace();
            match self.parse_value() {
                Some(val) => {
                    map.insert(key, val);
                }
                None => {
                    map.insert(key, Value::Null);
                    break;
                }
            }
        }

        self.depth -= 1;
        Value::Object(map)
    }

    fn parse_array(&mut self) -> Value {
        self.pos += 1; // skip '['
        self.depth += 1;
        let mut arr: Vec<Value> = Vec::new();
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Value::Array(arr);
        }

        loop {
            self.skip_whitespace();
            match self.peek() {
                None => break, // EOF → return partial
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                Some(b',') => {
                    self.pos += 1;
                    continue;
                }
                _ => {}
            }

            match self.parse_value() {
                Some(val) => arr.push(val),
                None => break,
            }
        }

        self.depth -= 1;
        Value::Array(arr)
    }

    fn parse_number(&mut self) -> Value {
        let start = self.pos;
        // Consume: optional '-', digits, optional '.', digits, optional e/E +/- digits
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let slice = &self.bytes[start..self.pos];
        let s = std::str::from_utf8(slice).unwrap_or("0");
        // Try integer first, then float
        if let Ok(i) = s.parse::<i64>() {
            Value::Number(i.into())
        } else if let Ok(f) = s.parse::<f64>() {
            serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    }

    fn parse_literal(&mut self, expected: &[u8], val: Value) -> Option<Value> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Some(val)
        } else {
            // Partial literal at EOF (e.g. "tru") — accept it
            let remaining = &self.bytes[self.pos..];
            if expected.starts_with(remaining) {
                self.pos = self.bytes.len();
                Some(val)
            } else {
                None
            }
        }
    }
}

// ── Public API ─────────────────────────────────────────────────

/// Parse potentially incomplete JSON, returning the best-effort value.
/// Never panics. Returns an empty object on total failure.
pub fn parse_streaming_json(input: &str) -> Value {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Value::Object(serde_json::Map::new());
    }

    // A complete object must end with '}'. Other top-level values still go through serde first.
    if (!trimmed.starts_with('{') || trimmed.ends_with('}'))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        return val;
    }

    let mut parser = Parser::new(trimmed);
    parser
        .parse_value()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Value {
        parse_streaming_json(raw)
    }

    fn get_str<'a>(v: &'a Value, key: &str) -> &'a str {
        v.get(key).and_then(|v| v.as_str()).unwrap_or("")
    }

    #[test]
    fn complete_json() {
        let v = parse(r#"{"command": "ls -la"}"#);
        assert_eq!(get_str(&v, "command"), "ls -la");
    }

    #[test]
    fn empty_and_whitespace() {
        assert_eq!(parse(""), Value::Object(serde_json::Map::new()));
        assert_eq!(parse("   "), Value::Object(serde_json::Map::new()));
    }

    #[test]
    fn unsigned_integer_is_exact_after_object_closes() {
        assert_eq!(
            parse(r#"  {"n":18446744073709551615  "#),
            serde_json::json!({"n": u64::MAX as f64}),
        );
        assert_eq!(
            parse(r#"  {"n":18446744073709551615}  "#),
            serde_json::json!({"n": u64::MAX}),
        );
    }

    #[test]
    fn non_object_top_level_values() {
        let cases = [
            ("[18446744073709551615]", serde_json::json!([u64::MAX])),
            ("18446744073709551615", serde_json::json!(u64::MAX)),
            (r#""{text""#, serde_json::json!("{text")),
            ("true", Value::Bool(true)),
            ("null", Value::Null),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn unterminated_string_value() {
        let v = parse(r#"{"command": "ls -la"#);
        assert_eq!(get_str(&v, "command"), "ls -la");
    }

    #[test]
    fn unterminated_key() {
        let v = parse(r#"{"comm"#);
        assert_eq!(get_str(&v, "comm"), "");
    }

    #[test]
    fn missing_closing_brace() {
        let v = parse(r#"{"path": "/tmp/test.py""#);
        assert_eq!(get_str(&v, "path"), "/tmp/test.py");
    }

    #[test]
    fn trailing_comma() {
        let v = parse(r#"{"a": "1","#);
        assert_eq!(get_str(&v, "a"), "1");
    }

    #[test]
    fn nested_incomplete() {
        let v = parse(r#"{"outer": {"inner": "val"#);
        let outer = v.get("outer").unwrap();
        assert_eq!(get_str(outer, "inner"), "val");
    }

    #[test]
    fn partial_object_ending_in_brace() {
        assert_eq!(
            parse(r#"{"outer": {"inner": "val"}"#),
            serde_json::json!({"outer": {"inner": "val"}}),
        );
        assert_eq!(
            parse(r#"{"content": "ends with }"#),
            serde_json::json!({"content": "ends with }"}),
        );
    }

    #[test]
    fn escaped_json_content_prefixes() {
        let parts = [
            ("{", "{"),
            (r#"\""#, "\""),
            ("a", "a"),
            (r#"\""#, "\""),
            (":", ":"),
            (r#"\""#, "\""),
            ("中", "中"),
            (r#"\""#, "\""),
            ("}", "}"),
        ];
        // The first escape starts at byte 7, 8, or 9 of the content.
        for padding in ["界界", "界界a", "界界ab"] {
            let mut raw = format!(r#"{{"content":"{padding}"#);
            let mut decoded = padding.to_owned();
            for (encoded, plain) in parts {
                for (end, _) in encoded.char_indices() {
                    let prefix = format!("{raw}{}", &encoded[..end]);
                    assert_eq!(
                        parse(&prefix),
                        serde_json::json!({"content": decoded}),
                        "{prefix:?}"
                    );
                }
                raw.push_str(encoded);
                decoded.push_str(plain);
            }
            let expected = serde_json::json!({"content": decoded});
            assert_eq!(parse(&raw), expected);
            raw.push_str("\"}");
            assert_eq!(parse(&raw), expected);
        }
    }

    #[test]
    fn array_incomplete() {
        let v = parse(r#"{"items": ["a", "b"#);
        let items = v.get("items").and_then(|v| v.as_array()).unwrap();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn raw_control_chars() {
        let v = parse("{\"content\": \"line1\nline2\"}");
        assert_eq!(get_str(&v, "content"), "line1\nline2");
    }

    #[test]
    fn partial_string_escapes() {
        let cases = [
            (
                r#"{"text": "\"\\\/\b\f\n\r\t\u4e2d"#,
                "\"\\/\x08\x0c\n\r\t中",
            ),
            (r#"{"text": "echo hello\"#, "echo hello"),
            (r#"{"text": "hello\中间"#, r"hello\中间"),
            (r#"{"text": "hello\u00"#, "hello"),
            (r#"{"text": "hello\uD83D\uDE"#, "hello"),
            (r#"{"text": "hello\uD83D\uDE00世界"#, "hello😀世界"),
            (r#"{"text": "hello\uD800"#, "hello\u{FFFD}"),
            (r#"{"text": "hello\uD800\u0041"#, "hello\u{FFFD}A"),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse(raw), serde_json::json!({"text": expected}), "{raw:?}");
        }
    }

    #[test]
    fn unicode_content() {
        let v = parse(r#"{"content": "你好世界"#);
        assert_eq!(get_str(&v, "content"), "你好世界");
    }

    #[test]
    fn trailing_colon() {
        let v = parse(r#"{"a":"#);
        // Key with no value → null
        assert!(v.get("a").is_some());
    }

    #[test]
    fn streaming_simulation() {
        let chunks = [
            r#"{"com"#,
            r#"{"command": "git"#,
            r#"{"command": "git status"#,
            r#"{"command": "git status"}"#,
        ];
        for chunk in &chunks {
            let v = parse(chunk);
            assert!(v.is_object());
        }
        assert_eq!(get_str(&parse(chunks[3]), "command"), "git status");
    }

    #[test]
    fn write_content_streaming() {
        let v = parse(r#"{"path": "/tmp/hello.py", "content": "def main():\n    print"#);
        assert_eq!(get_str(&v, "path"), "/tmp/hello.py");
        assert!(get_str(&v, "content").contains("def main():"));
    }

    #[test]
    fn numbers() {
        let v = parse(r#"{"int": 42, "float": 3.14, "neg": -1, "exp": 1e5"#);
        assert_eq!(v.get("int").and_then(|v| v.as_i64()), Some(42));
        assert!(v.get("float").and_then(|v| v.as_f64()).is_some());
        assert_eq!(v.get("neg").and_then(|v| v.as_i64()), Some(-1));
    }

    #[test]
    fn literals() {
        let v = parse(r#"{"a": true, "b": false, "c": null"#);
        assert_eq!(v.get("a").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(v.get("b").and_then(|v| v.as_bool()), Some(false));
        assert!(v.get("c").map(|v| v.is_null()).unwrap_or(false));
    }

    #[test]
    fn partial_literal_at_eof() {
        let v = parse(r#"{"a": tru"#);
        assert_eq!(v.get("a").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn surrogate_pair_emoji() {
        // 😀 = U+1F600 = \uD83D\uDE00
        let v = parse(r#"{"emoji": "\uD83D\uDE00"}"#);
        assert_eq!(get_str(&v, "emoji"), "😀");
    }

    #[test]
    fn deep_nesting_no_crash() {
        // 200 levels of nesting — should not stack overflow
        let deep = "[".repeat(200) + &"]".repeat(200);
        let v = parse(&deep);
        assert!(v.is_array());
    }

    #[test]
    fn deep_object_nesting_no_crash() {
        let deep = r#"{"a":"#.repeat(200) + &"}".repeat(200);
        let v = parse(&deep);
        assert!(v.is_object());
    }
}
