use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use serde_json::{Value, json};

use crate::boundary::tools::ToolEvent;

use super::{
    Arguments, CancellationToken, Document, ErrorKind, GatewayError, State, Tool, ToolOutput,
    ToolRequest, ToolResult, check_cancel, line_end, output, path_for, python_lines, rejected,
    warning,
};

const READ_MAX: usize = 64 << 20;
const LINE_MAX: usize = 1 << 20;
const MUTATION_MAX: usize = 16 << 20;
const EDIT_DIFF_MAX: usize = 16 << 20;
const MAX_EDIT_FACTS: usize = 8192;
const WRITE_PREVIEW: usize = 64 * 1024;

pub(super) async fn execute(
    state: Arc<State>,
    tool: Tool,
    request: ToolRequest,
    args: Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    let raw = args.text("path");
    if tool == Tool::Write && raw.contains('\0') {
        return Err(rejected(format!(
            "write: error writing '{raw}': embedded null character in path"
        )));
    }
    let path = path_for(request.workspace.as_deref(), raw)?;
    if tool == Tool::Read {
        let active = cancel.clone();
        let content = state
            .blocking(cancel, move || read(&path, &args, &active))
            .await?;
        check_cancel(cancel)?;
        return Ok(output(content, true));
    }
    let requested = path.clone();
    let target = state
        .blocking(cancel, move || {
            target_path(&requested).map_err(|error| mutation_error(tool, &requested, &error))
        })
        .await?;
    let lock = {
        let mut files = state.files.lock().unwrap();
        files.retain(|_, lock| lock.strong_count() > 0);
        match files.get(&target).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                files.insert(target.clone(), Arc::downgrade(&lock));
                lock
            }
        }
    };
    let _owner = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(super::cancelled().into()),
        owner = lock.lock_owned() => owner,
    };
    let active = cancel.clone();
    let requested = path.clone();
    let id = request.call.id.clone();
    let result = state
        .blocking(cancel, move || {
            check_cancel(&active)?;
            if target_path(&requested).map_err(|error| mutation_error(tool, &requested, &error))?
                != target
            {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    format!("write target changed for '{}'", requested.display()),
                )
                .into());
            }
            mutate(&requested, &target, tool, &args, &id, &active)
        })
        .await?;
    settle_facts(&request, &path, result.facts, &result.content).await?;
    Ok(output(result.content, result.success))
}

async fn settle_facts(
    request: &ToolRequest,
    path: &Path,
    facts: Vec<Document>,
    content: &str,
) -> ToolResult<()> {
    let hint = format!(
        "File change already committed at '{}'. {content}",
        path.display()
    );
    request
        .feedback
        .interruption_hint(&request.call.id, hint.clone());
    let count = facts.len();
    let mut rejected = 0;
    let mut first = None;
    for fields in facts {
        if let Err(error) = request
            .events
            .emit(ToolEvent::Fact {
                kind: "diff_content".into(),
                fields,
            })
            .await
        {
            rejected += 1;
            first.get_or_insert(error);
        }
    }
    if let Some(error) = first {
        let detail =
            format!("{hint}\nDiff delivery failed for {rejected} of {count} fact(s): {error}");
        let mut failure = GatewayError::new(ErrorKind::WriteUncertain, &detail);
        failure.source = Some(error.into());
        if let Err(notice) = warning(request, &detail).await {
            failure
                .detail
                .push_str(&format!("\nWarning delivery also failed: {notice}"));
            tracing::error!(path = %path.display(), %notice, "committed file change could not be reported through tool events");
        }
        return Err(failure.into());
    }
    Ok(())
}

pub(super) fn reason(error: &io::Error) -> &str {
    match error.kind() {
        io::ErrorKind::NotFound => "No such file",
        io::ErrorKind::PermissionDenied => "Permission denied",
        io::ErrorKind::IsADirectory => "Is a directory",
        io::ErrorKind::NotADirectory => "Not a directory",
        _ => "I/O error",
    }
}

pub(super) fn regular_file(path: &Path) -> io::Result<(File, Metadata)> {
    require_regular(&fs::metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    require_regular(&meta)?;
    Ok((file, meta))
}

fn require_regular(meta: &Metadata) -> io::Result<()> {
    if meta.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Not a regular file",
        ));
    }
    Ok(())
}

