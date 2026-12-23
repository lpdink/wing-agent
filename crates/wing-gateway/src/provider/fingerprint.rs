use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::boundary::model::CachePart;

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
    write_value(&mut out, value, canonical);
    out
}

fn write_value(out: &mut String, value: &Value, canonical: bool) {
    let comma = if canonical { "," } else { ", " };
    match value {
        Value::Object(fields) => {
            let mut entries: Vec<_> = fields.iter().collect();
            if canonical {
                entries.sort_unstable_by_key(|(key, _)| *key);
            }
            out.push('{');
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index != 0 {
                    out.push_str(comma);
                }
                out.push_str(&serde_json::to_string(key).expect("JSON string"));
                out.push_str(if canonical { ":" } else { ": " });
                write_value(out, value, canonical);
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    out.push_str(comma);
                }
                write_value(out, value, canonical);
            }
            out.push(']');
        }
        Value::Number(number) if number.is_f64() => {
            let text = format!("{:?}", number.as_f64().expect("JSON float"));
            if let Some((mantissa, exponent)) = text.split_once('e') {
                use std::fmt::Write;
                let exponent: i32 = exponent.parse().expect("float exponent");
                let _ = write!(out, "{mantissa}e{exponent:+03}");
            } else {
                out.push_str(&text);
            }
        }
        _ => out.push_str(&value.to_string()),
    }
}
