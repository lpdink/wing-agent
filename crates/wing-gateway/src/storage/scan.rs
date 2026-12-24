use std::{
    fs::{File, Metadata},
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use flate2::read::MultiGzDecoder;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::boundary::storage::{
    HistoryBatch, HistoryCheckpoint, HistoryLine, HistoryReader, HistorySource, HistoryVersion,
    StorageArea,
};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream};

use super::{
    disk::{self, GZIP, HISTORY, MAX_LINE},
    executor::{Jobs, cancelled},
    json,
    session::Store,
};

const BLOCK: u64 = 64 * 1024;
const STEP: usize = 128 * 1024;

pub(super) fn version_key(compressed: bool, frozen: bool, info: &Metadata) -> String {
    format!(
        "{}:{}:{}",
        u8::from(compressed),
        u8::from(frozen),
        disk::file_key(info)
    )
}

pub(super) struct Snapshot {
    input: Input,
    pub version: HistoryVersion,
    _descriptor: Option<tokio::sync::OwnedSemaphorePermit>,
    line_budget: super::executor::ByteLease,
    frozen: bool,
    plain_snapshot: Option<(u64, Option<std::time::SystemTime>)>,
}

#[allow(clippy::large_enum_variant)]
enum Input {
    Plain(BufReader<File>),
    Gzip(BufReader<MultiGzDecoder<File>>),
}

impl Input {
    fn reader(&mut self) -> &mut dyn BufRead {
        match self {
            Self::Plain(file) => file,
            Self::Gzip(file) => file,
        }
    }

    fn restart(&mut self, offset: u64) -> Result<()> {
        match self {
            Self::Plain(file) => {
                file.seek(SeekFrom::Start(offset)).map_err(disk::io)?;
            }
            Self::Gzip(file) => {
                let mut source = file.get_ref().get_ref().try_clone().map_err(disk::io)?;
                source.rewind().map_err(disk::io)?;
                *file = BufReader::new(MultiGzDecoder::new(source));
            }
        }
        Ok(())
    }
}

impl Snapshot {
    pub fn open(path: &Path, confirmed: Option<u64>, area: StorageArea) -> Result<Option<Self>> {
        if let Some(file) = disk::regular(&path.join(HISTORY), false)? {
            let info = file.metadata().map_err(disk::io)?;
            let frozen = area == StorageArea::Archived;
            if confirmed.is_some_and(|offset| offset > info.len()) {
                return Err(disk::uncertain(io::Error::other(
                    "history is shorter than its recovery boundary",
                )));
            }
            return Ok(Some(Self {
                input: Input::Plain(BufReader::new(file)),
                _descriptor: None,
                line_budget: super::executor::ByteLease::new(None),
                frozen,
                plain_snapshot: Some((info.len(), info.modified().ok())),
                version: HistoryVersion {
                    key: version_key(false, frozen, &info),
                    lineage: None,
                    upper: Some(confirmed.unwrap_or(info.len())),
                    compressed: false,
                },
            }));
        }
        if confirmed.is_some() {
            return Err(disk::uncertain(io::Error::other(
                "history was removed during recovery",
            )));
        }
        let Some(file) = disk::regular(&path.join(GZIP), false)? else {
            return Ok(None);
        };
        let info = file.metadata().map_err(disk::io)?;
        if info.len() == 0 {
            return Err(disk::io(io::Error::other("empty compressed history")));
        }
        Ok(Some(Self {
            input: Input::Gzip(BufReader::new(MultiGzDecoder::new(file))),
            _descriptor: None,
            line_budget: super::executor::ByteLease::new(None),
            frozen: true,
            plain_snapshot: None,
            version: HistoryVersion {
                key: version_key(true, true, &info),
                lineage: None,
                upper: None,
                compressed: true,
            },
        }))
    }

    pub fn admit(mut self, jobs: &Jobs) -> Result<Self> {
        self._descriptor = Some(
            jobs.readers
                .clone()
                .try_acquire_owned()
                .map_err(|_| super::executor::overloaded())?,
        );
        self.line_budget = super::executor::ByteLease::new(Some(jobs.read_bytes.clone()));
        Ok(self)
    }