pub(super) fn file_reason(error: &io::Error) -> String {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::NotADirectory
    ) {
        reason(error).into()
    } else {
        error.to_string()
    }
}

pub(super) fn mtime(meta: &Metadata) -> i64 {
    match meta
        .modified()
        .unwrap_or(std::time::UNIX_EPOCH)
        .duration_since(std::time::UNIX_EPOCH)
    {
        Ok(age) => age.as_secs() as i64,
        Err(age) => -(age.duration().as_secs() as i64),
    }
}

pub(super) fn size_label(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let kb = bytes as f64 / 1024.0;
    if (kb * 10.0).round() < 10240.0 {
        format!("{kb:.1} KB")
    } else {
        format!("{:.1} MB", kb / 1024.0)
    }
}

enum FailureForFile {
    TooLarge(super::Failure),
    Failed(super::Failure),
    InvalidUtf8,
}

fn read(path: &Path, args: &Arguments, cancel: &CancellationToken) -> ToolResult<String> {
    let err = |error: io::Error| {
        rejected(format!(
            "read_file: {}: {}",
            path.display(),
            file_reason(&error)
        ))
    };
    let (mut file, meta) = regular_file(path).map_err(err)?;
    let mut head = Vec::with_capacity(8192);
    (&mut file).take(8192).read_to_end(&mut head).map_err(err)?;
    if head.contains(&0) {
        let mime = mime_guess::from_path(path).first_raw().unwrap_or("unknown");
        let hint = if super::image::recognized(&head)
            || matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
            " — use ReadImage to view images"
        } else {
            ""
        };
        return Err(rejected(format!(
            "read_file: {}: Binary file ({mime}){hint}",
            path.display()
        )));
    }
    if meta.len() > READ_MAX as u64 {
        return Err(too_large_read(path, meta.len()));
    }
    let offset = args.integer("offset");
    let limit = args.integer("limit").clamp(1, 2000) as usize;
    let numbered = args.flag("line_numbers");
    let start = if offset < 0 {
        let (count, _, _) = read_window(&mut file, path, 0, 0, false, cancel)?;
        count.saturating_sub(offset.unsigned_abs() as usize)
    } else {
        offset.saturating_sub(1).max(0) as usize
    };
    let (total, encoding, lines) = read_window(&mut file, path, start, limit, numbered, cancel)?;
    let path = path.display();
    if total == 0 {
        return Ok(format!("[file: {path} | empty | {encoding}]"));
    }
    let mtime = mtime(&meta);
    if start >= total {
        return Ok(format!(
            "[file: {path} | offset {offset} beyond EOF ({total} lines) | {encoding} | mtime {mtime}]"
        ));
    }
    let end = start + lines.len();
    let mut result = format!(
        "[file: {path} | lines {}-{end}/{total} | {encoding} | mtime {mtime}]\n{}",
        start + 1,
        lines.join("\n")
    );
    if end < total {
        result.push_str(&format!("\n[... {} more lines]", total - end));
    }
    Ok(result)
}

fn too_large_read(path: &Path, bytes: u64) -> super::Failure {
    let quoted = shell_words::quote(&path.to_string_lossy()).into_owned();
    rejected(format!(
        "read_file: {}: {} exceeds the {} read gate (MAX_READ_BYTES).\nRead a slice instead, e.g.: sed -n '1,20p' {quoted}\nor grep it: Grep with pattern=... path={quoted}",
        path.display(),
        size_label(bytes),
        size_label(READ_MAX as u64),
    ))
}

#[derive(Clone, Copy)]
struct Window {
    start: usize,
    limit: usize,
    numbered: bool,
}

fn read_window(
    file: &mut File,
    path: &Path,
    start: usize,
    limit: usize,
    numbered: bool,
    cancel: &CancellationToken,
) -> ToolResult<(usize, &'static str, Vec<String>)> {
    let window = Window {
        start,
        limit,
        numbered,
    };
    match scan(file, path, window, false, cancel) {
        Ok((total, lines)) => Ok((total, "utf-8", lines)),
        Err(FailureForFile::InvalidUtf8) => scan(file, path, window, true, cancel)
            .map(|(total, lines)| (total, "latin-1", lines))
            .map_err(|error| match error {
                FailureForFile::Failed(error) | FailureForFile::TooLarge(error) => error,
                FailureForFile::InvalidUtf8 => unreachable!("Latin-1 accepts all bytes"),
            }),
        Err(FailureForFile::Failed(error) | FailureForFile::TooLarge(error)) => Err(error),
    }
}

