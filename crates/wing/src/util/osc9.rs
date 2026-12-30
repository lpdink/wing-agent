//! Desktop notifications via OSC 9 escape sequence.
//!
//! OSC 9 (`\x1b]9;message\x07`) triggers a desktop notification in terminals
//! that support it (Ghostty, iTerm2, WezTerm, etc.). The terminal emulator
//! displays a system-level notification with the message as body text.
//!
//! This is a best-effort signal: terminals that don't recognize OSC 9 will
//! silently ignore the sequence. Works transparently over SSH.

use std::io::Write;

use anyhow::{Context, Result};

/// Send a desktop notification via OSC 9 escape sequence.
///
/// The `message` is sanitized to remove C0 (except newline), DEL, and C1 controls.
/// Longer bodies are shortened on a UTF-8 boundary to the OSC 9 byte budget.
/// The terminal window title (set via OSC 0) is typically used as the subtitle.
pub fn send_notification(writer: &mut impl Write, message: &str) -> Result<()> {
    let printable = message
        .chars()
        .filter(|&c| c == '\n' || (c >= ' ' && c != '\x7f' && !('\u{80}'..='\u{9f}').contains(&c)));
    let mut safe = String::new();
    for c in printable {
        safe.push(c);
        if safe.len() > MAX_NOTIFICATION_BYTES {
            safe = truncate_bytes(&safe, MAX_NOTIFICATION_BYTES);
            break;
        }
    }
    // OSC 9 format: ESC ] 9 ; <message> BEL
    write!(writer, "\x1b]9;{safe}\x07").context("failed to send OSC 9 notification")?;
    writer.flush().context("failed to flush OSC 9 notification")
}

/// Format a duration in milliseconds to a compact human-readable string.
pub fn fmt_duration(ms: i64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        let remain = secs % 60;
        format!("{mins}m{remain:02}s")
    }
}

/// Wing's maximum notification body size in bytes.
///
/// The [original OSC 9 implementation][history] records Ghostty's 2,048-byte
/// parser buffer for the whole sequence and a separate 255-byte body field.
/// Wing caps the body at 250 bytes, leaving room for the five framing bytes.
///
/// [history]: https://github.com/lpdink/wing-agent/commit/64d3f6b51cd851be0a1428fe8db6ab389a04e894
const MAX_NOTIFICATION_BYTES: usize = 250;

/// Format a TurnResult notification message.
///
/// Stats come first (always visible), result text follows (truncated to
/// fit within the notification byte budget).
///
/// Example outputs:
/// - `"3 turns · 12s · 2.1k tokens\nCreated hello.rs"`
/// - `"1 turn · 5s"` (when result is empty)
pub fn fmt_turn_result(
    result: Option<&str>,
    num_turns: i64,
    duration_ms: i64,
    total_tokens: Option<i64>,
) -> String {
    // Stats line (always visible).
    let mut stats = Vec::new();
    if num_turns > 0 {
        stats.push(if num_turns == 1 {
            "1 turn".into()
        } else {
            format!("{num_turns} turns")
        });
    }
    stats.push(fmt_duration(duration_ms));
    if let Some(tokens) = total_tokens
        && tokens > 0
    {
        stats.push(fmt_tokens_compact(tokens));
    }
    let stats_line = stats.join(" · ");

    // Result text — join non-empty lines, truncate to byte budget.
    let result_text = result
        .map(|t| {
            t.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        })
        .unwrap_or_default();

    if result_text.is_empty() {
        stats_line
    } else {
        let budget = MAX_NOTIFICATION_BYTES
            .saturating_sub(stats_line.len())
            .saturating_sub(1); // 1 byte for '\n'
        let truncated = truncate_bytes(&result_text, budget);
        format!("{stats_line}\n{truncated}")
    }
}

