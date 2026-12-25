use std::{
    fmt,
    io::Write,
    ops::{Deref, DerefMut},
};

use serde::{Serialize, Serializer};
use serde_json::{
    Value,
    ser::{CompactFormatter, Formatter},
};

use super::history_scalar::{
    history_literal, logical_key, nonfinite, serialize_fragment, surrogate_key_literal,
};
use crate::boundary::Document;

#[derive(Default)]
pub struct OwnedDocument(Document, Option<usize>);

impl From<Document> for OwnedDocument {
    fn from(document: Document) -> Self {
        Self(document, None)
    }
}

impl OwnedDocument {
    pub(crate) fn from_history(document: Document, source_depth: usize) -> Self {
        Self(document, Some(source_depth))
    }

    pub(crate) fn source_depth(&self) -> Option<usize> {
        self.1
    }

    pub(crate) fn into_document(mut self) -> Document {
        std::mem::take(&mut self.0)
    }
}

impl std::borrow::Borrow<Document> for OwnedDocument {
    fn borrow(&self) -> &Document {
        &self.0
    }
}

impl Deref for OwnedDocument {
    type Target = Document;

    fn deref(&self) -> &Document {
        &self.0
    }
}

impl DerefMut for OwnedDocument {
    fn deref_mut(&mut self) -> &mut Document {
        &mut self.0
    }
}

impl Drop for OwnedDocument {
    fn drop(&mut self) {
        dispose_document(std::mem::take(&mut self.0));
    }
}

impl Clone for OwnedDocument {
    fn clone(&self) -> Self {
        Self(copy_document(self), self.1)
    }
}

impl fmt::Debug for OwnedDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_document(self, f)
    }
}

impl Serialize for OwnedDocument {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if plain_document(self, INLINE_DEPTH) {
            return self.0.serialize(serializer);
        }
        serialize_raw(
            Children::Object(self.iter()),
            serializer,
            CompactFormatter,
            true,
        )
    }
}

// Use serde's fast path for ordinary trees with small call stacks.
const INLINE_DEPTH: usize = 32;

pub(crate) struct DocumentDebug<'a>(pub &'a Document);

impl fmt::Debug for DocumentDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_document(self.0, f)
    }
}

fn fmt_document(document: &Document, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if plain_document(document, INLINE_DEPTH) {
        return fmt::Debug::fmt(document, f);
    }
    f.write_str(&document_text(document, CompactFormatter))
}

pub(crate) fn dispose_document(document: Document) {
    dispose(Value::Object(document));
}

pub(crate) fn dispose(value: Value) {
    fn descend(value: Value, pending: &mut Vec<Value>) {
        fn container(value: &Value) -> bool {
            value.is_array() || value.is_object()
        }
        match value {
            Value::Array(values) => pending.extend(values.into_iter().filter(container)),
            Value::Object(fields) => {
                pending.extend(fields.into_iter().map(|(_, value)| value).filter(container))
            }
            _ => (),
        }
    }
    let mut pending = Vec::new();
    descend(value, &mut pending);
    while let Some(value) = pending.pop() {
        descend(value, &mut pending);
    }
}

pub(crate) fn copy_document(document: &Document) -> Document {
    document
        .iter()
        .map(|(key, value)| (key.clone(), copy_value(value)))
        .collect()
}

pub(crate) fn copy_value(value: &Value) -> Value {
    fn copy(value: &Value, remaining: usize) -> Value {
        let Some(children) = Children::of(value) else {
            return value.clone();
        };
        if remaining == 0 {
            return copy_iterative(children);
        }
        match children {
            Children::Object(fields) => Value::Object(
                fields
                    .map(|(k, v)| (k.clone(), copy(v, remaining - 1)))
                    .collect(),
            ),
            Children::Array(items) => {
                Value::Array(items.map(|value| copy(value, remaining - 1)).collect())
            }
        }
    }
    copy(value, INLINE_DEPTH)
}