fn scan(
    file: &mut File,
    path: &Path,
    window: Window,
    latin1: bool,
    cancel: &CancellationToken,
) -> std::result::Result<(usize, Vec<String>), FailureForFile> {
    let io_error = |error: io::Error| {
        FailureForFile::Failed(rejected(format!("read_file: {}: {error}", path.display())))
    };
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut scan = Scanner {
        window,
        lines: Vec::new(),
        count: 0,
        current: String::new(),
        chars: 0,
        after_cr: false,
    };
    let mut bytes = vec![0; 65_536 + 4];
    let mut carry = 0;
    let mut total = 0;
    let mut first_chars = true;
    loop {
        check_cancel(cancel).map_err(|error| FailureForFile::Failed(error.into()))?;
        let read = file.read(&mut bytes[carry..]).map_err(io_error)?;
        total += read;
        if total > READ_MAX {
            return Err(FailureForFile::TooLarge(too_large_read(path, total as u64)));
        }
        if read == 0 {
            if carry != 0 {
                return Err(FailureForFile::InvalidUtf8);
            }
            break;
        }
        let end = carry + read;
        carry = 0;
        if latin1 {
            scan.accept(bytes[..end].iter().copied().map(char::from));
            continue;
        }
        let text = match std::str::from_utf8(&bytes[..end]) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                carry = end - error.valid_up_to();
                std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("valid UTF-8 prefix")
            }
            Err(_) => return Err(FailureForFile::InvalidUtf8),
        };
        if !text.is_empty() {
            let text = if first_chars {
                text.strip_prefix('\u{feff}').unwrap_or(text)
            } else {
                text
            };
            first_chars = false;
            scan.accept(text.chars());
        }
        bytes.copy_within(end - carry..end, 0);
    }
    if scan.chars != 0 {
        scan.line();
    }
    Ok((scan.count, scan.lines))
}

struct Scanner {
    window: Window,
    lines: Vec<String>,
    count: usize,
    current: String,
    chars: usize,
    after_cr: bool,
}

impl Scanner {
    fn keep_line(&self) -> bool {
        self.count >= self.window.start && self.count - self.window.start < self.window.limit
    }

    fn accept(&mut self, chars: impl Iterator<Item = char>) {
        for ch in chars {
            if std::mem::replace(&mut self.after_cr, ch == '\r') && ch == '\n' {
                continue;
            }
            if line_end(ch) {
                self.line();
            } else {
                if self.keep_line() && self.chars < LINE_MAX {
                    self.current.push(ch);
                }
                self.chars += 1;
            }
        }
    }

    fn line(&mut self) {
        if self.keep_line() {
            let mut line = if self.window.numbered {
                format!("{}→{}", self.count + 1, self.current)
            } else {
                std::mem::take(&mut self.current)
            };
            if self.chars > LINE_MAX {
                line.push_str(&format!(
                    "… [line truncated: +{} chars over MAX_LINE_BYTES]",
                    self.chars - LINE_MAX
                ));
            }
            self.lines.push(line);
        }
        self.current.clear();
        self.chars = 0;
        self.count += 1;
    }
}

struct Mutation {
    success: bool,
    content: String,
    facts: Vec<Document>,
}

fn mutation_error(tool: Tool, path: &Path, error: &io::Error) -> super::Failure {
    if tool == Tool::Write {
        write_error(path, error)
    } else {
        rejected(format!("edit: {}: {}", path.display(), file_reason(error)))
    }
}

