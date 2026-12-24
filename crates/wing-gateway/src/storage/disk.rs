use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::boundary::{Document, ErrorKind, GatewayError, Result};
use serde_json::Value;

pub const HISTORY: &str = "history.jsonl";
pub const GZIP: &str = "history.jsonl.gz";
pub const METADATA: &str = "metadata.json";
pub const MAX_LINE: usize = 32 * 1024 * 1024;

pub fn io(error: io::Error) -> GatewayError {
    let mut failure = GatewayError::new(ErrorKind::Unavailable, format!("storage I/O: {error}"));
    failure.source = Some(error.into());
    failure
}

pub fn optional<T>(result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(error)),
    }
}

pub fn invalid(message: &str) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, message)
}

pub fn changed(message: &str) -> GatewayError {
    GatewayError::new(ErrorKind::Conflict, message)
}

fn safe_name(name: &str, limit: usize) -> bool {
    !name.is_empty()
        && name.len() <= limit
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.contains("..")
        && !name.bytes().any(|byte| byte.is_ascii_control())
}

pub fn valid_id(name: &str) -> bool {
    safe_name(name, 128)
}

pub fn file_name(name: &str) -> Result<()> {
    if !safe_name(name, 128) {
        return Err(invalid(
            "invalid file name or conflict suffix exceeds the file name limit",
        ));
    }
    Ok(())
}

pub fn media_id(id: &str) -> Result<()> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("invalid media id"));
    }
    Ok(())
}

pub fn aux_name(key: &str) -> Result<String> {
    if key.is_empty()
        || key.len() > 100
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || matches!(key, "metadata" | "history")
    {
        return Err(invalid("invalid history auxiliary key"));
    }
    Ok(format!("{key}.json"))
}

pub fn directory(path: &Path) -> Result<Option<Metadata>> {
    let Some(metadata) = optional(fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    if !metadata.is_dir() {
        return Err(changed(
            "storage directory is occupied by a non-directory entry",
        ));
    }
    Ok(Some(metadata))
}

pub fn mkdir(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            directory(path)?.ok_or_else(|| changed("storage directory disappeared"))?;
            Ok(())
        }
        Err(error) => Err(io(error)),
    }
}

pub fn directory_entries(path: &Path) -> Result<Option<fs::ReadDir>> {
    if directory(path)?.is_none() {
        return Ok(None);
    }
    optional(fs::read_dir(path))
}

pub fn entry_id(metadata: &Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    format!("{:?}", metadata.created())
}

pub(super) fn physical_id(metadata: &Metadata) -> String {
    let birth = metadata.created().ok();
    format!("{}:{birth:?}", entry_id(metadata))
}

#[cfg(unix)]
pub(super) fn changed_at(metadata: &Metadata) -> Option<std::time::SystemTime> {
    use std::{
        os::unix::fs::MetadataExt,
        time::{Duration, SystemTime},
    };
    let seconds = metadata.ctime();
    let delta = Duration::from_secs(seconds.unsigned_abs());
    let integral = if seconds < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(delta)?
    } else {
        SystemTime::UNIX_EPOCH.checked_add(delta)?
    };
    integral.checked_add(Duration::from_nanos(metadata.ctime_nsec().try_into().ok()?))
}

#[cfg(not(unix))]
pub(super) fn changed_at(metadata: &Metadata) -> Option<std::time::SystemTime> {
    metadata.modified().ok()
}

pub fn file_key(metadata: &Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128,
            metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128
        )
    }
    #[cfg(not(unix))]
    format!(
        "{}:{}:{:?}",
        entry_id(metadata),
        metadata.len(),
        metadata.modified()
    )
}

pub fn actual_name(path: &Path, identity: &Metadata) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid storage name"))?;
    let parent = path.parent().expect("storage entry has a parent");
    #[cfg(target_os = "linux")]
    {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if let Ok(handle) = OpenOptions::new().read(true).custom_flags(flags).open(path)
            && let Ok(actual) = fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd()))
            && actual.parent() == Some(parent)
            && let Some(name) = actual.file_name().and_then(|name| name.to_str())
        {
            return Ok(name.to_owned());
        }
    }
    let mut alias = None;
    for entry in fs::read_dir(parent).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_name() == name {
            return Ok(name.to_owned());
        }
        if let Some(metadata) = optional(fs::symlink_metadata(entry.path()))?
            && entry_id(&metadata) == entry_id(identity)
        {
            alias = entry.file_name().into_string().ok();
        }
    }
    alias.ok_or_else(|| changed("could not resolve storage entry's on-disk name"))
}

pub fn regular(path: &Path, append: bool) -> Result<Option<File>> {
    open_regular(path, append, append, false)
}

pub(super) fn append_at(path: &Path, new: bool) -> Result<Option<File>> {
    open_regular(path, true, false, new)
}

