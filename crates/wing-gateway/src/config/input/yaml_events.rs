use std::{collections::HashMap, ffi::CStr, marker::PhantomData, mem::MaybeUninit, slice};

use serde::de::{Deserializer as _, Error as _, Visitor as _};
use serde_json::Value;

use super::{
    Plain, ScalarReader, Tag, YamlKey, YamlMap, YamlValue, legacy_scalar, yaml_12_only_number,
    yaml_scalar,
};

type Error = serde_yaml_ng::Error;

#[derive(Debug)]
pub(in crate::config) struct YamlError {
    pub(in crate::config) location: Option<(u64, u64)>,
    detail: String,
}

impl std::fmt::Display for YamlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl From<Error> for YamlError {
    fn from(error: Error) -> Self {
        Self {
            location: None,
            detail: error.to_string(),
        }
    }
}

pub(in crate::config) fn yaml(bytes: &[u8]) -> Result<(YamlValue, bool), YamlError> {
    let mut parser = Parser::new(bytes)?;
    let mut anchors = HashMap::new();
    let mut collections = Vec::<Collection>::new();
    let mut root = None;
    let mut seen_document = false;
    loop {
        let event = parser.next()?;
        let (value, anchor) = match event.0.type_ {
            unsafe_libyaml::YAML_STREAM_END_EVENT => break,
            unsafe_libyaml::YAML_STREAM_START_EVENT | unsafe_libyaml::YAML_DOCUMENT_END_EVENT => {
                continue;
            }
            unsafe_libyaml::YAML_DOCUMENT_START_EVENT => {
                if std::mem::replace(&mut seen_document, true) {
                    return Err(Error::custom("expected a single YAML document").into());
                }
                continue;
            }
            unsafe_libyaml::YAML_ALIAS_EVENT => {
                // The event owns the anchor string until it is deleted.
                let name =
                    unsafe { event.property(event.0.data.alias.anchor) }.expect("alias name");
                let value = anchors
                    .get(name)
                    .ok_or_else(|| Error::custom("undefined YAML alias"))?;
                let value = match value {
                    Some(value) => YamlValue::clone(value),
                    None => YamlValue::RecursiveAlias(name.to_owned()),
                };
                (value, None)
            }
            unsafe_libyaml::YAML_SCALAR_EVENT => {
                // The scalar event supplies a UTF-8 slice and optional NUL-terminated properties.
                let data = unsafe { event.0.data.scalar };
                let value = unsafe { slice::from_raw_parts(data.value, data.length as usize) };
                let value = str::from_utf8(value).map_err(Error::custom)?;
                let (tag, anchor) =
                    unsafe { (event.property(data.tag), event.property(data.anchor)) };
                reserve(&mut anchors, anchor)?;
                (
                    scalar(
                        value,
                        data.style == unsafe_libyaml::YAML_PLAIN_SCALAR_STYLE,
                        tag,
                    )?,
                    anchor.map(str::to_owned),
                )
            }
            unsafe_libyaml::YAML_MAPPING_START_EVENT
            | unsafe_libyaml::YAML_SEQUENCE_START_EVENT => {
                let mapping = event.0.type_ == unsafe_libyaml::YAML_MAPPING_START_EVENT;
                // The union member matches the parser event kind.
                let (tag, anchor) = unsafe {
                    if mapping {
                        let data = event.0.data.mapping_start;
                        (event.property(data.tag), event.property(data.anchor))
                    } else {
                        let data = event.0.data.sequence_start;
                        (event.property(data.tag), event.property(data.anchor))
                    }
                };
                reserve(&mut anchors, anchor)?;
                collections.push(Collection {
                    anchor: anchor.map(str::to_owned),
                    tag: collection_tag(tag, mapping)?,
                    items: Vec::new(),
                    mapping,
                });
                continue;
            }
            unsafe_libyaml::YAML_MAPPING_END_EVENT | unsafe_libyaml::YAML_SEQUENCE_END_EVENT => {
                let collection = collections
                    .pop()
                    .expect("parser paired collection start and end");
                collection.finish()?
            }
            _ => return Err(Error::custom("unexpected YAML event").into()),
        };
        if let Some(anchor) = anchor {
            anchors.insert(anchor, Some(value.clone()));
        }
        if let Some(parent) = collections.last_mut() {
            parent.items.push(value);
        } else {
            root = Some(value);
        }
    }
    let value = root.unwrap_or(YamlValue::Scalar(Value::Null)).into_node();
    let non_string = matches!(&value, YamlValue::Mapping(map) if map.keys().any(|key| !matches!(key, YamlKey::Text(_))));
    Ok((value, non_string))
}