fn mutate(
    path: &Path,
    target: &Path,
    tool: Tool,
    args: &Arguments,
    id: &str,
    cancel: &CancellationToken,
) -> ToolResult<Mutation> {
    let io_error = |error: io::Error| mutation_error(tool, path, &error);
    check_cancel(cancel)?;
    let metadata = match fs::symlink_metadata(target) {
        Ok(meta) => {
            #[cfg(target_os = "linux")]
            if tool == Tool::Write && !meta.is_file() && !meta.is_dir() {
                return special_write(path, target, &meta, args.text("content"), id, cancel);
            }
            require_regular(&meta).map_err(io_error)?;
            Some(meta)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && tool == Tool::Write => None,
        Err(error) => return Err(io_error(error)),
    };
    let mut snapshot = metadata
        .as_ref()
        .map(|expected| Snapshot::open(path, target, expected, tool))
        .transpose()?;
    let shown = path.to_string_lossy();
    let (mutation, text) = if tool == Tool::Write {
        let new = args.text("content");
        if new.len() > MUTATION_MAX {
            return Err(rejected("write: content exceeds 16 MiB"));
        }
        let bytes = new.len();
        let lines = python_lines(new).count();
        let old = snapshot
            .as_mut()
            .map(|file| file.write_preview(path, cancel))
            .transpose()?
            .flatten();
        let mut content = if snapshot.is_some() {
            let count = old.as_ref().map_or(0, |old| old.lines);
            format!("write: ok (overwritten)\n  {count} → {lines} lines, {bytes} bytes")
        } else {
            format!("write: ok (created)\n  {lines} lines, {bytes} bytes")
        };
        if old.as_ref().is_some_and(|old| old.partial) {
            content.push_str(
                "\n  Diff shows only the first 64 KiB of the previous file (at a UTF-8 boundary).",
            );
        }
        let before = old.as_ref().map(|old| old.text.as_str());
        (
            Mutation {
                success: true,
                content,
                facts: vec![diff(&shown, id, before, new, 1, 1)],
            },
            new.to_owned(),
        )
    } else {
        let old = snapshot
            .as_mut()
            .expect("Edit opened its target")
            .edit_text(path, cancel)?;
        edit(&shown, id, &old, args, cancel)?
    };
    let staged = StagedWrite::prepare(path, target, snapshot.as_ref(), &text, cancel)?;
    staged.commit(path, target, snapshot.as_ref(), cancel)?;
    Ok(mutation)
}

#[cfg(target_os = "linux")]
fn special_write(
    path: &Path,
    target: &Path,
    expected: &Metadata,
    text: &str,
    id: &str,
    cancel: &CancellationToken,
) -> ToolResult<Mutation> {
    use std::os::unix::fs::FileTypeExt;

    if text.len() > MUTATION_MAX {
        return Err(rejected("write: content exceeds 16 MiB"));
    }
    if !expected.file_type().is_fifo() {
        return write_special_descriptor(path, target, expected, text, id, cancel);
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                isolate_fifo_descriptors().map_err(|error| write_error(path, &error))?;
                write_special_descriptor(path, target, expected, text, id, cancel)
            })
            .map_err(|error| write_error(path, &error))?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(target_os = "linux")]