fn open_regular(path: &Path, append: bool, create: bool, exclusive: bool) -> Result<Option<File>> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .append(append)
        .create(create)
        .create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Some(file) = optional(options.open(path))? else {
        return Ok(None);
    };
    if !file.metadata().map_err(io)?.is_file() {
        return Err(changed("storage entry is not a regular file"));
    }
    Ok(Some(file))
}

pub fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(mut file) = regular(path, false)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(io)?;
    Ok(Some(data))
}

pub fn json_object(path: &Path) -> Result<Option<Document>> {
    let Some(bytes) = read_bytes(path)? else {
        return Ok(None);
    };
    match super::json::decode(&bytes)? {
        Some(data) => Ok(Some(data)),
        None => {
            tracing::warn!(path = %path.display(), "invalid storage JSON object");
            Ok(Some(Document::new()))
        }
    }
}

pub fn read_aux(path: &Path, heal: bool, strict: bool) -> Result<Option<Document>> {
    let Some(bytes) = read_bytes(path)? else {
        return Ok(None);
    };
    let decoded = if path
        .file_name()
        .is_some_and(|name| name == "pending_compact.json")
    {
        Ok(crate::provider::token_count::decode_pending(&bytes).ok())
    } else {
        super::json::decode(&bytes)
    };
    if strict && !matches!(&decoded, Ok(Some(_))) {
        return Err(uncertain(io::Error::other(
            "invalid durable history recovery marker",
        )));
    }
    match decoded? {
        Some(data) => Ok(Some(data)),
        None => {
            tracing::warn!(path = %path.display(), "corrupted history auxiliary data");
            if heal {
                optional(fs::remove_file(path))?;
            }
            Ok(None)
        }
    }
}

pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, bytes, false)
}

pub(super) fn atomic_visible(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, bytes, true)
}

fn atomic_write(path: &Path, bytes: &[u8], visible: bool) -> Result<()> {
    stage_atomic(path, bytes, visible)?
        .persist(path)
        .map_err(|error| io(error.error))?;
    Ok(())
}

pub(super) fn stage_atomic(
    path: &Path,
    bytes: &[u8],
    visible: bool,
) -> Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".wing-write-");
    #[cfg(unix)]
    if visible {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    #[cfg(not(unix))]
    let _ = visible;
    let mut tmp = builder
        .tempfile_in(path.parent().expect("storage file has a parent"))
        .map_err(io)?;
    tmp.write_all(bytes).map_err(io)?;
    if let Some(metadata) = optional(fs::symlink_metadata(path))? {
        if !metadata.is_file() {
            return Err(changed("storage target is not a regular file"));
        }
        tmp.as_file()
            .set_permissions(metadata.permissions())
            .map_err(io)?;
    }
    tmp.as_file().sync_all().map_err(io)?;
    Ok(tmp)
}

pub(super) fn clean_atomic_temps(path: &Path) -> Result<()> {
    let Some(entries) = directory_entries(path)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.map_err(io)?;
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(".wing-write-"))
            .is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            && entry.file_type().map_err(io)?.is_file()
        {
            optional(fs::remove_file(entry.path()))?;
        }
    }
    Ok(())
}

pub fn write_object(path: &Path, data: &Document) -> Result<()> {
    atomic_visible(path, &encode_object(path, data)?)
}

pub(super) fn encode_object(path: &Path, data: &Document) -> Result<Vec<u8>> {
    super::json::check_depth(data)?;
    if path
        .file_name()
        .is_some_and(|name| name == "pending_compact.json")
    {
        serde_json::to_vec(&crate::provider::token_count::Pending(data))
    } else {
        serde_json::to_vec(data)
    }
    .map_err(|_| invalid("cannot encode storage JSON object"))
}

/// Persists directory entries after an atomic write or a move.
pub fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .and_then(|file| file.sync_all())
            .map_err(io)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn first_title(row: &Document) -> Option<&str> {
    if row.get("role").and_then(Value::as_str) != Some("user")
        || matches!(
            row.get("sender").and_then(Value::as_str),
            Some("wake" | "system" | "compaction" | "mixed")
        )
    {
        return None;
    }
    row.get("content").and_then(Value::as_str).and_then(|text| {
        text.split([
            '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
            '\u{2029}',
        ])
        .find(|line| !line.trim_matches(python_space).is_empty())
    })
}

fn python_space(value: char) -> bool {
    value.is_whitespace() || matches!(value, '\u{1c}'..='\u{1f}')
}

pub(super) fn display_title(line: &str) -> String {
    line.split(python_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(100)
        .collect()
}

pub fn title(rows: impl Iterator<Item = Document>) -> Option<String> {
    let mut image = false;
    for row in rows {
        if let Some(line) = first_title(&row) {
            return Some(display_title(line));
        }
        image |= row.get("role").and_then(Value::as_str) == Some("user")
            && !matches!(
                row.get("sender").and_then(Value::as_str),
                Some("wake" | "system" | "compaction" | "mixed")
            )
            && row
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|v| !v.is_empty());
    }
    image.then(|| "[image message]".into())
}

