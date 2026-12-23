use std::{io::Read, path::Path, sync::Arc};

use bytes::Bytes;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::boundary::storage::MediaRef;

use super::{
    Arguments, CancellationToken, ErrorKind, State, ToolOutput, ToolRequest, ToolResult, admitted,
    check_cancel,
    files::{file_reason, mtime, regular_file, size_label},
    path_for, rejected,
};

#[path = "image/payload.rs"]
mod payload;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

pub(super) async fn execute(
    state: Arc<State>,
    request: &ToolRequest,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    check_cancel(cancel)?;
    let config = state.config.snapshot()?;
    if !request.model.vision {
        return Err(rejected(no_vision(
            &request.model.model_name,
            config.effective().get("providers"),
        )));
    }
    let path = path_for(request.workspace.as_deref(), args.text("path"))?;
    let shown = path.to_string_lossy().into_owned();
    let images = config.effective().get("images");
    let max_bytes = images
        .and_then(|images| images.get("max_bytes"))
        .and_then(|value| value.as_u64())
        .unwrap_or(4_718_592);
    let max_edge = images
        .and_then(|images| images.get("max_edge"))
        .and_then(|value| value.as_u64())
        .unwrap_or(8000);
    let _media_write = admitted(&state.media_writes, cancel).await?;
    let active = cancel.clone();
    let (content, media, bytes) = state
        .blocking(cancel, move || {
            read_image(&path, max_bytes, max_edge, &active)
        })
        .await?;
    let files = request.files.as_ref().ok_or_else(|| {
        rejected(
            "ReadImage: no media store is mounted for this session — images cannot be attached",
        )
    })?;
    check_cancel(cancel)?;
    if let Err(error) = files.write_media(&media.id, bytes, cancel).await {
        if error.kind == ErrorKind::Conflict
            && error.detail == "storage directory is occupied by a non-directory entry"
        {
            return Err(rejected(format!(
                "ReadImage: {shown}: failed to persist image bytes: Not a directory ({error})"
            )));
        }
        let known_io_failure = matches!(error.kind, ErrorKind::Unavailable | ErrorKind::Forbidden)
            || (error.kind == ErrorKind::Internal
                && error
                    .source
                    .as_ref()
                    .is_some_and(|source| source.is::<std::io::Error>()));
        if known_io_failure {
            return Err(rejected(format!(
                "ReadImage: {shown}: failed to persist image bytes: {error}"
            )));
        }
        return Err(error.into());
    }
    Ok(ToolOutput {
        content,
        media: vec![media],
        success: true,
    })
}

fn no_vision(model: &str, providers: Option<&Value>) -> String {
    let mut matches = providers
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|provider| models(provider).any(|item| model_name(item) == Some(model)));
    let first = matches.next();
    let ambiguous = matches.next().is_some();
    let unique = first.filter(|_| !ambiguous);
    let provider = unique
        .and_then(|provider| provider["name"].as_str())
        .unwrap_or("<your-provider>");
    let mut message = format!(
        "ReadImage: model '{model}' does not declare vision capability — images cannot be attached. No file was read.\nTo enable it, declare vision for '{model}' in config.yaml, e.g.:\n  providers:\n    - name: {provider}\n      models:\n        - name: {}\n          capabilities: {{vision: true}}",
        serde_json::to_string(model).expect("model name is serializable"),
    );
    if let Some(configured) = unique {
        let sibling = models(configured)
            .filter(|item| item["capabilities"]["vision"].as_bool() == Some(true))
            .filter_map(model_name)
            .find(|other| *other != model);
        if let Some(sibling) = sibling {
            message.push_str(&format!("\nAlternatively, switch to a model that declares vision (e.g. '{sibling}' in provider '{provider}')."));
        }
    } else {
        let reason = if ambiguous {
            "is declared by several providers"
        } else {
            "is not declared by any provider in the current config"
        };
        message.push_str(&format!("\nNote: '{model}' {reason} — <your-provider> above stands for the provider this session actually uses."));
    }
    message
}

fn models(provider: &Value) -> impl Iterator<Item = &Value> {
    provider["models"].as_array().into_iter().flatten()
}

fn model_name(model: &Value) -> Option<&str> {
    model.as_str().or_else(|| model["name"].as_str())
}