fn isolate_fifo_descriptors() -> io::Result<()> {
    // An unrelated fork can inherit a CLOEXEC writer until its exec completes.
    // Detach this short-lived thread's fd table before opening the writer.
    let result = unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_UNSHARE as i32) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
    ) {
        return Err(error);
    }
    if unsafe { libc::unshare(libc::CLONE_FILES) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
fn write_special_descriptor(
    path: &Path,
    target: &Path,
    expected: &Metadata,
    text: &str,
    id: &str,
    cancel: &CancellationToken,
) -> ToolResult<Mutation> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    };
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(1);
    const RETRY: Duration = Duration::from_millis(5);
    let error = |error: io::Error| write_error(path, &error);
    let pinned = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(target)
        .map_err(error)?;
    let actual = pinned.metadata().map_err(error)?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(GatewayError::new(
            ErrorKind::Conflict,
            format!("write target changed for '{}'", path.display()),
        )
        .into());
    }
    let file_type = actual.file_type();
    let bounded_device = file_type.is_char_device()
        && libc::major(actual.rdev()) == 1
        && matches!(libc::minor(actual.rdev()), 3 | 5 | 7);
    if !file_type.is_fifo() && !bounded_device {
        return Err(rejected(format!(
            "write: cannot write '{}': Not a supported special file",
            path.display()
        )));
    }
    let descriptor = format!("/proc/thread-self/fd/{}", pinned.as_raw_fd());
    let deadline = Instant::now() + WAIT;
    let mut file = loop {
        check_cancel(cancel)?;
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&descriptor)
        {
            Ok(file) => break file,
            Err(io)
                if file_type.is_fifo()
                    && io.raw_os_error() == Some(libc::ENXIO)
                    && Instant::now() < deadline =>
            {
                std::thread::park_timeout(RETRY);
            }
            Err(io) => return Err(error(io)),
        }
    };
    let mut written = 0;
    let bytes = text.as_bytes();
    let mut interrupted = None;
    while written < bytes.len() {
        if cancel.is_cancelled() {
            if written == 0 {
                return Err(super::cancelled().into());
            }
            interrupted = Some("cancelled".into());
            break;
        }
        if Instant::now() >= deadline {
            let reason = "timed out waiting for special file to accept bytes";
            if written == 0 {
                return Err(rejected(format!(
                    "write: cannot write '{}': {reason}",
                    path.display()
                )));
            }
            interrupted = Some(reason.into());
            break;
        }
        let end = (written + 65_536).min(bytes.len());
        match file.write(&bytes[written..end]) {
            Ok(size) if size > 0 => written += size,
            Err(io)
                if matches!(
                    io.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) && Instant::now() < deadline =>
            {
                std::thread::park_timeout(RETRY);
            }
            result => {
                let io = result
                    .err()
                    .unwrap_or_else(|| io::ErrorKind::WriteZero.into());
                if written == 0 {
                    return Err(error(io));
                }
                interrupted = Some(file_reason(&io));
                break;
            }
        }
    }
    let complete =
        std::str::from_utf8(&bytes[..written]).map_or_else(|error| error.valid_up_to(), str::len);
    let accepted = &text[..complete];
    let fragment = written - complete;
    let old = (bounded_device && libc::minor(actual.rdev()) == 3).then_some("");
    let success = interrupted.is_none();
    let mut content = match interrupted {
        Some(reason) => format!(
            "write: stopped after writing {written}/{} bytes to '{}': {reason}",
            bytes.len(),
            path.display()
        ),
        None => format!(
            "write: ok (overwritten)\n  0 → {} lines, {written} bytes",
            python_lines(text).count()
        ),
    };
    if fragment != 0 {
        content.push_str(&format!(". The final {fragment} byte(s) are an incomplete UTF-8 character and are omitted from the diff."));
    }
    Ok(Mutation {
        success,
        content,
        facts: vec![diff(&path.to_string_lossy(), id, old, accepted, 1, 1)],
    })
}

