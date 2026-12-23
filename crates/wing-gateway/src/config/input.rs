use std::{
    borrow::Cow,
    cell::Cell,
    collections::HashMap,
    fmt,
    fs::{File, Metadata, OpenOptions, Permissions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use indexmap::IndexMap;
use serde::de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};
use yaml_edit::{YamlFile, YamlNode};

pub(super) const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

pub(super) const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_LEGACY_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct ConfigFile {
    pub bytes: Option<Vec<u8>>,
    pub fingerprint: String,
    pub permissions: Permissions,
}

pub(super) fn config_file(path: &Path) -> io::Result<Option<ConfigFile>> {
    let mut bytes = Some(Vec::new());
    scan_config(path, |chunk| {
        if let Some(buffer) = &mut bytes {
            if buffer.len() + chunk.len() <= MAX_DOCUMENT_BYTES {
                buffer.extend_from_slice(chunk);
            } else {
                bytes = None;
            }
        }
        Ok(())
    })
    .map(|file| {
        file.map(|(fingerprint, permissions)| ConfigFile {
            bytes,
            fingerprint,
            permissions,
        })
    })
}

pub(super) fn config_fingerprint(path: &Path) -> io::Result<String> {
    scan_config(path, |_| Ok(()))
        .map(|file| file.map_or_else(|| "absent".into(), |(fingerprint, _)| fingerprint))
}

pub(super) fn scan_config(
    path: &Path,
    mut consume: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Option<(String, Permissions)>> {
    let (mut file, metadata) = match open_regular(path) {
        Ok(open) => open,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.len() > MAX_LEGACY_BYTES as u64 {
        return Err(config_too_large());
    }
    let mut digest = Sha256::new();
    let mut total = 0;
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count;
        if total > MAX_LEGACY_BYTES {
            return Err(config_too_large());
        }
        digest.update(&buffer[..count]);
        consume(&buffer[..count])?;
    }
    Ok(Some((hex_digest(digest), metadata.permissions())))
}

pub(super) fn fingerprint(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    hex_digest(digest)
}

fn hex_digest(digest: Sha256) -> String {
    use std::fmt::Write;

    let mut hex = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(hex, "{byte:02x}").expect("write to a string");
    }
    hex
}

fn config_too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "configuration exceeds the 64 MiB file limit",
    )
}

pub(super) fn read_file(path: &Path, limit: usize) -> io::Result<(Vec<u8>, std::fs::Metadata)> {
    let (file, metadata) = open_regular(path)?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds the byte limit",
        ));
    }
    Ok((bytes, metadata))
}

fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok((file, metadata))
}

pub(super) fn expand_home(path: &Path, home: &Path) -> io::Result<PathBuf> {
    let mut parts = path.components();
    let Some(std::path::Component::Normal(first)) = parts.next() else {
        return Ok(path.to_owned());
    };
    let Some(account) = first.as_encoded_bytes().strip_prefix(b"~") else {
        return Ok(path.to_owned());
    };
    let root = if account.is_empty() {
        home.to_owned()
    } else {
        account_home(account)?
    };
    let rest = parts.as_path();
    Ok(if rest.as_os_str().is_empty() {
        root
    } else {
        root.join(rest)
    })
}

