use std::{borrow::Cow, collections::HashMap, fmt::Write};

// Locked CPython 3.12.13 uses a 10,000-entry C recursion counter on Linux x86-64.
// FastAPI/Starlette HTTP uses eight entries; Uvicorn's WS route uses seven, measured at the TCP endpoints.
const HTTP_CONTAINERS: usize = 9_992;
const WS_CONTAINERS: usize = 9_993;
const MAX_INTEGER_DIGITS: usize = 4_300;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DecodeError {
    Syntax,
    Encoding,
    IntegerLimit,
    DepthLimit,
}

type Result<T> = std::result::Result<T, DecodeError>;

pub(crate) fn http_text(bytes: &[u8]) -> Result<Cow<'_, str>> {
    let text = byte_text(bytes)?;
    Ok(
        match scan_json(&text, HTTP_CONTAINERS, NonFiniteMode::Overflow)?.0 {
            Some(normalized) => Cow::Owned(normalized),
            None => text,
        },
    )
}

pub(crate) fn websocket_text(text: &str) -> Result<Cow<'_, str>> {
    Ok(
        match scan_json(text, WS_CONTAINERS, NonFiniteMode::Overflow)?.0 {
            Some(normalized) => Cow::Owned(normalized),
            None => Cow::Borrowed(text),
        },
    )
}

pub(crate) fn history_text(bytes: &[u8], depth: usize) -> Result<Cow<'_, str>> {
    let text = byte_text(bytes)?;
    scan_json(&text, depth, NonFiniteMode::Preserve)?;
    Ok(text)
}

#[derive(Clone, Copy)]
pub(crate) enum NonFinite {
    NaN,
    PositiveInfinity,
    NegativeInfinity,
}

pub(crate) fn settings_text(bytes: &[u8]) -> Result<(Cow<'_, str>, HashMap<usize, NonFinite>)> {
    let text = byte_text(bytes)?;
    let (normalized, tokens) = scan_json(
        &text,
        HTTP_CONTAINERS,
        NonFiniteMode::Offsets(HashMap::new()),
    )?;
    Ok((
        normalized.map_or(text, Cow::Owned),
        tokens.unwrap_or_default(),
    ))
}

fn byte_text(bytes: &[u8]) -> Result<Cow<'_, str>> {
    // Match json.detect_encoding: check BOMs before looking for the leading zero-byte pattern.
    match bytes {
        [0, 0, 0xfe, 0xff, body @ ..] => utf32(body, false),
        [0xff, 0xfe, 0, 0, body @ ..] => utf32(body, true),
        [0xfe, 0xff, body @ ..] => utf16(body, false),
        [0xff, 0xfe, body @ ..] => utf16(body, true),
        [0xef, 0xbb, 0xbf, body @ ..] => utf8(body),
        [0, 0, _, _, ..] => utf32(bytes, false),
        [0, _, _, _, ..] | [0, _] => utf16(bytes, false),
        [_, 0, 0, 0, ..] => utf32(bytes, true),
        [_, 0, _, _, ..] | [_, 0] => utf16(bytes, true),
        _ => utf8(bytes),
    }
}

fn surrogate(out: &mut String, unit: u16) {
    let backslashes = out
        .as_bytes()
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count();
    if backslashes % 2 != 0 {
        // After an unpaired backslash a literal surrogate is an invalid escape, not an escaped backslash.
        out.push('\0');
    } else {
        write!(out, "\\u{unit:04x}").expect("writing to String cannot fail");
    }
}

