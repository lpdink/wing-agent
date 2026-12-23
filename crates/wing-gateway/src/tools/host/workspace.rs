use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use axum::{
    Json,
    body::Body,
    extract::{RawQuery, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::{
    casefold::CASE_FOLD,
    etag::{stat_timestamp, workspace_etag},
    routes::{HttpResult, RouteError, RouteState, permit, query_value, quoted, required_query},
};

const MAX_DIR_ENTRIES: usize = 100_000;
const CHUNK: usize = 64 * 1024;
const MAX_RANGES: usize = 16;
const FILENAME_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub(super) async fn roots(State(state): State<RouteState>) -> HttpResult<Json<Value>> {
    state
        .blocking(|| {
            let mut roots = Vec::new();
            let mut last = None;
            for (kind, path) in [
                ("home", dirs::home_dir()),
                ("cwd", std::env::current_dir().ok()),
            ] {
                let Some(path) = path.as_deref().and_then(Path::to_str) else {
                    continue;
                };
                let path = if Path::new(path).is_absolute() {
                    normalize(path)?
                } else if let Ok(cwd) = std::env::current_dir() {
                    normalize(&cwd.join(path).to_string_lossy())?
                } else {
                    continue;
                };
                if path.parent().is_none() || last.as_ref() == Some(&path) || !path.is_dir() {
                    continue;
                }
                roots.push(json!({"path": path, "kind": kind, "name": basename(&path)}));
                last = Some(path);
            }
            Ok(Json(json!({"roots": roots})))
        })
        .await
}

fn normalize(raw: &str) -> HttpResult<PathBuf> {
    if raw.contains('\0') {
        return Err(RouteError::bad("path contains a NUL byte"));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(RouteError::bad(format!(
            "path must be absolute: {}",
            quoted(raw)
        )));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    #[cfg(unix)]
    if raw.starts_with("//") && !raw.starts_with("///") {
        normalized = PathBuf::from(format!("/{}", normalized.display()));
    }
    Ok(normalized)
}

fn basename(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or_default())
}

fn io_error(operation: Operation, path: &Path, err: io::Error) -> RouteError {
    let path = path.display();
    let action = match operation {
        Operation::List => "list directory",
        Operation::Stat => "stat",
        Operation::Read => "read",
    };
    let missing = match operation {
        Operation::List => "directory not found",
        _ => "no such entry",
    };
    match err.kind() {
        io::ErrorKind::NotFound => RouteError::missing(format!("{missing}: {path}")),
        io::ErrorKind::PermissionDenied => {
            RouteError::new(StatusCode::FORBIDDEN, format!("permission denied: {path}"))
        }
        io::ErrorKind::NotADirectory if matches!(operation, Operation::List) => {
            RouteError::bad(format!("not a directory: {path}"))
        }
        _ => RouteError::bad(format!("cannot {action}: {path}")),
    }
}

#[derive(Clone, Copy)]
enum Operation {
    List,
    Stat,
    Read,
}

fn mime_type(name: &str) -> Option<&'static str> {
    // Python's mimetypes unwraps common compression suffixes before inferring the media type.
    let path = Path::new(name);
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("gz" | "bz2" | "xz" | "Z" | "br") => path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(mime_type),
        Some("svgz") => Some("image/svg+xml"),
        Some("tgz" | "tbz2" | "txz" | "tz") => Some("application/x-tar"),
        Some("xml" | "XML") => Some("application/xml"),
        _ => mime_guess::from_path(path).first_raw(),
    }
}

fn describe(path: &Path, name: &str, meta: &Metadata) -> Value {
    let (kind, target, broken) = if meta.is_symlink() {
        (
            "symlink",
            fs::read_link(path)
                .ok()
                .and_then(|target| target.into_os_string().into_string().ok()),
            !path.exists(),
        )
    } else if meta.is_dir() {
        ("dir", None, false)
    } else if meta.is_file() {
        ("file", None, false)
    } else {
        ("other", None, false)
    };
    json!({"name": name, "path": path, "type": kind,
        "size": meta.is_file().then_some(meta.len()),
        "mtime": stat_timestamp(meta.modified().unwrap_or(UNIX_EPOCH).into()),
        "mime": meta.is_file().then(|| mime_type(name)).flatten(),
        "symlink_target": target, "broken": broken,
    })
}