fn reserve(
    anchors: &mut HashMap<String, Option<YamlValue>>,
    anchor: Option<&str>,
) -> Result<(), Error> {
    if let Some(anchor) = anchor
        && anchors.insert(anchor.to_owned(), None).is_some()
    {
        return Err(Error::custom("duplicate YAML anchor"));
    }
    Ok(())
}

struct Collection {
    anchor: Option<String>,
    tag: Option<Tag>,
    items: Vec<YamlValue>,
    mapping: bool,
}

impl Collection {
    fn finish(self) -> Result<(YamlValue, Option<String>), Error> {
        let value = if self.mapping {
            YamlValue::Mapping(mapping(self.items)?)
        } else {
            YamlValue::List(self.items)
        };
        let value = match self.tag {
            Some(tag) => YamlValue::Tagged(tag, Box::new(value)),
            None => value,
        };
        Ok((value.shared_with_anchor(self.anchor.clone()), self.anchor))
    }
}

fn mapping(items: Vec<YamlValue>) -> Result<YamlMap, Error> {
    let mut map = YamlMap::new();
    let mut merges = Vec::new();
    let mut pairs = items.into_iter();
    while let Some(key) = pairs.next() {
        let value = pairs.next().expect("parser pairs mapping keys and values");
        let key = match key.into_node() {
            YamlValue::Merge => {
                match value.into_node() {
                    YamlValue::List(items) => merges.extend(items),
                    value => merges.push(value),
                }
                continue;
            }
            YamlValue::Scalar(Value::String(key)) => YamlKey::Text(key),
            YamlValue::Scalar(key) => YamlKey::Scalar {
                yaml: yaml_scalar(&key),
                text: match key {
                    Value::Bool(true) => "True".into(),
                    Value::Bool(false) => "False".into(),
                    Value::Null => "None".into(),
                    _ => key.to_string(),
                },
            },
            YamlValue::RawScalar(yaml) => YamlKey::Scalar {
                text: yaml.clone(),
                yaml,
            },
            YamlValue::Tagged(Tag::Binary | Tag::Timestamp, _) => YamlKey::Unsupported,
            _ => return Err(Error::custom("unhashable YAML mapping key")),
        };
        map.insert(key, value);
    }
    for merged in merges {
        let YamlValue::Mapping(entries) = merged.into_node() else {
            return Err(Error::custom("YAML merge must refer to a mapping"));
        };
        for (key, value) in entries {
            map.entry(key).or_insert(value);
        }
    }
    Ok(map)
}

fn collection_tag(tag: Option<&str>, mapping: bool) -> Result<Option<Tag>, Error> {
    Ok(match (tag.and_then(core_tag), mapping) {
        (None, _) if tag.is_none() || tag == Some("!") => None,
        (Some("map"), true) | (Some("seq"), false) => None,
        (Some("set"), true) => Some(Tag::Set),
        (Some("omap"), false) => Some(Tag::Omap),
        (Some("pairs"), false) => Some(Tag::Pairs),
        _ => return Err(Error::custom("unsupported YAML collection tag")),
    })
}

fn core_tag(tag: &str) -> Option<&str> {
    tag.strip_prefix("tag:yaml.org,2002:")
}

fn scalar(value: &str, plain: bool, tag: Option<&str>) -> Result<YamlValue, Error> {
    stacker::maybe_grow(256 * 1024, 1024 * 1024, || {
        resolve_scalar(value, plain, tag)
    })
}

fn resolve_scalar(value: &str, plain: bool, tag: Option<&str>) -> Result<YamlValue, Error> {
    if let Some(tag) = tag.filter(|tag| *tag != "!") {
        return match core_tag(tag) {
            Some("str") => ScalarReader.visit_str(value),
            Some("binary" | "timestamp") => Ok(YamlValue::Tagged(
                if core_tag(tag) == Some("binary") {
                    Tag::Binary
                } else {
                    Tag::Timestamp
                },
                Box::new(ScalarReader.visit_str::<Error>(value)?),
            )),
            Some("merge") => Ok(YamlValue::Merge),
            Some(tag @ ("int" | "bool" | "float" | "null")) => {
                if let Some(result) = plain_scalar(value)
                    && result.as_ref().is_ok_and(|result| matches_tag(tag, result))
                {
                    return result;
                }
                let source = format!("!!{tag} {}", Value::String(value.to_owned()));
                let result =
                    serde_yaml_ng::Deserializer::from_str(&source).deserialize_any(ScalarReader)?;
                if matches_tag(tag, &result) {
                    Ok(result)
                } else {
                    Err(Error::custom("invalid scalar for its YAML tag"))
                }
            }
            _ => Err(Error::custom("unsupported YAML scalar tag")),
        };
    }
    if !plain || yaml_12_only_number(value) {
        return ScalarReader.visit_str(value);
    }
    if let Some(result) = plain_scalar(value) {
        return result;
    }
    if value.is_empty() {
        return ScalarReader.visit_unit();
    }
    // Resolve only scalar tokens here. Collection syntax has already been parsed by libyaml.
    let first = value.as_bytes()[0];
    if first.is_ascii_digit()
        || matches!(
            first,
            b'+' | b'-' | b'.' | b'~' | b't' | b'T' | b'f' | b'F' | b'n' | b'N'
        )
    {
        let parsed = serde_yaml_ng::Deserializer::from_str(value).deserialize_any(ScalarReader);
        if matches!(&parsed, Ok(result) if !matches!(result, YamlValue::Scalar(Value::String(_)))) {
            return parsed;
        }
    }
    ScalarReader.visit_str(value)
}