fn utf8(mut bytes: &[u8]) -> Result<Cow<'_, str>> {
    let mut out = String::new();
    loop {
        match str::from_utf8(bytes) {
            Ok(text) if out.is_empty() => return Ok(Cow::Borrowed(text)),
            Ok(text) => {
                out.push_str(text);
                return Ok(Cow::Owned(out));
            }
            Err(error) => {
                let (prefix, rest) = bytes.split_at(error.valid_up_to());
                let [
                    0xed,
                    middle @ 0xa0..=0xbf,
                    tail @ 0x80..=0xbf,
                    remaining @ ..,
                ] = rest
                else {
                    return Err(DecodeError::Encoding);
                };
                out.push_str(str::from_utf8(prefix).expect("valid UTF-8 prefix"));
                let unit = 0xd000 | (u16::from(*middle & 0x3f) << 6) | u16::from(*tail & 0x3f);
                surrogate(&mut out, unit);
                bytes = remaining;
            }
        }
    }
}

fn utf16(bytes: &[u8], little_endian: bool) -> Result<Cow<'_, str>> {
    let (units, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(DecodeError::Encoding);
    }
    let read = if little_endian {
        u16::from_le_bytes
    } else {
        u16::from_be_bytes
    };
    let mut out = String::new();
    for ch in char::decode_utf16(units.iter().copied().map(read)) {
        match ch {
            Ok(ch) => out.push(ch),
            Err(unpaired) => surrogate(&mut out, unpaired.unpaired_surrogate()),
        }
    }
    Ok(Cow::Owned(out))
}

fn utf32(bytes: &[u8], little_endian: bool) -> Result<Cow<'_, str>> {
    let (units, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(DecodeError::Encoding);
    }
    let read = if little_endian {
        u32::from_le_bytes
    } else {
        u32::from_be_bytes
    };
    let mut out = String::new();
    for unit in units.iter().copied().map(read) {
        match unit {
            0xd800..=0xdfff => surrogate(&mut out, unit as u16),
            _ => out.push(char::from_u32(unit).ok_or(DecodeError::Encoding)?),
        }
    }
    Ok(Cow::Owned(out))
}

struct Container {
    end: u8,
    first: bool,
}

struct Scanner<'a> {
    text: &'a str,
    remaining: &'a [u8],
    stack: Vec<Container>,
    max_depth: usize,
    normalized: Option<(String, usize)>,
    nonfinite: NonFiniteMode,
}

enum NonFiniteMode {
    Overflow,
    Offsets(HashMap<usize, NonFinite>),
    Preserve,
}

type Scan = (Option<String>, Option<HashMap<usize, NonFinite>>);

fn scan_json(text: &str, max_depth: usize, nonfinite: NonFiniteMode) -> Result<Scan> {
    let mut scanner = Scanner {
        text,
        remaining: text.as_bytes(),
        stack: Vec::new(),
        max_depth,
        normalized: None,
        nonfinite,
    };
    scanner.value()?;
    while let Some(container) = scanner.stack.last() {
        let (end, first) = (container.end, container.first);
        scanner.space();
        if scanner.eat(&[end]) {
            scanner.stack.pop();
            continue;
        }
        if !first {
            scanner.expect(b",")?;
            scanner.space();
        }
        if end == b'}' {
            scanner.string()?;
            scanner.space();
            scanner.expect(b":")?;
        }
        scanner.stack.last_mut().unwrap().first = false;
        scanner.value()?;
    }
    scanner.space();
    if !scanner.remaining.is_empty() {
        return Err(DecodeError::Syntax);
    }
    Ok((
        scanner.normalized.map(|(mut out, last)| {
            out.push_str(&text[last..]);
            out
        }),
        match scanner.nonfinite {
            NonFiniteMode::Offsets(tokens) => Some(tokens),
            _ => None,
        },
    ))
}

