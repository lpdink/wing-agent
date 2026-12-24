use std::{borrow::Cow, io};

use bytes::BytesMut;
use http::{HeaderMap, HeaderValue, header::SEC_WEBSOCKET_EXTENSIONS};
use zlib_rs::{Inflate, InflateFlush, Status};

use super::ingress::{BLOCK, InputError};

#[derive(Clone, Copy)]
pub(super) struct Deflate {
    pub(super) window: u8,
    pub(super) no_context: bool,
}

/// The Uvicorn Sans-I/O driver offers a 12-bit window in both directions.
pub(super) fn negotiate(headers: &HeaderMap) -> Result<Option<(HeaderValue, Deflate)>, ()> {
    let mut selected = None;
    for header in headers.get_all(SEC_WEBSOCKET_EXTENSIONS) {
        let header = header.to_str().map_err(|_| ())?;
        let mut offers = header
            .split(',')
            .map(trim)
            .filter(|offer| !offer.is_empty())
            .peekable();
        if offers.peek().is_none() {
            return Err(());
        }
        for offer in offers {
            let mut fields = offer.split(';').map(trim);
            let name = fields.next().filter(|name| is_token(name)).ok_or(())?;
            let mut params = Offer::default();
            let mut valid = true;
            for field in fields {
                let (key, value) = match field.split_once('=') {
                    Some((key, value)) => (trim(key), Some(parameter(trim(value))?)),
                    None => (field, None),
                };
                if !is_token(key) {
                    return Err(());
                }
                if name == "permessage-deflate" && !params.apply(key, value.as_deref()) {
                    valid = false;
                }
            }
            if name == "permessage-deflate" && valid && selected.is_none() {
                selected = params.select();
            }
        }
    }
    Ok(selected)
}

fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn parameter(value: &str) -> Result<Cow<'_, str>, ()> {
    if is_token(value) {
        return Ok(Cow::Borrowed(value));
    }
    let quoted = value
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or(())?;
    let mut chars = quoted.chars();
    let mut token = String::new();
    while let Some(ch) = chars.next() {
        let ch = if ch == '\\' {
            chars.next().ok_or(())?
        } else {
            ch
        };
        token.push(ch);
    }
    is_token(&token).then_some(Cow::Owned(token)).ok_or(())
}

#[derive(Default)]
struct Offer {
    server_no_context: bool,
    client_no_context: bool,
    server_window: Option<u8>,
    client_window: Option<u8>,
}

impl Offer {
    fn apply(&mut self, name: &str, value: Option<&str>) -> bool {
        match (name, value) {
            ("server_no_context_takeover", None) if !self.server_no_context => {
                self.server_no_context = true
            }
            ("client_no_context_takeover", None) if !self.client_no_context => {
                self.client_no_context = true
            }
            ("server_max_window_bits", Some(value)) if self.server_window.is_none() => {
                self.server_window = window(value);
                return self.server_window.is_some();
            }
            ("client_max_window_bits", value) if self.client_window.is_none() => {
                self.client_window = value.map_or(Some(12), window);
                return self.client_window.is_some();
            }
            _ => return false,
        }
        true
    }

    fn select(self) -> Option<(HeaderValue, Deflate)> {
        let server = self.server_window.unwrap_or(12).min(12);
        if server == 8 {
            return None;
        }
        let client = self.client_window.map(|bits| bits.min(12));
        let mut header = String::from("permessage-deflate");
        if self.server_no_context {
            header.push_str("; server_no_context_takeover");
        }
        if self.client_no_context {
            header.push_str("; client_no_context_takeover");
        }
        header.push_str(&format!("; server_max_window_bits={server}"));
        if let Some(client) = client {
            header.push_str(&format!("; client_max_window_bits={client}"));
        }
        Some((
            HeaderValue::from_str(&header).expect("deflate response is ASCII"),
            Deflate {
                window: client.unwrap_or(15),
                no_context: self.client_no_context,
            },
        ))
    }
}

fn window(value: &str) -> Option<u8> {
    match value {
        "8" | "9" | "10" | "11" | "12" | "13" | "14" | "15" => value.parse().ok(),
        _ => None,
    }
}

pub(super) struct InflateFrame {
    decoder: Inflate,
    input: BytesMut,
    cursor: usize,
    output: Vec<u8>,
    remaining: usize,
}

impl InflateFrame {
    pub(super) fn new(decoder: Inflate, input: BytesMut, remaining: usize) -> Self {
        Self {
            decoder,
            input,
            cursor: 0,
            output: Vec::new(),
            remaining,
        }
    }

    pub(super) fn unmask(&mut self, mask: [u8; 4], final_frame: bool) {
        for (byte, key) in self.input.iter_mut().zip(mask.into_iter().cycle()) {
            *byte ^= key;
        }
        if final_frame {
            self.input.extend_from_slice(&[0, 0, 0xff, 0xff]);
        }
    }

    /// Execute one small codec step on the I/O task, transferring unfinished work to the CPU worker.
    pub(super) fn step(&mut self) -> io::Result<bool> {
        let mut output = [0; BLOCK];
        let offered = self.remaining.saturating_add(1).min(output.len());
        let from = self.cursor;
        let end = (from + BLOCK).min(self.input.len());
        let consumed = self.decoder.total_in();
        let produced = self.decoder.total_out();
        let status = self
            .decoder
            .decompress(
                &self.input[from..end],
                &mut output[..offered],
                InflateFlush::SyncFlush,
            )
            .map_err(|error| match error {
                zlib_rs::InflateError::MemError => {
                    InputError::Worker(io::ErrorKind::OutOfMemory.into())
                }
                _ => InputError::Protocol,
            })?;
        self.cursor += (self.decoder.total_in() - consumed) as usize;
        let written = (self.decoder.total_out() - produced) as usize;
        if written > self.remaining {
            return Err(InputError::Size.into());
        }
        self.remaining -= written;
        self.output.extend_from_slice(&output[..written]);
        if status == Status::StreamEnd || (self.cursor == self.input.len() && written < offered) {
            return Ok(true);
        }
        if self.cursor == from && written == 0 {
            return Err(InputError::Protocol.into());
        }
        Ok(false)
    }

    pub(super) fn finish(mut self) -> io::Result<(Inflate, Vec<u8>)> {
        while !self.step()? {}
        Ok(self.into_parts())
    }

    pub(super) fn into_parts(self) -> (Inflate, Vec<u8>) {
        (self.decoder, self.output)
    }
}