fn copy_iterative(children: Children<'_>) -> Value {
    enum Target {
        Object(Document),
        Array(Vec<Value>),
    }
    impl Target {
        fn for_children(children: &Children<'_>) -> Self {
            match children {
                Children::Object(_) => Self::Object(Document::new()),
                Children::Array(items) => Self::Array(Vec::with_capacity(items.len())),
            }
        }
        fn push(&mut self, key: Option<&String>, value: Value) {
            match self {
                Self::Object(fields) => {
                    fields.insert(key.expect("object key").clone(), value);
                }
                Self::Array(items) => items.push(value),
            }
        }
        fn finish(self) -> Value {
            match self {
                Self::Object(fields) => Value::Object(fields),
                Self::Array(items) => Value::Array(items),
            }
        }
    }
    let target = Target::for_children(&children);
    let mut pending = vec![(children, target, None)];
    loop {
        let (children, target, _) = pending.last_mut().unwrap();
        match children.next() {
            Some((key, value)) => {
                if let Some(children) = Children::of(value) {
                    let target = Target::for_children(&children);
                    pending.push((children, target, key));
                } else {
                    target.push(key, value.clone());
                }
            }
            None => {
                let (_, target, key) = pending.pop().unwrap();
                let value = target.finish();
                let Some((_, parent, _)) = pending.last_mut() else {
                    return value;
                };
                parent.push(key, value);
            }
        }
    }
}

pub(crate) fn equal(left: &Value, right: &Value) -> bool {
    let mut pending = vec![(left, right)];
    while let Some((left, right)) = pending.pop() {
        match (left, right) {
            (Value::Object(left), Value::Object(right)) if left.len() == right.len() => {
                for (key, value) in left {
                    let Some(other) = right.get(key) else {
                        return false;
                    };
                    pending.push((value, other));
                }
            }
            (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
                pending.extend(left.iter().zip(right))
            }
            (Value::Object(_) | Value::Array(_), _) | (_, Value::Object(_) | Value::Array(_)) => {
                return false;
            }
            _ if left != right => return false,
            _ => (),
        }
    }
    true
}

impl PartialEq<Document> for OwnedDocument {
    fn eq(&self, other: &Document) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key).is_some_and(|other| equal(value, other)))
    }
}

impl PartialEq for OwnedDocument {
    fn eq(&self, other: &Self) -> bool {
        self == &other.0
    }
}

fn document_within(document: &Document, depth: usize) -> bool {
    document.values().all(|value| within(value, depth))
}

fn within(value: &Value, depth: usize) -> bool {
    match value {
        Value::Object(fields) => depth > 0 && document_within(fields, depth - 1),
        Value::Array(items) => depth > 0 && items.iter().all(|item| within(item, depth - 1)),
        _ => true,
    }
}

