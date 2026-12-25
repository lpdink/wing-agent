use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use rusqlite::{
    Connection,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use crate::boundary::{
    ErrorKind, GatewayError,
    config::{AgentTemplate, ConfigSnapshot, ModelBinding, ProviderConfig},
    storage::SqliteJob,
};

use super::*;

#[derive(Clone)]
struct TestConfig(Document);

impl ConfigSource for TestConfig {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(self.clone()))
    }
}

impl ConfigSnapshot for TestConfig {
    fn model(&self, _: &str) -> Result<ModelBinding> {
        unreachable!()
    }
    fn provider(&self, _: &str) -> Result<Arc<ProviderConfig>> {
        unreachable!()
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!()
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

struct Gate {
    arrived: Semaphore,
    release: Semaphore,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            arrived: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }

    async fn hold(&self) {
        self.arrived.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }

    async fn arrived(&self, n: u32) {
        tokio::time::timeout(Duration::from_secs(5), self.arrived.acquire_many(n))
            .await
            .expect("database did not reach the test gate")
            .unwrap()
            .forget();
    }
}

pub(in crate::services) struct FileDb {
    conn: Arc<StdMutex<Connection>>,
    before: StdMutex<Option<Arc<Gate>>>,
    after: StdMutex<Option<Arc<Gate>>>,
    fail_confirmation: AtomicBool,
    cold_wal: AtomicBool,
    calls: AtomicUsize,
}

impl FileDb {
    pub(in crate::services) fn open(path: &Path) -> Arc<Self> {
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_millis(50)).unwrap();
        Arc::new(Self {
            conn: Arc::new(StdMutex::new(conn)),
            before: StdMutex::new(None),
            after: StdMutex::new(None),
            fail_confirmation: AtomicBool::new(false),
            cold_wal: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Database for FileDb {
    async fn execute(&self, job: SqliteJob, _: &CancellationToken) -> Result<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let before = self.before.lock().unwrap().clone();
        if let Some(gate) = before {
            gate.hold().await;
        }
        let conn = Arc::clone(&self.conn);
        let cold_wal = self.cold_wal.load(Ordering::Relaxed);
        let result = tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock().unwrap();
            if cold_wal {
                conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
                    .map_err(|error| {
                        if sql::is_busy(&error) {
                            GatewayError {
                                kind: ErrorKind::TimedOut,
                                detail: "Private test adapter path".into(),
                                source: Some(error.into()),
                            }
                        } else {
                            sql::sqlite(error)
                        }
                    })?;
            }
            job(&mut conn)
        })
        .await
        .unwrap();
        let after = self.after.lock().unwrap().clone();
        if let Some(gate) = after.filter(|_| result.is_ok()) {
            gate.hold().await;
        }
        if self.fail_confirmation.swap(false, Ordering::Relaxed) {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "private adapter details",
            ));
        }
        result
    }
}

fn doc(value: Value) -> Document {
    value.as_object().unwrap().clone()
}

pub(in crate::services) fn fixture(path: &Path) {
    fs::write(path, include_bytes!("fixtures/base.db")).unwrap();
}

pub(super) fn trace_config(enabled: bool) -> Arc<dyn ConfigSource> {
    Arc::new(TestConfig(doc(json!({"memory":{"index_history":enabled}}))))
}

async fn open(db: Arc<FileDb>, history: bool) -> Managed<dyn MemoryAccess> {
    open_memory(trace_config(history), db.clone(), db)
        .await
        .unwrap()
}

async fn send(router: &Router, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut request = Request::builder().method(method).uri(path);
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!("{method} {path}: {status} invalid response {error}: {bytes:?}")
    });
    (status, json)
}

#[derive(Deserialize)]
struct Wire {
    method: String,
    path: String,
    request: Option<Value>,
    status: u16,
    response: Value,
}

