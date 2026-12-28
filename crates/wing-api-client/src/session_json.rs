//! Numeric projections for session display. The gateway retains exact JSON on
//! disk and on the wire. Never use these display values as model or tool input.

use std::borrow::Cow;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Error as _, IgnoredAny};
use serde_json::{Deserializer, Error, Number, Result};

/// Decode one complete gateway event, including a buffered or reassembled event.
/// Call this on the original text before serde buffers an internally tagged enum.
/// Lossy tool numbers are displayed as `[number: <original token>]` strings.
/// Session counters saturate at i64 bounds. Out-of-range token counts for an
/// individual model call are read as zero, matching Go's usage accounting.
pub fn decode_event<T: DeserializeOwned>(text: &str) -> Result<T> {
    decode(text, Scope::Event)
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Scope {
    Get,
    Info,
    Aside,
    Compact,
    Cache,
    Event,
    Snapshot,
    Events,
    Tool,
    Assistant,
    Turn,
    Metrics,
    Messages,
    Message,
    Calls,
    Call,
    Blocks,
    Block,
    Arguments,
    Ledger,
    Summary,
    TurnUsage,
    Aggregate,
    Individual,
    Ignore,
}

impl Scope {
    fn event(text: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Tag<'a> {
            #[serde(rename = "type")]
            #[serde(borrow)]
            kind: Cow<'a, str>,
        }
        // Ignored fields are skipped without converting numbers to f64. The
        // discriminator may follow the payload, even inside replayed events.
        let mut tags = Deserializer::from_str(text).into_iter::<Tag>();
        let tag = tags
            .next()
            .ok_or_else(|| Error::custom("missing event"))??;
        Ok(match tag.kind.as_ref() {
            "sync_session" | "session_history_refreshed" => Self::Snapshot,
            "tool_call" | "tool_call_result" => Self::Tool,
            "assistant_turn" => Self::Assistant,
            "turn_result" => Self::Turn,
            "llm_call_metrics" | "aside_done" => Self::Metrics,
            "compact_done" => Self::Compact,
            _ => Self::Ignore,
        })
    }

    fn field(self, key: &str) -> Self {
        use Scope::*;
        match (self, key) {
            (Get | Snapshot, "messages") => Messages,
            (Snapshot, "events") => Events,
            (Snapshot, "uncommitted") => Message,
            (Message, "tool_calls") => Calls,
            (Assistant, "content_blocks") => Blocks,
            (Call, "arguments") | (Tool, "tool_args") | (Block, "input") | (Arguments, _) => {
                Arguments
            }
            (Info | Snapshot, "usage") => Ledger,
            (
                Ledger,
                "user_messages" | "human_messages" | "llm_calls" | "tool_calls" | "turns"
                | "prompt_tokens" | "completion_tokens" | "cached_tokens" | "llm_time_ms"
                | "tool_time_ms",
            ) => Aggregate,
            (Cache, "summary") => Summary,
            (Summary, "prompt_tokens" | "cached_tokens" | "expected_tokens") => Aggregate,
            (Aside, "usage") => Metrics,
            (Metrics, "prompt_tokens" | "completion_tokens" | "cached_tokens") => Individual,
            (Compact, "original_tokens" | "compressed_tokens") => Individual,
            (Assistant | Turn, "usage") => TurnUsage,
            (TurnUsage, "input_tokens" | "output_tokens" | "cached_tokens") => Individual,
            _ => Ignore,
        }
    }

    fn project(self, token: &str) -> Result<Option<Cow<'static, str>>> {
        match self {
            Self::Individual | Self::Aggregate => Ok(counter(token, self)?.map(Cow::Borrowed)),
            Self::Arguments
                if matches!(token.as_bytes()[0], b'-' | b'0'..=b'9') && !preserved(token) =>
            {
                Ok(Some(Cow::Owned(format!("\"[number: {token}]\""))))
            }
            _ => Ok(None),
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Messages => Self::Message,
            Self::Calls => Self::Call,
            Self::Blocks => Self::Block,
            Self::Events => Self::Event,
            Self::Arguments => Self::Arguments,
            _ => Self::Ignore,
        }
    }
}

// StreamDeserializer supplies the exact byte range of one value, even for
// numbers which serde_json::Number cannot represent. Keep original separators,
// duplicate fields and key order for the final typed decoder.
fn token_len(text: &str) -> Result<usize> {
    let mut tokens = Deserializer::from_str(text).into_iter::<IgnoredAny>();
    tokens
        .next()
        .ok_or_else(|| Error::custom("missing JSON value"))??;
    Ok(tokens.byte_offset())
}

