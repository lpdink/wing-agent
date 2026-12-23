use std::{
    cell::Cell,
    collections::HashMap,
    fmt,
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};

use indexmap::IndexMap;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use yaml_edit::{YamlFile, YamlNode};

pub(super) const MAX_CONFIG_BYTES: usize = 1024 * 1024;

pub(super) fn read_file(path: &Path, limit: usize) -> io::Result<(Vec<u8>, std::fs::Metadata)> {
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

pub(super) enum YamlValue {
    Scalar(Value),
    List(Vec<YamlValue>),
    Mapping(IndexMap<String, YamlValue>),
    Unsupported,
    Merge,
}

impl YamlValue {
    pub(super) fn json(self) -> Value {
        match self {
            Self::Scalar(value) => value,
            Self::List(list) => Value::Array(list.into_iter().map(Self::json).collect()),
            Self::Mapping(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, value.json()))
                    .collect(),
            ),
            Self::Unsupported | Self::Merge => Value::Null,
        }
    }
}

pub(super) fn yaml(bytes: &[u8]) -> Result<(YamlValue, bool), serde_yaml_ng::Error> {
    let remaining = Cell::new(65_536);
    let non_string_top_key = Cell::new(false);
    // The CST supplies plain-scalar spans. Serde supplies decoded values and enforces the expansion budget.
    let styles = std::str::from_utf8(bytes)
        .ok()
        .map(plain_scalar_types)
        .unwrap_or_default();
    let reader = YamlReader {
        remaining: &remaining,
        non_string_top_key: &non_string_top_key,
        source_start: bytes.as_ptr() as usize,
        styles: &styles,
        top: true,
    };
    let value = reader.deserialize(serde_yaml_ng::Deserializer::from_slice(bytes))?;
    Ok((value, non_string_top_key.get()))
}

#[derive(Clone, Copy)]
enum Plain {
    Bool(bool),
    Unsupported,
    Merge,
    Integer(i64),
}

fn plain_scalar_types(source: &str) -> HashMap<usize, Plain> {
    let file = YamlFile::parse(source).tree();
    let mut styles = HashMap::new();
    let root = file.documents().flat_map(|doc| {
        doc.as_mapping()
            .map(YamlNode::Mapping)
            .or_else(|| doc.as_sequence().map(YamlNode::Sequence))
            .or_else(|| doc.as_scalar().map(YamlNode::Scalar))
    });
    for node in root {
        collect_styles(node, source, &mut styles);
    }
    styles
}

fn collect_styles(node: YamlNode, source: &str, styles: &mut HashMap<usize, Plain>) {
    match node {
        YamlNode::Mapping(mapping) => {
            for entry in mapping.entries() {
                if let Some(key) = entry.key_node() {
                    collect_styles(key, source, styles);
                }
                if let Some(value) = entry.value_node() {
                    collect_styles(value, source, styles);
                }
            }
        }
        YamlNode::Sequence(sequence) => {
            for item in sequence.values() {
                collect_styles(item, source, styles);
            }
        }
        YamlNode::Scalar(scalar) => {
            let range = scalar.byte_range();
            let Some(text) = source.get(range.start as usize..range.end as usize) else {
                return;
            };
            let start = range.start as usize + text.len() - text.trim_start().len();
            if let Some(style) = legacy_scalar(text.trim()) {
                styles.insert(start, style);
            }
        }
        YamlNode::Alias(_) | YamlNode::TaggedNode(_) => {}
    }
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
                return Some(Plain::Unsupported);
            }
            let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
            if digits.len() > 1
                && digits.starts_with('0')
                && digits.bytes().all(|b| matches!(b, b'0'..=b'7' | b'_'))
            {
                let magnitude = i64::from_str_radix(&digits.replace('_', ""), 8).ok()?;
                return Some(Plain::Integer(if value.starts_with('-') {
                    -magnitude
                } else {
                    magnitude
                }));
            }
            None
        }
    }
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
        Ok(
            i64::try_from(value).map_or(YamlValue::Unsupported, |value| {
                YamlValue::Scalar(value.into())
            }),
        )
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<YamlValue, E> {
        Ok(
            u64::try_from(value).map_or(YamlValue::Unsupported, |value| {
                YamlValue::Scalar(value.into())
            }),
        )
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<YamlValue, E> {
        Ok(
            serde_json::Number::from_f64(value).map_or(YamlValue::Unsupported, |value| {
                YamlValue::Scalar(Value::Number(value))
            }),
        )
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<YamlValue, E> {
        let style = (value.as_ptr() as usize)
            .checked_sub(self.source_start)
            .and_then(|offset| self.styles.get(&offset));
        match style {
            Some(Plain::Bool(value)) => self.visit_bool(*value),
            Some(Plain::Integer(value)) => self.visit_i64(*value),
            Some(Plain::Unsupported) => Ok(YamlValue::Unsupported),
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

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<YamlValue, A::Error> {
        let nested = Self { top: false, ..self };
        let mut object = IndexMap::new();
        let mut merges = Vec::new();
        while let Some(key) = map.next_key_seed(nested)? {
            let value = map.next_value_seed(nested)?;
            match key {
                YamlValue::Merge => merges.extend(merge_maps(value)?),
                YamlValue::Scalar(Value::String(key)) => {
                    object.insert(key, value);
                }
                _ if self.top => self.non_string_top_key.set(true),
                _ => {}
            }
        }
        for merged in merges {
            for (key, value) in merged {
                object.entry(key).or_insert(value);
            }
        }
        Ok(YamlValue::Mapping(object))
    }
}

fn merge_maps<E: de::Error>(value: YamlValue) -> Result<Vec<IndexMap<String, YamlValue>>, E> {
    let mapping = |value| match value {
        YamlValue::Mapping(object) => Ok(object),
        _ => Err(E::custom("YAML merge must refer to a mapping")),
    };
    match value {
        YamlValue::List(seq) => seq.into_iter().map(mapping).collect(),
        value => Ok(vec![mapping(value)?]),
    }
}