#[cfg(test)]
pub fn history_payload(records: &[Document]) -> Result<Vec<u8>> {
    Ok(encode_history(records, None)?.bytes)
}

pub(super) struct EncodedHistory {
    bytes: Vec<u8>,
    pub(super) budget: super::executor::ByteLease,
}

impl std::ops::Deref for EncodedHistory {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl EncodedHistory {
    #[cfg(test)]
    pub fn for_test(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            budget: super::executor::ByteLease::new(None),
        }
    }
}

pub(super) fn encode_history(
    records: &[Document],
    pool: Option<std::sync::Arc<tokio::sync::Semaphore>>,
) -> Result<EncodedHistory> {
    struct Encoder(EncodedHistory);
    impl Write for Encoder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let size = self.0.bytes.len().saturating_add(bytes.len());
            self.0.budget.reserve(size).map_err(io::Error::other)?;
            if size > self.0.bytes.capacity() {
                let capacity = size.div_ceil(64 * 1024) * (64 * 1024);
                self.0
                    .bytes
                    .try_reserve_exact(capacity - self.0.bytes.len())
                    .map_err(io::Error::other)?;
            }
            self.0.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut encoder = Encoder(EncodedHistory {
        bytes: Vec::new(),
        budget: super::executor::ByteLease::new(pool),
    });
    for record in records {
        serde_json::to_writer(&mut encoder, &crate::provider::token_count::Report(record))
            .map_err(|error| {
                if error.is_io() {
                    super::executor::overloaded()
                } else {
                    invalid("cannot encode history batch")
                }
            })?;
        encoder
            .write_all(b"\n")
            .map_err(|_| super::executor::overloaded())?;
    }
    Ok(encoder.0)
}

pub trait HistoryFile: Read + Write + Seek {
    fn length(&self) -> io::Result<u64>;
    fn version_metadata(&self) -> io::Result<Metadata>;
    fn truncate(&self, at: u64) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

impl HistoryFile for File {
    fn version_metadata(&self) -> io::Result<Metadata> {
        self.metadata()
    }

    fn length(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
    fn truncate(&self, at: u64) -> io::Result<()> {
        self.set_len(at)
    }
    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

pub fn append(
    file: &mut impl HistoryFile,
    payload: &[u8],
    confirmed: &mut Option<u64>,
) -> Result<()> {
    let start = match *confirmed {
        Some(offset) => {
            repair(file, offset).map_err(uncertain)?;
            offset
        }
        None => file.length().map_err(io)?,
    };
    let separator = needs_separator(file, start)?;
    *confirmed = Some(start);
    let write = if separator {
        file.write_all(b"\n").and_then(|()| file.write_all(payload))
    } else {
        file.write_all(payload)
    };
    if let Err(error) = write.and_then(|()| file.flush()).and_then(|()| file.sync()) {
        repair(file, start).map_err(uncertain)?;
        *confirmed = None;
        return Err(io(error));
    }
    *confirmed = None;
    Ok(())
}

pub(super) fn needs_separator(file: &mut impl HistoryFile, start: u64) -> Result<bool> {
    if start == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(start - 1)).map_err(io)?;
    let mut byte = [0];
    file.read_exact(&mut byte).map_err(io)?;
    Ok(byte[0] != b'\n')
}

fn repair(file: &mut impl HistoryFile, offset: u64) -> io::Result<()> {
    if file.length()? < offset {
        return Err(io::Error::other(
            "history ends before its confirmed boundary",
        ));
    }
    file.truncate(offset)?;
    file.sync()
}

pub fn uncertain(error: io::Error) -> GatewayError {
    let mut failure =
        GatewayError::new(ErrorKind::WriteUncertain, "history requires tail recovery");
    failure.source = Some(error.into());
    failure
}

pub fn archive_root(root: &Path) -> PathBuf {
    root.join(".archive")
}

pub(super) fn rename_new(source: &Path, target: &Path) -> Result<()> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let moved = nix::fcntl::renameat2(
        nix::fcntl::AT_FDCWD,
        source,
        nix::fcntl::AT_FDCWD,
        target,
        nix::fcntl::RenameFlags::RENAME_NOREPLACE,
    )
    .map_err(|error| io::Error::from_raw_os_error(error as i32));
    #[cfg(target_os = "macos")]
    let moved = (|| {
        use std::os::unix::ffi::OsStrExt;
        let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
        let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
        // Both C strings are valid for the duration of the call.
        if unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })();
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
    let moved = {
        let _ = (source, target);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "exclusive directory rename is unavailable",
        ))
    };
    moved.map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => {
            changed("session destination already exists")
        }
        _ => io(error),
    })
}
