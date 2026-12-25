use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::boundary::{
    json::{history_literal, logical_key, surrogate_key_literal},
    model::CachePart,
};

pub(super) fn part(label: String, value: &Value) -> CachePart {
    let canonical = python_json(value, true);
    CachePart {
        label,
        sha: short_hash(Sha256::digest(canonical.as_bytes())),
        chars: canonical.chars().count(),
        source: None,
    }
}

pub(super) fn keys<'a>(items: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut hasher = Sha256::new();
    for (position, (label, sha)) in items.into_iter().enumerate() {
        if position != 0 {
            hasher.update(b"|");
        }
        hasher.update(label);
        hasher.update(b":");
        hasher.update(sha);
    }
    short_hash(hasher.finalize())
}

pub(super) fn prefixes(parts: &[CachePart]) -> Vec<String> {
    let mut hasher = Sha256::new();
    let mut prefixes = vec![short_hash(hasher.clone().finalize())];
    prefixes.reserve(parts.len());
    for (index, part) in parts.iter().enumerate() {
        if index != 0 {
            hasher.update(b"|");
        }
        hasher.update(part.label.as_bytes());
        hasher.update(b":");
        hasher.update(part.sha.as_bytes());
        prefixes.push(short_hash(hasher.clone().finalize()));
    }
    prefixes
}

fn short_hash(hash: impl AsRef<[u8]>) -> String {
    hash.as_ref()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn python_json(value: &Value, canonical: bool) -> String {
    let mut out = String::new();
    if let Some(frame) = Frame::of(value, canonical) {
        write_tree(&mut out, frame, canonical);
    } else {
        write_scalar(&mut out, value);
    }
    out
}

pub(super) fn python_object(fields: &crate::boundary::Document) -> String {
    let mut out = String::new();
    write_tree(&mut out, Frame::object(fields, false), false);
    out
}

enum Frame<'a> {
    Object(std::vec::IntoIter<(&'a String, &'a Value)>),
    Array(std::slice::Iter<'a, Value>),
}

impl<'a> Frame<'a> {
    fn object(fields: &'a crate::boundary::Document, canonical: bool) -> Self {
        let mut entries: Vec<_> = fields.iter().collect();
        if canonical {
            entries.sort_unstable_by_key(|(key, _)| *key);
        }
        Self::Object(entries.into_iter())
    }

    fn of(value: &'a Value, canonical: bool) -> Option<Self> {
        match value {
            Value::Object(fields) if history_literal(value).is_none() => {
                Some(Self::object(fields, canonical))
            }
            Value::Array(items) => Some(Self::Array(items.iter())),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<(Option<&'a String>, &'a Value)> {
        match self {
            Self::Object(fields) => fields.next().map(|(key, value)| (Some(key), value)),
            Self::Array(items) => items.next().map(|item| (None, item)),
        }
    }

    fn delimiters(&self) -> (char, char) {
        match self {
            Self::Object(_) => ('{', '}'),
            Self::Array(_) => ('[', ']'),
        }
    }
}

fn write_tree(out: &mut String, root: Frame<'_>, canonical: bool) {
    let comma = if canonical { "," } else { ", " };
    out.push(root.delimiters().0);
    let mut frames = vec![(root, true)];
    while let Some((frame, first)) = frames.last_mut() {
        let Some((key, value)) = frame.next() else {
            out.push(frame.delimiters().1);
            frames.pop();
            continue;
        };
        if !*first {
            out.push_str(comma);
        }
        *first = false;
        if let Some(key) = key {
            if let Some(raw) = surrogate_key_literal(key) {
                out.push_str(raw);
            } else {
                out.push_str(&serde_json::to_string(logical_key(key)).expect("JSON string"));
            }
            out.push_str(if canonical { ":" } else { ": " });
        }
        if let Some(frame) = Frame::of(value, canonical) {
            out.push(frame.delimiters().0);
            frames.push((frame, true));
        } else {
            write_scalar(out, value);
        }
    }
}

fn write_scalar(out: &mut String, value: &Value) {
    if let Some(raw) = history_literal(value) {
        out.push_str(raw);
    } else if let Value::Number(number) = value
        && let Some(number) = number.as_f64().filter(|_| number.is_f64())
    {
        let text = format!("{number:?}");
        if let Some((mantissa, exponent)) = text.split_once('e') {
            use std::fmt::Write;
            let exponent: i32 = exponent.parse().expect("float exponent");
            let _ = write!(out, "{mantissa}e{exponent:+03}");
        } else {
            out.push_str(&text);
        }
    } else {
        out.push_str(&value.to_string());
    }
}
