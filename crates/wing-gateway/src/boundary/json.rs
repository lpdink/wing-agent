use std::{
    collections::HashMap,
    fmt,
    io::{self, Write},
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{MapAccess, Visitor},
};
use serde_json::ser::Formatter;
use serde_json::value::RawValue;

mod decode;
mod history_scalar;
mod tree;

pub use tree::OwnedDocument;
pub(crate) use tree::{
    DocumentDebug, JsonValue, PydanticValue, copy_document, copy_value, dispose, dispose_document,
    document_containers_within, document_text, equal, history_is_http_json, history_is_utf8,
    nonempty_containers_within, normalize_history_nonfinite, value_text,
};

pub(crate) use decode::{
    DecodeError, NonFinite, history_text, http_text, settings_text, websocket_text,
};
pub(crate) use history_scalar::{
    history_key, history_literal, literal_value, logical_key, surrogate_key, surrogate_key_literal,
};

pub(crate) const SOFT_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum AsciiJson {
    Compact,
    Spaced,
    RetryNotice,
}

impl Formatter for AsciiJson {
    fn begin_array_value<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else if !matches!(self, Self::Compact) {
            writer.write_all(b", ")
        } else {
            writer.write_all(b",")
        }
    }

    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(match self {
            Self::Compact => b":",
            Self::Spaced | Self::RetryNotice => b": ",
        })
    }

    fn write_raw_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        // The retry event uses CPython's JSON spelling for an overflowing backoff interval.
        let fragment = match (*self, fragment) {
            (Self::RetryNotice, "-1e999") => "-Infinity",
            (Self::RetryNotice, "1e999") => "Infinity",
            _ => fragment,
        };
        writer.write_all(fragment.as_bytes())
    }

    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let last_literal = match self {
            Self::Compact => '\u{7f}',
            Self::Spaced | Self::RetryNotice => '~',
        };
        if fragment.is_ascii() && (last_literal == '\u{7f}' || !fragment.as_bytes().contains(&127))
        {
            return writer.write_all(fragment.as_bytes());
        }
        let mut start = 0;
        for (offset, ch) in fragment.char_indices().filter(|&(_, ch)| ch > last_literal) {
            writer.write_all(&fragment.as_bytes()[start..offset])?;
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(writer, "\\u{unit:04x}")?;
            }
            start = offset + ch.len_utf8();
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }
}

pub(crate) fn compact_len(value: &impl Serialize) -> serde_json::Result<usize> {
    #[derive(Default)]
    struct Count(usize);

    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut sink = Count::default();
    value.serialize(&mut serde_json::Serializer::with_formatter(
        &mut sink,
        AsciiJson::Compact,
    ))?;
    Ok(sink.0)
}

struct Key(Option<String>);

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl Visitor<'_> for KeyVisitor {
            type Value = Key;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON member name")
            }

            fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Key, E> {
                Ok(Key(str::from_utf8(bytes).ok().map(str::to_owned)))
            }
        }
        deserializer.deserialize_bytes(KeyVisitor)
    }
}

pub(crate) struct RawObject<'a>(pub(crate) HashMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for RawObject<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = RawObject<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut fields = HashMap::new();
                while let Some((Key(key), value)) = access.next_entry::<Key, &RawValue>()? {
                    // Unpaired surrogates are valid JSON keys and cannot name a protocol field.
                    if let Some(key) = key {
                        fields.insert(key, value);
                    }
                }
                Ok(RawObject(fields))
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}