#[tokio::test]
async fn routes_match_base_python_serialization_on_a_real_base_database() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    fixture(&path);
    let db = FileDb::open(&path);
    let managed = open(Arc::clone(&db), false).await;
    assert_eq!(db.calls.load(Ordering::Relaxed), 0);
    let router = routes(Arc::clone(&managed.port));
    let wires: Vec<Wire> = serde_json::from_str(include_str!("fixtures/wire.json")).unwrap();
    for Wire {
        method,
        path,
        request,
        status,
        response,
    } in wires
    {
        assert_eq!(
            send(&router, &method, &path, request.clone()).await,
            (status, response),
            "BASE {method} {path} {request:?}"
        );
    }
    managed.shutdown.shutdown().await.unwrap();
    drop(db);
    let (status, body) = send(&router, "POST", "/api/memory/list", Some(json!({}))).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"], "service_unavailable");
}

#[derive(Deserialize)]
struct AnalyzerCase {
    text: String,
    terms: (String, String),
    stages: Option<Vec<String>>,
}

#[test]
fn unicode_and_code_term_encodings_match_base_python() {
    let cases: Vec<AnalyzerCase> =
        serde_json::from_str(include_str!("fixtures/analyzer.json")).unwrap();
    for case in cases {
        assert_eq!(
            analyzer::index_text(None, &case.text),
            case.terms,
            "{:?}",
            case.text
        );
        let stages = analyzer::search_stages(&case.text).map(|stages| {
            stages
                .into_iter()
                .map(|stage| stage.expression)
                .collect::<Vec<_>>()
        });
        assert_eq!(stages, case.stages, "{:?}", case.text);
    }
}

#[tokio::test]
async fn rust_writes_survive_shutdown_reopen_and_keep_base_documents() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    fixture(&path);
    let managed = open(FileDb::open(&path), false).await;
    let router = routes(Arc::clone(&managed.port));
    let (status, created) = send(&router, "POST", "/api/memory", Some(json!({
        "summary":"Rust inserted --rust-removed", "content":"Original Rust body",
        "origin":{"session_id":"s-rust-proof","model_name":"frozen-model","workspace":"/fixture/rust"}
    }))).await;
    assert_eq!(status, 201);
    assert_eq!(created["source"], "explicit");
    assert_eq!(created["session_id"], "s-rust-proof");
    assert_eq!(created["model_name"], "frozen-model");
    assert!(created.get("content").is_none());
    let id = created["id"].as_i64().unwrap();
    assert!(id > 5);
    let route = format!("/api/memory/{id}");
    let body = "Changed durably by Rust.\n  BEIJING 北京";
    let (status, edited) = send(
        &router,
        "PATCH",
        &route,
        Some(json!({
            "summary":"Rust inserted --rust-roundtrip", "content":body
        })),
    )
    .await;
    assert_eq!(status, 200);
    let mut expected = doc(created);
    expected.insert("updated_at".into(), edited["updated_at"].clone());
    assert_eq!(edited, Value::Object(expected));
    assert_eq!(
        send(&router, "DELETE", "/api/memory/2", None).await,
        (200, json!({"id":2}))
    );
    managed.shutdown.shutdown().await.unwrap();
    drop(router);
    drop(managed);

    let reopened = open(FileDb::open(&path), false).await;
    let cancel = CancellationToken::new();
    let detail = reopened
        .port
        .query(doc(json!({"id":id})), &cancel)
        .await
        .unwrap();
    assert_eq!(detail["content"], body);
    assert_eq!(detail["source"], "explicit");
    assert_eq!(detail["updated_at"], edited["updated_at"]);
    let proven_absent = reopened
        .port
        .query(doc(json!({"text":"--rust-removed"})), &cancel)
        .await
        .unwrap();
    assert_eq!(proven_absent["items"], json!([]));
    let old_trace = reopened
        .port
        .query(doc(json!({"id":4})), &cancel)
        .await
        .unwrap();
    assert_eq!(old_trace["segment"], 1);
    let dream = reopened
        .port
        .query(doc(json!({"id":3})), &cancel)
        .await
        .unwrap();
    assert_eq!(dream["source"], "dream");
    assert_eq!(dream["message_uuid"], "dream-u1");
    reopened.shutdown.shutdown().await.unwrap();
    drop(reopened);
    assert!(!path.with_file_name("memory.db-wal").exists());
    if let Some(output) = std::env::var_os("MEMORY_ROUNDTRIP_OUTPUT") {
        fs::copy(&path, output).unwrap();
    }
}