enum Children<'a> {
    Object(serde_json::map::Iter<'a>),
    Array(std::slice::Iter<'a, Value>),
}

impl<'a> Children<'a> {
    fn of(value: &'a Value) -> Option<Self> {
        match value {
            Value::Object(fields) => Some(Self::Object(fields.iter())),
            Value::Array(items) => Some(Self::Array(items.iter())),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<(Option<&'a String>, &'a Value)> {
        match self {
            Self::Object(fields) => fields.next().map(|(k, v)| (Some(k), v)),
            Self::Array(items) => items.next().map(|value| (None, value)),
        }
    }
}

pub(crate) fn document_containers_within(document: &Document, limit: usize) -> bool {
    limit > 0 && document_within(document, INLINE_DEPTH.min(limit - 1))
        || containers_within(Children::Object(document.iter()), limit, Children::of)
}

pub(crate) fn nonempty_containers_within(value: &Value, limit: usize) -> bool {
    fn nonempty(value: &Value) -> Option<Children<'_>> {
        match value {
            Value::Object(fields) if !fields.is_empty() => Some(Children::Object(fields.iter())),
            Value::Array(items) if !items.is_empty() => Some(Children::Array(items.iter())),
            _ => None,
        }
    }
    within(value, INLINE_DEPTH.min(limit))
        || nonempty(value).is_none_or(|children| containers_within(children, limit, nonempty))
}

fn containers_within<'a>(
    root: Children<'a>,
    limit: usize,
    child_containers: impl Fn(&'a Value) -> Option<Children<'a>>,
) -> bool {
    if limit == 0 {
        return false;
    }
    let mut stack = vec![root];
    while let Some(frame) = stack.last_mut() {
        if let Some((_, value)) = frame.next() {
            if let Some(children) = child_containers(value) {
                if stack.len() == limit {
                    return false;
                }
                stack.push(children);
            }
        } else {
            stack.pop();
        }
    }
    true
}

fn plain_document(document: &Document, remaining: usize) -> bool {
    document
        .iter()
        .all(|(key, value)| !key.starts_with('\0') && plain_value(value, remaining))
}

fn plain_value(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Object(fields) => remaining > 0 && plain_document(fields, remaining - 1),
        Value::Array(items) => {
            remaining > 0 && items.iter().all(|item| plain_value(item, remaining - 1))
        }
        _ => true,
    }
}

pub(crate) fn history_is_utf8(document: &Document) -> bool {
    history_members_fit(document, |raw| !raw.starts_with('"'))
}

pub(crate) fn history_is_http_json(document: &Document) -> bool {
    history_members_fit(document, |raw| !raw.starts_with('"') && !nonfinite(raw))
}

fn history_members_fit(document: &Document, accept: impl Fn(&str) -> bool) -> bool {
    if plain_document(document, INLINE_DEPTH) {
        return true;
    }
    let mut pending = vec![Children::Object(document.iter())];
    while let Some(children) = pending.last_mut() {
        if let Some((key, value)) = children.next() {
            if key.is_some_and(|key| surrogate_key_literal(key).is_some())
                || history_literal(value).is_some_and(|raw| !accept(raw))
            {
                return false;
            }
            if let Some(children) = Children::of(value) {
                pending.push(children);
            }
        } else {
            pending.pop();
        }
    }
    true
}

pub(crate) fn normalize_history_nonfinite(fields: &mut Document) {
    if plain_document(fields, INLINE_DEPTH) {
        return;
    }
    let mut pending: Vec<_> = fields.values_mut().collect();
    while let Some(value) = pending.pop() {
        if history_literal(value).is_some_and(nonfinite) {
            *value = Value::Null;
        } else {
            match value {
                Value::Object(fields) => pending.extend(fields.values_mut()),
                Value::Array(items) => pending.extend(items),
                _ => (),
            }
        }
    }
}

pub(crate) struct PydanticValue<'a, F>(pub &'a Value, pub F);

impl<F: Formatter + Clone> Serialize for PydanticValue<'_, F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_value(self.0, serializer, self.1.clone(), true)
    }
}

pub(crate) struct JsonValue<'a, F>(pub &'a Value, pub F);

impl<F: Formatter + Clone> Serialize for JsonValue<'_, F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_value(self.0, serializer, self.1.clone(), false)
    }
}

fn serialize_value<S: Serializer, F: Formatter + Clone>(
    value: &Value,
    serializer: S,
    format: F,
    pydantic: bool,
) -> Result<S::Ok, S::Error> {
    if let Some(raw) = history_literal(value) {
        return serialize_fragment(
            if pydantic && nonfinite(raw) {
                "null"
            } else {
                raw
            },
            serializer,
        );
    }
    match Children::of(value) {
        Some(children) if !plain_value(value, INLINE_DEPTH) => {
            serialize_raw(children, serializer, format, pydantic)
        }
        _ => value.serialize(serializer),
    }
}

fn serialize_raw<S: Serializer, F: Formatter + Clone>(
    children: Children<'_>,
    serializer: S,
    format: F,
    pydantic: bool,
) -> Result<S::Ok, S::Error> {
    let mut output = Vec::new();
    write_children(&mut output, children, format, pydantic).map_err(serde::ser::Error::custom)?;
    let text = std::str::from_utf8(&output).expect("JSON formatter emits UTF-8");
    serialize_fragment(text, serializer)
}