fn target_path(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_owned();
    for _ in 0..40 {
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_symlink() => {
                let link = fs::read_link(&target)?;
                target = target.parent().unwrap_or(Path::new(".")).join(link);
                if !target.parent().is_some_and(Path::is_dir) {
                    return Err(io::ErrorKind::NotFound.into());
                }
            }
            Ok(_) => return target.canonicalize(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return canonical_missing(&target);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many symbolic links"))
}

fn canonical_missing(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(mut base) => {
                base.extend(missing.into_iter().rev());
                return Ok(base);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or(error)?);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

struct Snapshot {
    file: File,
    revision: Metadata,
    readable: bool,
}

impl Snapshot {
    fn open(path: &Path, target: &Path, expected: &Metadata, tool: Tool) -> ToolResult<Self> {
        let error = |error: io::Error| mutation_error(tool, path, &error);
        let (file, readable) = match mutation_file(target, false) {
            Ok(file) => (file, true),
            Err(e) if tool == Tool::Write && e.kind() == io::ErrorKind::PermissionDenied => {
                (mutation_file(target, true).map_err(error)?, false)
            }
            Err(e) => return Err(error(e)),
        };
        let revision = file.metadata().map_err(error)?;
        require_regular(&revision).map_err(error)?;
        if !same_revision(expected, &revision) {
            return Err(changed_target(path));
        }
        Ok(Self {
            file,
            revision,
            readable,
        })
    }

    fn edit_text(&mut self, path: &Path, cancel: &CancellationToken) -> ToolResult<String> {
        if self.revision.len() > MUTATION_MAX as u64 {
            return Err(rejected("edit: previous file exceeds 16 MiB"));
        }
        let mut bytes = Vec::new();
        let mut input = (&mut self.file).take(self.revision.len());
        let mut chunk = [0; 65_536];
        loop {
            check_cancel(cancel)?;
            let size = input
                .read(&mut chunk)
                .map_err(|e| mutation_error(Tool::Edit, path, &e))?;
            if size == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..size]);
        }
        if bytes.len() as u64 != self.revision.len() {
            return Err(changed_target(path));
        }
        let text = String::from_utf8(bytes)
            .map_err(|error| rejected(format!("edit: {}: {error}", path.display())))?;
        Ok(normalize_newlines(text))
    }

    fn write_preview(
        &mut self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> ToolResult<Option<Preview>> {
        if !self.readable {
            return Ok(None);
        }
        let partial = self.revision.len() > MUTATION_MAX as u64;
        let cap = if partial {
            WRITE_PREVIEW
        } else {
            self.revision.len() as usize
        };
        let mut input = (&mut self.file).take(self.revision.len());
        let mut bytes = [0; 65_536 + 3];
        let mut trailing = 0;
        let mut scanned = 0;
        let mut prefix = String::new();
        let mut prefix_complete = false;
        let mut lines = 0;
        let mut last = None;
        loop {
            check_cancel(cancel)?;
            let size = match input.read(&mut bytes[trailing..]) {
                Ok(0) => break,
                Ok(size) => size,
                Err(_) => return Ok(None),
            };
            scanned += size as u64;
            let available = &bytes[..trailing + size];
            let text = match std::str::from_utf8(available) {
                Ok(text) => text,
                Err(error) if error.error_len().is_none() => {
                    std::str::from_utf8(&available[..error.valid_up_to()])
                        .expect("validated UTF-8 prefix")
                }
                Err(_) => return Ok(None),
            };
            if !prefix_complete {
                let end =
                    text.floor_char_boundary(cap.saturating_sub(prefix.len()).min(text.len()));
                prefix.push_str(&text[..end]);
                prefix_complete = end < text.len() || prefix.len() == cap;
            }
            for ch in text.chars() {
                if line_end(ch) && !(ch == '\n' && last == Some('\r')) {
                    lines += 1;
                }
                last = Some(ch);
            }
            let complete = text.len();
            trailing = available.len() - complete;
            bytes.copy_within(complete..complete + trailing, 0);
        }
        if scanned != self.revision.len() {
            return Err(changed_target(path));
        }
        if trailing != 0 {
            return Ok(None);
        }
        if last.is_some_and(|ch| !line_end(ch)) {
            lines += 1;
        }
        Ok(Some(Preview {
            text: normalize_newlines(prefix),
            lines,
            partial,
        }))
    }
}

struct Preview {
    text: String,
    lines: usize,
    partial: bool,
}

fn normalize_newlines(text: String) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    }
}

fn changed_target(path: &Path) -> super::Failure {
    GatewayError::new(
        ErrorKind::Conflict,
        format!(
            "write target changed for '{}'; reread it before retrying",
            path.display()
        ),
    )
    .into()
}

fn mutation_file(target: &Path, write: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(!write).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(target)
}

fn same_revision(a: &Metadata, b: &Metadata) -> bool {
    if !a.is_file() || !b.is_file() || a.len() != b.len() || a.modified().ok() != b.modified().ok()
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            a.dev(),
            a.ino(),
            a.mode(),
            a.uid(),
            a.gid(),
            a.nlink(),
            a.ctime(),
            a.ctime_nsec(),
        ) == (
            b.dev(),
            b.ino(),
            b.mode(),
            b.uid(),
            b.gid(),
            b.nlink(),
            b.ctime(),
            b.ctime_nsec(),
        )
    }
    #[cfg(not(unix))]
    {
        a.created().ok() == b.created().ok() && a.permissions() == b.permissions()
    }
}

fn diff(
    path: &str,
    id: &str,
    old: Option<&str>,
    new: &str,
    old_line: usize,
    new_line: usize,
) -> Document {
    let Value::Object(mut fields) = json!({
        "path": path, "new_text": new, "old_start_line": old_line, "new_start_line": new_line, "tool_call_id": id,
    }) else {
        unreachable!()
    };
    if let Some(old) = old {
        fields.insert("old_text".into(), old.into());
    }
    fields
}

