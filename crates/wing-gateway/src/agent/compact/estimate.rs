use crate::boundary::model::{ContentBlock, ModelContent, ModelMessage};

#[derive(Default)]
struct Size {
    chars: usize,
    cjk: usize,
}

impl Size {
    fn add(&mut self, text: &str) {
        if text.is_ascii() {
            self.chars += text.len();
            return;
        }
        for ch in text.chars() {
            self.chars += 1;
            if matches!(ch, '\u{4e00}'..='\u{9fff}' | '\u{3400}'..='\u{4dbf}' | '\u{f900}'..='\u{faff}' | '\u{2e80}'..='\u{2eff}')
            {
                self.cjk += 1;
            }
        }
    }

    fn quoted<'a>(&mut self, label: &str, parts: impl Iterator<Item = &'a str> + Clone) {
        if parts.clone().all(str::is_empty) {
            return;
        }
        self.chars += label.len() + 2;
        let quote = if parts.clone().any(|part| part.contains('\''))
            && !parts.clone().any(|part| part.contains('"'))
        {
            '"'
        } else {
            '\''
        };
        for part in parts {
            self.add(part);
            for ch in part.chars() {
                self.chars += match ch {
                    '\t' | '\r' | '\n' | '\\' => 1,
                    ch if ch == quote => 1,
                    ch if python_nonprintable(ch) => match ch as u32 {
                        0..=255 => 3,
                        256..=65_535 => 5,
                        _ => 9,
                    },
                    _ => 0,
                };
            }
        }
    }
}

fn python_nonprintable(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_control();
    }
    let mut buffer = [b'x'; 5];
    let len = ch.encode_utf8(&mut buffer[1..]).len() + 1;
    // A printable prefix keeps Rust's string escape from escaping an initial combining mark.
    std::str::from_utf8(&buffer[..len])
        .unwrap()
        .escape_debug()
        .count()
        > 2
}

#[derive(Clone, Copy)]
struct PythonJson;

impl serde_json::ser::Formatter for PythonJson {
    fn begin_array_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
    fn begin_object_key<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.begin_array_value(writer, first)
    }
    fn begin_object_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        writer.write_all(b": ")
    }
}

pub(super) fn tokens(message: &ModelMessage) -> u64 {
    let mut size = Size::default();
    let mut image_tokens = 0u64;
    match &message.content {
        ModelContent::System(text) => {
            size.add("Message(system)");
            size.quoted(" content=", std::iter::once(text.as_str()));
        }
        ModelContent::User { text, media, .. } | ModelContent::Tool { text, media, .. } => {
            if let ModelContent::Tool { tool_call_id, .. } = &message.content {
                size.add("Message(tool)");
                if !tool_call_id.is_empty() {
                    size.add(" tool_call_id=");
                    size.add(tool_call_id);
                }
            } else {
                size.add("Message(user)");
            }
            size.quoted(" content=", std::iter::once(text.as_str()));
            for image in media {
                let pixels = u64::try_from(image.width.max(0))
                    .unwrap_or_default()
                    .saturating_mul(u64::try_from(image.height.max(0)).unwrap_or_default());
                image_tokens = image_tokens.saturating_add(pixels.div_ceil(750));
            }
        }
        ModelContent::Assistant(blocks) => {
            size.add("Message(assistant)");
            size.quoted(
                " reasoning=",
                blocks.iter().filter_map(|block| match block {
                    ContentBlock::Thinking {
                        text,
                        redacted: false,
                        ..
                    } => Some(text.as_str()),
                    _ => None,
                }),
            );
            size.quoted(
                " content=",
                blocks.iter().filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                }),
            );
            let mut sep = " tool_calls=[";
            for block in blocks {
                if let ContentBlock::ToolUse(call) = block {
                    size.add(sep);
                    size.add(&call.name);
                    size.chars += 2;
                    let mut args = Vec::new();
                    let mut serializer =
                        serde_json::Serializer::with_formatter(&mut args, PythonJson);
                    if serde::Serialize::serialize(&call.arguments, &mut serializer).is_ok()
                        && let Ok(text) = std::str::from_utf8(&args)
                    {
                        size.add(text);
                    }
                    sep = ", ";
                }
            }
            if sep == ", " {
                size.chars += 1;
            }
        }
    }
    (((size.chars - size.cjk) as f64 * 0.3 + size.cjk as f64 * 0.7) as u64)
        .saturating_add(image_tokens)
}