#[tokio::test]
async fn cold_schema_rebuild_is_fenced_and_recovers_derived_postings() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    fixture(&path);
    let old = schema_sql::INDEX_VERSION ^ 0x10000;
    {
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", old).unwrap();
        db.execute(
            "INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO memory_fts(rowid, exact, words) VALUES (1, 'aoldindex', '')",
            [],
        )
        .unwrap();
    }
    let managed = open(FileDb::open(&path), false).await;
    let cancel = CancellationToken::new();
    let query = |text: &str| doc(json!({"text": text}));
    let page = managed
        .port
        .query(query("STRASSEN"), &cancel)
        .await
        .unwrap();
    assert_eq!(page["items"][0]["id"], 1);
    assert_eq!(
        managed
            .port
            .query(query("oldindex"), &cancel)
            .await
            .unwrap()["items"],
        json!([])
    );
    managed.shutdown.shutdown().await.unwrap();
    drop(managed);
    let db = Connection::open(&path).unwrap();
    let count = |sql| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM memory_documents"), 5);
    assert_eq!(
        count("SELECT seq FROM sqlite_sequence WHERE name='memory_documents'"),
        5
    );
    assert_eq!(
        count("SELECT count(*) FROM trace_cursors WHERE paused=1"),
        1
    );
    assert_eq!(count("PRAGMA user_version"), schema_sql::INDEX_VERSION);
}