    fn check_plain(&self) -> Result<()> {
        if let (Input::Plain(file), Some((length, modified))) = (&self.input, self.plain_snapshot) {
            let info = file.get_ref().metadata().map_err(disk::io)?;
            if self.version.upper.is_some_and(|upper| info.len() < upper) {
                return Err(shrank());
            }
            if info.len() == length && info.modified().ok() != modified {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn check_gzip(&self) -> Result<()> {
        if let Input::Gzip(file) = &self.input {
            let info = file.get_ref().get_ref().metadata().map_err(disk::io)?;
            if version_key(true, true, &info) != self.version.key {
                return Err(GatewayError::new(
                    ErrorKind::HistoryChanged,
                    "compressed history changed during read",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Prefix {
    blocks: [u8; 32],
    position: u64,
    tail: Sha256,
}

impl Prefix {
    fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let size = bytes.len().min((BLOCK - self.position % BLOCK) as usize);
            self.tail.update(&bytes[..size]);
            self.position += size as u64;
            bytes = &bytes[size..];
            if self.position.is_multiple_of(BLOCK) {
                let mut combine = Sha256::new();
                if self.position > BLOCK {
                    combine.update(self.blocks);
                }
                combine.update(self.tail.finalize_reset());
                self.blocks = combine.finalize().into();
            }
        }
    }

    fn digest(&self) -> Vec<u8> {
        let mut digest = self.blocks.to_vec();
        digest.extend(self.tail.clone().finalize());
        digest
    }
}

fn parse(bytes: &[u8]) -> Result<(Option<Document>, bool)> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok((None, true));
    }
    if memchr::memmem::find(bytes, b"compact_done").is_some() {
        match crate::provider::token_count::decode_report(bytes) {
            Ok(Some(report)) => return Ok((Some(report), false)),
            Ok(None) => (),
            Err(_) => return Ok((None, false)),
        }
    }
    Ok((json::decode(bytes)?, false))
}

fn take_piece(
    reader: &mut dyn BufRead,
    remaining: usize,
    line: &mut Vec<u8>,
    prefix: Option<&mut Prefix>,
    budget: &mut super::executor::ByteLease,
) -> Result<(usize, bool)> {
    let chunk = reader.fill_buf().map_err(disk::io)?;
    let end = chunk.len().min(remaining);
    let new_line = memchr::memchr(b'\n', &chunk[..end]);
    let count = new_line.map_or(end, |at| at + 1);
    if prefix.is_some() && line.len() + count > MAX_LINE {
        return Err(GatewayError::new(
            ErrorKind::HistoryTooLarge,
            "JSONL record exceeds history reader limit",
        ));
    }
    budget.reserve(line.len().saturating_add(count))?;
    let size = line.len() + count;
    if size > line.capacity() {
        line.try_reserve_exact(size.div_ceil(STEP) * STEP - line.len())
            .map_err(|_| super::executor::overloaded())?;
    }
    line.extend_from_slice(&chunk[..count]);
    if let Some(prefix) = prefix {
        prefix.update(&chunk[..count]);
    }
    reader.consume(count);
    Ok((count, new_line.is_some()))
}

struct RecordCursor {
    snapshot: Snapshot,
    line: Vec<u8>,
    position: u64,
    eof: bool,
}

impl RecordCursor {
    fn new(snapshot: Snapshot) -> Self {
        Self {
            snapshot,
            line: Vec::new(),
            position: 0,
            eof: false,
        }
    }

    fn step(&mut self, limit: usize) -> Result<Vec<Document>> {
        self.snapshot.check_plain()?;
        let mut output = Vec::new();
        let mut budget = limit;
        while budget > 0 && output.len() < 128 && !self.eof {
            let available = self.snapshot.version.upper.map_or(budget, |upper| {
                (upper - self.position).min(budget as u64) as usize
            });
            let (count, end) = if available == 0 {
                (0, false)
            } else {
                take_piece(
                    self.snapshot.input.reader(),
                    available,
                    &mut self.line,
                    None,
                    &mut self.snapshot.line_budget,
                )?
            };
            if count == 0
                && self
                    .snapshot
                    .version
                    .upper
                    .is_some_and(|upper| upper > self.position)
            {
                return Err(shrank());
            }
            self.position += count as u64;
            budget -= count;
            self.eof = count == 0;
            if end || self.eof {
                if let (Some(record), _) = parse(&self.line)? {
                    output.push(record);
                }
                if self.line.capacity() > STEP {
                    self.line = Vec::new();
                } else {
                    self.line.clear();
                }
            }
        }
        self.snapshot.check_plain()?;
        Ok(output)
    }
}

pub(super) fn records(
    jobs: Arc<Jobs>,
    snapshot: Snapshot,
    cancel: CancellationToken,
) -> ResultStream<Document> {
    let cursor = Arc::new(Mutex::new(RecordCursor::new(snapshot)));
    Box::pin(async_stream::try_stream! {
        loop {
            let mut state = cursor.clone().lock_owned().await;
            let (items, eof) = jobs.background(&cancel, move || {
                let items = state.step(STEP)?;
                Ok((items, state.eof))
            }).await?;
            for item in items { yield item; }
            if eof { break; }
        }
    })
}

pub(super) fn snapshot_title(
    snapshot: Snapshot,
    cancel: &CancellationToken,
    stop: &CancellationToken,
) -> Result<Option<String>> {
    let mut cursor = RecordCursor::new(snapshot);
    let mut image_title = None;
    while !cursor.eof {
        if cancel.is_cancelled() || stop.is_cancelled() {
            return Err(cancelled());
        }
        let rows = cursor.step(STEP)?;
        let has_text = rows.iter().any(|row| disk::first_title(row).is_some());
        let title = disk::title(rows.into_iter());
        if has_text {
            return Ok(title);
        }
        image_title = image_title.or(title);
    }
    Ok(image_title)
}

pub(super) async fn directories(
    jobs: Arc<Jobs>,
    path: PathBuf,
    cancel: CancellationToken,
) -> Result<ResultStream<String>> {
    entry_names(jobs, path, cancel, true).await
}

pub(super) async fn valid_names(
    jobs: Arc<Jobs>,
    path: PathBuf,
    cancel: CancellationToken,
) -> Result<ResultStream<String>> {
    entry_names(jobs, path, cancel, false).await
}

async fn entry_names(
    jobs: Arc<Jobs>,
    path: PathBuf,
    cancel: CancellationToken,
    only_dirs: bool,
) -> Result<ResultStream<String>> {
    let entries = jobs
        .background(&cancel, move || disk::directory_entries(&path))
        .await?;
    let entries = Arc::new(Mutex::new(entries));
    Ok(Box::pin(async_stream::stream! {
        loop {
            let mut entries = entries.clone().lock_owned().await;
            let batch = jobs.background(&cancel, move || {
                let mut names = Vec::new();
                if let Some(iter) = entries.as_mut() {
                    for _ in 0..128 {
                        let Some(entry) = iter.next() else { return Ok((names, true)) };
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(error) => { names.push(Err(disk::io(error))); continue; }
                        };
                        if let Ok(id) = entry.file_name().into_string() && disk::valid_id(&id) {
                            if only_dirs {
                                match entry.file_type() {
                                    Ok(kind) if kind.is_dir() => names.push(Ok(id)),
                                    Ok(_) => {},
                                    Err(error) => names.push(Err(disk::io(error))),
                                }
                            } else { names.push(Ok(id)); }
                        }
                    }
                    return Ok((names, false));
                }
                Ok((names, true))
            }).await;
            match batch {
                Ok((names, eof)) => {
                    for name in names { yield name; }
                    if eof { break; }
                }
                Err(error) => { yield Err(error); break; }
            }
        }
    }))
}

fn shrank() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryShrank,
        "history ends before its confirmed offset",
    )
}
fn changed() -> GatewayError {
    GatewayError::new(ErrorKind::HistoryChanged, "history prefix changed")
}

struct Cursor {
    snapshot: Snapshot,
    checkpoint: HistoryCheckpoint,
    prefix: Prefix,
    position: u64,
    checked_gzip: u64,
    verified: bool,
    line: Vec<u8>,
}

impl Cursor {
    fn new(snapshot: Snapshot) -> Self {
        Self {
            snapshot,
            checkpoint: HistoryCheckpoint {
                offset: 0,
                prefix: None,
                version: None,
                lineage: None,
            },
            prefix: Prefix::default(),
            position: 0,
            checked_gzip: 0,
            verified: false,
            line: Vec::new(),
        }
    }

    fn begin(&mut self, checkpoint: HistoryCheckpoint) -> Result<()> {
        self.line = Vec::new();
        self.snapshot.line_budget.release();
        self.prefix = Prefix::default();
        self.position = 0;
        self.verified = false;
        self.checked_gzip = 0;
        self.checkpoint = checkpoint;
        if self.snapshot.version.compressed {
            self.snapshot.version.upper = None;
        }
        let version = &self.snapshot.version;
        let same = self.checkpoint.version.as_ref() == Some(&version.key)
            || (self.checkpoint.lineage.is_some() && self.checkpoint.lineage == version.lineage);
        if !version.compressed
            && same
            && let Some(expected) = self.checkpoint.prefix.as_ref()
            && expected.len() == 64
            && self.checkpoint.offset >= BLOCK
        {
            self.position = self.checkpoint.offset - self.checkpoint.offset % BLOCK;
            self.prefix.position = self.position;
            self.prefix.blocks.copy_from_slice(&expected[..32]);
        }
        self.snapshot.input.restart(self.position)
    }

    fn check_prefix(&self) -> Result<()> {
        if self.checkpoint.offset != 0
            && self.checkpoint.prefix.as_ref() != Some(&self.prefix.digest())
        {
            return Err(changed());
        }
        Ok(())
    }

    fn verify_gzip(&mut self, budget: usize) -> Result<()> {
        if budget == 0 {
            return Ok(());
        }
        let mut buffer = vec![0; budget];
        let size = self
            .snapshot
            .input
            .reader()
            .read(&mut buffer)
            .map_err(disk::io)?;
        if size > 0 {
            let needed = self.checkpoint.offset.saturating_sub(self.checked_gzip);
            self.prefix.update(&buffer[..size.min(needed as usize)]);
            self.checked_gzip += size as u64;
            return Ok(());
        }
        self.snapshot.check_gzip()?;
        if self.checked_gzip < self.checkpoint.offset {
            return Err(shrank());
        }
        self.check_prefix()?;
        self.snapshot.version.upper = Some(self.checked_gzip);
        if self.checked_gzip == self.checkpoint.offset {
            self.position = self.checked_gzip;
            self.verified = true;
        } else {
            self.snapshot.input.restart(0)?;
        }
        Ok(())
    }

    fn read(&mut self, max_bytes: usize, max_lines: usize) -> Result<HistoryBatch> {
        let mut budget = max_bytes.min(STEP);
        let mut batch = HistoryBatch {
            lines: Vec::new(),
            eof: false,
            partial: false,
            damaged_tail: false,
        };
        let Some(upper) = self.snapshot.version.upper else {
            self.verify_gzip(budget)?;
            return Ok(batch);
        };
        self.snapshot.check_plain()?;
        if self.checkpoint.offset > upper {
            return Err(shrank());
        }
        if !self.verified {
            let limit = (self.checkpoint.offset - self.position).min(budget as u64) as usize;
            if limit > 0 {
                let mut buffer = vec![0; limit];
                let size = self
                    .snapshot
                    .input
                    .reader()
                    .read(&mut buffer)
                    .map_err(disk::io)?;
                if size == 0 {
                    return Err(shrank());
                }
                if !self.snapshot.version.compressed {
                    self.prefix.update(&buffer[..size]);
                }
                budget -= size;
                self.position += size as u64;
            }
            if self.position != self.checkpoint.offset {
                return Ok(batch);
            }
            self.check_prefix()?;
            self.verified = true;
        }
        while budget > 0 && batch.lines.len() < max_lines.min(128) && self.position < upper {
            let remaining = (upper - self.position).min(budget as u64) as usize;
            let (size, end) = take_piece(
                self.snapshot.input.reader(),
                remaining,
                &mut self.line,
                Some(&mut self.prefix),
                &mut self.snapshot.line_budget,
            )?;
            if size == 0 {
                return Err(shrank());
            }
            self.position += size as u64;
            budget -= size;
            if end {
                batch.lines.push(self.finish_line()?);
            }
        }
        batch.eof = self.position == upper;
        if batch.eof
            && self.snapshot.frozen
            && !self.line.is_empty()
            && batch.lines.len() < max_lines
        {
            let last = self.finish_line()?;
            batch.damaged_tail = last.record.is_none() && !last.blank;
            if !batch.damaged_tail {
                batch.lines.push(last);
            }
        }
        batch.partial = batch.eof && !self.line.is_empty();
        self.snapshot.check_gzip()?;
        self.snapshot.check_plain()?;
        Ok(batch)
    }

    fn finish_line(&mut self) -> Result<HistoryLine> {
        let (record, blank) = parse(&self.line)?;
        self.line.clear();
        Ok(HistoryLine {
            end: self.position,
            prefix: self.prefix.digest(),
            record,
            blank,
        })
    }
}

struct ReadState {
    cursor: Cursor,
    epoch: u64,
    ready: Option<Result<HistoryBatch>>,
    ready_limits: (usize, usize),
    error: Option<(ErrorKind, String)>,
}

struct Reader {
    state: Arc<Mutex<ReadState>>,
    jobs: Arc<Jobs>,
    version: HistoryVersion,
    pending: Option<HistoryCheckpoint>,
    verified: Option<u64>,
    epoch: u64,
}

impl Reader {
    fn new(snapshot: Snapshot, jobs: Arc<Jobs>) -> Self {
        let version = HistoryVersion {
            key: snapshot.version.key.clone(),
            lineage: snapshot.version.lineage.clone(),
            upper: snapshot.version.upper,
            compressed: snapshot.version.compressed,
        };
        let state = ReadState {
            cursor: Cursor::new(snapshot),
            epoch: 0,
            ready: None,
            ready_limits: (0, 0),
            error: None,
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            jobs,
            version,
            pending: None,
            verified: None,
            epoch: 0,
        }
    }
}

#[async_trait]
impl HistoryReader for Reader {
    fn version(&self) -> &HistoryVersion {
        &self.version
    }

    fn resume(&mut self, checkpoint: HistoryCheckpoint) {
        self.pending = Some(checkpoint);
        self.verified = None;
        self.epoch += 1;
    }

    fn at_offset(&self, offset: u64) -> bool {
        self.verified == Some(offset)
    }

    async fn read(
        &mut self,
        max_bytes: usize,
        max_lines: usize,
        cancel: &CancellationToken,
    ) -> Result<HistoryBatch> {
        let mut state = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            _ = self.jobs.stop.cancelled() => return Err(cancelled()),
            guard = self.state.clone().lock_owned() => guard,
        };
        let epoch = self.epoch;
        let checkpoint = self.pending.as_ref().map(|value| HistoryCheckpoint {
            offset: value.offset,
            prefix: value.prefix.clone(),
            version: value.version.clone(),
            lineage: value.lineage.clone(),
        });
        // The cursor retains completed work until the polling caller actually receives it.
        state = self.jobs.background(cancel, move || {
            if state.epoch != epoch {
                state.epoch = epoch;
                state.ready = None;
                state.error = None;
                if let Some(checkpoint) = checkpoint && let Err(error) = state.cursor.begin(checkpoint) {
                    state.error = Some((error.kind, error.detail.clone()));
                    state.ready_limits = (max_bytes, max_lines);
                    state.ready = Some(Err(error));
                }
            }
            if state.ready.is_some() && state.ready_limits != (max_bytes, max_lines) {
                return Err(disk::changed("retry pending history read with the same budget, or resume from its checkpoint"));
            }
            if state.ready.is_none() {
                state.ready_limits = (max_bytes, max_lines);
                let result = if let Some((kind, detail)) = &state.error {
                    Err(GatewayError::new(*kind, detail.clone()))
                } else { state.cursor.read(max_bytes, max_lines) };
                if let Err(error) = &result { state.error = Some((error.kind, error.detail.clone())); }
                state.ready = Some(result);
            }
            Ok(state)
        }).await?;
        self.pending = None;
        self.version.upper = state.cursor.snapshot.version.upper;
        let result = state.ready.take().expect("completed read has a result");
        self.verified = (result.is_ok() && state.cursor.verified).then_some(state.cursor.position);
        result
    }
}

#[async_trait]
impl HistorySource for Store {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let Some(path) = self.area(area) else {
            return Ok(None);
        };
        let owner = self.clone();
        self.jobs
            .run(cancel, move || {
                Ok(disk::directory(&path)?
                    .as_ref()
                    .map(|metadata| owner.visibility_key(metadata)))
            })
            .await
    }

    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>> {
        let Some(path) = self.area(area) else {
            return Ok(Box::pin(futures_util::stream::empty()));
        };
        let store = self.clone();
        let mut names = directories(self.jobs.clone(), path.clone(), cancel.clone()).await?;
        Ok(Box::pin(async_stream::stream! {
            while let Some(next) = names.next().await {
                let id = match next { Ok(id) => id, Err(error) => { yield Err(error); continue; } };
                let name = id.clone();
                let directory = path.join(&id);
                let owner = store.clone();
                match store.at(&id, &cancel, move |state| owner.history_visible(state, &name, &directory)).await {
                    Ok(true) => yield Ok(id),
                    Ok(false) => {},
                    Err(error) => yield Err(error),
                }
                if cancel.is_cancelled() || store.jobs.stop.is_cancelled() { break; }
            }
        }))
    }

