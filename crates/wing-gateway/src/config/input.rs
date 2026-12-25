use std::{
    collections::HashSet,
    fmt,
    fs::{File, Metadata, OpenOptions, Permissions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use indexmap::IndexMap;
use serde::de::{self, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};

mod yaml_events;
pub(super) use yaml_events::yaml;

pub(super) struct ConfigFile {
    pub bytes: Vec<u8>,
    pub fingerprint: String,
    pub permissions: Permissions,
}

pub(super) fn config_file(path: &Path) -> io::Result<Option<ConfigFile>> {
    let mut bytes = Vec::new();
    scan_config(path, |chunk| {
        bytes.extend_from_slice(chunk);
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
    let mut digest = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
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

pub(super) fn read_file(path: &Path) -> io::Result<(Vec<u8>, Metadata)> {
    let (mut file, metadata) = open_regular(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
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

pub(super) fn home_dir() -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            return Ok(home.into());
        }
        passwd_home(None)
    }
    #[cfg(not(unix))]
    dirs::home_dir().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

#[cfg(unix)]
fn account_home(account: &[u8]) -> io::Result<PathBuf> {
    let account = std::ffi::CString::new(account)?;
    passwd_home(Some(&account))
}

#[cfg(unix)]
fn passwd_home(account: Option<&std::ffi::CStr>) -> io::Result<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
        ptr,
    };

    let mut buffer = vec![0_u8; 4096];
    let mut record = MaybeUninit::<libc::passwd>::uninit();
    let mut result = ptr::null_mut();
    loop {
        let bytes = buffer.as_mut_ptr().cast();
        // POSIX fills the caller's record and backs its strings with this buffer.
        let status = unsafe {
            if let Some(account) = account {
                libc::getpwnam_r(
                    account.as_ptr(),
                    record.as_mut_ptr(),
                    bytes,
                    buffer.len(),
                    &mut result,
                )
            } else {
                libc::getpwuid_r(
                    libc::getuid(),
                    record.as_mut_ptr(),
                    bytes,
                    buffer.len(),
                    &mut result,
                )
            }
        };
        match status {
            0 => break,
            libc::ERANGE => {
                let growth = buffer.len();
                let next = growth
                    .checked_mul(2)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
                buffer.try_reserve_exact(growth).map_err(io::Error::other)?;
                buffer.resize(next, 0);
            }
            error => return Err(io::Error::from_raw_os_error(error)),
        }
    }
    if result.is_null() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    // The record is initialized and its NUL-terminated directory is valid until buffer drop.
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

#[derive(Clone, Debug)]
pub(super) enum YamlValue {
    Scalar(Value),
    List(Vec<YamlValue>),
    Mapping(YamlMap),
    RawScalar(String),
    Tagged(Tag, Box<YamlValue>),
    Merge,
    RecursiveAlias(String),
    Shared(Shared),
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
    pub(super) fn shared(self) -> Self {
        self.shared_with_anchor(None)
    }

    fn shared_with_anchor(self, anchor: Option<String>) -> Self {
        Self::Shared(Shared {
            value: Some(Arc::new(self)),
            anchor: anchor.map(Arc::from),
        })
    }

    pub(super) fn anchor(&self) -> Option<&str> {
        match self {
            Self::Shared(node) => node.anchor.as_deref(),
            _ => None,
        }
    }

    pub(super) fn shared_id(&self) -> Option<usize> {
        match self {
            Self::Shared(value) => Some(value.id()),
            _ => None,
        }
    }

    pub(super) fn get(&self) -> &Self {
        match self {
            Self::Shared(node) => node.value.as_deref().expect("live YAML node"),
            value => value,
        }
    }

    pub(super) fn get_mut(&mut self) -> &mut Self {
        match self {
            Self::Shared(node) => Arc::make_mut(node.value.as_mut().expect("live YAML node")),
            value => value,
        }
    }

    pub(super) fn from_json(value: Value) -> Self {
        match value {
            Value::Object(map) => Self::Mapping(
                map.into_iter()
                    .map(|(key, value)| (YamlKey::Text(key), Self::from_json(value)))
                    .collect(),
            ),
            Value::Array(items) => Self::List(items.into_iter().map(Self::from_json).collect()),
            value => Self::Scalar(value),
        }
    }

    pub(super) fn into_node(self) -> Self {
        match self {
            Self::Shared(mut node) => {
                let inner = node.value.take().expect("live YAML node");
                Arc::unwrap_or_clone(inner)
            }
            value => value,
        }
    }

    #[cfg(test)]
    pub(super) fn json(self) -> Value {
        match self.into_node() {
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
            Self::Tagged(..) | Self::RawScalar(_) | Self::Merge | Self::RecursiveAlias(_) => {
                Value::Null
            }
            Self::Shared(_) => unreachable!("one shared edge"),
        }
    }
}

#[derive(Clone)]
pub(super) struct Shared {
    value: Option<Arc<YamlValue>>,
    anchor: Option<Arc<str>>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<YAML collection>")
    }
}

impl Shared {
    pub(super) fn id(&self) -> usize {
        Arc::as_ptr(self.value.as_ref().expect("live YAML node")) as usize
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(node) = self.value.take().and_then(Arc::into_inner) {
            let mut pending = vec![node];
            while let Some(node) = pending.pop() {
                match node {
                    YamlValue::List(items) => pending.extend(items),
                    YamlValue::Mapping(map) => pending.extend(map.into_values()),
                    YamlValue::Tagged(_, nested) => pending.push(*nested),
                    YamlValue::Shared(mut nested) => {
                        pending.extend(nested.value.take().and_then(Arc::into_inner));
                    }
                    _ => (),
                }
            }
        }
    }
}

impl PartialEq for YamlValue {
    fn eq(&self, other: &Self) -> bool {
        let mut pending = vec![(self, other)];
        let mut compared = HashSet::new();
        while let Some((left, right)) = pending.pop() {
            if let (Self::Shared(left), Self::Shared(right)) = (left, right)
                && (left.id() == right.id() || !compared.insert((left.id(), right.id())))
            {
                continue;
            }
            match (left.get(), right.get()) {
                (Self::Scalar(a), Self::Scalar(b)) if a == b => (),
                (Self::RawScalar(a), Self::RawScalar(b))
                | (Self::RecursiveAlias(a), Self::RecursiveAlias(b))
                    if a == b =>
                {
                    ()
                }
                (Self::Merge, Self::Merge) => (),
                (Self::List(a), Self::List(b)) if a.len() == b.len() => {
                    pending.extend(a.iter().zip(b))
                }
                (Self::Mapping(a), Self::Mapping(b)) if a.len() == b.len() => {
                    for (key, value) in a {
                        let Some(other) = b.get(key) else {
                            return false;
                        };
                        pending.push((value, other));
                    }
                }
                (Self::Tagged(a, left), Self::Tagged(b, right)) if a == b => {
                    pending.push((left, right))
                }
                _ => return false,
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
enum Plain {
    Bool(bool),
    RawScalar,
    Merge,
    Integer(i128),
    Float(f64),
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

struct ScalarReader;

impl<'de> Visitor<'de> for ScalarReader {
    type Value = YamlValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML scalar")
    }

    fn visit_unit<E: de::Error>(self) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(Value::Null))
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
        if let Ok(value) = u64::try_from(value) {
            return self.visit_u64(value);
        }
        Ok(YamlValue::RawScalar(value.to_string()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<YamlValue, E> {
        Ok(serde_json::Number::from_f64(value).map_or_else(
            || {
                YamlValue::RawScalar(
                    if value.is_nan() {
                        ".nan"
                    } else if value.is_sign_negative() {
                        "-.inf"
                    } else {
                        ".inf"
                    }
                    .into(),
                )
            },
            |value| YamlValue::Scalar(Value::Number(value)),
        ))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<YamlValue, E> {
        Ok(YamlValue::Scalar(Value::String(value.to_owned())))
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
