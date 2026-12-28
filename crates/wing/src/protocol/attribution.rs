//! Display and validation rules for source session IDs projected onto one line.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

// Match the Unicode categories checked by conversation.OriginRequiresEscape.
static ORIGIN_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("valid Unicode categories"));

pub(crate) fn origin_requires_escaping(origin: &str) -> bool {
    ORIGIN_ESCAPE.is_match(origin)
}

pub(crate) fn escape_origin(origin: &str) -> Cow<'_, str> {
    ORIGIN_ESCAPE.replace_all(origin, |captures: &Captures<'_>| {
        // Spelling matches Python `ascii()` (\xNN / \uNNNN / \UNNNNNNNN): the same
        // origin renders identically in the model attribution line and TUI labels.
        let mut escaped = String::new();
        for ch in captures[0].chars() {
            let cp = ch as u32;
            if cp <= 0xFF {
                escaped.push_str(&format!("\\x{cp:02x}"));
            } else if cp <= 0xFFFF {
                escaped.push_str(&format!("\\u{cp:04x}"));
            } else {
                escaped.push_str(&format!("\\U{cp:08x}"));
            }
        }
        escaped
    })
}

#[cfg(test)]
mod tests {
    use super::escape_origin;

    #[test]
    fn escaping_matches_the_python_attribution_spelling() {
        // Preserve the original attribution spelling for these Unicode categories:
        // C1, Cf, line/paragraph separators and supplementary-plane characters.
        assert_eq!(escape_origin("plain-id"), "plain-id");
        assert_eq!(
            escape_origin("source\u{85}\u{200d}\u{2028}\u{e0001}-child"),
            "source\\x85\\u200d\\u2028\\U000e0001-child"
        );
        assert_eq!(escape_origin("a\u{202e}b"), "a\\u202eb");
    }
}