#[tokio::test]
async fn rejected_schema_is_visible_and_keeps_disk_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    fixture(&path);
    let incompatible = schema_sql::INDEX_VERSION + (1 << 24);
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", incompatible)
        .unwrap();
    db.close().unwrap();
    let before = fs::read(&path).unwrap();
    let managed = open(FileDb::open(&path), false).await;
    let router = routes(Arc::clone(&managed.port));
    let (status, response) = send(&router, "POST", "/api/memory/list", Some(json!({}))).await;
    assert_eq!(status, 503);
    assert_eq!(response["error"], "memory_schema_error");
    assert!(
        response["detail"]
            .as_str()
            .unwrap()
            .contains("back up the entire memory database directory")
    );
    managed.shutdown.shutdown().await.unwrap();
    drop(router);
    drop(managed);
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn sqlite_failure_rolls_back_document_and_fts_and_real_writer_lock_is_visible() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    fixture(&path);
    let db = FileDb::open(&path);
    let managed = open(Arc::clone(&db), false).await;
    let router = routes(Arc::clone(&managed.port));
    let route = "/api/memory/1";
    let saved = send(&router, "GET", route, None).await;
    let inserts = AtomicUsize::new(0);
    db.conn
        .lock()
        .unwrap()
        .authorizer(Some(move |context: AuthContext<'_>| {
            if matches!(
                context.action,
                AuthAction::Insert {
                    table_name: "memory_fts"
                }
            ) && inserts.fetch_add(1, Ordering::SeqCst) == 1
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }))
        .unwrap();
    let failed = send(
        &router,
        "PATCH",
        route,
        Some(json!({"summary":"--rollback-spinel"})),
    )
    .await;
    assert_eq!(
        failed,
        (
            503,
            json!({"error":"service_unavailable","detail":"Memory storage is unavailable."})
        )
    );
    db.conn
        .lock()
        .unwrap()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    assert_eq!(send(&router, "GET", route, None).await, saved);
    let (_, hits) = send(
        &router,
        "POST",
        "/api/memory/search",
        Some(json!({"text":"STRASSEN"})),
    )
    .await;
    assert_eq!(hits["items"][0]["id"], 1);
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (status, response) = send(
        &router,
        "POST",
        "/api/memory",
        Some(json!({"summary":"blocked", "content":"blocking"})),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(
        response,
        json!({"error":"memory_busy","detail":"Memory storage is busy. This write did not commit. Retry shortly."})
    );
    assert_eq!(send(&router, "GET", route, None).await, saved);
    other.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        send(
            &router,
            "PATCH",
            route,
            Some(json!({"summary":"--after-retry"}))
        )
        .await
        .0,
        200
    );
    managed.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_before_start_and_after_commit_drains_in_flight_database_work() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    let db = FileDb::open(&path);
    let managed = open(Arc::clone(&db), true).await;
    let cancel = CancellationToken::new();
    assert_eq!(
        managed.port.query(Document::new(), &cancel).await.unwrap(),
        doc(json!({"items":[],"warnings":["轨迹索引尚未追平"]}))
    );

    let before = Gate::new();
    db.before.lock().unwrap().replace(Arc::clone(&before));
    let rejected = tokio::spawn({
        let port = Arc::clone(&managed.port);
        let cancel = cancel.clone();
        async move {
            port.write(
                "create",
                doc(json!({"summary":"queued","content":"never written"})),
                &cancel,
            )
            .await
        }
    });
    before.arrived(1).await;
    cancel.cancel();
    assert_eq!(
        rejected.await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    db.before.lock().unwrap().take();
    before.release.add_permits(1);

    let after = Gate::new();
    db.after.lock().unwrap().replace(Arc::clone(&after));
    let detached = tokio::spawn({
        let port = Arc::clone(&managed.port);
        async move {
            port.write(
                "create",
                doc(json!({"summary":"committed","content":"stored"})),
                &CancellationToken::new(),
            )
            .await
        }
    });
    after.arrived(1).await;
    assert!(!detached.is_finished());
    detached.abort();
    assert!(detached.await.unwrap_err().is_cancelled());
    let mut shutdown = std::pin::pin!(managed.shutdown.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert_eq!(
        managed
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    after.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    let table = Connection::open(path).unwrap();
    let notes = table
        .prepare("SELECT summary FROM memory_documents")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(notes, ["committed"]);
}

#[tokio::test]
async fn shared_read_workers_wait_without_rejecting_and_write_confirmation_is_uncertain() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    let db = FileDb::open(&path);
    let reads = FileDb::open(&path);
    let managed = open_memory(trace_config(false), db.clone(), reads.clone())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    managed.port.query(Document::new(), &cancel).await.unwrap();
    let before = Gate::new();
    reads.before.lock().unwrap().replace(Arc::clone(&before));
    let mut tasks = tokio::task::JoinSet::new();
    let workers = crate::platform::default_executor::workers();
    const PREVIOUS_CAPACITY: usize = 32;
    for _ in 0..PREVIOUS_CAPACITY {
        let port = Arc::clone(&managed.port);
        tasks.spawn(async move { port.query(Document::new(), &CancellationToken::new()).await });
    }
    before.arrived(u32::try_from(workers).unwrap()).await;
    let router = routes(Arc::clone(&managed.port));
    let extra = tokio::spawn({
        let router = router.clone();
        async move { send(&router, "POST", "/api/memory/list", Some(json!({}))).await }
    });
    db.fail_confirmation.store(true, Ordering::Relaxed);
    let (status, response) = send(
        &router,
        "POST",
        "/api/memory",
        Some(json!({"summary":"confirmed later","content":"stored"})),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(
        response,
        json!({"error":"memory_write_unconfirmed",
        "detail":"Memory create could not be confirmed. The write may have committed. Check by ID or search before retrying."})
    );
    assert!(!extra.is_finished());
    assert_eq!(before.arrived.available_permits(), 0);
    reads.before.lock().unwrap().take();
    before.release.add_permits(PREVIOUS_CAPACITY + 1);
    let (status, response) = extra.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(response["items"][0]["summary"], "confirmed later");
    while let Some(outcome) = tasks.join_next().await {
        outcome.unwrap().unwrap();
    }
    let page = managed.port.query(Document::new(), &cancel).await.unwrap();
    assert_eq!(page["items"][0]["summary"], "confirmed later");
    managed.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_rebuild_marks_even_the_empty_index_dirty_for_base_python() {
    let tmp = tempfile::tempdir().unwrap();
    for completed_batches in [0, 1] {
        let path = tmp.path().join(format!("memory-{completed_batches}.db"));
        fixture(&path);
        let seeded = open(FileDb::open(&path), false).await;
        let cancel = CancellationToken::new();
        for index in 0..37 {
            seeded
                .port
                .write(
                    "create",
                    doc(json!({"summary":format!("Migration fixture {index}"),
                "content":format!("--migration-fixture-{index}")})),
                    &cancel,
                )
                .await
                .unwrap();
        }
        seeded.shutdown.shutdown().await.unwrap();
        drop(seeded);
        let old_version = 0x0110_0000;
        let external = Connection::open(&path).unwrap();
        external
            .pragma_update(None, "user_version", old_version)
            .unwrap();
        drop(external);

        let db = FileDb::open(&path);
        let interrupted = open(Arc::clone(&db), false).await;
        let after = Gate::new();
        db.after.lock().unwrap().replace(Arc::clone(&after));
        let task = tokio::spawn({
            let port = Arc::clone(&interrupted.port);
            async move { port.query(Document::new(), &CancellationToken::new()).await }
        });
        for _ in 0..completed_batches {
            after.arrived(1).await;
            after.release.add_permits(1);
        }
        after.arrived(1).await;
        {
            let mut shutdown = std::pin::pin!(interrupted.shutdown.shutdown());
            assert!(futures_util::poll!(&mut shutdown).is_pending());
            after.release.add_permits(1);
            tokio::time::timeout(Duration::from_secs(5), shutdown)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(task.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
        drop(interrupted);
        drop(db);
        let external = Connection::open(&path).unwrap();
        let count = |sql| {
            external
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(count("PRAGMA user_version"), 0);
        assert_eq!(
            count("SELECT count(*) FROM memory_fts"),
            32 * completed_batches
        );
        assert_eq!(count("SELECT count(*) FROM memory_documents"), 42);
        assert_eq!(
            count("SELECT seq FROM sqlite_sequence WHERE name='memory_documents'"),
            42
        );
        assert_eq!(
            count("SELECT count(*) FROM trace_cursors WHERE paused = 1"),
            1
        );
        drop(external);
        if let Some(output) = std::env::var_os("MEMORY_INTERRUPTED_OUTPUT") {
            fs::copy(
                &path,
                Path::new(&output).join(format!("interrupted-{completed_batches}.db")),
            )
            .unwrap();
        }
        let reopened = open(FileDb::open(&path), false).await;
        for (query, id) in [("STRASSEN", 1), ("--migration-fixture-36", 42)] {
            let page = reopened
                .port
                .query(doc(json!({"text":query})), &cancel)
                .await
                .unwrap();
            assert_eq!(page["items"][0]["id"], id);
        }
        reopened.shutdown.shutdown().await.unwrap();
        drop(reopened);
        let external = Connection::open(path).unwrap();
        assert_eq!(
            external
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            schema_sql::INDEX_VERSION
        );
        assert_eq!(
            external
                .query_row("SELECT count(*) FROM memory_fts", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            42
        );
    }
}

#[tokio::test]
async fn rejected_delete_mode_legacy_database_keeps_its_storage_mode_and_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    let external = Connection::open(&path).unwrap();
    external
        .execute_batch(
            "CREATE TABLE legacy(content TEXT); INSERT INTO legacy VALUES ('preserve me');",
        )
        .unwrap();
    drop(external);
    let before = fs::read(&path).unwrap();
    let managed = open(FileDb::open(&path), false).await;
    let router = routes(Arc::clone(&managed.port));
    let (status, response) = send(&router, "POST", "/api/memory/list", Some(json!({}))).await;
    assert_eq!(status, 503);
    assert_eq!(response["error"], "memory_schema_error");
    managed.shutdown.shutdown().await.unwrap();
    drop(router);
    drop(managed);
    assert_eq!(fs::read(&path).unwrap(), before);
    let external = Connection::open(path).unwrap();
    let mode: String = external
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}

#[tokio::test]
async fn first_write_with_sqlite_busy_before_job_start_is_safe_to_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    let external = Connection::open(&path).unwrap();
    external.execute_batch("BEGIN IMMEDIATE").unwrap();
    let db = FileDb::open(&path);
    db.cold_wal.store(true, Ordering::Relaxed);
    let managed = open(Arc::clone(&db), false).await;
    let router = routes(Arc::clone(&managed.port));
    let note = json!({"summary":"Try again", "content":"One confirmed note"});
    let (status, response) = send(&router, "POST", "/api/memory", Some(note.clone())).await;
    assert_eq!(status, 503);
    assert_eq!(
        response,
        json!({"error":"memory_busy","detail":"Memory storage is busy. This write did not commit. Retry shortly."})
    );
    assert_eq!(
        external
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    external.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        send(&router, "POST", "/api/memory", Some(note)).await.0,
        201
    );
    assert_eq!(
        external
            .query_row("SELECT count(*) FROM memory_documents", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    managed.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn oversized_page_integers_follow_base_validation_without_touching_sqlite() {
    #[derive(Deserialize)]
    struct PageCase {
        path: String,
        request: String,
        status: u16,
        response: Value,
    }
    let cases: Vec<PageCase> =
        serde_json::from_str(include_str!("fixtures/base-pagination.json")).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("memory.db");
    fixture(&path);
    let db = FileDb::open(&path);
    let (memory, handle) = open_memory_with_handle(trace_config(false), db.clone(), db.clone())
        .await
        .unwrap();
    let app = routes(memory.port.clone());
    for case in cases {
        let request = Request::post(case.path)
            .header("content-type", "application/json")
            .body(Body::from(case.request))
            .unwrap();
        let result = app.clone().oneshot(request).await.unwrap();
        assert_eq!(result.status().as_u16(), case.status);
        let actual = to_bytes(result.into_body(), 8192).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&actual).unwrap(),
            case.response
        );
    }
    assert!(!*handle.0.ready.lock().await);
    assert!(
        handle
            .read_metrics()
            .iter()
            .all(|(_, reads, hits)| *reads == 0 && *hits == 0)
    );
    memory.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn accepted_memory_read_survives_caller_cancellation_and_drains() {
    use crate::platform::default_executor;

    let dir = tempfile::tempdir().unwrap();
    let db = crate::storage::database::open(dir.path().to_path_buf(), CancellationToken::new())
        .await
        .unwrap();
    let (managed, handle) = open_memory_with_handle(
        trace_config(false),
        db.memory.clone(),
        db.memory_reads.clone(),
    )
    .await
    .unwrap();
    let memory = handle.0;
    let cancel = CancellationToken::new();
    memory.ensure_ready(&cancel).await.unwrap();
    let mut held = Vec::new();
    for _ in 0..default_executor::workers() {
        held.push(default_executor::borrow(&cancel).await.unwrap());
    }
    let query = |connection: &mut Connection, _| {
        assert!(connection.is_readonly("main").unwrap());
        connection
            .query_row("SELECT count(*) FROM memory_documents", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(sql::sqlite)
    };
    let accepted = memory
        .admit(cancel.clone(), "query", false, query)
        .await
        .unwrap();
    cancel.cancel();
    assert_eq!(
        memory
            .admit(cancel, "query", false, query)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    let shutdown = managed.shutdown.shutdown();
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
    drop(held.pop().unwrap());
    assert_eq!(accepted.await.unwrap().unwrap(), 0);
    shutdown.await.unwrap();
    drop(held);
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_disconnect_cancels_an_entered_memory_sqlite_snapshot() {
    use tokio::{io::AsyncWriteExt, sync::oneshot, time::timeout};

    struct ReadProbe {
        entered: oneshot::Sender<CancellationToken>,
        interrupted: oneshot::Sender<rusqlite::ErrorCode>,
    }

    struct ReadGate {
        db: Arc<dyn Database>,
        probe: StdMutex<Option<ReadProbe>>,
    }

    #[async_trait]
    impl Database for ReadGate {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            let probe = self.probe.lock().unwrap().take();
            let token = cancel.clone();
            self.db.execute(Box::new(move |db| {
                if let Some(ReadProbe { entered, interrupted }) = probe {
                    assert!(db.is_readonly("main").unwrap());
                    entered.send(token).unwrap();
                    let error = db.query_row(
                        "WITH RECURSIVE i(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM i WHERE n < 1000000000)
                         SELECT sum(n) FROM i",
                        [], |row| row.get::<_, i64>(0),
                    ).unwrap_err();
                    interrupted.send(error.sqlite_error_code().unwrap()).unwrap();
                    return Err(sql::sqlite(error));
                }
                job(db)
            }), cancel).await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = crate::storage::database::open(dir.path().to_path_buf(), CancellationToken::new())
        .await
        .unwrap();
    let (entered, reading) = oneshot::channel();
    let (interrupted, cancelled_sql) = oneshot::channel();
    let reads = Arc::new(ReadGate {
        db: db.memory_reads.clone(),
        probe: StdMutex::new(Some(ReadProbe {
            entered,
            interrupted,
        })),
    });
    let memory = open_memory(trace_config(false), db.memory.clone(), reads)
        .await
        .unwrap();
    let routes = routes(memory.port.clone());
    let (status, note) = send(
        &routes,
        "POST",
        "/api/memory",
        Some(json!({"summary":"snapshot", "content":"durable"})),
    )
    .await;
    assert_eq!(status, 201);
    let url = format!("/api/memory/{}", note["id"]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(listener, routes.clone())
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    let mut client = tokio::net::TcpStream::connect(peer).await.unwrap();
    client
        .write_all(format!("GET {url} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let budget = Duration::from_secs(3);
    let token = timeout(budget, reading).await.unwrap().unwrap();
    assert!(!token.is_cancelled());
    drop(client);
    timeout(budget, token.cancelled()).await.unwrap();
    assert_eq!(
        timeout(budget, cancelled_sql).await.unwrap().unwrap(),
        rusqlite::ErrorCode::OperationInterrupted
    );
    let (status, row) = send(&routes, "GET", &url, None).await;
    assert_eq!((status, row["content"].as_str()), (200, Some("durable")));
    stop.cancel();
    server.await.unwrap().unwrap();
    memory.shutdown.shutdown().await.unwrap();
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn independent_bodies_are_polled_while_other_clients_stall_or_disconnect() {
    let temp = tempfile::tempdir().unwrap();
    let managed = open(FileDb::open(&temp.path().join("memory.db")), false).await;
    let router = routes(managed.port.clone());
    let polled = Arc::new(Semaphore::new(0));
    let request = |body| {
        Request::post("/api/memory/list")
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    };
    let mut requests = Vec::new();
    for _ in 0..8 {
        let polled = polled.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            polled.add_permits(1);
            std::future::pending::<std::result::Result<bytes::Bytes, std::io::Error>>().await
        }));
        requests.push(tokio::spawn(router.clone().oneshot(request(body))));
    }
    for _ in 0..8 {
        tokio::time::timeout(Duration::from_secs(3), polled.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }
    let large_body = format!("{}{{}}", " ".repeat(2 * 1024 * 1024));
    let reply = router
        .clone()
        .oneshot(request(Body::from(large_body)))
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    let bytes = to_bytes(reply.into_body(), 8192).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["items"],
        json!([])
    );
    for task in requests {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    let reply = router.oneshot(request(Body::from("{}"))).await.unwrap();
    assert_eq!(reply.status(), 200);
    managed.shutdown.shutdown().await.unwrap();
}
