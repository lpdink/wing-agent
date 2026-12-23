use std::fmt::Write;

use sha2::{Digest, Sha256};

use super::routes::RouteError;
use crate::boundary::storage::MediaRef;

/// Snapshot of confirmed uploads. S8 can project these totals from the same Tools instance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MediaUploadCounts {
    pub uploads: u64,
    pub bytes: u64,
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const FORMATS: &str = "gif/jpeg/png/webp";
const MAX_NAME: usize = 255;

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(PNG) {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub(super) fn upload_ref(
    data: &[u8],
    name: Option<String>,
    max_edge: u64,
) -> Result<MediaRef, RouteError> {
    if data.is_empty() {
        return Err(RouteError::bad(format!(
            "empty request body: expected image bytes ({FORMATS}, detected by content)"
        )));
    }
    if let Some(len) = name
        .as_ref()
        .map(|name| name.chars().count())
        .filter(|&len| len > MAX_NAME)
    {
        return Err(RouteError::bad(format!(
            "image name too long: {len} characters exceeds the {MAX_NAME} character limit"
        )));
    }
    let mime = mime(data).ok_or_else(|| RouteError::bad(format!(
        "not a supported image ({FORMATS} expected; detected from content, not from the file extension)"
    )))?;
    let (width, height) = dimensions(data, mime).ok_or_else(|| {
        if mime == "image/png" && data.get(12..16) == Some(b"CgBI") {
            RouteError::bad(concat!(
                "Apple CgBI PNG variant — dimensions cannot be read ",
                "(non-standard layout: the CgBI chunk precedes IHDR; the file itself is valid). ",
                "Convert it first, e.g.: sips -s format png <file> --out <file>.png"
            ))
        } else {
            RouteError::bad(format!(
                "cannot read {} image dimensions (header truncated or corrupt)",
                &mime[6..]
            ))
        }
    })?;
    if u64::from(width.max(height)) > max_edge {
        return Err(RouteError::bad(format!(
            "image too large in pixels: {width}x{height} exceeds the {max_edge} px long-edge limit (config images.max_edge)"
        )));
    }
    let mut id = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        write!(id, "{byte:02x}").expect("formatting a string cannot fail");
    }
    Ok(MediaRef {
        id,
        mime: mime.into(),
        bytes: data.len() as i64,
        width: i64::from(width),
        height: i64::from(height),
        name: name.filter(|name| !name.is_empty()),
    })
}

fn dimensions(data: &[u8], mime: &str) -> Option<(u32, u32)> {
    let (width, height) = match mime {
        "image/png" if data.get(12..16) == Some(b"IHDR") => (
            u32::from_be_bytes(data.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(data.get(20..24)?.try_into().ok()?),
        ),
        "image/gif" => (le16(data.get(6..)?)?.into(), le16(data.get(8..)?)?.into()),
        "image/jpeg" => jpeg(data)?,
        "image/webp" => webp(data)?,
        _ => return None,
    };
    (width != 0 && height != 0).then_some((width, height))
}

fn jpeg(data: &[u8]) -> Option<(u32, u32)> {
    let mut rest = data.get(2..)?;
    while let [0xff, marker, ..] = rest {
        match marker {
            0xff => rest = &rest[1..],
            0 | 1 | 0xd0..=0xd9 => rest = &rest[2..],
            0xda => return None,
            _ => {
                let length = usize::from(u16::from_be_bytes(rest.get(2..4)?.try_into().ok()?));
                if length < 2 {
                    return None;
                }
                let segment = rest.get(2..2 + length)?;
                if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                    let height = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
                    let width = u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?);
                    return Some((width.into(), height.into()));
                }
                rest = &rest[2 + length..];
            }
        }
    }
    None
}

fn webp(data: &[u8]) -> Option<(u32, u32)> {
    match data.get(12..16)? {
        b"VP8X" => Some((le24(data.get(24..)?)? + 1, le24(data.get(27..)?)? + 1)),
        b"VP8L" if data.get(20) == Some(&0x2f) => {
            let bits = u32::from_le_bytes(data.get(21..25)?.try_into().ok()?);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8 " if data.get(23..26) == Some(b"\x9d\x01\x2a") => Some((
            u32::from(le16(data.get(26..)?)? & 0x3fff),
            u32::from(le16(data.get(28..)?)? & 0x3fff),
        )),
        _ => None,
    }
}

fn le16(data: &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(..2)?.try_into().ok()?))
}

fn le24(data: &[u8]) -> Option<u32> {
    let [low, middle, high] = *data.get(..3)? else {
        return None;
    };
    Some(u32::from_le_bytes([low, middle, high, 0]))
}