fn matches_tag(tag: &str, value: &YamlValue) -> bool {
    match (tag, value) {
        ("int", YamlValue::Scalar(Value::Number(number))) => !number.is_f64(),
        ("int", YamlValue::RawScalar(text)) => super::super::extension::decimal(text).is_some(),
        ("float", YamlValue::Scalar(Value::Number(number))) => number.is_f64(),
        ("float", YamlValue::RawScalar(text)) => {
            super::super::provider_values::yaml_delay(text).is_some()
        }
        ("bool", YamlValue::Scalar(Value::Bool(_))) | ("null", YamlValue::Scalar(Value::Null)) => {
            true
        }
        _ => false,
    }
}

fn plain_scalar(value: &str) -> Option<Result<YamlValue, Error>> {
    Some(match legacy_scalar(value)? {
        Plain::Bool(value) => ScalarReader.visit_bool(value),
        Plain::Integer(value) => ScalarReader.visit_i128(value),
        Plain::Float(value) => ScalarReader.visit_f64(value),
        Plain::RawScalar => Ok(YamlValue::RawScalar(value.to_owned())),
        Plain::Merge => Ok(YamlValue::Merge),
    })
}

struct Parser<'a>(
    Box<MaybeUninit<unsafe_libyaml::yaml_parser_t>>,
    PhantomData<&'a [u8]>,
);

impl<'a> Parser<'a> {
    fn new(input: &'a [u8]) -> Result<Self, Error> {
        str::from_utf8(input).map_err(Error::custom)?;
        let mut parser = Box::new(MaybeUninit::uninit());
        // The boxed parser stays at a fixed address and the borrowed input outlives it.
        unsafe {
            if unsafe_libyaml::yaml_parser_initialize(parser.as_mut_ptr()).fail {
                return Err(Error::custom("could not initialize YAML parser"));
            }
            unsafe_libyaml::yaml_parser_set_encoding(
                parser.as_mut_ptr(),
                unsafe_libyaml::YAML_UTF8_ENCODING,
            );
            unsafe_libyaml::yaml_parser_set_input_string(
                parser.as_mut_ptr(),
                input.as_ptr(),
                input.len() as u64,
            );
        }
        Ok(Self(parser, PhantomData))
    }

    fn next(&mut self) -> Result<Event, YamlError> {
        let mut event = MaybeUninit::uninit();
        // On success libyaml initializes the event and transfers ownership to the caller.
        unsafe {
            if unsafe_libyaml::yaml_parser_parse(self.0.as_mut_ptr(), event.as_mut_ptr()).fail {
                let parser = &*self.0.as_ptr();
                let detail = if parser.problem.is_null() {
                    "libyaml could not parse the document".to_owned()
                } else {
                    CStr::from_ptr(parser.problem)
                        .to_string_lossy()
                        .into_owned()
                };
                return Err(YamlError {
                    location: Some((parser.problem_mark.line + 1, parser.problem_mark.column + 1)),
                    detail,
                });
            }
            Ok(Event(event.assume_init()))
        }
    }
}

impl Drop for Parser<'_> {
    fn drop(&mut self) {
        // A Parser is only constructed after successful initialization.
        unsafe { unsafe_libyaml::yaml_parser_delete(self.0.as_mut_ptr()) }
    }
}

struct Event(unsafe_libyaml::yaml_event_t);

impl Drop for Event {
    fn drop(&mut self) {
        // Each successful parse hands this wrapper exactly one owned event.
        unsafe { unsafe_libyaml::yaml_event_delete(&mut self.0) }
    }
}

impl Event {
    unsafe fn property(&self, pointer: *const u8) -> Option<&str> {
        // The pointer is an optional NUL-terminated property owned by this event.
        (!pointer.is_null()).then(|| {
            unsafe { CStr::from_ptr(pointer.cast()) }
                .to_str()
                .expect("UTF-8 YAML property")
        })
    }
}