fn case_fold(name: &str) -> String {
    let mut folded = String::with_capacity(name.len());
    for ch in name.chars() {
        if let Ok(index) = CASE_FOLD.binary_search_by_key(&ch, |(ch, _)| *ch) {
            folded.push_str(CASE_FOLD[index].1);
        } else {
            folded.extend(ch.to_lowercase());
        }
    }
    folded
}

pub(super) async fn list(State(state): State<RouteState>, query: RawQuery) -> HttpResult<Response> {
    let path = normalize(&required_query(&query, "path")?)?;
    let offset = number(&query, "offset", 0, 0, None)?;
    let limit = number(&query, "limit", 200, 1, Some(1000))?;
    state
        .blocking(move || {
            let entries =
                fs::read_dir(&path).map_err(|err| io_error(Operation::List, &path, err))?;
            let mut candidates = Vec::new();
            for (index, entry) in entries.enumerate() {
                if index >= MAX_DIR_ENTRIES {
                    return Err(RouteError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "workspace directory scan limit reached",
                    ));
                }
                let entry = entry.map_err(|err| io_error(Operation::List, &path, err))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    candidates.push((!meta.is_dir(), case_fold(&name), name, meta));
                }
            }
            candidates.sort_unstable_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));
            let total = candidates.len();
            let page_end = offset.saturating_add(limit);
            let entries: Vec<_> = candidates
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(_, _, name, meta)| describe(&path.join(&name), &name, &meta))
                .collect();
            Ok(
                Json(json!({"path": path, "entries": entries, "total": total,
                "next_offset": (page_end < total).then_some(page_end)}))
                .into_response(),
            )
        })
        .await
}

fn number(
    query: &RawQuery,
    name: &str,
    default: usize,
    min: usize,
    max: Option<usize>,
) -> HttpResult<usize> {
    let Some(value) = query_value(query, name) else {
        return Ok(default);
    };
    let value = value.trim().parse::<i128>().map_err(|_| {
        RouteError::validation(
            "Input should be a valid integer, unable to parse string as an integer",
        )
    })?;
    if value < min as i128 {
        return Err(RouteError::validation(format!(
            "Input should be greater than or equal to {min}"
        )));
    }
    if let Some(max) = max.filter(|&max| value > max as i128) {
        return Err(RouteError::validation(format!(
            "Input should be less than or equal to {max}"
        )));
    }
    Ok(usize::try_from(value).unwrap_or(usize::MAX))
}

pub(super) async fn stat(
    State(state): State<RouteState>,
    query: RawQuery,
) -> HttpResult<Json<Value>> {
    let path = normalize(&required_query(&query, "path")?)?;
    state
        .blocking(move || {
            let meta =
                fs::symlink_metadata(&path).map_err(|err| io_error(Operation::Stat, &path, err))?;
            Ok(Json(describe(&path, basename(&path), &meta)))
        })
        .await
}