impl Scanner<'_> {
    fn space(&mut self) {
        self.skip(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'));
    }

    fn skip(&mut self, accept: impl Fn(u8) -> bool) -> usize {
        let count = self
            .remaining
            .iter()
            .take_while(|&&byte| accept(byte))
            .count();
        self.remaining = &self.remaining[count..];
        count
    }

    fn eat(&mut self, token: &[u8]) -> bool {
        if let Some(rest) = self.remaining.strip_prefix(token) {
            self.remaining = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &[u8]) -> Result<()> {
        self.eat(token).then_some(()).ok_or(DecodeError::Syntax)
    }

    fn value(&mut self) -> Result<()> {
        self.space();
        match self.remaining {
            [open @ (b'{' | b'['), rest @ ..] => {
                if self.stack.len() == self.max_depth {
                    return Err(DecodeError::DepthLimit);
                }
                self.stack.push(Container {
                    end: if *open == b'{' { b'}' } else { b']' },
                    first: true,
                });
                self.remaining = rest;
                Ok(())
            }
            [b'"', ..] => self.string(),
            [b'n', ..] => self.expect(b"null"),
            [b't', ..] => self.expect(b"true"),
            [b'f', ..] => self.expect(b"false"),
            [b'N', ..] => self.nonfinite(b"NaN", NonFinite::NaN),
            [b'I', ..] => self.nonfinite(b"Infinity", NonFinite::PositiveInfinity),
            [b'-', b'I', ..] => self.nonfinite(b"-Infinity", NonFinite::NegativeInfinity),
            [b'-' | b'0'..=b'9', ..] => self.number(),
            _ => Err(DecodeError::Syntax),
        }
    }

    fn string(&mut self) -> Result<()> {
        self.expect(b"\"")?;
        while let Some((&byte, rest)) = self.remaining.split_first() {
            self.remaining = rest;
            match byte {
                b'"' => return Ok(()),
                b'\\' => match self.remaining {
                    [
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't',
                        rest @ ..,
                    ] => {
                        self.remaining = rest;
                    }
                    [b'u', a, b, c, d, rest @ ..]
                        if [a, b, c, d].iter().all(|ch| ch.is_ascii_hexdigit()) =>
                    {
                        self.remaining = rest;
                    }
                    _ => return Err(DecodeError::Syntax),
                },
                0..=31 => return Err(DecodeError::Syntax),
                _ => {}
            }
        }
        Err(DecodeError::Syntax)
    }

    fn number(&mut self) -> Result<()> {
        self.eat(b"-");
        let digits = if self.eat(b"0") {
            1
        } else {
            self.skip(|byte| byte.is_ascii_digit())
        };
        if digits == 0 {
            return Err(DecodeError::Syntax);
        }
        let mut float = false;
        if let [b'.', b'0'..=b'9', rest @ ..] = self.remaining {
            float = true;
            self.remaining = rest;
            self.skip(|byte| byte.is_ascii_digit());
        }
        if let [b'e' | b'E', rest @ ..] = self.remaining {
            let rest = match rest {
                [b'+' | b'-', rest @ ..] => rest,
                _ => rest,
            };
            if let [b'0'..=b'9', rest @ ..] = rest {
                float = true;
                self.remaining = rest;
                self.skip(|byte| byte.is_ascii_digit());
            }
        }
        if !float && digits > MAX_INTEGER_DIGITS {
            return Err(DecodeError::IntegerLimit);
        }
        Ok(())
    }

    fn nonfinite(&mut self, literal: &[u8], value: NonFinite) -> Result<()> {
        let start = self.text.len() - self.remaining.len();
        self.expect(literal)?;
        if matches!(self.nonfinite, NonFiniteMode::Preserve) {
            return Ok(());
        }
        // RawValue accepts an overflowing float token. Finite protocol fields still reject it.
        let (out, last) = self.normalized.get_or_insert_with(|| (String::new(), 0));
        out.push_str(&self.text[*last..start]);
        if let NonFiniteMode::Offsets(tokens) = &mut self.nonfinite {
            // Maintain byte offsets for borrowed RawValue tokens in the settings document.
            tokens.insert(start, value);
            out.push('0');
            out.extend(std::iter::repeat_n(' ', literal.len() - 1));
        } else {
            out.push_str(match value {
                NonFinite::NegativeInfinity => "-1e999",
                _ => "1e999",
            });
        }
        *last = start + literal.len();
        Ok(())
    }
}