fn edit(
    path: &str,
    id: &str,
    old: &str,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<(Mutation, String)> {
    let needle = args.text("old_string");
    let replacement = args.text("new_string");
    let all = args.flag("replace_all");
    if needle.is_empty() {
        return Err(rejected("edit: old_string cannot be empty"));
    }
    let mut positions = Vec::new();
    let mut count = 0;
    for (at, _) in old.match_indices(needle) {
        if count % 256 == 0 {
            check_cancel(cancel)?;
        }
        count += 1;
        if count <= 5 {
            positions.push(at);
        }
    }
    if count == 0 {
        let total = python_lines(old).count();
        if total == 0 {
            return Err(rejected("edit: old_string not found (file is empty)"));
        }
        let first = python_lines(old).take(3).collect::<Vec<_>>().join("\n");
        return Err(rejected(format!(
            "edit: old_string not found in {total} lines\nfile starts with:\n{first}"
        )));
    }
    let old_lines = LineIndex::new(old);
    if count > 1 && !all {
        let lines = positions
            .iter()
            .map(|at| old_lines.line(*at).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(rejected(format!(
            "edit: ambiguous ({count} matches) at lines: {lines} — use replace_all=True"
        )));
    }
    let size =
        (old.len() - count * needle.len()).saturating_add(count.saturating_mul(replacement.len()));
    if size > MUTATION_MAX {
        return Err(rejected("edit: resulting file exceeds 16 MiB"));
    }
    let mut text = String::with_capacity(size);
    let mut previous = 0;
    for (at, _) in old.match_indices(needle) {
        check_cancel(cancel)?;
        text.push_str(&old[previous..at]);
        text.push_str(replacement);
        previous = at + needle.len();
    }
    text.push_str(&old[previous..]);
    let mut facts = Vec::new();
    if count <= MAX_EDIT_FACTS {
        let new_lines = LineIndex::new(&text);
        let mut bytes = 0usize;
        let mut delta = 0isize;
        for (at, _) in old.match_indices(needle) {
            check_cancel(cancel)?;
            let new_at = at.saturating_add_signed(delta);
            delta += replacement.len() as isize - needle.len() as isize;
            let (before, old_line) = old_lines.window(at, needle.len());
            let (after, new_line) = new_lines.window(new_at, replacement.len());
            bytes += before.len() + after.len();
            if bytes > EDIT_DIFF_MAX {
                return Err(rejected(
                    "edit: too many replacements for the diff budget (total diff windows exceed 16 MiB)",
                ));
            }
            facts.push(diff(
                path,
                id,
                Some(&diff_text(before)),
                &diff_text(after),
                old_line,
                new_line,
            ));
        }
    }
    if facts.is_empty() {
        facts.push(diff(path, id, Some(old), &text, 1, 1));
    }
    let old_total = python_lines(old).count();
    let new_total = python_lines(&text).count();
    let content = if all {
        format!("edit: ok ({count} replacements)\n  file: {old_total} → {new_total} lines")
    } else {
        let line = old_lines.line(positions[0]);
        let (old_count, new_count) = (
            python_lines(needle).count(),
            python_lines(replacement).count(),
        );
        format!(
            "edit: ok @ line {line}\n  replaced: {old_count} → {new_count} lines\n  file: {old_total} → {new_total} lines"
        )
    };
    Ok((
        Mutation {
            success: true,
            content,
            facts,
        },
        text,
    ))
}

struct LineIndex<'a> {
    text: &'a str,
    starts: Vec<u32>,
}

impl<'a> LineIndex<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| (at + 1) as u32));
        Self { text, starts }
    }

    fn line(&self, at: usize) -> usize {
        self.starts.partition_point(|start| *start as usize <= at)
    }

    fn window(&self, at: usize, len: usize) -> (&'a str, usize) {
        let first = self.line(at).saturating_sub(4);
        let last = self.line(at + len.saturating_sub(1)) + 3;
        let start = self.starts[first] as usize;
        let end = self
            .starts
            .get(last)
            .map_or(self.text.len(), |end| *end as usize);
        (&self.text[start..end], first + 1)
    }
}

