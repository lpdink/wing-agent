//! Display and validation rules for source session IDs projected onto one line.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

// Match wing/attribution.py's Cc, Cf, Zl and Zp Unicode categories.
static ORIGIN_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("valid Unicode categories"));

pub(crate) fn origin_requires_escaping(origin: &str) -> bool {
    ORIGIN_ESCAPE.is_match(origin)
}

pub(crate) fn escape_origin(origin: &str) -> Cow<'_, str> {
    ORIGIN_ESCAPE.replace_all(origin, |captures: &Captures<'_>| {
        captures[0]
            .chars()
            .flat_map(char::escape_unicode)
            .collect::<String>()
    })
}