#[cfg(unix)]
fn account_home(account: &[u8]) -> io::Result<PathBuf> {
    use std::{
        ffi::{CStr, CString, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
        ptr,
    };
    let account =
        CString::new(account).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut record = MaybeUninit::<libc::passwd>::uninit();
    let mut result = ptr::null_mut();
    // POSIX writes a passwd record only on success. Its strings borrow `buffer`.
    let status = unsafe {
        libc::getpwnam_r(
            account.as_ptr(),
            record.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if result.is_null() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    // A successful lookup points to the initialized record and a NUL-terminated directory.
    let directory = unsafe { record.assume_init().pw_dir };
    if directory.is_null() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let path = unsafe { CStr::from_ptr(directory) };
    if path.to_bytes().is_empty() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(unix))]
fn account_home(_: &[u8]) -> io::Result<PathBuf> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum YamlValue {
    Scalar(Value),
    List(Vec<YamlValue>),
    Mapping(YamlMap),
    RawScalar(String),
    Tagged(Tag, Box<YamlValue>),
    Merge,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Tag {
    Binary,
    Timestamp,
    Set,
    Omap,
    Pairs,
}

pub(super) type YamlMap = IndexMap<YamlKey, YamlValue>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum YamlKey {
    Text(String),
    Scalar { yaml: String, text: String },
    Unsupported,
}

impl YamlValue {
    pub(super) fn json(self) -> Value {
        match self {
            Self::Scalar(value) => value,
            Self::List(list) => Value::Array(list.into_iter().map(Self::json).collect()),
            Self::Mapping(map) => Value::Object(
                map.into_iter()
                    .filter_map(|(key, value)| match key {
                        YamlKey::Text(key) => Some((key, value.json())),
                        _ => None,
                    })
                    .collect(),
            ),
            Self::Tagged(..) | Self::RawScalar(_) | Self::Merge => Value::Null,
        }
    }
}

pub(super) fn yaml(bytes: &[u8]) -> Result<(YamlValue, bool), serde_yaml_ng::Error> {
    let original =
        std::str::from_utf8(bytes).map_err(<serde_yaml_ng::Error as de::Error>::custom)?;
    let source = source_for_serde(original)?;
    let remaining = Cell::new(65_536);
    let non_string_top_key = Cell::new(false);
    // The CST supplies plain-scalar spans. Serde decodes the values and caps alias expansion.
    let mut styles = HashMap::new();
    walk_yaml(&source, &mut |node| {
        if let YamlNode::Scalar(_) = node {
            let range = node.byte_range();
            if let Some(raw) = source.get(range.start as usize..range.end as usize)
                && let Some(style) = legacy_scalar(raw.trim())
            {
                styles.insert(
                    range.start as usize + raw.len() - raw.trim_start().len(),
                    style,
                );
            }
        }
    });
    let reader = YamlReader {
        remaining: &remaining,
        non_string_top_key: &non_string_top_key,
        source_start: source.as_ptr() as usize,
        styles: &styles,
        top: true,
    };
    let value = reader.deserialize(serde_yaml_ng::Deserializer::from_str(&source))?;
    Ok((value, non_string_top_key.get()))
}

#[derive(Clone, Copy)]
enum Plain {
    Bool(bool),
    RawScalar,
    Merge,
    Integer(i128),
    Float(f64),
}

fn walk_yaml(source: &str, visit: &mut impl FnMut(&YamlNode)) {
    let file = YamlFile::parse(source).tree();
    for doc in file.documents() {
        if let Some(node) = doc
            .as_mapping()
            .map(YamlNode::Mapping)
            .or_else(|| doc.as_sequence().map(YamlNode::Sequence))
            .or_else(|| doc.as_scalar().map(YamlNode::Scalar))
            .or_else(|| doc.as_tagged().map(YamlNode::TaggedNode))
        {
            visit_yaml(node, visit);
        }
    }
}

fn visit_yaml(node: YamlNode, visit: &mut impl FnMut(&YamlNode)) {
    visit(&node);
    match node {
        YamlNode::Mapping(mapping) => {
            for entry in mapping.entries() {
                for node in [entry.key_node(), entry.value_node()].into_iter().flatten() {
                    visit_yaml(node, visit);
                }
            }
        }
        YamlNode::Sequence(sequence) => {
            for item in sequence.values() {
                visit_yaml(item, visit);
            }
        }
        YamlNode::TaggedNode(tagged) => {
            if let Some(node) = tagged
                .as_mapping()
                .map(YamlNode::Mapping)
                .or_else(|| tagged.as_sequence().map(YamlNode::Sequence))
            {
                visit_yaml(node, visit);
            }
        }
        YamlNode::Scalar(_) | YamlNode::Alias(_) => {}
    }
}

fn source_for_serde(source: &str) -> Result<Cow<'_, str>, serde_yaml_ng::Error> {
    let mut edits = Vec::new();
    let mut unknown_tag = false;
    walk_yaml(source, &mut |node| {
        let range = node.byte_range();
        let Some(raw) = source.get(range.start as usize..range.end as usize) else {
            return;
        };
        let value = raw.trim();
        let start = range.start as usize + raw.len() - raw.trim_start().len();
        match node {
            YamlNode::TaggedNode(tagged) => {
                let replacement = match tagged.resolved_tag().as_deref() {
                    Some("!!binary") => "!wing-settings-binary",
                    Some("!!timestamp") => "!wing-settings-timestamp",
                    Some("!!set") => "!wing-settings-set",
                    Some("!!omap") => "!wing-settings-omap",
                    Some("!!pairs") => "!wing-settings-pairs",
                    Some(
                        "!!str" | "!!int" | "!!bool" | "!!float" | "!!null" | "!!map" | "!!seq",
                    ) => return,
                    _ => {
                        unknown_tag = true;
                        return;
                    }
                };
                if let Some(tag) = tagged.tag()
                    && value.starts_with(&tag)
                {
                    edits.push((start, start + tag.len(), replacement.to_owned()));
                } else {
                    unknown_tag = true;
                }
            }
            YamlNode::Scalar(_) if matches!(legacy_integer(value), Some(Plain::RawScalar)) => {
                edits.push((
                    start,
                    start + value.len(),
                    format!("!wing-settings-integer {}", Value::String(value.to_owned())),
                ));
            }
            YamlNode::Scalar(_) if yaml_12_only_number(value) => {
                edits.push((
                    start,
                    start + value.len(),
                    Value::String(value.to_owned()).to_string(),
                ));
            }
            _ => {}
        }
    });
    if unknown_tag {
        return Err(de::Error::custom("unsupported YAML tag"));
    }
    if edits.is_empty() {
        return Ok(Cow::Borrowed(source));
    }
    let mut normalized = String::with_capacity(source.len());
    let mut copied = 0;
    edits.sort_unstable_by_key(|(start, _, _)| *start);
    for (start, end, replacement) in edits {
        if start < copied || !source.is_char_boundary(end) {
            return Err(de::Error::custom("invalid YAML scalar span"));
        }
        normalized.push_str(&source[copied..start]);
        normalized.push_str(&replacement);
        copied = end;
    }
    normalized.push_str(&source[copied..]);
    Ok(Cow::Owned(normalized))
}

fn yaml_12_only_number(value: &str) -> bool {
    static NUMBER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex = NUMBER.get_or_init(|| {
        regex::Regex::new(
            r"^(?:[+-]?(?:0o[0-7]+|0[0-9]*[89][0-9]*|[0-9]+[eE][+-]?[0-9]+|[0-9]*\.[0-9]*[eE][0-9]+)|[+-]\.[0-9]+(?:[eE][+-]?[0-9]+)?)$",
        )
        .expect("YAML 1.2 numeric forms absent from PyYAML")
    });
    regex.is_match(value)
}

fn legacy_scalar(value: &str) -> Option<Plain> {
    match value {
        "off" | "Off" | "OFF" | "no" | "No" | "NO" => Some(Plain::Bool(false)),
        "on" | "On" | "ON" | "yes" | "Yes" | "YES" => Some(Plain::Bool(true)),
        "<<" => Some(Plain::Merge),
        _ => {
            static TIMESTAMP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let timestamp = TIMESTAMP.get_or_init(|| {
                regex::Regex::new(concat!(
                    r"^(?:[0-9]{4}-[0-9]{2}-[0-9]{2}|",
                    r"[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(?:[Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}",
                    r"(?:\.[0-9]*)?(?:[ \t]*(?:Z|[+-][0-9]{1,2}(?::[0-9]{2})?))?)$"
                ))
                .expect("YAML 1.1 timestamp pattern")
            });
            if timestamp.is_match(value) {
                return Some(Plain::RawScalar);
            }
            sexagesimal(value)
                .or_else(|| legacy_integer(value))
                .or_else(|| underscored_float(value))
        }
    }
}

fn sexagesimal(value: &str) -> Option<Plain> {
    static NUMBER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let matcher = NUMBER.get_or_init(|| {
        regex::Regex::new(r"^([+-]?)([0-9][0-9_]*(?::[0-5]?[0-9])+)(\.[0-9_]*)?$")
            .expect("PyYAML sexagesimal number")
    });
    let captures = matcher.captures(value)?;
    let digits = captures.get(2)?.as_str();
    let negative = &captures[1] == "-";
    let magnitude = digits.split(':').try_fold(0_i128, |sum, part| {
        sum.checked_mul(60)?
            .checked_add(part.replace('_', "").parse().ok()?)
    });
    if let Some(fraction) = captures.get(3) {
        let Some(integer) = magnitude else {
            return Some(Plain::RawScalar);
        };
        let text = format!(
            "{}{integer}{}",
            &captures[1],
            fraction.as_str().replace('_', "")
        );
        return text.parse().ok().map(Plain::Float);
    }
    if digits.starts_with('0') {
        return None;
    }
    Some(magnitude.map_or(Plain::RawScalar, |int| {
        Plain::Integer(if negative { -int } else { int })
    }))
}

fn legacy_integer(value: &str) -> Option<Plain> {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    let (digits, radix) = if let Some(binary) = digits.strip_prefix("0b") {
        (binary, 2)
    } else if let Some(hex) = digits.strip_prefix("0x") {
        (hex, 16)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (digits, 8)
    } else if digits.contains('_') || digits.len() >= 39 {
        (digits, 10)
    } else {
        return None;
    };
    if !digits.chars().any(|ch| ch.is_digit(radix))
        || !digits.chars().all(|ch| ch == '_' || ch.is_digit(radix))
    {
        return None;
    }
    let magnitude = i128::from_str_radix(&digits.replace('_', ""), radix);
    Some(magnitude.map_or(Plain::RawScalar, |int| {
        Plain::Integer(if value.starts_with('-') { -int } else { int })
    }))
}

fn underscored_float(value: &str) -> Option<Plain> {
    if !value.contains('_') {
        return None;
    }
    static FLOAT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let float = FLOAT.get_or_init(|| {
        regex::Regex::new(r"^(?:[-+]?[0-9][0-9_]*\.[0-9_]*|\.[0-9][0-9_]*)(?:[eE][-+][0-9]+)?$")
            .expect("PyYAML decimal number")
    });
    float
        .is_match(value)
        .then(|| value.replace('_', "").parse().ok().map(Plain::Float))
        .flatten()
}

#[derive(Clone, Copy)]
struct YamlReader<'a> {
    remaining: &'a Cell<usize>,
    non_string_top_key: &'a Cell<bool>,
    source_start: usize,
    styles: &'a HashMap<usize, Plain>,
    top: bool,
}

impl<'de> DeserializeSeed<'de> for YamlReader<'_> {
    type Value = YamlValue;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<YamlValue, D::Error> {
        let capacity = self
            .remaining
            .get()
            .checked_sub(1)
            .ok_or_else(|| de::Error::custom("expanded YAML exceeds the node limit"))?;
        self.remaining.set(capacity);
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for YamlReader<'_> {
    type Value = YamlValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML data value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(Value::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<YamlValue, E> {
        self.visit_unit()
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(value.into()))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(value.into()))
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> Result<YamlValue, E> {
        if let Ok(value) = i64::try_from(value) {
            return self.visit_i64(value);
        }
        if let Ok(value) = u64::try_from(value) {
            return self.visit_u64(value);
        }
        Ok(YamlValue::RawScalar(value.to_string()))
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<YamlValue, E> {
        Ok(u64::try_from(value).map_or_else(
            |_| YamlValue::RawScalar(value.to_string()),
            |value| YamlValue::Scalar(value.into()),
        ))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<YamlValue, E> {
        Ok(serde_json::Number::from_f64(value).map_or_else(
            || {
                let text = if value.is_nan() {
                    ".nan"
                } else if value.is_sign_negative() {
                    "-.inf"
                } else {
                    ".inf"
                };
                YamlValue::RawScalar(text.into())
            },
            |value| YamlValue::Scalar(Value::Number(value)),
        ))
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<YamlValue, E> {
        let style = (value.as_ptr() as usize)
            .checked_sub(self.source_start)
            .and_then(|offset| self.styles.get(&offset));
        match style {
            Some(Plain::Bool(value)) => self.visit_bool(*value),
            Some(Plain::Integer(value)) => self.visit_i128(*value),
            Some(Plain::Float(value)) => self.visit_f64(*value),
            Some(Plain::RawScalar) => Ok(YamlValue::RawScalar(value.to_owned())),
            Some(Plain::Merge) => Ok(YamlValue::Merge),
            None => self.visit_str(value),
        }
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<YamlValue, E> {
        let available = self
            .remaining
            .get()
            .checked_sub(value.len().div_ceil(64))
            .ok_or_else(|| E::custom("expanded YAML exceeds the scalar byte limit"))?;
        self.remaining.set(available);
        Ok(YamlValue::Scalar(Value::String(value.to_owned())))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<YamlValue, A::Error> {
        let nested = Self { top: false, ..self };
        let mut items = Vec::new();
        while let Some(value) = seq.next_element_seed(nested)? {
            items.push(value);
        }
        Ok(YamlValue::List(items))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<YamlValue, A::Error> {
        let (tag, variant) = data.variant::<String>()?;
        let (tag, value) = match tag.as_str() {
            "wing-settings-integer" => {
                let value: String = variant.newtype_variant()?;
                self.visit_str::<A::Error>(&value)?;
                return Ok(YamlValue::RawScalar(value));
            }
            "wing-settings-binary" | "wing-settings-timestamp" => {
                let text: String = variant.newtype_variant()?;
                let tag = if tag == "wing-settings-binary" {
                    Tag::Binary
                } else {
                    Tag::Timestamp
                };
                (tag, self.visit_str::<A::Error>(&text)?)
            }
            "wing-settings-set" => (
                Tag::Set,
                variant.newtype_variant_seed(Self { top: false, ..self })?,
            ),
            "wing-settings-omap" => (
                Tag::Omap,
                variant.newtype_variant_seed(Self { top: false, ..self })?,
            ),
            "wing-settings-pairs" => (
                Tag::Pairs,
                variant.newtype_variant_seed(Self { top: false, ..self })?,
            ),
            _ => return Err(de::Error::custom("unsupported YAML tag")),
        };
        Ok(YamlValue::Tagged(tag, Box::new(value)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<YamlValue, A::Error> {
        let nested = Self { top: false, ..self };
        let mut object = IndexMap::new();
        let mut merges = Vec::new();
        while let Some(key) = map.next_key_seed(nested)? {
            let value = map.next_value_seed(nested)?;
            let key = match key {
                YamlValue::Merge => {
                    merges.extend(merge_maps(value)?);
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
                _ => YamlKey::Unsupported,
            };
            if self.top && !matches!(key, YamlKey::Text(_)) {
                self.non_string_top_key.set(true);
            }
            object.insert(key, value);
        }
        for merged in merges {
            for (key, value) in merged {
                if self.top && !matches!(key, YamlKey::Text(_)) {
                    self.non_string_top_key.set(true);
                }
                object.entry(key).or_insert(value);
            }
        }
        Ok(YamlValue::Mapping(object))
    }
}

fn merge_maps<E: de::Error>(value: YamlValue) -> Result<Vec<YamlMap>, E> {
    let mapping = |value| match value {
        YamlValue::Mapping(object) => Ok(object),
        _ => Err(E::custom("YAML merge must refer to a mapping")),
    };
    match value {
        YamlValue::List(seq) => seq.into_iter().map(mapping).collect(),
        value => Ok(vec![mapping(value)?]),
    }
}

// Python YAML recognizes scientific notation as a float only with a decimal point and signed exponent.
pub(super) fn yaml_scalar(value: &Value) -> String {
    let text = value.to_string();
    if let Value::Number(number) = value
        && number.is_f64()
        && let Some((mantissa, exponent)) = text.split_once('e')
    {
        let dot = if mantissa.contains('.') { "" } else { ".0" };
        let sign = if exponent.starts_with(['+', '-']) {
            ""
        } else {
            "+"
        };
        return format!("{mantissa}{dot}e{sign}{exponent}");
    }
    text
}