fn open_file(path: &Path) -> HttpResult<(File, Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|err| io_error(Operation::Read, path, err))?;
    let meta = file
        .metadata()
        .map_err(|err| io_error(Operation::Read, path, err))?;
    if meta.is_dir() {
        return Err(RouteError::bad(format!(
            "is a directory: {}",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(RouteError::bad(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok((file, meta))
}

pub(super) async fn read(
    State(state): State<RouteState>,
    query: RawQuery,
    method: Method,
    headers: HeaderMap,
) -> HttpResult<Response> {
    let path = normalize(&required_query(&query, "path")?)?;
    let permit = permit(&state.workspace_reads, "workspace read")?;
    let name = basename(&path).to_owned();
    let (file, meta, permit) = state
        .blocking(move || {
            let (file, meta) = open_file(&path)?;
            Ok((file, meta, permit))
        })
        .await?;
    let size = meta.len();
    let time: DateTime<Utc> = meta.modified().unwrap_or(UNIX_EPOCH).into();
    let last_modified = time.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let etag = workspace_etag(time, size);
    let mime = mime_type(&name).unwrap_or("application/octet-stream");
    let content_type = if mime.starts_with("text/") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_owned()
    };
    let filename = utf8_percent_encode(&name, FILENAME_ESCAPE).to_string();
    let disposition = if filename == name {
        format!("inline; filename=\"{filename}\"")
    } else {
        format!("inline; filename*=utf-8''{filename}")
    };
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, &content_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::LAST_MODIFIED, &last_modified)
        .header(header::ETAG, &etag)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if matches!(
        mime,
        "text/html" | "application/xhtml+xml" | "image/svg+xml" | "application/xml" | "text/xml"
    ) {
        response = response.header(header::CONTENT_SECURITY_POLICY, "sandbox");
    }
    let use_range = headers
        .get(header::IF_RANGE)
        .is_none_or(|value| value == &last_modified || value == &etag);
    let range = headers.get(header::RANGE).filter(|_| use_range);
    let (sections, tail, length) = if let Some(range) = range {
        let ranges = match parse_ranges(range.to_str().unwrap_or(""), size) {
            Ok(ranges) => ranges,
            Err(RangeError::Malformed(message)) => {
                return Ok(range_error(StatusCode::BAD_REQUEST, message, method, None));
            }
            Err(RangeError::Unsatisfiable) => {
                return Ok(range_error(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "",
                    method,
                    Some(size),
                ));
            }
        };
        response = response.status(StatusCode::PARTIAL_CONTENT);
        if let [(start, end)] = ranges.as_slice() {
            response = response.header(header::CONTENT_RANGE, content_range(*start, *end, size));
            (
                vec![Section {
                    start: *start,
                    end: *end,
                    prefix: None,
                }],
                None,
                end - start,
            )
        } else {
            let random = Uuid::new_v4().simple().to_string();
            let boundary = &random[..26];
            response
                .headers_mut()
                .expect("valid file headers")
                .remove(header::CONTENT_TYPE);
            response = response.header(
                header::CONTENT_TYPE,
                format!("multipart/byteranges; boundary={boundary}"),
            );
            let sections: Vec<_> = ranges.into_iter().map(|(start, end)| {
                let range = content_range(start, end, size);
                Section { start, end, prefix: Some(Bytes::from(format!("--{boundary}\r\nContent-Type: {content_type}\r\nContent-Range: {range}\r\n\r\n"))) }
            }).collect();
            let tail = Bytes::from(format!("--{boundary}--"));
            let length = sections
                .iter()
                .map(|section| {
                    section.end - section.start
                        + section.prefix.as_ref().map_or(0, |p| p.len() as u64)
                        + 2
                })
                .sum::<u64>()
                + tail.len() as u64;
            (sections, Some(tail), length)
        }
    } else {
        (
            vec![Section {
                start: 0,
                end: size,
                prefix: None,
            }],
            None,
            size,
        )
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(stream_file(
            StreamFile {
                file,
                _permit: permit,
            },
            state.workspace_read_io,
            sections,
            tail,
        ))
    };
    Ok(response
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .expect("valid file headers"))
}

struct StreamFile {
    file: File,
    _permit: OwnedSemaphorePermit,
}

fn stream_file(
    mut file: StreamFile,
    read_slots: Arc<Semaphore>,
    sections: Vec<Section>,
    tail: Option<Bytes>,
) -> impl futures_util::Stream<Item = io::Result<Bytes>> {
    async_stream::try_stream! {
        let mut cursor = 0;
        for section in sections {
            if let Some(prefix) = section.prefix { yield prefix; }
            let mut offset = section.start;
            while offset < section.end {
                let size = (section.end - offset).min(CHUNK as u64) as usize;
                let read_slot = read_slots.clone().acquire_owned().await.expect("workspace pool is never closed");
                // The blocking job owns both the file and its slot if the HTTP body is dropped.
                let (returned_file, chunk) = tokio::task::spawn_blocking(move || -> io::Result<_> {
                    let _read_slot = read_slot;
                    if cursor != offset { file.file.seek(io::SeekFrom::Start(offset))?; }
                    let mut chunk = vec![0; size];
                    file.file.read_exact(&mut chunk)?;
                    Ok((file, Bytes::from(chunk)))
                }).await.map_err(io::Error::other)??;
                file = returned_file;
                offset += chunk.len() as u64;
                cursor = offset;
                yield chunk;
            }
            if tail.is_some() { yield Bytes::from_static(b"\r\n"); }
        }
        if let Some(tail) = tail { yield tail; }
    }
}

struct Section {
    start: u64,
    end: u64,
    prefix: Option<Bytes>,
}

enum RangeError {
    Malformed(&'static str),
    Unsatisfiable,
}

fn range_error(status: StatusCode, message: &str, method: Method, size: Option<u64>) -> Response {
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(message.to_owned())
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, message.len());
    if let Some(size) = size {
        response = response.header(header::CONTENT_RANGE, format!("bytes */{size}"));
    }
    response
        .body(body)
        .expect("valid range headers")
        .into_response()
}

fn content_range(start: u64, end: u64, size: u64) -> String {
    format!("bytes {start}-{}/{size}", end - 1)
}

fn parse_ranges(header: &str, size: u64) -> Result<Vec<(u64, u64)>, RangeError> {
    if header.len() > 4096 {
        return Err(RangeError::Malformed("Range header: too large"));
    }
    let (unit, ranges) = header
        .split_once('=')
        .ok_or(RangeError::Malformed("Malformed range header."))?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeError::Malformed("Only support bytes range"));
    }
    let mut parsed = Vec::new();
    for part in ranges.split(',') {
        let Some((first, last)) = part.trim().split_once('-') else {
            continue;
        };
        let first = first.trim();
        let last = last.trim();
        let (start, end) = if first.is_empty() {
            let Ok(suffix) = range_number(last) else {
                continue;
            };
            (size.saturating_sub(suffix), size)
        } else {
            let Ok(start) = range_number(first) else {
                continue;
            };
            let end = if last.is_empty() {
                size
            } else {
                let Ok(last) = range_number(last) else {
                    continue;
                };
                last.saturating_add(1).min(size)
            };
            (start, end)
        };
        parsed.push((start, end));
    }
    if parsed.is_empty() {
        return Err(RangeError::Malformed(
            "Range header: range must be requested",
        ));
    }
    if parsed.iter().any(|&(start, _)| start >= size) {
        return Err(RangeError::Unsatisfiable);
    }
    if parsed.iter().any(|&(start, end)| start >= end) {
        return Err(RangeError::Malformed(
            "Range header: start must be less than end",
        ));
    }
    parsed.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in parsed {
        if let Some((_, previous_end)) = merged.last_mut().filter(|(_, end)| start <= *end) {
            *previous_end = (*previous_end).max(end);
        } else {
            if merged.len() >= MAX_RANGES {
                return Err(RangeError::Malformed("Range header: too many ranges"));
            }
            merged.push((start, end));
        }
    }
    Ok(merged)
}

fn range_number(value: &str) -> Result<u64, std::num::ParseIntError> {
    value
        .parse::<u64>()
        .or_else(|err: std::num::ParseIntError| {
            if *err.kind() == std::num::IntErrorKind::PosOverflow
                && value
                    .trim_start_matches('+')
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
            {
                Ok(u64::MAX)
            } else {
                Err(err)
            }
        })
}
