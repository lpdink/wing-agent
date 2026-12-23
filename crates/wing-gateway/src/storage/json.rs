use serde_json::{Value, value::RawValue};

use crate::boundary::{Document, ErrorKind, GatewayError, Result};

const DEPTH_LIMIT: usize = 1000;

fn too_deep() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryTooLarge,
        "storage JSON exceeds the nesting limit",
    )
}

pub(super) fn check_depth(document: &Document) -> Result<()> {
    let mut levels: Vec<Box<dyn Iterator<Item = &Value>>> = vec![Box::new(document.values())];
    while let Some(current) = levels.last_mut() {
        let children: Box<dyn Iterator<Item = &Value>> = match current.next() {
            Some(Value::Array(values)) => Box::new(values.iter()),
            Some(Value::Object(values)) => Box::new(values.values()),
            Some(_) => continue,
            None => {
                levels.pop();
                continue;
            }
        };
        if levels.len() == DEPTH_LIMIT {
            return Err(too_deep());
        }
        levels.push(children);
    }
    Ok(())
}

pub(super) fn decode(bytes: &[u8]) -> Result<Option<Document>> {
    if let Ok(object) = serde_json::from_slice(bytes) {
        return Ok(Some(object));
    }
    let Ok(raw) = serde_json::from_slice::<&RawValue>(bytes) else {
        return Ok(None);
    };
    if !raw.get().starts_with('{') {
        return Ok(None);
    }
    match Builder::default().decode(raw.get().as_bytes())? {
        Value::Object(object) => Ok(Some(object)),
        _ => unreachable!("validated JSON object"),
    }
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Value>,
}

enum Frame {
    Object(Document, Option<String>),
    Array(Vec<Value>),
}

impl Builder {
    // RawValue validates the syntax iteratively before the fallback builds containers.
    fn decode(mut self, mut bytes: &[u8]) -> Result<Value> {
        while let Some((&first, rest)) = bytes.split_first() {
            bytes = match first {
                b'{' | b'[' => {
                    if self.stack.len() == DEPTH_LIMIT {
                        return Err(too_deep());
                    }
                    let frame = if first == b'{' {
                        Frame::Object(Document::new(), None)
                    } else {
                        Frame::Array(Vec::new())
                    };
                    self.stack.push(frame);
                    rest
                }
                b'}' | b']' => {
                    let value = match self.stack.pop().expect("validated JSON container") {
                        Frame::Array(values) => Value::Array(values),
                        Frame::Object(values, _) => Value::Object(values),
                    };
                    self.attach(value);
                    rest
                }
                b',' | b':' => rest,
                byte if byte.is_ascii_whitespace() => rest,
                b'"' => {
                    let length = string_end(rest) + 1;
                    let text =
                        serde_json::from_slice::<String>(&bytes[..length]).map_err(scalar_error)?;
                    if let Some(Frame::Object(_, key @ None)) = self.stack.last_mut() {
                        *key = Some(text);
                    } else {
                        self.attach(Value::String(text));
                    }
                    &bytes[length..]
                }
                _ => {
                    let length = bytes
                        .iter()
                        .position(|&byte| {
                            byte.is_ascii_whitespace() || matches!(byte, b',' | b']' | b'}')
                        })
                        .unwrap_or(bytes.len());
                    let value = serde_json::from_slice(&bytes[..length]).map_err(scalar_error)?;
                    self.attach(value);
                    &bytes[length..]
                }
            };
        }
        Ok(self.root.expect("validated JSON root"))
    }

    fn attach(&mut self, value: Value) {
        match self.stack.last_mut() {
            Some(Frame::Array(values)) => values.push(value),
            Some(Frame::Object(values, key)) => {
                values.insert(key.take().expect("validated JSON object key"), value);
            }
            None => self.root = Some(value),
        }
    }
}

fn string_end(mut bytes: &[u8]) -> usize {
    let mut consumed = 0;
    loop {
        let end = memchr::memchr2(b'"', b'\\', bytes).expect("validated JSON string terminator");
        if bytes[end] == b'"' {
            return consumed + end + 1;
        }
        consumed += end + 2;
        bytes = &bytes[end + 2..];
    }
}

fn scalar_error(source: serde_json::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Unavailable,
        detail: "storage JSON scalar cannot be represented".into(),
        source: Some(source.into()),
    }
}
