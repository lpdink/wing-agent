use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rusqlite::{
    Connection,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde_json::{Value, json};
use tokio::{sync::Notify, time::timeout};

use crate::{
    boundary::{
        Document, Managed, Result,
        config::{ConfigSource, Paths},
        services::MemoryAccess,
        storage::{
            Database, HistoryBatch, HistoryCheckpoint, HistoryReader, HistoryVersion, SqliteJob,
        },
    },
    storage::{self, Storage},
};

use super::*;
use crate::services::memory::{MemoryHandle, cancelled, open_memory_with_handle};

const HISTORY: &[u8] = include_bytes!("fixtures/history.jsonl");
const EXPECTED: &str = include_str!("fixtures/expected.json");

struct Fixture {
    paths: Paths,
    storage: Storage,
    memory: Managed<dyn MemoryAccess>,
    handle: MemoryHandle,
    token: CancellationToken,
}

impl Fixture {
    async fn open(root: &Path, enabled: bool) -> Self {
        let paths = Paths {
            core: root.join("core"),
            sessions: root.join("sessions"),
        };
        let token = CancellationToken::new();
        let storage = storage::open(paths.clone(), token.clone()).await.unwrap();
        let (memory, handle) = open_memory_with_handle(
            config(enabled),
            storage.memory_db.clone(),
            storage.memory_reads.clone(),
        )
        .await
        .unwrap();
        Self {
            paths,
            storage,
            memory,
            handle,
            token,
        }
    }

    async fn index(&self) -> Arc<TraceIndexer> {
        self.handle
            .history_index(self.storage.history.clone(), self.paths.sessions.clone())
            .await
            .unwrap()
            .unwrap()
    }

    async fn stop(self) {
        self.memory.shutdown.shutdown().await.unwrap();
        self.storage.shutdown.shutdown().await.unwrap();
    }

    fn db_path(&self) -> PathBuf {
        self.paths.core.join("memory/memory.db")
    }

    fn history(&self, id: &str, area: StorageArea) -> PathBuf {
        let parent = match area {
            StorageArea::Live => self.paths.sessions.clone(),
            StorageArea::Archived => self.paths.sessions.join(".archive"),
        };
        parent.join(id).join("history.jsonl")
    }

    fn write(&self, id: &str, area: StorageArea, bytes: &[u8]) -> PathBuf {
        let history = self.history(id, area);
        fs::create_dir_all(history.parent().unwrap()).unwrap();
        fs::write(history.parent().unwrap().join("metadata.json"), "{}").unwrap();
        fs::write(&history, bytes).unwrap();
        history
    }

    async fn search(&self, text: &str) -> Value {
        self.query(json!({"text":text,"sources":["trace"],"limit":100}))
            .await
            .unwrap()
    }

    async fn query(&self, options: Value) -> Result<Value> {
        self.memory
            .port
            .query(as_doc(options), &self.token)
            .await
            .map(Value::Object)
    }
}

fn as_doc(value: Value) -> Document {
    value.as_object().unwrap().clone()
}

fn config(enabled: bool) -> Arc<dyn ConfigSource> {
    crate::services::memory::tests::trace_config(enabled)
}

fn record(index: usize) -> Document {
    serde_json::from_slice(HISTORY.split(|byte| *byte == b'\n').nth(index).unwrap()).unwrap()
}

fn user(uuid: &str, content: &str) -> Document {
    let mut row = record(0);
    row.insert("uuid".into(), json!(uuid));
    row.insert("content".into(), json!(content));
    row
}

fn wire(rows: impl IntoIterator<Item = Document>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn gzip(path: &Path, bytes: &[u8]) -> PathBuf {
    let compressed = path.with_extension("jsonl.gz");
    let mut encoder = GzEncoder::new(fs::File::create(&compressed).unwrap(), Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap();
    if path.exists() {
        fs::remove_file(path).unwrap();
    }
    compressed
}

async fn round(index: &TraceIndexer, state: &mut State) {
    state
        .step(&index.worker, &CancellationToken::new())
        .await
        .unwrap();
    state.publish(&index.worker.store.memory.trace_status);
}

async fn rounds(index: &TraceIndexer, state: &mut State, steps: usize) {
    for _ in 0..steps {
        round(index, state).await;
    }
}

fn items(page: &Value) -> &[Value] {
    page["items"].as_array().unwrap()
}

fn warning(page: &Value, text: &str) -> bool {
    page["warnings"].as_array().is_some_and(|warnings| {
        warnings
            .iter()
            .any(|message| message.as_str().unwrap().contains(text))
    })
}

#[tokio::test]
async fn python_projection_wire_and_storage_round_trip() {
    let evidence = std::env::var_os("TRACE_ROUNDTRIP_DIR").map(PathBuf::from);
    let dir = match &evidence {
        Some(output) => tempfile::tempdir_in(output).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.write("oracle", StorageArea::Live, HISTORY);
    let index = fixture.index().await;
    assert!(warning(&fixture.search("beryllium").await, LAGGING));
    let stop = CancellationToken::new();
    let run = tokio::spawn({
        let index = index.clone();
        let stop = stop.clone();
        async move { index.run(stop).await }
    });
    timeout(Duration::from_secs(5), async {
        while index.metrics().lagging {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        index.run(CancellationToken::new()).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    stop.cancel();
    run.await.unwrap().unwrap();
    let expected: Value = serde_json::from_str(EXPECTED).unwrap();
    for row in expected["rows"].as_array().unwrap() {
        let id = row["live"]["id"].as_i64().unwrap();
        let result = fixture.query(json!({"id":id})).await.unwrap();
        assert_eq!(result, row["live"]);
        let db = Connection::open(fixture.db_path()).unwrap();
        let time: Option<i64> = db
            .query_row(
                "SELECT ts_us FROM memory_documents WHERE id = ?",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        if row["live"]["ts"] != "2026-01-02T03:04:07.123456"
            || std::env::var("TZ").as_deref() == Ok("UTC")
        {
            assert_eq!(json!(time), row["ts_us"]);
        } else {
            assert!(time.is_some());
        }
    }
    assert_eq!(items(&fixture.search("beryllium").await).len(), 2);
    assert_eq!(items(&fixture.search("amethyst").await).len(), 1);
    for token in [
        "notindexedwrite",
        "notindexededit",
        "notindexedquery",
        "notindexedthinking",
        "notindexedmemory",
        "notindexedrewind",
        "notindexedcompact",
        "notindexedwake",
        "notindexedagent",
    ] {
        assert!(items(&fixture.search(token).await).is_empty(), "{token}");
    }
    let exact = fixture.query(json!({"text":"magnetite", "since":"2026-01-01T21:33:49.5Z", "until":"2026-01-01T21:33:49.500001Z"})).await.unwrap();
    assert_eq!(items(&exact).len(), 1);
    let after = fixture
        .query(json!({"text":"magnetite", "since":"2026-01-01T21:33:49.500001Z"}))
        .await
        .unwrap();
    assert!(items(&after).is_empty());
    let metrics = index.metrics();
    let counts = &expected["counts"];
    assert_eq!(json!(metrics.bad_records), counts["bad"]);
    assert_eq!(json!(metrics.unmatched_tools), counts["unmatched"]);
    assert_eq!(json!(metrics.workspace_total), counts["workspace_total"]);
    assert_eq!(json!(metrics.workspace_known), counts["workspace_known"]);
    assert_eq!(json!(metrics.model_total), counts["model_total"]);
    assert_eq!(json!(metrics.model_known), counts["model_known"]);
    assert_eq!(metrics.attribution_ratios()[0], ("model_name", Some(1.0)));
    let cursor = index
        .worker
        .store
        .load(Arc::from("oracle"), &fixture.token)
        .await
        .unwrap();
    assert!(cursor.settled);
    assert_eq!(cursor.point.offset, HISTORY.len() as u64);
    assert_eq!(cursor.point.prefix.as_ref().unwrap().len(), 64);
    let saved = fixture.db_path();
    fixture.stop().await;

    let fixture = Fixture::open(dir.path(), false).await;
    assert!(
        fixture
            .handle
            .history_index(
                fixture.storage.history.clone(),
                PathBuf::from("/unavailable-disabled-root")
            )
            .await
            .unwrap()
            .is_none()
    );
    fixture.write(
        "new-disabled",
        StorageArea::Live,
        &wire([user("new", "hidden before enabled")]),
    );
    for row in expected["rows"].as_array().unwrap() {
        assert_eq!(
            fixture
                .query(json!({"id":row["disabled"]["id"]}))
                .await
                .unwrap(),
            row["disabled"]
        );
    }
    assert!(items(&fixture.search("hidden").await).is_empty());
    assert!(!warning(
        &fixture
            .query(json!({"sources":["explicit"]}))
            .await
            .unwrap(),
        "采集"
    ));
    fixture.stop().await;
    if let Some(output) = evidence {
        let root = dir.keep().join("sessions");
        fs::copy(saved, output.join("memory.db")).unwrap();
        fs::write(output.join("root.txt"), root.display().to_string()).unwrap();
    }
}

#[tokio::test]
async fn long_live_history_restarts_after_partial_segment_commit_and_detects_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let body = "persisted-ruby-雪\n".repeat(34_000);
    let bytes = wire([user("long", &body)]);
    let path = fixture.write("long", StorageArea::Live, &bytes);
    let mut pending = Cursor::default();
    for _ in 0..24 {
        round(&index, &mut state).await;
        pending = index
            .worker
            .store
            .load(Arc::from("long"), &fixture.token)
            .await
            .unwrap();
        if pending.pending.offset > 0 {
            break;
        }
    }
    assert_eq!(pending.point.offset, 0);
    assert_eq!(pending.pending.offset, bytes.len() as u64);
    assert!(warning(&fixture.search("persisted").await, LAGGING));
    let id = items(&fixture.search("persisted").await)[0]["id"].clone();
    let before: i64 = Connection::open(fixture.db_path())
        .unwrap()
        .query_row("SELECT count(*) FROM memory_documents", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(before > 0);
    drop(state);
    fixture.stop().await;

    let mut replaced = bytes.clone();
    let position = replaced
        .windows(4)
        .position(|part| part == b"ruby")
        .unwrap();
    replaced[position..position + 4].copy_from_slice(b"onyx");
    let temp = path.with_extension("next");
    fs::write(&temp, replaced).unwrap();
    fs::rename(temp, &path).unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    rounds(&index, &mut state, 20).await;
    assert_eq!(index.metrics().paused_sources, 1);
    let page = fixture.search("persisted").await;
    assert!(items(&page).is_empty());
    assert!(warning(&page, "已暂停"));
    assert_eq!(
        fixture.query(json!({"id":id})).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert!(items(&fixture.search("onyx").await).is_empty());
    fs::write(&path, &bytes).unwrap();
    rounds(&index, &mut state, 150).await;
    let cursor = index
        .worker
        .store
        .load(Arc::from("long"), &fixture.token)
        .await
        .unwrap();
    assert!(cursor.settled);
    assert_eq!(cursor.pending.offset, 0);
    assert_eq!(cursor.point.offset, bytes.len() as u64);
    assert_eq!(cursor.counts.workspace_total, 1);
    assert_eq!(index.metrics().paused_sources, 0);
    let db = Connection::open(fixture.db_path()).unwrap();
    let after: i64 = db
        .query_row("SELECT count(*) FROM memory_documents", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(after > before);
    assert!(
        db.query_row(
            "SELECT 1 FROM memory_documents WHERE id = ? AND message_uuid = 'long'",
            [id.as_i64().unwrap()],
            |row| row.get::<_, i64>(0)
        )
        .is_ok()
    );
    drop(db);
    fixture.stop().await;
}

#[tokio::test]
async fn archives_validate_crc_and_last_record_and_restore_unterminated_history() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let path = fixture.write("cold", StorageArea::Archived, HISTORY);
    let compressed = gzip(&path, &HISTORY[..HISTORY.len() - 1]);
    let valid = fs::read(&compressed).unwrap();
    fs::write(&compressed, &valid[..valid.len() - 6]).unwrap();
    fixture.write(
        "second",
        StorageArea::Live,
        &wire([user("unrelated", "unrelated-diamond")]),
    );
    let archive = fixture.write("damaged", StorageArea::Archived, b"{\"role\":");
    let index = fixture.index().await;
    let mut state = State::default();
    rounds(&index, &mut state, 6).await;
    assert!(items(&fixture.search("hematite").await).is_empty());
    let independent = fixture.search("diamond").await;
    assert_eq!(items(&independent).len(), 1);
    assert!(warning(&independent, "将重试"));
    assert_eq!(index.metrics().retrying_sources, 1);
    assert_eq!(index.metrics().damaged_archives, 1);
    fs::write(&compressed, valid).unwrap();
    fs::write(&archive, wire([user("recovered", "recovered-amber")])).unwrap();
    rounds(&index, &mut state, 8).await;
    let page = fixture.search("hematite").await;
    assert_eq!(items(&page).len(), 1);
    assert!(page.get("warnings").is_none());
    let old_id = items(&page)[0]["id"].clone();
    fixture
        .storage
        .file
        .restore("cold", &fixture.token)
        .await
        .unwrap();
    let session = fixture
        .storage
        .file
        .resolve("cold", &fixture.token)
        .await
        .unwrap()
        .unwrap();
    let log = fixture
        .storage
        .file
        .open_log(&session, &fixture.token)
        .await
        .unwrap();
    log.append(vec![user("new", "restored-corundum")], &fixture.token)
        .await
        .unwrap();
    rounds(&index, &mut state, 8).await;
    assert_eq!(items(&fixture.search("hematite").await)[0]["id"], old_id);
    assert_eq!(items(&fixture.search("corundum").await).len(), 1);
    assert!(!index.metrics().lagging);
    fixture.stop().await;
}

#[tokio::test]
async fn missing_shrunk_and_conflicting_sources_stay_paused_until_restored() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let path = fixture.write("liable", StorageArea::Live, HISTORY);
    round(&index, &mut state).await;
    let page = fixture.search("hematite").await;
    assert_eq!(items(&page).len(), 1);
    fs::remove_file(&path).unwrap();
    round(&index, &mut state).await;
    assert_eq!(index.metrics().retrying_sources, 1);
    round(&index, &mut state).await;
    assert_eq!(index.metrics().paused_sources, 1);
    assert!(items(&fixture.search("hematite").await).is_empty());
    fs::write(&path, &HISTORY[..16]).unwrap();
    round(&index, &mut state).await;
    assert_eq!(index.metrics().paused_sources, 1);
    fs::write(&path, HISTORY).unwrap();
    round(&index, &mut state).await;
    assert_eq!(index.metrics().paused_sources, 0);
    let candidate = user("user-original", "conflicting-coordinate");
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(&wire([candidate])).unwrap();
    for _ in 0..2 {
        round(&index, &mut state).await;
    }
    assert_eq!(index.metrics().paused_sources, 1);
    assert!(items(&fixture.search("coordinate").await).is_empty());
    assert!(items(&fixture.search("hematite").await).is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn incomplete_tools_partial_lines_and_broken_groups_keep_correct_counts() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let mut assistant = record(1);
    assistant
        .get_mut("content_blocks")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .truncate(4);
    let mut bytes = wire([record(0), assistant.clone()]);
    let mut result = record(11);
    assert_eq!(result["tool_call_id"], "shell");
    result.insert("uuid".into(), json!("first-result"));
    let tail = wire([result.clone()]);
    bytes.extend_from_slice(&tail[..30]);
    let path = fixture.write("unfinished", StorageArea::Live, &bytes);
    round(&index, &mut state).await;
    assert!(warning(&fixture.search("beryllium").await, LAGGING));
    assert!(items(&fixture.search("iolite").await).is_empty());
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&tail[30..]).unwrap();
    round(&index, &mut state).await;
    assert!(!index.metrics().lagging);
    assert_eq!(items(&fixture.search("amethyst").await).len(), 1);

    let mut assistant2 = assistant;
    assistant2.insert("uuid".into(), json!("broken-group"));
    let mut result2 = result.clone();
    result2.insert("uuid".into(), json!("hidden-result"));
    result2.insert("content".into(), json!("dontshownephrite"));
    let mut broken = wire([assistant2, result2]);
    broken.extend_from_slice(b"bad json\n\n");
    let mut invalid = record(1);
    invalid.insert("content_blocks".into(), json!([{"type":"bad-block"}]));
    broken.extend(wire([invalid, result]));
    file.write_all(&broken).unwrap();
    round(&index, &mut state).await;
    assert_eq!(index.metrics().bad_records, 2);
    assert_eq!(index.metrics().unmatched_tools, 2);
    assert!(items(&fixture.search("dontshownephrite").await).is_empty());
    assert!(warning(
        &fixture.search("iolite").await,
        "2 条异常记录和 2 条未配对"
    ));
    assert_eq!(items(&fixture.search("iolite").await).len(), 2);
    fixture.stop().await;
}

struct GatedHistory {
    delegate: Arc<dyn HistorySource>,
    started: Arc<Notify>,
    release: Arc<Semaphore>,
    scan_failure: AtomicBool,
    pause_before_read: bool,
    archive_gate: Option<(Arc<Notify>, Arc<Semaphore>)>,
}

#[async_trait]
impl HistorySource for GatedHistory {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        if area == StorageArea::Archived && self.scan_failure.load(Ordering::Acquire) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "injected directory I/O failure",
            ));
        }
        if area == StorageArea::Archived
            && let Some((arrived, release)) = &self.archive_gate
        {
            arrived.notify_one();
            tokio::select! {
                () = cancel.cancelled() => return Err(cancelled()),
                permit = release.acquire() => permit.unwrap().forget(),
            }
        }
        self.delegate.directory_version(area, cancel).await
    }

    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>> {
        self.delegate.sessions(area, cancel).await
    }

    async fn open_reader(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        let reader = self.delegate.open_reader(id, cancel).await?;
        Ok(if id == "slow" {
            reader.map(|reader| {
                Box::new(GatedReader {
                    reader,
                    started: self.started.clone(),
                    release: self.release.clone(),
                    before_read: self.pause_before_read,
                }) as Box<dyn HistoryReader>
            })
        } else {
            reader
        })
    }
}

struct GatedReader {
    reader: Box<dyn HistoryReader>,
    started: Arc<Notify>,
    release: Arc<Semaphore>,
    before_read: bool,
}

#[async_trait]
impl HistoryReader for GatedReader {
    fn version(&self) -> &HistoryVersion {
        self.reader.version()
    }
    fn resume(&mut self, checkpoint: HistoryCheckpoint) {
        self.reader.resume(checkpoint);
    }
    fn at_offset(&self, offset: u64) -> bool {
        self.reader.at_offset(offset)
    }
    async fn read(
        &mut self,
        bytes: usize,
        lines: usize,
        cancel: &CancellationToken,
    ) -> Result<HistoryBatch> {
        let actual = if self.before_read {
            None
        } else {
            Some(self.reader.read(bytes, lines, cancel).await?)
        };
        self.started.notify_one();
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled()),
            gate = self.release.acquire() => gate.unwrap().forget(),
        }
        if let Some(actual) = actual {
            Ok(actual)
        } else {
            self.reader.read(bytes, lines, cancel).await
        }
    }
}

#[derive(Debug)]
enum ReaderEvent {
    Read(String, usize, usize),
    Dropped(String),
}

struct ObservedHistory {
    source: Arc<dyn HistorySource>,
    events: tokio::sync::mpsc::UnboundedSender<ReaderEvent>,
    gates: HashMap<String, Arc<Semaphore>>,
}

#[async_trait]
impl HistorySource for ObservedHistory {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.source.directory_version(area, cancel).await
    }

    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>> {
        self.source.sessions(area, cancel).await
    }

    async fn open_reader(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        Ok(self.source.open_reader(id, cancel).await?.map(|inner| {
            Box::new(ObservedReader {
                id: id.to_owned(),
                inner,
                events: self.events.clone(),
                gate: self.gates.get(id).cloned(),
            }) as Box<dyn HistoryReader>
        }))
    }
}

struct ObservedReader {
    id: String,
    inner: Box<dyn HistoryReader>,
    events: tokio::sync::mpsc::UnboundedSender<ReaderEvent>,
    gate: Option<Arc<Semaphore>>,
}

impl Drop for ObservedReader {
    fn drop(&mut self) {
        let _ = self.events.send(ReaderEvent::Dropped(self.id.clone()));
    }
}

#[async_trait]
impl HistoryReader for ObservedReader {
    fn version(&self) -> &HistoryVersion {
        self.inner.version()
    }
    fn resume(&mut self, checkpoint: HistoryCheckpoint) {
        self.inner.resume(checkpoint);
    }
    fn at_offset(&self, offset: u64) -> bool {
        self.inner.at_offset(offset)
    }
    async fn read(
        &mut self,
        bytes: usize,
        lines: usize,
        cancel: &CancellationToken,
    ) -> Result<HistoryBatch> {
        let _ = self
            .events
            .send(ReaderEvent::Read(self.id.clone(), bytes, lines));
        if let Some(gate) = self.gate.take() {
            tokio::select! {
                () = cancel.cancelled() => return Err(cancelled()),
                permit = gate.acquire() => permit.unwrap().forget(),
            }
        }
        self.inner.read(bytes, lines, cancel).await
    }
}

#[tokio::test]
async fn real_gzip_readers_hold_four_slots_without_blocking_plain_history() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(directory.path(), true).await;
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut gates = HashMap::new();
    for i in 0..4 {
        let id = format!("archive-{i}");
        let history = wire([user(&id, "stored aragonite")]);
        gzip(
            &fixture.write(&id, StorageArea::Archived, &history),
            &history,
        );
        gates.insert(id, Arc::new(Semaphore::new(0)));
    }
    let source = Arc::new(ObservedHistory {
        source: fixture.storage.history.clone(),
        events,
        gates,
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let stop = stop.clone();
        let index = index.clone();
        async move { index.run_every(stop, Duration::from_millis(15)).await }
    });
    let mut opened = HashSet::new();
    timeout(Duration::from_secs(3), async {
        while opened.len() < 4 {
            if let Some(ReaderEvent::Read(id, _, _)) = received.recv().await {
                opened.insert(id);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(index.worker.gzip.available_permits(), 0);
    let after = wire([user("fifth", "stored aragonite")]);
    gzip(
        &fixture.write("fifth", StorageArea::Archived, &after),
        &after,
    );
    fixture.write(
        "plain",
        StorageArea::Live,
        &wire([user("plain", "independent celestine")]),
    );
    timeout(Duration::from_secs(3), async {
        let mut plain = false;
        let mut deferred = false;
        while !plain || !deferred {
            match received.recv().await.unwrap() {
                ReaderEvent::Read(id, _, _) if id == "fifth" => {
                    panic!("fifth gzip reader bypassed its format slots")
                }
                ReaderEvent::Read(id, _, _) if id == "plain" => plain = true,
                ReaderEvent::Dropped(id) if id == "fifth" => deferred = true,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(index.worker.gzip.available_permits(), 0);
    source.gates["archive-0"].add_permits(1);
    timeout(Duration::from_secs(3), async {
        while let Some(event) = received.recv().await {
            if matches!(event, ReaderEvent::Read(id, _, _) if id == "fifth") {
                return;
            }
        }
    })
    .await
    .unwrap();
    for gate in source.gates.values() {
        gate.add_permits(1);
    }
    timeout(Duration::from_secs(3), async {
        while items(&fixture.search("aragonite").await).len() != 5 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(items(&fixture.search("celestine").await).len(), 1);
    stop.cancel();
    runner.await.unwrap().unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_trace_visit_reads_at_most_512_kibibytes_or_32_records() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(directory.path(), true).await;
    fixture.write(
        "by-bytes",
        StorageArea::Live,
        &wire([user("large", &"chunk sapphire\n".repeat(42_000))]),
    );
    fixture.write(
        "by-lines",
        StorageArea::Live,
        &wire((0..40).map(|number| user(&format!("line-{number}"), "record moonstone"))),
    );
    let (events, mut reads) = tokio::sync::mpsc::unbounded_channel();
    let source = Arc::new(ObservedHistory {
        source: fixture.storage.history.clone(),
        events,
        gates: HashMap::new(),
    });
    let index = fixture
        .handle
        .history_index(source, fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let mut state = State::default();
    round(&index, &mut state).await;
    let mut physical = HashMap::<String, Vec<(usize, usize)>>::new();
    while let Ok(event) = reads.try_recv() {
        if let ReaderEvent::Read(id, bytes, lines) = event {
            physical.entry(id).or_default().push((bytes, lines));
        }
    }
    assert_eq!(physical["by-bytes"], vec![(128 * 1024, 32); 4]);
    assert_eq!(physical["by-lines"], [(128 * 1024, 32)]);
    assert_eq!(items(&fixture.search("moonstone").await).len(), 32);
    assert!(items(&fixture.search("sapphire").await).is_empty());
    rounds(&index, &mut state, 5).await;
    assert_eq!(items(&fixture.search("moonstone").await).len(), 40);
    assert!(!items(&fixture.search("sapphire").await).is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn overlapping_discovery_shares_the_live_trace_content_budget() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(directory.path(), true).await;
    fixture.write(
        "slow",
        StorageArea::Live,
        &wire([user("slow", &"trace quartz\n".repeat(17_000))]),
    );
    let slow_open = Arc::new(Semaphore::new(0));
    let (events, mut reads) = tokio::sync::mpsc::unbounded_channel();
    let source = Arc::new(ObservedHistory {
        source: fixture.storage.history.clone(),
        events,
        gates: HashMap::from([("slow".into(), slow_open.clone())]),
    });
    let index = fixture
        .handle
        .history_index(source, fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let stop = CancellationToken::new();
    let mut state = State::default();
    let mut jobs = Jobs::new();
    state
        .tick(&index.worker, &stop, &mut jobs, &None)
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                event = reads.recv() => {
                    if let Some(ReaderEvent::Read(id, bytes, lines)) = event {
                        assert_eq!(id, "slow");
                        assert_eq!((bytes, lines), (128 * 1024, 32));
                        break;
                    }
                }
                Some(result) = jobs.next() => {
                    state.receive(result, &stop);
                    state.dispatch(&index.worker, &stop, &mut jobs, &None);
                }
            }
        }
    })
    .await
    .unwrap();
    fixture.write(
        "fast",
        StorageArea::Live,
        &wire([user("fast", &"trace calcite\n".repeat(16_000))]),
    );
    state
        .tick(&index.worker, &stop, &mut jobs, &None)
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while let Some(result) = jobs.next().await {
            let fast =
                matches!(&result, Completion::Visit(outcome) if outcome.id.as_ref() == "fast");
            state.receive(result, &stop);
            state.dispatch(&index.worker, &stop, &mut jobs, &None);
            if fast {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(!items(&fixture.search("calcite").await).is_empty());
    assert!(items(&fixture.search("quartz").await).is_empty());
    slow_open.add_permits(1);
    while let Some(result) = jobs.next().await {
        state.receive(result, &stop);
        state.dispatch(&index.worker, &stop, &mut jobs, &None);
    }
    let conn = Connection::open(fixture.db_path()).unwrap();
    let bytes = |conn: &Connection| {
        conn.query_row(
            "SELECT COALESCE(SUM(length(CAST(content AS BLOB))), 0) FROM memory_documents",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert!((224_000..=256 * 1024).contains(&bytes(&conn)));
    assert!(state.active.contains_key("slow"));
    drop(jobs);
    rounds(&index, &mut state, 3).await;
    assert!(bytes(&conn) > 440_000);
    drop(conn);
    fixture.stop().await;
}

#[tokio::test]
async fn truncated_first_snapshot_is_retried_without_creating_a_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let bytes = wire([user("new", "celestine")]);
    let path = fixture.write("slow", StorageArea::Live, &bytes);
    assert!(items(&fixture.search("celestine").await).is_empty());
    let source = Arc::new(GatedHistory {
        delegate: fixture.storage.history.clone(),
        started: Arc::new(Notify::new()),
        release: Arc::new(Semaphore::new(0)),
        scan_failure: false.into(),
        pause_before_read: true,
        archive_gate: None,
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let attempt = tokio::spawn({
        let worker = index.worker.clone();
        let token = fixture.token.clone();
        async move {
            worker
                .visit(
                    "slow".into(),
                    None,
                    None,
                    Arc::new(store::SaveBudget::new()),
                    &token,
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), source.started.notified())
        .await
        .unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(0)
        .unwrap();
    source.release.add_permits(1);
    let outcome = timeout(Duration::from_secs(5), attempt)
        .await
        .unwrap()
        .unwrap();
    assert!(
        index
            .worker
            .store
            .ids(String::new(), &fixture.token)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(outcome.issue, Some(Issue::Retry(ErrorKind::HistoryShrank)));
    assert!(items(&fixture.search("celestine").await).is_empty());
    fs::write(&path, bytes).unwrap();
    source.release.add_permits(1);
    timeout(
        Duration::from_secs(5),
        rounds(&index, &mut State::default(), 2),
    )
    .await
    .unwrap();
    assert_eq!(
        items(&fixture.search("celestine").await)[0]["session_id"],
        "slow"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn independent_trace_source_opens_cross_previous_visit_cap() {
    struct HeldOpens {
        source: Arc<dyn HistorySource>,
        entered: Semaphore,
        release: Semaphore,
    }

    #[async_trait]
    impl HistorySource for HeldOpens {
        async fn directory_version(
            &self,
            area: StorageArea,
            cancel: &CancellationToken,
        ) -> Result<Option<String>> {
            self.source.directory_version(area, cancel).await
        }

        async fn sessions(
            &self,
            area: StorageArea,
            cancel: CancellationToken,
        ) -> Result<ResultStream<String>> {
            self.source.sessions(area, cancel).await
        }

        async fn open_reader(
            &self,
            id: &str,
            cancel: &CancellationToken,
        ) -> Result<Option<Box<dyn HistoryReader>>> {
            self.entered.add_permits(1);
            let permit = tokio::select! {
                () = cancel.cancelled() => return Err(cancelled()),
                permit = self.release.acquire() => permit.unwrap(),
            };
            permit.forget();
            self.source.open_reader(id, cancel).await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    for index in 0..13 {
        let id = format!("independent-{index}");
        fixture.write(
            &id,
            StorageArea::Live,
            &wire([user(&id, "independent zoisite")]),
        );
    }
    let source = Arc::new(HeldOpens {
        source: fixture.storage.history.clone(),
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let scan = tokio::spawn({
        let index = index.clone();
        async move {
            let mut state = State::default();
            round(&index, &mut state).await;
            state
        }
    });
    let reached = timeout(Duration::from_secs(3), source.entered.acquire_many(13)).await;
    assert!(!scan.is_finished());
    source.release.add_permits(13);
    reached.unwrap().unwrap().forget();
    let _ = scan.await.unwrap();
    let mut state = State::default();
    let index = fixture.index().await;
    rounds(&index, &mut state, 8).await;
    let page = fixture.search("zoisite").await;
    assert_eq!(items(&page).len(), 13);
    assert_eq!(index.metrics().workspace_total, 13);
    fixture.stop().await;
}

#[tokio::test]
async fn slow_read_isolation_capacity_fairness_scan_errors_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let oversized = vec![b'a'; 32 * 1024 * 1024 + 1];
    fixture.write("over-capacity", StorageArea::Live, &oversized);
    let slow = wire([user("slow-message", "slow-celestine")]);
    fixture.write("slow", StorageArea::Live, &slow);
    fixture.write(
        "fast",
        StorageArea::Live,
        &wire([user("fast-message", "fast-kunzite")]),
    );
    let source = Arc::new(GatedHistory {
        delegate: fixture.storage.history.clone(),
        started: Arc::new(Notify::new()),
        release: Arc::new(Semaphore::new(0)),
        scan_failure: AtomicBool::new(true),
        pause_before_read: false,
        archive_gate: None,
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let task = tokio::spawn({
        let index = index.clone();
        async move {
            index
                .run_every(CancellationToken::new(), Duration::from_millis(10))
                .await
        }
    });
    timeout(Duration::from_secs(5), source.started.notified())
        .await
        .unwrap();
    let started = std::time::Instant::now();
    timeout(Duration::from_secs(2), async {
        loop {
            let page = fixture.search("kunzite").await;
            if !items(&page).is_empty() {
                assert!(warning(&page, "无法扫描"));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let normal = fixture
        .memory
        .port
        .write(
            "create",
            as_doc(json!({"summary":"normal", "content":"normal evidence"})),
            &fixture.token,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.query(json!({"id":normal["id"]})).await.unwrap()["source"],
        "explicit"
    );
    assert!(items(&fixture.search("celestine").await).is_empty());
    println!(
        "fast trace and explicit write elapsed {:?} while the actual S2 read's reply was withheld",
        started.elapsed()
    );
    source.release.add_permits(1);
    source.scan_failure.store(false, Ordering::Release);
    timeout(Duration::from_secs(5), async {
        loop {
            if !index.metrics().scan_failed && items(&fixture.search("celestine").await).len() == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(2), fixture.memory.shutdown.shutdown())
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap().unwrap();

    let fixture = {
        fixture.stop().await;
        Fixture::open(dir.path(), true).await
    };
    let index = fixture.index().await;
    let mut state = State::default();
    rounds(&index, &mut state, 260).await;
    assert_eq!(index.metrics().oversized_sources, 1);
    assert!(warning(&fixture.search("kunzite").await, "超出读取容量"));
    assert_eq!(items(&fixture.search("kunzite").await).len(), 1);
    fixture.write(
        "over-capacity",
        StorageArea::Live,
        &wire([user("capacity-fixed", "capacity-stibnite")]),
    );
    rounds(&index, &mut state, 3).await;
    assert_eq!(index.metrics().oversized_sources, 0);
    assert_eq!(items(&fixture.search("stibnite").await).len(), 1);
    fixture.stop().await;
}

struct ReceiptGate {
    delegate: Arc<dyn Database>,
    writes: Arc<AtomicUsize>,
    hold: AtomicBool,
    uncertain: AtomicBool,
    arrived: Notify,
    release: Semaphore,
}

#[async_trait]
impl Database for ReceiptGate {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        let writes = self.writes.clone();
        let did_write = Arc::new(AtomicBool::new(false));
        let committed = did_write.clone();
        self.delegate
            .execute(
                Box::new(move |db| {
                    let notes = |db: &Connection| {
                        db.query_row("SELECT count(*) FROM memory_documents", [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .ok()
                    };
                    let before = notes(db);
                    job(db)?;
                    if notes(db) > before {
                        writes.fetch_add(1, Ordering::Relaxed);
                        committed.store(true, Ordering::Release);
                    }
                    Ok(())
                }),
                cancel,
            )
            .await?;
        if did_write.load(Ordering::Acquire) && self.hold.swap(false, Ordering::AcqRel) {
            self.arrived.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        if did_write.load(Ordering::Acquire) && self.uncertain.swap(false, Ordering::AcqRel) {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "injected lost SQLite confirmation",
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn trace_cursor_diagnostics_and_confirmation_read_while_memory_writer_waits_for_wal() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.write("snapshot", StorageArea::Live, HISTORY);
    let index = fixture.index().await;
    round(&index, &mut State::default()).await;
    let store = &index.worker.store;
    let sid: Arc<str> = Arc::from("snapshot");
    let settled = store.load(sid.clone(), &fixture.token).await.unwrap();
    assert!(settled.point.offset > 0);
    let lock = Connection::open(fixture.db_path()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE; DELETE FROM trace_cursors")
        .unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let writer = fixture.storage.memory_db.clone();
    let write = tokio::spawn(async move {
        writer
            .execute(
                Box::new(move |db| {
                    entered.send(()).unwrap();
                    db.execute_batch("BEGIN IMMEDIATE; COMMIT")
                        .map_err(crate::services::memory::sql::sqlite)
                }),
                &CancellationToken::new(),
            )
            .await
    });
    started.await.unwrap();
    let snapshot = timeout(Duration::from_secs(2), async {
        assert_eq!(
            store.load(sid.clone(), &fixture.token).await.unwrap(),
            settled
        );
        assert_eq!(
            store.ids(String::new(), &fixture.token).await.unwrap(),
            ["snapshot"]
        );
        let info = store
            .diagnostics(String::new(), &fixture.token)
            .await
            .unwrap();
        assert_eq!(info.len(), 1);
        assert_eq!((&*info[0].0, info[0].1), ("snapshot", false));
        assert!(
            store
                .confirm(sid.clone(), settled.clone(), None, None, &fixture.token)
                .await
                .unwrap()
        );
        assert!(!write.is_finished());
    })
    .await;
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    write.await.unwrap().unwrap();
    snapshot.expect("Trace waited for the Memory writer");
    fixture.stop().await;

    let reopened = Fixture::open(dir.path(), true).await;
    assert!(!items(&reopened.search("beryllium").await).is_empty());
    let index = reopened.index().await;
    assert_eq!(
        index.worker.store.load(sid, &reopened.token).await.unwrap(),
        settled
    );
    reopened.stop().await;
}

#[tokio::test]
async fn cancellation_waits_for_admitted_real_sqlite_commit_and_recovers_uncertain_ack() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let _ = fixture.search("before").await;
    let db = Arc::new(ReceiptGate {
        delegate: fixture.storage.memory_db.clone(),
        writes: Arc::new(AtomicUsize::new(0)),
        hold: AtomicBool::new(true),
        uncertain: AtomicBool::new(true),
        arrived: Notify::new(),
        release: Semaphore::new(0),
    });
    let (memory, handle) = open_memory_with_handle(
        config(true),
        db.clone(),
        fixture.storage.memory_reads.clone(),
    )
    .await
    .unwrap();
    let index = handle
        .history_index(
            fixture.storage.history.clone(),
            fixture.paths.sessions.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    fixture.write(
        "admitted",
        StorageArea::Live,
        &wire([user(
            "admitted",
            &"admitted-garnet
"
            .repeat(27_000),
        )]),
    );
    let join = tokio::spawn({
        let index = index.clone();
        async move {
            index
                .run_every(CancellationToken::new(), Duration::from_millis(15))
                .await
        }
    });
    timeout(Duration::from_secs(5), db.arrived.notified())
        .await
        .unwrap();
    // The durable row is visible before this owner receives the commit's reply.
    let sid = Arc::<str>::from("admitted");
    let partial = index
        .worker
        .store
        .load(sid.clone(), &fixture.token)
        .await
        .unwrap();
    assert!(!items(&fixture.search("garnet").await).is_empty());
    assert!(partial.pending.offset > 0);
    let closing = memory.shutdown.shutdown();
    tokio::pin!(closing);
    assert!(
        timeout(Duration::from_millis(25), &mut closing)
            .await
            .is_err()
    );
    assert!(!join.is_finished());
    db.release.add_permits(1);
    closing.await.unwrap();
    join.await.unwrap().unwrap();
    assert!(db.writes.load(Ordering::Relaxed) > 1);
    let committed = index.worker.store.load(sid, &fixture.token).await.unwrap();
    assert_eq!(committed.pending.offset, 0);
    assert!(committed.settled);
    let index = fixture.index().await;
    let mut state = State::default();
    round(&index, &mut state).await;
    assert_eq!(index.metrics().workspace_total, 1);
    assert!(items(&fixture.search("garnet").await).len() > 1);
    fixture.stop().await;
}

#[tokio::test]
async fn unsupported_shadow_schema_is_rejected_before_mutating_existing_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.db");
    crate::services::memory::tests::fixture(&path);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA journal_mode = DELETE; DROP TABLE memory_fts_docsize")
        .unwrap();
    drop(connection);
    let bytes = fs::read(&path).unwrap();
    let db = crate::services::memory::tests::FileDb::open(&path);
    let (memory, _) = open_memory_with_handle(config(true), db.clone(), db)
        .await
        .unwrap();
    let error = memory
        .port
        .query(Document::new(), &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        crate::services::memory::failure(&error),
        Some(crate::services::memory::StorageFailure::Schema)
    ));
    memory.shutdown.shutdown().await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert!(
        conn.query_row("SELECT count(*) FROM memory_documents", [], |row| row
            .get::<_, i64>(0))
            .unwrap()
            > 0
    );
    assert!(!path.with_extension("db-wal").exists());
}

#[tokio::test]
async fn paged_discovery_backfills_and_detects_growth_among_saturated_gzip_readers() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    for i in 0..35 {
        let sid = format!("old-{i:02}");
        fixture.write(
            &sid,
            StorageArea::Live,
            &wire([user(&sid, "page-lazulite")]),
        );
    }
    round(&index, &mut state).await;
    assert!(index.metrics().lagging);
    let page = fixture.search("lazulite").await;
    assert!(warning(&page, LAGGING));
    assert!(items(&page).len() < 35);
    rounds(&index, &mut state, 12).await;
    assert_eq!(items(&fixture.search("lazulite").await).len(), 35);
    assert!(!index.metrics().lagging);

    // Both archives wait for the Python per-format reader slots.
    let held = index
        .worker
        .gzip
        .clone()
        .try_acquire_many_owned(SLOTS as u32)
        .unwrap();
    let brief = wire([user("tiny", "archive-citrine")]);
    let short = fixture.write("tiny", StorageArea::Archived, &brief);
    gzip(&short, &brief);
    let long = wire([user("longer", &"substantive sodalite\n".repeat(100_000))]);
    let large = fixture.write("large", StorageArea::Archived, &long);
    gzip(&large, &long);
    round(&index, &mut state).await;
    assert!(items(&fixture.search("citrine").await).is_empty());
    assert!(items(&fixture.search("sodalite").await).is_empty());
    assert!(index.metrics().lagging);
    drop(held);
    rounds(&index, &mut state, 190).await;
    assert_eq!(items(&fixture.search("citrine").await).len(), 1);
    assert!(!items(&fixture.search("sodalite").await).is_empty());
    assert!(!index.metrics().lagging);
    assert_eq!(index.metrics().workspace_total, 37);
    fixture.stop().await;
}

#[tokio::test]
async fn lost_commit_receipt_is_rechecked_without_double_counting() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let real = fixture.storage.memory_db.clone();
    let db = Arc::new(ReceiptGate {
        delegate: real,
        writes: Arc::new(AtomicUsize::new(0)),
        hold: AtomicBool::new(false),
        uncertain: AtomicBool::new(false),
        arrived: Notify::new(),
        release: Semaphore::new(0),
    });
    let (memory, handle) = open_memory_with_handle(
        config(true),
        db.clone(),
        fixture.storage.memory_reads.clone(),
    )
    .await
    .unwrap();
    memory
        .port
        .query(Document::new(), &fixture.token)
        .await
        .unwrap();
    let index = handle
        .history_index(
            fixture.storage.history.clone(),
            fixture.paths.sessions.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut state = State::default();
    db.uncertain.store(true, Ordering::Release);
    let path = fixture.write(
        "maybe",
        StorageArea::Live,
        &wire([user("maybe", "durable-sapphire")]),
    );
    round(&index, &mut state).await;
    assert!(!index.metrics().scan_failed);
    assert_eq!(index.metrics().retrying_sources, 0);
    assert_eq!(index.metrics().workspace_total, 1);
    round(&index, &mut state).await;
    assert_eq!(index.metrics().workspace_total, 1);
    assert_ne!(db.writes.load(Ordering::Acquire), 0);
    assert!(!index.metrics().scan_failed);
    assert_eq!(index.metrics().retrying_sources, 0);
    assert_eq!(items(&fixture.search("sapphire").await).len(), 1);

    let malformed_root = fixture.paths.sessions.join("nonexistent");
    assert_eq!(
        handle
            .history_index(fixture.storage.history.clone(), malformed_root)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
    fs::remove_file(path).unwrap();
    rounds(&index, &mut state, 2).await;
    assert_eq!(index.metrics().paused_sources, 1);
    memory.shutdown.shutdown().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn malformed_tool_group_ambiguity_skips_duplicates_and_publishes_capacity_limit() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let mut assistant = record(1);
    let blocks = assistant
        .get_mut("content_blocks")
        .unwrap()
        .as_array_mut()
        .unwrap();
    blocks.truncate(6);
    let shell = blocks[3].clone();
    blocks.push(shell);
    blocks[5]["name"] = json!("\0");
    let duplicate = record(10);
    assert_eq!(duplicate["tool_call_id"], "read");
    let invalid = Value::Object(record(9));
    assert_eq!(invalid["tool_call_id"], "image");
    let mut bytes = wire([
        assistant,
        duplicate.clone(),
        duplicate,
        as_doc(invalid),
        record(11),
    ]);
    bytes.extend_from_slice(b"{}\n");
    fixture.write("ambiguous", StorageArea::Live, &bytes);
    let mut rows = vec![record(1)];
    rows.extend(std::iter::repeat_n(record(11), 4097));
    let massive = fixture.write("massive-tool", StorageArea::Live, &wire(rows));
    rounds(&index, &mut state, 140).await;
    assert_eq!(index.metrics().oversized_sources, 1);
    assert_eq!(index.metrics().unmatched_tools, 7);
    assert_eq!(items(&fixture.search("iolite").await).len(), 1);
    assert!(items(&fixture.search("amethyst").await).is_empty());
    assert!(items(&fixture.search("quartz").await).is_empty());
    fs::write(&massive, wire([user("valid", "called-serpentine")])).unwrap();
    rounds(&index, &mut state, 3).await;
    assert_eq!(index.metrics().oversized_sources, 0);
    fixture.stop().await;
}

#[tokio::test]
async fn real_sqlite_lock_does_not_block_runtime_or_independent_history_write() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.search("initialize prepare").await;
    let mut state = State::default();
    let index = fixture.index().await;
    let (locked, acquired) = tokio::sync::oneshot::channel();
    let (unlock, released) = std::sync::mpsc::sync_channel::<()>(1);
    let path = fixture.db_path();
    let holder = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).unwrap();
        conn.execute_batch("ROLLBACK").unwrap();
    });
    acquired.await.unwrap();
    fixture.write(
        "locked-out",
        StorageArea::Live,
        &wire([user("locked", "ruby after writer lock")]),
    );
    let watch = tokio::spawn({
        let index = index.clone();
        async move {
            round(&index, &mut state).await;
            state
        }
    });
    let begin = std::time::Instant::now();
    timeout(Duration::from_secs(2), async {
        let entry = fixture
            .storage
            .file
            .claim("normal", &fixture.token)
            .await
            .unwrap();
        fixture
            .storage
            .file
            .save_metadata(&entry, Document::new(), &fixture.token)
            .await
            .unwrap();
        let history = fixture
            .storage
            .file
            .open_log(&entry, &fixture.token)
            .await
            .unwrap();
        history
            .append(vec![user("normal", "concurrent-lapis")], &fixture.token)
            .await
            .unwrap();
        let reader = fixture
            .storage
            .history
            .open_reader("normal", &fixture.token)
            .await
            .unwrap();
        assert!(reader.is_some());
        tokio::time::sleep(Duration::from_millis(30)).await;
    })
    .await
    .unwrap();
    assert!(!watch.is_finished());
    println!(
        "independent S2 claim, append, reader and Tokio timer under real SQLite writer lock: {:?}",
        begin.elapsed()
    );
    unlock.send(()).unwrap();
    holder.await.unwrap();
    state = watch.await.unwrap();
    round(&index, &mut state).await;
    assert_eq!(items(&fixture.search("ruby").await).len(), 1);
    assert_eq!(items(&fixture.search("lapis").await).len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn damaged_archive_leaves_incomplete_tool_group_unpublished_and_retains_live_append() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let mut assistant = record(1);
    assistant
        .get_mut("content_blocks")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .truncate(4);
    let mut archived = wire([user("seen", "seen-peridot"), assistant]);
    archived.extend_from_slice(b"{\"role\":\"tool\"");
    let path = fixture.write("incomplete", StorageArea::Archived, &archived);
    rounds(&index, &mut state, 2).await;
    assert_eq!(items(&fixture.search("peridot").await).len(), 1);
    assert!(items(&fixture.search("iolite").await).is_empty());
    assert_eq!(index.metrics().damaged_archives, 1);
    assert_eq!(index.metrics().unmatched_tools, 0);
    let session = fixture
        .storage
        .file
        .restore("incomplete", &fixture.token)
        .await;
    assert!(session.is_ok());
    let path = path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let session = fixture
        .storage
        .file
        .resolve(path, &fixture.token)
        .await
        .unwrap()
        .unwrap();
    let log = fixture
        .storage
        .file
        .open_log(&session, &fixture.token)
        .await
        .unwrap();
    log.append(
        vec![user("beyond", "beyond-damaged-malachite")],
        &fixture.token,
    )
    .await
    .unwrap();
    round(&index, &mut state).await;
    assert_eq!(items(&fixture.search("malachite").await).len(), 1);
    assert_eq!(index.metrics().damaged_archives, 0);
    assert_eq!(index.metrics().unmatched_tools, 1);
    assert_eq!(index.metrics().bad_records, 1);
    assert!(!index.metrics().lagging);
    let rows = (0..75)
        .map(|i| user(&format!("new-{i}"), "live-append-axinite"))
        .collect();
    log.append(rows, &fixture.token).await.unwrap();
    round(&index, &mut state).await;
    assert!(index.metrics().lagging);
    assert!(warning(&fixture.search("axinite").await, LAGGING));
    rounds(&index, &mut state, 5).await;
    assert!(!index.metrics().lagging);
    assert_eq!(items(&fixture.search("axinite").await).len(), 75);
    fixture.stop().await;
}

#[tokio::test]
async fn invalid_record_fields_diagnose_bad_rows_without_hiding_valid_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let mut bad_user = record(0);
    bad_user.insert("content".into(), json!({"broken": true}));
    let mut missing_user_uuid = record(0);
    missing_user_uuid.remove("uuid");
    let mut bad_assistant = record(1);
    bad_assistant.insert("content_blocks".into(), json!({"broken": true}));
    let mut bad_tool = record(11);
    bad_tool.insert("content".into(), json!("bad\0content"));
    let mut assistant = record(1);
    let blocks = assistant
        .get_mut("content_blocks")
        .unwrap()
        .as_array_mut()
        .unwrap();
    blocks.truncate(4);
    blocks[1]["redacted"] = json!("OFF");
    let mut invalid_time = user("last-unknown-time", "retained-tourmaline");
    invalid_time.insert("ts".into(), json!("bad-time"));
    let rows = [
        bad_user,
        missing_user_uuid,
        bad_assistant,
        assistant,
        bad_tool,
        invalid_time,
    ];
    fixture.write("malformed", StorageArea::Live, &wire(rows));
    round(&index, &mut state).await;
    assert_eq!(index.metrics().bad_records, 4);
    assert_eq!(index.metrics().unmatched_tools, 1);
    let page = fixture.search("tourmaline").await;
    assert_eq!(items(&page)[0]["ts"], "bad-time");
    assert!(warning(&page, "4 条异常记录和 1 条未配对"));
    assert_eq!(items(&fixture.search("iolite").await).len(), 1);
    assert!(items(&fixture.search("amethyst").await).is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn closing_finishes_only_batches_already_partially_committed() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let body = "drain-smokyquartz\n".repeat(22_000);
    let bytes = wire([user("draining", &body)]);
    fixture.write("parked-batch", StorageArea::Live, &bytes);
    let mut state = State::default();
    round(&index, &mut state).await;
    let before = index
        .worker
        .store
        .load(Arc::from("parked-batch"), &fixture.token)
        .await
        .unwrap();
    assert_eq!(before.point.offset, 0);
    assert_eq!(before.pending.offset, bytes.len() as u64);
    fixture.write("never-started", StorageArea::Live, HISTORY);
    let cancel = CancellationToken::new();
    cancel.cancel();
    state.step(&index.worker, &cancel).await.unwrap_err();
    state.drain(&index.worker).await.unwrap();
    let after = index
        .worker
        .store
        .load(Arc::from("parked-batch"), &fixture.token)
        .await
        .unwrap();
    assert_eq!(after.pending.offset, 0);
    assert_eq!(after.point.offset, bytes.len() as u64);
    assert!(after.settled);
    assert_eq!(after.counts.workspace_total, 1);
    assert!(items(&fixture.search("beryllium").await).is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn held_archive_listing_and_held_live_read_allow_new_and_multibatch_live_history() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.write(
        "slow",
        StorageArea::Live,
        &wire([user("held", "held-kyanite")]),
    );
    fixture.write(
        "several-batches",
        StorageArea::Live,
        &wire((0..80).map(|i| user(&format!("multi-{i}"), "parallel-almandine"))),
    );
    let source = Arc::new(GatedHistory {
        delegate: fixture.storage.history.clone(),
        started: Arc::new(Notify::new()),
        release: Arc::new(Semaphore::new(0)),
        scan_failure: AtomicBool::new(false),
        pause_before_read: false,
        archive_gate: Some((Arc::new(Notify::new()), Arc::new(Semaphore::new(0)))),
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let stop = CancellationToken::new();
    let run = tokio::spawn({
        let stop = stop.clone();
        async move { index.run_every(stop, Duration::from_millis(20)).await }
    });
    let (archive_started, _) = source.archive_gate.as_ref().unwrap();
    timeout(Duration::from_secs(3), async {
        archive_started.notified().await;
        source.started.notified().await;
    })
    .await
    .unwrap();
    fixture.write(
        "introduced-later",
        StorageArea::Live,
        &wire([user("new", "late-lazurite")]),
    );
    timeout(Duration::from_secs(3), async {
        loop {
            if items(&fixture.search("almandine").await).len() == 80
                && items(&fixture.search("lazurite").await).len() == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(items(&fixture.search("kyanite").await).is_empty());
    stop.cancel();
    timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    fixture.stop().await;
}

struct WriteFault {
    delegate: Arc<dyn Database>,
    armed: Arc<AtomicBool>,
    repeat: Arc<AtomicBool>,
    paused_reply: AtomicBool,
    arrived: Notify,
    release: Semaphore,
}

#[async_trait]
impl Database for WriteFault {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        let armed = self.armed.clone();
        let repeat = self.repeat.clone();
        let denied = Arc::new(AtomicBool::new(false));
        let observed = denied.clone();
        let result = self
            .delegate
            .execute(
                Box::new(move |db| {
                    db.authorizer(Some(move |ctx: AuthContext<'_>| {
                        if matches!(
                            ctx.action,
                            AuthAction::Insert {
                                table_name: "memory_documents"
                            }
                        ) && (repeat.load(Ordering::Acquire)
                            || armed.swap(false, Ordering::AcqRel))
                        {
                            observed.store(true, Ordering::Release);
                            Authorization::Deny
                        } else {
                            Authorization::Allow
                        }
                    }))
                    .unwrap();
                    let result = job(db);
                    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
                        .unwrap();
                    result
                }),
                cancel,
            )
            .await;
        if denied.load(Ordering::Acquire) && self.paused_reply.swap(false, Ordering::AcqRel) {
            self.arrived.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        result
    }
}

#[tokio::test]
async fn partially_committed_batch_retries_or_reports_real_drain_failure() {
    for repeat in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Fixture::open(dir.path(), true).await;
        let db = Arc::new(WriteFault {
            delegate: fixture.storage.memory_db.clone(),
            armed: Arc::new(AtomicBool::new(false)),
            repeat: Arc::new(AtomicBool::new(false)),
            paused_reply: AtomicBool::new(true),
            arrived: Notify::new(),
            release: Semaphore::new(0),
        });
        let (memory, handle) = open_memory_with_handle(
            config(true),
            db.clone(),
            fixture.storage.memory_reads.clone(),
        )
        .await
        .unwrap();
        let index = handle
            .history_index(
                fixture.storage.history.clone(),
                fixture.paths.sessions.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        let bytes = wire([user("drain", &"subsequent-shattuckite\n".repeat(22_000))]);
        fixture.write("drain", StorageArea::Live, &bytes);
        let stop = CancellationToken::new();
        let run = tokio::spawn({
            let index = index.clone();
            let stop = stop.clone();
            async move { index.run_every(stop, Duration::from_millis(70)).await }
        });
        let id = Arc::<str>::from("drain");
        timeout(Duration::from_secs(5), async {
            loop {
                let cursor = index.worker.store.load(id.clone(), &fixture.token).await;
                if cursor
                    .as_ref()
                    .is_ok_and(|cursor| cursor.pending.offset > 0)
                    && !items(&fixture.search("shattuckite").await).is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        db.armed.store(true, Ordering::Release);
        db.repeat.store(repeat, Ordering::Release);
        timeout(Duration::from_secs(3), db.arrived.notified())
            .await
            .unwrap();
        stop.cancel();
        assert!(!run.is_finished());
        db.release.add_permits(1);
        let result = timeout(Duration::from_secs(4), run).await.unwrap().unwrap();
        if repeat {
            assert_eq!(result.unwrap_err().kind, ErrorKind::Unavailable);
        } else {
            result.unwrap();
        }
        let cursor = index
            .worker
            .store
            .load(id.clone(), &fixture.token)
            .await
            .unwrap();
        if repeat {
            assert!(cursor.pending.offset > 0);
            db.repeat.store(false, Ordering::Release);
            let mut state = State::default();
            rounds(&index, &mut state, 140).await;
        } else {
            assert_eq!(cursor.pending.offset, 0);
        }
        let cursor = index.worker.store.load(id, &fixture.token).await.unwrap();
        assert_eq!(cursor.pending.offset, 0);
        assert_eq!(cursor.point.offset, bytes.len() as u64);
        assert_eq!(cursor.counts.workspace_total, 1);
        memory.shutdown.shutdown().await.unwrap();
        fixture.stop().await;
    }
}

#[tokio::test]
async fn unicode_attribution_is_saved_across_old_binding_limit() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let mut normal = user("large-binding", &"covellite 雪\n".repeat(8_000));
    normal.insert("workspace".into(), json!("积".repeat(37_000)));
    fixture.write("large-binding", StorageArea::Live, &wire([normal]));
    let mut invalid = user("huge-binding", "unindexed-proustite");
    invalid.insert("workspace".into(), json!("积".repeat(550_000)));
    fixture.write("huge-binding", StorageArea::Live, &wire([invalid]));
    let index = fixture.index().await;
    let mut state = State::default();
    round(&index, &mut state).await;
    assert!(items(&fixture.search("covellite").await).len() > 1);
    let manual = fixture
        .memory
        .port
        .write(
            "create",
            as_doc(json!({"summary":"isolated", "content":"explicit continues"})),
            &fixture.token,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.query(json!({"id":manual["id"]})).await.unwrap()["source"],
        "explicit"
    );
    rounds(&index, &mut state, 24).await;
    let page = fixture.search("covellite").await;
    assert!(items(&page).len() > 5);
    assert_eq!(index.metrics().oversized_sources, 0);
    let page = fixture.search("proustite").await;
    assert_eq!(items(&page).len(), 1);
    assert_eq!(items(&page)[0]["workspace"], "积".repeat(550_000));
    fixture.stop().await;
}

struct ReopenGate {
    source: Arc<dyn HistorySource>,
    opened: AtomicUsize,
    arrived: Notify,
    release: Semaphore,
}

#[async_trait]
impl HistorySource for ReopenGate {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.source.directory_version(area, cancel).await
    }
    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>> {
        self.source.sessions(area, cancel).await
    }
    async fn open_reader(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        if id == "reopen" && self.opened.fetch_add(1, Ordering::AcqRel) == 1 {
            self.arrived.notify_one();
            tokio::select! {
                () = cancel.cancelled() => return Err(cancelled()),
                permit = self.release.acquire() => permit.unwrap().forget(),
            }
        }
        self.source.open_reader(id, cancel).await
    }
}

#[tokio::test]
async fn verified_pending_reader_reopen_distinguishes_replacement_removal_and_s2_append() {
    for action in ["replace", "remove", "append"] {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Fixture::open(dir.path(), true).await;
        let body = "before-reopen-azurite\n".repeat(18_000);
        let bytes = wire([user("old", &body)]);
        let path = fixture.write("reopen", StorageArea::Live, &bytes);
        let index = fixture.index().await;
        let mut state = State::default();
        round(&index, &mut state).await;
        let old = fixture.search("azurite").await;
        let first_id = items(&old)[0]["id"].clone();
        let pending = index
            .worker
            .store
            .load(Arc::from("reopen"), &fixture.token)
            .await
            .unwrap();
        assert_eq!(pending.pending.offset, bytes.len() as u64);
        drop(state);
        fixture.stop().await;
        let fixture = Fixture::open(dir.path(), true).await;
        let source = Arc::new(ReopenGate {
            source: fixture.storage.history.clone(),
            opened: AtomicUsize::new(0),
            arrived: Notify::new(),
            release: Semaphore::new(0),
        });
        let index = fixture
            .handle
            .history_index(source.clone(), fixture.paths.sessions.clone())
            .await
            .unwrap()
            .unwrap();
        let stop = CancellationToken::new();
        let task = tokio::spawn({
            let index = index.clone();
            let stop = stop.clone();
            async move { index.run_every(stop, Duration::from_millis(15)).await }
        });
        timeout(Duration::from_secs(5), source.arrived.notified())
            .await
            .unwrap();
        match action {
            "replace" => {
                let substitute = path.with_extension("replace");
                fs::write(&substitute, wire([user("replace", "replacement-pyrite")])).unwrap();
                fs::rename(substitute, &path).unwrap();
            }
            "remove" => fs::remove_file(&path).unwrap(),
            _ => {
                let resource = fixture
                    .storage
                    .file
                    .resolve("reopen", &fixture.token)
                    .await
                    .unwrap()
                    .unwrap();
                let log = fixture
                    .storage
                    .file
                    .open_log(&resource, &fixture.token)
                    .await
                    .unwrap();
                log.append(vec![user("new", "append-pyrite")], &fixture.token)
                    .await
                    .unwrap();
            }
        }
        source.release.add_permits(1);
        timeout(Duration::from_secs(5), async {
            loop {
                if action == "append" {
                    if !items(&fixture.search("pyrite").await).is_empty() {
                        break;
                    }
                } else if index.metrics().paused_sources == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let old = fixture.query(json!({"id":first_id})).await;
        if action == "append" {
            assert_eq!(old.unwrap()["message_uuid"], "old");
        } else {
            assert_eq!(old.unwrap_err().kind, ErrorKind::NotFound);
            assert!(items(&fixture.search("pyrite").await).is_empty());
        }
        stop.cancel();
        task.await.unwrap().unwrap();
        fixture.stop().await;
    }
}

fn oversized_after_prefix() -> Vec<u8> {
    let mut history = Vec::new();
    GzDecoder::new(&include_bytes!("fixtures/oversized-after-prefix.jsonl.gz")[..])
        .read_to_end(&mut history)
        .unwrap();
    history
}

#[tokio::test]
async fn failed_later_trace_segment_keeps_the_confirmed_prefix_and_recovers_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.handle.0.ensure_ready(&fixture.token).await.unwrap();
    let history = wire([
        user("first-evidence", "committed smithsonite"),
        user("second-evidence", "later willemite"),
    ]);
    fixture.write("trace-partial", StorageArea::Live, &history);
    let path = fixture.db_path();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_later_trace BEFORE INSERT ON memory_documents
         WHEN NEW.message_uuid = 'second-evidence' BEGIN SELECT RAISE(ABORT, 'later write fails'); END;"
    ).unwrap();
    drop(conn);
    let index = fixture.index().await;
    let mut state = State::default();
    round(&index, &mut state).await;
    let id: Arc<str> = "trace-partial".into();
    let pending = index
        .worker
        .store
        .load(id.clone(), &fixture.token)
        .await
        .unwrap();
    assert_eq!(pending.pending.offset, history.len() as u64);
    assert_eq!(pending.point.offset, 0);
    assert!(pending.pending.prefix.is_some());
    assert_eq!(index.metrics().retrying_sources, 1);
    let before = fixture.search("smithsonite").await;
    assert_eq!(items(&before).len(), 1);
    assert!(items(&fixture.search("willemite").await).is_empty());
    state.drain(&index.worker).await.unwrap();
    fixture.stop().await;

    let conn = Connection::open(&path).unwrap();
    let committed: i64 = conn
        .query_row("SELECT count(*) FROM memory_documents", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(committed, 1);
    conn.execute_batch("DROP TRIGGER fail_later_trace").unwrap();
    drop(conn);
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    rounds(&index, &mut state, 3).await;
    assert_eq!(items(&fixture.search("smithsonite").await), items(&before));
    assert_eq!(items(&fixture.search("willemite").await).len(), 1);
    let settled = index.worker.store.load(id, &fixture.token).await.unwrap();
    assert!(settled.settled);
    assert_eq!(settled.pending.offset, 0);
    assert_eq!(settled.counts.workspace_total, 2);
    fixture.stop().await;
}

#[tokio::test]
async fn accepted_partial_batches_drain_and_remain_idempotent_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let mut history = oversized_after_prefix();
    history.extend(wire([user(
        "next-large",
        &"aquamarine long line\n".repeat(20_000),
    )]));
    let id: Arc<str> = "drain".into();
    fixture.write(&id, StorageArea::Live, &history);
    let index = fixture.index().await;
    let mut state = State::default();
    for _ in 0..14 {
        round(&index, &mut state).await;
        if state.active.get(&id).is_some_and(worker::Work::accepted) {
            break;
        }
    }
    let cursor = index
        .worker
        .store
        .load(id.clone(), &fixture.token)
        .await
        .unwrap();
    assert!(cursor.pending.offset > cursor.point.offset);
    assert!(state.active.get(&id).is_some_and(worker::Work::accepted));
    let before = fixture.search("aquamarine").await;
    assert!(!items(&before).is_empty());
    state.drain(&index.worker).await.unwrap();
    let drained = index
        .worker
        .store
        .load(id.clone(), &fixture.token)
        .await
        .unwrap();
    assert_eq!(drained.pending.offset, 0);
    assert_eq!(drained.point.offset, cursor.pending.offset);
    assert_eq!(index.worker.plain.available_permits(), SLOTS);
    let after = fixture.search("aquamarine").await;
    assert!(items(&after).len() > items(&before).len());
    assert_eq!(items(&fixture.search("kassiterite").await).len(), 1);
    fixture.stop().await;

    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    rounds(&index, &mut state, 8).await;
    let restarted = fixture.search("aquamarine").await;
    assert_eq!(items(&restarted), items(&after));
    assert_eq!(index.metrics().oversized_sources, 0);
    assert_eq!(
        index.worker.store.load(id, &fixture.token).await.unwrap(),
        drained
    );
    fixture.stop().await;
}

#[tokio::test]
async fn cold_paused_census_and_issue_retries_keep_every_source() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    fixture.handle.0.ensure_ready(&fixture.token).await.unwrap();
    let index = fixture.index().await;
    let root = &index.worker.store.root;
    let mut connection = Connection::open(fixture.db_path()).unwrap();
    let tx = connection.transaction().unwrap();
    let count = 16 * PAGE * 12;
    for index in 0..count {
        tx.execute(
            "INSERT INTO trace_cursors
                (root, session_id, offset, settled, paused, bad, unmatched,
                 model_known, model_total, workspace_known, workspace_total)
             VALUES (?1, ?2, 0, 1, 1, 0, 0, 0, 0, 0, 0)",
            (root.as_ref(), format!("paused-{index:05}")),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(connection);
    let mut state = State::default();
    state
        .load_diagnostics(&index.worker.store, &fixture.token)
        .await
        .unwrap();
    assert_eq!(state.paused.ids.len(), count);
    assert!(state.paused.ids.contains("paused-00000"));
    state.publish(&index.worker.store.memory.trace_status);
    let warnings = index.worker.store.memory.trace_status.warnings();
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("paused-00004"))
    );
    assert!(
        !warnings
            .iter()
            .any(|message| message.contains("paused-00005"))
    );
    for index in 0..count {
        state.issues.update(
            Arc::from(format!("bad-{index:05}")),
            Some(Issue::Oversized("immutable version".into())),
        );
    }
    state
        .issues
        .update(Arc::from("missing"), Some(Issue::Missing));
    assert_eq!(state.issues.by_id.len(), count + 1);
    let visited: HashSet<_> = (0..count / PAGE + 1)
        .flat_map(|_| state.issues.retry_page())
        .collect();
    assert_eq!(visited.len(), count + 1);
    assert!(visited.contains("missing"));
    state.publish(&index.worker.store.memory.trace_status);
    assert_eq!(index.metrics().oversized_sources, count);
    assert_eq!(index.metrics().paused_sources, count);
    fixture.write(
        "new-healthy",
        StorageArea::Live,
        &wire([user("healthy", "xenotime")]),
    );
    rounds(&index, &mut state, 2).await;
    let page = fixture.search("xenotime").await;
    assert_eq!(items(&page).len(), 1);
    assert!(index.metrics().oversized_sources > 16 * PAGE);
    assert!(warning(
        &page,
        &format!("有 {} 个来源的单条记录", index.metrics().oversized_sources)
    ));
    fixture.stop().await;
}

#[tokio::test]
async fn discarded_fork_never_indexes_and_same_id_can_be_published_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    fixture.write(
        "parent",
        StorageArea::Live,
        &wire([user("old", "anglesite")]),
    );
    rounds(&index, &mut state, 3).await;
    let original = items(&fixture.search("anglesite").await)[0]["id"].clone();

    let stage = fixture
        .storage
        .begin_fork(storage::SessionBackend::File, "child", &fixture.token)
        .await
        .unwrap();
    stage
        .save_metadata(as_doc(json!({"session_name": "fork"})), &fixture.token)
        .await
        .unwrap();
    stage
        .history
        .append(vec![user("discarded", "realgar")], &fixture.token)
        .await
        .unwrap();
    rounds(&index, &mut state, 3).await;
    assert!(items(&fixture.search("realgar").await).is_empty());
    stage.discard().await.unwrap();
    rounds(&index, &mut state, 3).await;
    assert_eq!(
        index
            .worker
            .store
            .ids(String::new(), &fixture.token)
            .await
            .unwrap(),
        ["parent"]
    );
    assert_eq!(items(&fixture.search("anglesite").await)[0]["id"], original);
    fixture.stop().await;

    let fixture = Fixture::open(dir.path(), true).await;
    let index = fixture.index().await;
    let mut state = State::default();
    let stage = fixture
        .storage
        .begin_fork(storage::SessionBackend::File, "child", &fixture.token)
        .await
        .unwrap();
    stage
        .save_metadata(as_doc(json!({"session_name": "fork"})), &fixture.token)
        .await
        .unwrap();
    stage
        .history
        .append(vec![user("confirmed", "azurite")], &fixture.token)
        .await
        .unwrap();
    stage.publish(&fixture.token).await.unwrap();
    rounds(&index, &mut state, 3).await;
    assert!(items(&fixture.search("realgar").await).is_empty());
    assert_eq!(
        items(&fixture.search("azurite").await)[0]["session_id"],
        "child"
    );
    assert_eq!(items(&fixture.search("anglesite").await)[0]["id"], original);
    fixture.stop().await;
}

struct PendingHistory {
    inner: Arc<dyn HistorySource>,
    pending: AtomicBool,
}

#[async_trait]
impl HistorySource for PendingHistory {
    async fn directory_version(
        &self,
        area: StorageArea,
        stop: &CancellationToken,
    ) -> Result<Option<String>> {
        self.inner.directory_version(area, stop).await
    }

    async fn sessions(
        &self,
        area: StorageArea,
        stop: CancellationToken,
    ) -> Result<ResultStream<String>> {
        self.inner.sessions(area, stop).await
    }

    async fn open_reader(
        &self,
        id: &str,
        stop: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        if self.pending.load(Ordering::Acquire) && matches!(id, "unconfirmed" | "known") {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "history publication is pending",
            ));
        }
        self.inner.open_reader(id, stop).await
    }
}

#[tokio::test]
async fn pending_source_retries_without_publishing_or_pausing_confirmed_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::open(dir.path(), true).await;
    let source = Arc::new(PendingHistory {
        inner: fixture.storage.history.clone(),
        pending: false.into(),
    });
    let index = fixture
        .handle
        .history_index(source.clone(), fixture.paths.sessions.clone())
        .await
        .unwrap()
        .unwrap();
    let mut state = State::default();
    fixture.write(
        "known",
        StorageArea::Live,
        &wire([user("known", "anglesite")]),
    );
    rounds(&index, &mut state, 2).await;
    assert_eq!(items(&fixture.search("anglesite").await).len(), 1);
    source.pending.store(true, Ordering::Release);
    fixture.write(
        "unconfirmed",
        StorageArea::Live,
        &wire([user("pending", "realgar")]),
    );
    rounds(&index, &mut state, 3).await;
    assert_eq!(items(&fixture.search("anglesite").await).len(), 1);
    assert!(items(&fixture.search("realgar").await).is_empty());
    assert_eq!(
        index
            .worker
            .store
            .load("unconfirmed".into(), &fixture.token)
            .await
            .unwrap(),
        Cursor::default()
    );
    assert_eq!(
        index
            .worker
            .store
            .ids(String::new(), &fixture.token)
            .await
            .unwrap(),
        ["known"]
    );
    assert_eq!(index.metrics().paused_sources, 0);
    assert_eq!(index.metrics().retrying_sources, 2);
    source.pending.store(false, Ordering::Release);
    rounds(&index, &mut state, 3).await;
    assert_eq!(items(&fixture.search("realgar").await).len(), 1);
    assert_eq!(index.metrics().retrying_sources, 0);
    fixture.stop().await;
}