pub(crate) fn decode<T: DeserializeOwned>(text: &str, root: Scope) -> Result<T> {
    let mut output = String::new();
    let mut copied = 0;
    let mut stack = Vec::new();
    let mut scope = root;
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let byte = rest.as_bytes()[0];
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' | b':' => {
                pos += 1;
                continue;
            }
            b',' | b'}' | b']' => {
                if byte != b',' {
                    stack.pop();
                }
                scope = stack.last().map_or(Scope::Ignore, |&(_, item)| item);
                pos += 1;
                continue;
            }
            _ => {}
        }
        if scope == Scope::Event {
            // Replay entries are opaque to the snapshot decoder. Leave any
            // unrecognized entries to the caller's existing deserializer.
            scope = Scope::event(rest).unwrap_or(Scope::Ignore);
            if scope == Scope::Ignore && stack.is_empty() {
                break;
            }
        }
        if !matches!(scope, Scope::Ignore | Scope::Individual | Scope::Aggregate)
            && matches!(byte, b'{' | b'[')
        {
            if stack.len() >= 128 {
                return Err(Error::custom("session JSON nesting limit exceeded"));
            }
            let item = if byte == b'[' {
                scope.element()
            } else {
                Scope::Ignore
            };
            stack.push((scope, item));
            scope = item;
            pos += 1;
            continue;
        }
        let len = token_len(rest)?;
        let token = &rest[..len];
        if byte == b'"' && rest[len..].trim_ascii_start().starts_with(':') {
            let parent = stack.last().map_or(Scope::Ignore, |&(parent, _)| parent);
            scope = if token.contains('\\') {
                parent.field(&serde_json::from_str::<String>(token)?)
            } else {
                parent.field(&token[1..len - 1])
            };
        } else if let Some(replacement) = scope.project(token)? {
            output.push_str(&text[copied..pos]);
            output.push_str(&replacement);
            copied = pos + len;
        }
        pos += len;
    }
    if copied == 0 {
        return serde_json::from_str(text);
    }
    // Replacing a scalar must never make malformed input acceptable.
    serde_json::from_str::<IgnoredAny>(text)?;
    output.push_str(&text[copied..]);
    serde_json::from_str(&output)
}

// Strip insignificant zeros without expanding powers of ten. Exponents beyond
// i64 cannot be offset by the length of any in-memory mantissa.
fn decimal(token: &str) -> (bool, String, i64) {
    let negative = token.starts_with('-');
    let unsigned = token.trim_start_matches('-');
    let (mantissa, exp) = unsigned
        .split_once(['e', 'E'])
        .map_or((unsigned, 0), |(m, e)| {
            let bound = if e.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            };
            (m, e.parse::<i64>().unwrap_or(bound))
        });
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    digits.truncate(digits.trim_end_matches('0').len());
    let scale = if digits.is_empty() {
        0
    } else {
        exp.saturating_add(whole.len() as i64 - digits.len() as i64)
    };
    digits.drain(..digits.len() - digits.trim_start_matches('0').len());
    (negative, digits, scale)
}

fn preserved(token: &str) -> bool {
    if !token.contains(['.', 'e', 'E']) {
        return token.parse::<i64>().is_ok() || token.parse::<u64>().is_ok();
    }
    let Ok(value) = token.parse::<Number>() else {
        return false;
    };
    let printed = value.to_string();
    printed == token || decimal(token) == decimal(&printed)
}

fn counter(token: &str, scope: Scope) -> Result<Option<&'static str>> {
    if token.parse::<i64>().is_ok() {
        return Ok(None);
    }
    if !matches!(token.as_bytes()[0], b'-' | b'0'..=b'9') {
        return Err(Error::custom("expected integer counter"));
    }
    let (negative, digits, scale) = decimal(token);
    if scale < 0 || digits.is_empty() {
        return Err(Error::custom("expected integer counter"));
    }
    // Only exact, out-of-range integers need projecting. In-range decimal
    // literals must still satisfy the normal integer decoder's syntax.
    if scale.saturating_add(digits.len() as i64) <= 19 {
        let magnitude = digits.parse::<u64>().map_err(Error::custom)? * 10_u64.pow(scale as u32);
        if magnitude <= i64::MAX as u64 + u64::from(negative) {
            return Err(Error::custom("expected integer counter"));
        }
    }
    // storage.diskInteger saturates aggregates. conversation.Usage and the
    // live ledger ignore individual token counts that do not fit int64.
    Ok(Some(match (scope, negative) {
        (Scope::Individual, _) => "0",
        (_, true) => "-9223372036854775808",
        (_, false) => "9223372036854775807",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn decimal_equivalence_preserves_ordinary_numbers() {
        for token in [
            "0",
            "-0",
            "0.10",
            "1.25e+2",
            "1e-5",
            "-2.5e-2",
            "-0.00",
            "18446744073709551615",
            "-9223372036854775808",
        ] {
            let value = decode::<Value>(token, Scope::Arguments).unwrap();
            assert!(value.is_number(), "{token}: {value:?}");
            assert_eq!(value, serde_json::from_str::<Value>(token).unwrap());
        }
        for token in [
            "-9223372036854775809",
            "-1e-500",
            "1e99999999999999999999999",
            "0.12345678901234567890123456789",
        ] {
            let value = decode::<Value>(token, Scope::Arguments).unwrap();
            assert_eq!(value, format!("[number: {token}]"));
        }
    }

    #[test]
    fn only_exact_overflow_counts_are_projected() {
        for (token, limit) in [
            ("9223372036854775808.0", i64::MAX),
            ("-92233720368547758090e-1", i64::MIN),
            ("9.3E18", i64::MAX),
            ("-1.5e5000", i64::MIN),
            ("1e999999999999999999999", i64::MAX),
        ] {
            assert_eq!(decode::<i64>(token, Scope::Aggregate).unwrap(), limit);
            assert_eq!(decode::<i64>(token, Scope::Individual).unwrap(), 0);
        }
        for token in [
            "1e-999999999999999999999",
            "92233720368547758081e-1",
            "9223372036854775807.0",
            "1e2",
            "1.0",
            "1e-",
            "1e500 0",
            "NaN",
        ] {
            assert!(decode::<i64>(token, Scope::Aggregate).is_err(), "{token}");
            assert!(decode::<i64>(token, Scope::Individual).is_err(), "{token}");
        }
    }
}