/// Truncate a string to at most `max_bytes` bytes, without splitting
/// UTF-8 code points. Appends "…" if truncation occurred.
///
/// Shared with the TUI's disconnect toast, which carries the gateway close
/// reason (an IO error text can be arbitrarily long).
pub(crate) fn truncate_bytes(s: &str, max_bytes: usize) -> String {
    if max_bytes < 3 {
        return String::new();
    }
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Find the largest char boundary <= max_bytes (accounting for "…" = 3 bytes).
    let target = max_bytes.saturating_sub(3); // reserve 3 bytes for "…"
    let mut end = target;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Format token count in compact notation (记法本身见 [`crate::util::format::tokens`]).
fn fmt_tokens_compact(n: i64) -> String {
    format!("{} tokens", crate::util::format::tokens(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_notification_writes_osc9_sequence() {
        let mut buf = Vec::new();
        send_notification(&mut buf, "hello").unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output, "\x1b]9;hello\x07");
    }

    #[test]
    fn send_notification_strips_control_chars() {
        let mut buf = Vec::new();
        send_notification(&mut buf, "hello\x07world\x1b!").unwrap();
        let output = String::from_utf8(buf).unwrap();
        // \x07 and \x1b are stripped, only printable chars remain.
        assert_eq!(output, "\x1b]9;helloworld!\x07");
    }

    #[test]
    fn send_notification_strips_c1_controls() {
        let mut buf = Vec::new();
        // U+009C (STRING TERMINATOR) could prematurely close OSC 9.
        send_notification(&mut buf, "hello\u{9c}world").unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output, "\x1b]9;helloworld\x07");
    }

    #[test]
    fn send_notification_preserves_newlines() {
        let mut buf = Vec::new();
        send_notification(&mut buf, "line1\nline2").unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output, "\x1b]9;line1\nline2\x07");
    }

    #[test]
    fn send_notification_keeps_the_full_budget_after_filtering_controls() {
        let prefix = "a".repeat(248);
        let message = format!("{prefix}\t\nZ{}", "\x7f\u{9f}".repeat(250));
        let mut buf = Vec::new();
        send_notification(&mut buf, &message).unwrap();
        assert_eq!(buf, format!("\x1b]9;{prefix}\nZ\x07").as_bytes());
    }

    #[test]
    fn send_notification_writes_an_empty_body_when_all_characters_are_filtered() {
        let mut buf = Vec::new();
        send_notification(&mut buf, "\x00\x07\x1b\x7f\u{80}\u{9f}").unwrap();
        assert_eq!(buf, b"\x1b]9;\x07");
    }

    #[test]
    fn send_notification_truncates_overlong_bodies_at_complete_characters() {
        let prefix = "a".repeat(246);
        for (tail, preview) in [("aaaaa", "a…"), ("éaaa", "…"), ("问aa", "…"), ("😀a", "…")]
        {
            let mut buf = Vec::new();
            send_notification(&mut buf, &format!("{prefix}{tail}")).unwrap();
            assert_eq!(buf, format!("\x1b]9;{prefix}{preview}\x07").as_bytes());
        }
    }

    #[test]
    fn send_notification_propagates_write_and_flush_failures() {
        #[derive(Default)]
        struct FailingWriter {
            bytes: Vec<u8>,
            fail_write: bool,
            flush_attempted: bool,
        }

        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    return Err(std::io::Error::other("write error"));
                }
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.flush_attempted = true;
                Err(std::io::Error::other("flush error"))
            }
        }

        let mut writer = FailingWriter {
            fail_write: true,
            ..Default::default()
        };
        let err = send_notification(&mut writer, "hello").unwrap_err();
        assert_eq!(err.to_string(), "failed to send OSC 9 notification");
        assert_eq!(err.root_cause().to_string(), "write error");
        assert!(!writer.flush_attempted);

        let mut writer = FailingWriter::default();
        let err = send_notification(&mut writer, "hello").unwrap_err();
        assert_eq!(err.to_string(), "failed to flush OSC 9 notification");
        assert_eq!(err.root_cause().to_string(), "flush error");
        assert_eq!(writer.bytes, b"\x1b]9;hello\x07");
    }

    #[test]
    fn fmt_duration_seconds() {
        assert_eq!(fmt_duration(5000), "5s");
        assert_eq!(fmt_duration(59000), "59s");
    }

    #[test]
    fn fmt_duration_minutes() {
        assert_eq!(fmt_duration(65000), "1m05s");
        assert_eq!(fmt_duration(125000), "2m05s");
    }

    #[test]
    fn fmt_tokens_compact_boundaries() {
        assert_eq!(fmt_tokens_compact(999), "999 tokens");
        assert_eq!(fmt_tokens_compact(1000), "1.00k tokens");
        // 差一点到 1M 的时候走一档：`1000.00k` 读起来该是 `1.00M`（记法见 format::tokens）。
        assert_eq!(fmt_tokens_compact(999_999), "1.00M tokens");
        assert_eq!(fmt_tokens_compact(1_000_000), "1.00M tokens");
    }

    #[test]
    fn fmt_turn_result_success_with_result() {
        let msg = fmt_turn_result(Some("Created hello.rs"), 3, 12000, Some(2100));
        assert_eq!(msg, "3 turns · 12s · 2.10k tokens\nCreated hello.rs");
    }

    #[test]
    fn fmt_turn_result_no_result() {
        let msg = fmt_turn_result(None, 2, 5000, None);
        assert_eq!(msg, "2 turns · 5s");
    }

    #[test]
    fn fmt_turn_result_single_turn() {
        let msg = fmt_turn_result(None, 1, 3000, Some(500));
        assert_eq!(msg, "1 turn · 3s · 500 tokens");
    }

    #[test]
    fn fmt_turn_result_multiline_joins_with_dot() {
        let msg = fmt_turn_result(Some("Line 1\nLine 2\nLine 3"), 1, 1000, None);
        assert_eq!(msg, "1 turn · 1s\nLine 1 · Line 2 · Line 3");
    }

    #[test]
    fn fmt_turn_result_truncates_long_result() {
        let long_text = "A".repeat(500);
        let msg = fmt_turn_result(Some(&long_text), 1, 1000, None);
        // Total output must be within MAX_NOTIFICATION_BYTES.
        assert!(msg.len() <= super::MAX_NOTIFICATION_BYTES);
        assert!(msg.ends_with('…'));
    }

    #[test]
    fn truncate_bytes_within_limit() {
        assert_eq!(truncate_bytes("hello", 10), "hello");
        assert_eq!(truncate_bytes("hello world", 5), "he…");
    }

    #[test]
    fn truncate_bytes_tiny_budget() {
        // Budget < 3 bytes (size of "…") → empty string.
        assert_eq!(truncate_bytes("hello", 2), "");
        assert_eq!(truncate_bytes("hello", 0), "");
    }

    #[test]
    fn truncate_bytes_no_split_utf8() {
        // "é" is 2 bytes in UTF-8. Truncating at boundary 4 should not split it.
        let s = "café";
        let result = truncate_bytes(s, 4);
        // "c" (1) + "a" (1) = 2 bytes, then "f" would be 3, "é" would be 5.
        // Budget for text = 4 - 3 (for …) = 1 byte → "c…"
        assert_eq!(result, "c…");
    }
}
