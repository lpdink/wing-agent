use std::{
    cell::Cell,
    fmt,
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::boundary::Document;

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

pub(super) fn expand_home(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_owned(),
        Ok(rest) => home.join(rest),
        Err(_) => path.to_owned(),
    }
}

pub(super) fn yaml(bytes: &[u8]) -> Result<(Value, bool), serde_yaml_ng::Error> {
    let remaining = Cell::new(65_536);
    let non_string_top_key = Cell::new(false);
    let reader = YamlReader {
        remaining: &remaining,
        non_string_top_key: &non_string_top_key,
        top: true,
    };
    let value = reader.deserialize(serde_yaml_ng::Deserializer::from_slice(bytes))?;
    Ok((value, non_string_top_key.get()))
}

#[derive(Clone, Copy)]
struct YamlReader<'a> {
    remaining: &'a Cell<usize>,
    non_string_top_key: &'a Cell<bool>,
    top: bool,
}

impl<'de> DeserializeSeed<'de> for YamlReader<'_> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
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
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML data value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("configuration numbers must be finite"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        self.visit_string(value.to_owned())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        let available = self
            .remaining
            .get()
            .checked_sub(value.len().div_ceil(64))
            .ok_or_else(|| E::custom("expanded YAML exceeds the scalar byte limit"))?;
        self.remaining.set(available);
        Ok(Value::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let nested = Self { top: false, ..self };
        let mut items = Vec::new();
        while let Some(value) = seq.next_element_seed(nested)? {
            items.push(value);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let nested = Self { top: false, ..self };
        let mut object = Document::new();
        let mut merges = Vec::new();
        while let Some(key) = map.next_key_seed(nested)? {
            let value = map.next_value_seed(nested)?;
            match key {
                Value::String(key) if key == "<<" => merges = merge_maps(value)?,
                Value::String(key) => {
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
        Ok(Value::Object(object))
    }
}

fn merge_maps<E: de::Error>(value: Value) -> Result<Vec<Document>, E> {
    let mapping = |value| match value {
        Value::Object(object) => Ok(object),
        _ => Err(E::custom("YAML merge must refer to a mapping")),
    };
    match value {
        Value::Array(seq) => seq.into_iter().map(mapping).collect(),
        value => Ok(vec![mapping(value)?]),
    }
}