pub(crate) fn value_text(value: &Value, format: impl Formatter + Clone) -> String {
    let mut output = Vec::new();
    if let Some(raw) = history_literal(value) {
        return raw.to_owned();
    }
    if let Some(children) = Children::of(value) {
        write_children(&mut output, children, format, false)
            .expect("writing JSON to a Vec cannot fail");
    } else {
        value
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut output,
                format,
            ))
            .expect("writing JSON to a Vec cannot fail");
    }
    String::from_utf8(output).expect("JSON formatter emits UTF-8")
}

pub(crate) fn document_text(document: &Document, format: impl Formatter + Clone) -> String {
    let mut output = Vec::new();
    write_children(
        &mut output,
        Children::Object(document.iter()),
        format,
        false,
    )
    .expect("writing to a Vec cannot fail");
    String::from_utf8(output).expect("JSON formatter emits UTF-8")
}

fn write_children<W: Write, F: Formatter + Clone>(
    out: &mut W,
    root: Children<'_>,
    mut format: F,
    pydantic: bool,
) -> serde_json::Result<()> {
    fn begin<W: Write>(
        format: &mut impl Formatter,
        out: &mut W,
        children: &Children<'_>,
    ) -> std::io::Result<()> {
        match children {
            Children::Object(_) => format.begin_object(out),
            Children::Array(_) => format.begin_array(out),
        }
    }
    let wrap_io = serde_json::Error::io;
    begin(&mut format, out, &root).map_err(wrap_io)?;
    let mut pending = vec![(root, true)];
    while let Some((children, first)) = pending.last_mut() {
        let Some((key, value)) = children.next() else {
            match children {
                Children::Object(_) => format.end_object(out),
                Children::Array(_) => format.end_array(out),
            }
            .map_err(wrap_io)?;
            pending.pop();
            continue;
        };
        if let Some(key) = key {
            format.begin_object_key(out, *first).map_err(wrap_io)?;
            if let Some(raw) = surrogate_key_literal(key) {
                out.write_all(raw.as_bytes()).map_err(wrap_io)?;
            } else {
                logical_key(key).serialize(&mut serde_json::Serializer::with_formatter(
                    &mut *out,
                    format.clone(),
                ))?;
            }
            format.begin_object_value(out).map_err(wrap_io)?;
        } else {
            format.begin_array_value(out, *first).map_err(wrap_io)?;
        }
        *first = false;
        if let Some(raw) = history_literal(value) {
            let raw = if pydantic && nonfinite(raw) {
                "null"
            } else {
                raw
            };
            out.write_all(raw.as_bytes()).map_err(wrap_io)?;
        } else if let Some(children) = Children::of(value) {
            begin(&mut format, out, &children).map_err(wrap_io)?;
            pending.push((children, true));
        } else {
            value.serialize(&mut serde_json::Serializer::with_formatter(
                &mut *out,
                format.clone(),
            ))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::json::AsciiJson;

    #[test]
    fn deep_document_clone_format_compare_and_drop_on_small_stack() {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let depth = 20_000;
                let mut value = Value::String("🦊\n".into());
                for _ in 0..depth {
                    value = Value::Array(vec![Value::Object(Document::from_iter([(
                        "k".into(),
                        value,
                    )]))]);
                }
                let original = OwnedDocument::from(Document::from_iter([("tree".into(), value)]));
                let mut copied = original.clone();
                assert_eq!(original, copied);
                copied.insert("other".into(), true.into());
                assert_ne!(original, copied);
                let value = &copied["tree"];
                let expected = format!(
                    "{}\"\\ud83e\\udd8a\\n\"{}",
                    "[{\"k\": ".repeat(depth),
                    "}]".repeat(depth)
                );
                assert_eq!(value_text(value, AsciiJson::Spaced), expected);
                assert_eq!(
                    serde_json::to_string(&JsonValue(value, AsciiJson::Spaced)).unwrap(),
                    expected
                );
                assert!(!document_containers_within(&copied, 40_000));
                assert!(document_containers_within(&copied, 40_001));
                assert_eq!(
                    format!("{original:?}"),
                    serde_json::to_string(&original).unwrap()
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