fn diff_text(text: &str) -> String {
    text.split_terminator('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_error(path: &Path, error: &io::Error) -> super::Failure {
    let reason = if error.kind() == io::ErrorKind::NotFound {
        "No such file or directory".into()
    } else {
        file_reason(error)
    };
    rejected(format!(
        "write: cannot write '{}': {reason}",
        path.display()
    ))
}

struct StagedWrite {
    temporary: tempfile::NamedTempFile,
    directories: CreatedDirectories,
}

impl StagedWrite {
    fn prepare(
        path: &Path,
        target: &Path,
        old: Option<&Snapshot>,
        text: &str,
        cancel: &CancellationToken,
    ) -> ToolResult<Self> {
        let error = |error: io::Error| write_error(path, &error);
        let parent = target
            .parent()
            .ok_or_else(|| rejected("cannot write filesystem root"))?;
        check_cancel(cancel)?;
        let mut directories = CreatedDirectories::default();
        directories.create(parent, cancel)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".wing-write-");
        #[cfg(unix)]
        if old.is_none() {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
        let mut temporary = builder.tempfile_in(parent).map_err(error)?;
        for chunk in text.as_bytes().chunks(65_536) {
            check_cancel(cancel)?;
            temporary.write_all(chunk).map_err(error)?;
        }
        if let Some(old) = old {
            temporary
                .as_file()
                .set_permissions(old.revision.permissions())
                .map_err(error)?;
        }
        temporary.as_file().sync_all().map_err(error)?;
        Ok(Self {
            temporary,
            directories,
        })
    }

    fn commit(
        mut self,
        path: &Path,
        target: &Path,
        old: Option<&Snapshot>,
        cancel: &CancellationToken,
    ) -> ToolResult<()> {
        let error = |error: io::Error| write_error(path, &error);
        check_cancel(cancel)?;
        if target_path(path).ok().as_deref() != Some(target) {
            return Err(changed_target(path));
        }
        if let Some(old) = old {
            let named = fs::symlink_metadata(target).map_err(|_| changed_target(path))?;
            if !same_revision(&old.revision, &named) {
                return Err(changed_target(path));
            }
            let writable = mutation_file(target, true).map_err(error)?;
            let pinned = old.file.metadata().map_err(error)?;
            let current = writable.metadata().map_err(error)?;
            if !same_revision(&old.revision, &pinned) || !same_revision(&old.revision, &current) {
                return Err(changed_target(path));
            }
            check_cancel(cancel)?;
            self.temporary.persist(target).map_err(|e| error(e.error))?;
        } else {
            check_cancel(cancel)?;
            self.temporary.persist_noclobber(target).map_err(|e| {
                if e.error.kind() == io::ErrorKind::AlreadyExists {
                    changed_target(path)
                } else {
                    error(e.error)
                }
            })?;
        }
        self.directories.committed = true;
        Ok(())
    }
}

#[cfg(test)]
#[path = "files/repair_tests.rs"]
mod repair_tests;

#[derive(Default)]
struct CreatedDirectories {
    paths: Vec<PathBuf>,
    committed: bool,
}

impl CreatedDirectories {
    fn create(&mut self, parent: &Path, cancel: &CancellationToken) -> ToolResult<()> {
        let missing = parent
            .ancestors()
            .take_while(|ancestor| !ancestor.is_dir())
            .collect::<Vec<_>>();
        for directory in missing.into_iter().rev() {
            check_cancel(cancel)?;
            match fs::create_dir(directory) {
                Ok(()) => self.paths.push(directory.to_owned()),
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists && directory.is_dir() => {}
                Err(error) => {
                    return Err(rejected(format!(
                        "cannot create directory '{}': {}",
                        directory.display(),
                        file_reason(&error)
                    )));
                }
            }
        }
        Ok(())
    }
}

impl Drop for CreatedDirectories {
    fn drop(&mut self) {
        if !self.committed {
            for path in self.paths.iter().rev() {
                if let Err(error) = fs::remove_dir(path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(path = %path.display(), %error, "could not roll back builtin write directory");
                }
            }
        }
    }
}