fn read_image(
    path: &Path,
    max_bytes: u64,
    max_edge: u64,
    cancel: &CancellationToken,
) -> ToolResult<(String, MediaRef, Bytes)> {
    check_cancel(cancel)?;
    let shown = path.to_string_lossy();
    let quoted = shell_words::quote(&shown);
    let small = format!("{shown}.small.png");
    let small = shell_words::quote(&small);
    let downscale = format!("sips -Z {} {quoted} --out {small}", max_edge.min(1568));
    let too_large = |bytes| {
        rejected(format!(
            "ReadImage: {shown}: {} exceeds the {} per-image limit (config images.max_bytes). Downscale it first, then read the smaller file, e.g.: {downscale}",
            size_label(bytes),
            size_label(max_bytes)
        ))
    };
    let error =
        |error: std::io::Error| rejected(format!("ReadImage: {shown}: {}", file_reason(&error)));
    let (file, meta) = regular_file(path).map_err(error)?;
    if meta.len() > max_bytes {
        return Err(too_large(meta.len()));
    }
    let mut staged = payload::Payload::default();
    let mut file = file.take(max_bytes.saturating_add(1));
    let mut chunk = [0; 65_536];
    let mut size = 0;
    let mut digest = Sha256::new();
    loop {
        check_cancel(cancel)?;
        let read = file.read(&mut chunk).map_err(error)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        if size > max_bytes {
            return Err(too_large(size));
        }
        staged.push(&chunk[..read]).map_err(error)?;
        digest.update(&chunk[..read]);
    }
    let data = staged.finish().map_err(error)?;
    if data.is_empty() {
        return Err(rejected(format!(
            "ReadImage: {shown}: empty file (0 bytes)"
        )));
    }
    let converted = format!("{shown}.png");
    let convert = format!(
        "sips -s format png {quoted} --out {}",
        shell_words::quote(&converted)
    );
    let format = format(&data).ok_or_else(|| rejected(format!("ReadImage: {shown}: not a supported image (gif/jpeg/png/webp expected; detected from file content, not from the extension). Convert it first, e.g.: {convert}")))?;
    if format == "png" && data.get(12..16) == Some(b"CgBI") {
        return Err(rejected(format!(
            "ReadImage: {shown}: Apple CgBI PNG variant — dimensions cannot be read by this tool (non-standard layout: the CgBI chunk precedes IHDR). Convert it first, e.g.: {convert}"
        )));
    }
    let (width, height) = dimensions(format, &data).filter(|&(w, h)| w > 0 && h > 0)
        .ok_or_else(|| rejected(format!("ReadImage: {shown}: image header is truncated or corrupt (cannot parse {format} dimensions)")))?;
    if u64::from(width.max(height)) > max_edge {
        return Err(rejected(format!(
            "ReadImage: {shown}: {width}x{height} exceeds the {max_edge} px long-edge limit (config images.max_edge). Downscale it first, then read the smaller file, e.g.: {downscale}"
        )));
    }
    check_cancel(cancel)?;
    use std::fmt::Write;
    let mut id = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(&mut id, "{byte:02x}").expect("writing to String cannot fail");
    }
    let content = format!(
        "[image: {shown} | {format} {width}x{height} | {} | id {} | mtime {}]",
        size_label(data.len() as u64),
        &id[..8],
        mtime(&meta)
    );
    let media = MediaRef {
        id,
        mime: format!("image/{format}"),
        bytes: data.len() as i64,
        width: width.into(),
        height: height.into(),
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
    };
    Ok((content, media, data))
}

pub(super) fn recognized(data: &[u8]) -> bool {
    format(data).is_some()
}

fn format(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(PNG) {
        Some("png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else {
        None
    }
}

fn dimensions(format: &str, data: &[u8]) -> Option<(u32, u32)> {
    match format {
        "png" if data.get(12..16)? == b"IHDR" => Some((
            u32::from_be_bytes(data.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(data.get(20..24)?.try_into().ok()?),
        )),
        "gif" => Some((
            u16::from_le_bytes(data.get(6..8)?.try_into().ok()?).into(),
            u16::from_le_bytes(data.get(8..10)?.try_into().ok()?).into(),
        )),
        "jpeg" => jpeg_dimensions(data),
        "webp" => webp_dimensions(data),
        _ => None,
    }
}

fn jpeg_dimensions(mut data: &[u8]) -> Option<(u32, u32)> {
    data = data.get(2..)?;
    while let [0xff, marker, ..] = data {
        match marker {
            0xff => data = data.get(1..)?,
            0x00 | 0x01 | 0xd0..=0xd9 => data = data.get(2..)?,
            0xda => return None,
            _ => {
                let len = u16::from_be_bytes(data.get(2..4)?.try_into().ok()?) as usize;
                if len < 2 {
                    return None;
                }
                let segment = data.get(2..2 + len)?;
                if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                    let h = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
                    let w = u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?);
                    return Some((w.into(), h.into()));
                }
                data = data.get(2 + len..)?;
            }
        }
    }
    None
}

fn webp_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    match data.get(12..16)? {
        b"VP8X" => {
            let [a, b, c, d, e, f] = *data.get(24..30)? else {
                return None;
            };
            Some((
                u32::from_le_bytes([a, b, c, 0]) + 1,
                u32::from_le_bytes([d, e, f, 0]) + 1,
            ))
        }
        b"VP8L" if *data.get(20)? == 0x2f => {
            let bits = u32::from_le_bytes(data.get(21..25)?.try_into().ok()?);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8 " if data.get(23..26)? == b"\x9d\x01\x2a" => {
            let w = u16::from_le_bytes(data.get(26..28)?.try_into().ok()?) & 0x3fff;
            let h = u16::from_le_bytes(data.get(28..30)?.try_into().ok()?) & 0x3fff;
            Some((w.into(), h.into()))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "image/repair_tests.rs"]
mod repair_tests;