    async fn open_reader(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        self.open_history_reader(session_id, false, cancel).await
    }
}

impl Store {
    async fn open_history_reader(
        &self,
        session_id: &str,
        strict: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        let id = match self.canonical(session_id, cancel).await {
            Ok(Some(id)) => id,
            Ok(None) if strict && disk::valid_id(session_id) => session_id.to_owned(),
            Ok(None) => return Ok(None),
            Err(error) if strict && self.pending_move(session_id, cancel).await?.is_some() => {
                return Err(super::session::write_uncertain(error));
            }
            Err(error) => return Err(error),
        };
        let store = self.clone();
        let name = id.clone();
        let snapshot = self
            .at(&id, cancel, move |state| {
                if strict
                    && !store
                        .check_move_read(state, &name)
                        .map_err(super::session::write_uncertain)?
                {
                    return Err(GatewayError::new(
                        ErrorKind::WriteUncertain,
                        "history move is still settling",
                    ));
                }
                if disk::directory(
                    &store
                        .area(StorageArea::Live)
                        .expect("file source")
                        .join(&name),
                )?
                .is_some()
                {
                    return store.history_snapshot(state, &name, StorageArea::Live);
                }
                store.history_snapshot(state, &name, StorageArea::Archived)
            })
            .await?;
        Ok(snapshot.map(|snapshot| {
            Box::new(Reader::new(snapshot, self.jobs.clone())) as Box<dyn HistoryReader>
        }))
    }
}

/// Trace keeps its existing cursor when an extant history is temporarily moving.
pub(super) struct TraceHistory(pub Arc<Store>);

#[async_trait]
impl HistorySource for TraceHistory {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.0.directory_version(area, cancel).await
    }

    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>> {
        self.0.sessions(area, cancel).await
    }

    async fn open_reader(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        self.0.open_history_reader(session_id, true, cancel).await
    }
}
