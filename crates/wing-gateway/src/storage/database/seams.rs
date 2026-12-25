use std::{sync::Arc, time::Instant};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    boundary::{
        BackgroundService, Document, Shutdown,
        config::{
            AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, Paths, ProviderConfig,
        },
        services::{WakeDelivery, WakeSessionState, WakeSessions},
    },
    services::{
        self,
        ops::{self, AuditFact, MetricsSource, Ops, RuntimeMetrics},
    },
    storage,
};

use super::super::{DatabaseReadiness, connection::Kind, worker};
use super::*;

const LONG_SQL: &str = "WITH RECURSIVE counter(n) AS (
    SELECT 0 UNION ALL SELECT n + 1 FROM counter WHERE n < 1000000000
) SELECT sum(n) FROM counter";

#[derive(Default)]
struct Config(Document);

impl ConfigSource for Config {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

impl ConfigSnapshot for Config {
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

struct Live(DatabaseReadiness);

impl MetricsSource for Live {
    fn snapshot(&self) -> RuntimeMetrics {
        RuntimeMetrics::default()
    }
    fn in_setup_mode(&self) -> bool {
        false
    }
    fn database_ready(&self) -> Option<bool> {
        Some(self.0.is_ready())
    }
}

struct Sessions;

#[async_trait]
impl WakeSessions for Sessions {
    async fn state(&self, id: &str, _: &CancellationToken) -> Result<WakeSessionState> {
        assert_eq!(id, "fixture-target");
        Ok(WakeSessionState::Live {
            will_run_again: false,
        })
    }

    async fn deliver(&self, _: WakeDelivery, _: &CancellationToken) -> Result<()> {
        panic!("the future timer must not deliver during this test")
    }
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn long_read(started: oneshot::Sender<()>) -> impl FnOnce(&mut Connection) -> Result<()> {
    move |conn| {
        conn.execute_batch("BEGIN; SELECT count(*) FROM audit_llm_call")
            .map_err(sqlite_error)?;
        let mut started = Some(started);
        conn.progress_handler(
            1024,
            Some(move || {
                if let Some(started) = started.take() {
                    started.send(()).ok();
                }
                false
            }),
        )
        .map_err(sqlite_error)?;
        conn.query_row(LONG_SQL, [], |_| Ok(()))
            .map_err(sqlite_error)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_progress_and_snapshot_do_not_delay_real_audit_or_wake_commits() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let store = storage::open(
        Paths {
            core: dir.path().join("core"),
            sessions: dir.path().join("sessions"),
        },
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(store.database_ready());
    let live = Arc::new(Live(store.database_readiness()));
    let config = Arc::new(Config::default());
    let ops = Ops::new(
        config.clone(),
        store.db.clone(),
        store.usage_reads.clone(),
        store.audit_writer.clone(),
        store.audit_witness.clone(),
    )
    .unwrap();
    let audit = ops.audit.clone();
    let audit_stop = CancellationToken::new();
    let audit_task = tokio::spawn({
        let audit = audit.clone();
        let stop = audit_stop.clone();
        async move { audit.run(stop).await }
    });
    timeout(DEADLINE, audit.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    let wake = services::new_wake(config, store.db.clone()).unwrap();
    let sessions: Arc<dyn WakeSessions> = Arc::new(Sessions);
    wake.attach_sessions(sessions.clone()).unwrap();
    let wake_stop = CancellationToken::new();
    let wake_task = tokio::spawn({
        let wake = wake.clone();
        let stop = wake_stop.clone();
        async move { wake.run(stop).await }
    });
    timeout(DEADLINE, wake.wait_started(&cancel))
        .await
        .unwrap()
        .unwrap();
    let (signal, entered) = oneshot::channel();
    let read_cancel = CancellationToken::new();
    let mut reading = store
        .usage_reads
        .execute(Box::new(long_read(signal)), &read_cancel);
    assert!(poll!(&mut reading).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    let started = Instant::now();
    let receipt = audit
        .submit(
            AuditFact::Llm {
                at: "2025-01-01T12:00:00".parse().unwrap(),
                session_id: Some("fixture-target".into()),
                request_id: None,
                model: "fixture".into(),
                provider: Some("test".into()),
                prompt_tokens: 23,
                completion_tokens: 4,
                cached_tokens: 0,
                first_chunk_rt_ms: 10.0,
                tokens_per_sec: 5.0,
                duration_ms: 30,
                stop_reason: None,
            },
            &cancel,
        )
        .unwrap();
    let wake_routes = wake.routes();
    let write = request(
        &wake_routes,
        "POST",
        "/api/wake/create",
        Some(json!({
            "kind":"timer", "target_session_id":"fixture-target", "spec":"in:1h", "prompt":"future test wake",
        })),
    );
    let (receipt, (status, response)) = timeout(Duration::from_secs(4), async {
        tokio::join!(receipt.committed(), write)
    })
    .await
    .unwrap();
    receipt.unwrap();
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["created"], true);
    assert!(poll!(&mut reading).is_pending());
    assert!(live.0.is_ready());
    read_cancel.cancel();
    assert_eq!(
        timeout(DEADLINE, reading).await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        integer(&*store.usage_reads, "SELECT count(*) FROM wake_trigger").await,
        1
    );
    let router = ops::routes(ops, live.clone());
    let (status, report) = request(
        &router,
        "GET",
        "/api/usage?since=2025-01-01&until=2025-01-01",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["totals"]["prompt_tokens"], 23);
    println!(
        "audit and Wake committed during the active WAL read; post-cancel usage confirmed in {:?}",
        started.elapsed()
    );
    wake_stop.cancel();
    wake_task.await.unwrap().unwrap();
    audit.shutdown().await.unwrap();
    audit_task.await.unwrap().unwrap();
    store.shutdown.shutdown().await.unwrap();
    assert!(!live.0.is_ready());
}

#[tokio::test]
async fn usage_reads_only_accept_sql_reads_and_start_after_main_migration() {
    let (_dir, db) = test_db().await;
    let cancel = CancellationToken::new();
    assert!(db.database_ready());
    assert_eq!(integer(&*db.usage_reads, "PRAGMA user_version").await, 8);
    assert_eq!(integer(&*db.usage_reads, "PRAGMA query_only").await, 1);
    assert!(
        read(&*db.usage_reads, |conn| conn.is_readonly("main"))
            .await
            .unwrap()
    );
    assert!(
        !read(&*db.main, |conn| conn.is_readonly("main"))
            .await
            .unwrap()
    );
    assert_eq!(
        read(&*db.usage_reads, |conn| conn.pragma_query_value(
            None,
            "journal_mode",
            |r| r.get::<_, String>(0)
        ))
        .await
        .unwrap(),
        "wal"
    );
    for statement in [
        "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(0,'2025-01-01','forbidden')",
        "CREATE TEMP TABLE forbidden(x)",
        "ATTACH DATABASE ':memory:' AS writable",
        "PRAGMA query_only = OFF",
        "PRAGMA wal_checkpoint",
    ] {
        let error = sql(&*db.usage_reads, statement).await.unwrap_err();
        assert_eq!(
            error
                .source
                .as_ref()
                .unwrap()
                .downcast_ref::<rusqlite::Error>()
                .unwrap()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::AuthorizationForStatementDenied)
        );
        assert!(db.database_ready());
    }
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM audit_llm_call").await,
        0
    );
    assert_eq!(
        integer(&*db.usage_reads, "SELECT count(*) FROM usage_rollup_meta").await,
        0
    );
    assert_eq!(
        db.usage_reads
            .execute(Box::new(|_| panic!("pre-cancelled read ran")), &{
                cancel.cancel();
                cancel
            })
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn usage_queue_cancels_waiters_and_hot_shutdown_joins_the_reader() {
    let (dir, db) = test_db().await;
    sql(
        &*db.main,
        "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','hot')",
    )
    .await
    .unwrap();
    let wal = dir.path().join("wing.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    let (signal, entered) = oneshot::channel();
    let cancel = CancellationToken::new();
    let stale = CancellationToken::new();
    let mut active = db.usage_reads.execute(Box::new(long_read(signal)), &cancel);
    assert!(poll!(&mut active).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    let mut queued = Vec::new();
    for _ in 0..QUEUED_JOBS {
        let mut pending = db
            .usage_reads
            .execute(Box::new(|_| panic!("cancelled queued read ran")), &stale);
        assert!(poll!(&mut pending).is_pending());
        queued.push(pending);
    }
    let mut healthy = db.usage_reads.execute(
        Box::new(|conn| {
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                    .map_err(sqlite_error)?,
                8
            );
            Ok(())
        }),
        &cancel,
    );
    assert!(poll!(&mut healthy).is_pending());
    stale.cancel();
    drop(active);
    for pending in queued {
        assert_eq!(
            timeout(DEADLINE, pending).await.unwrap().unwrap_err().kind,
            ErrorKind::Cancelled
        );
    }
    timeout(DEADLINE, healthy).await.unwrap().unwrap();
    assert_eq!(integer(&*db.usage_reads, "PRAGMA user_version").await, 8);
    let (signal, entered) = oneshot::channel();
    let mut hot = db.usage_reads.execute(Box::new(long_read(signal)), &cancel);
    assert!(poll!(&mut hot).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    timeout(DEADLINE, db.shutdown.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hot.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        sql(&*db.usage_reads, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(!db.database_ready());
    assert!(!wal.exists());
    assert!(!dir.path().join("wing.db-shm").exists());
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        1
    );
}

#[tokio::test]
async fn main_degradation_and_reader_start_failure_are_visible_separately() {
    let corrupt = tempfile::tempdir().unwrap();
    fs::write(corrupt.path().join("wing.db"), b"bad SQLite file").unwrap();
    let degraded = open(corrupt.path().to_owned(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!degraded.database_ready());
    assert!(
        sql(&*degraded.usage_reads, "SELECT 1")
            .await
            .unwrap_err()
            .detail
            .contains("require the main database")
    );
    for audit in [&degraded.audit_writer, &degraded.audit_witness] {
        let error = sql(audit.as_ref(), "SELECT 1").await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert!(
            error
                .detail
                .contains("requires the main database to be ready")
        );
    }
    degraded.shutdown.shutdown().await.unwrap();

    let (dir, db) = test_db().await;
    let path = dir.path().join("wrong.db");
    let legacy = Connection::open(&path).unwrap();
    legacy
        .execute_batch("PRAGMA user_version = 8; CREATE TABLE ordinary(x)")
        .unwrap();
    drop(legacy);
    let bytes = fs::read(&path).unwrap();
    let cancel = CancellationToken::new();
    let (reader, thread, entered) = worker::start(
        path.clone(),
        Kind::UsageReads,
        cancel.clone(),
        worker::CloseOrder::Independent,
    )
    .unwrap();
    entered.await.unwrap();
    assert!(db.database_ready());
    assert!(
        sql(&*reader, "SELECT 1")
            .await
            .unwrap_err()
            .detail
            .contains("in WAL mode")
    );
    let live = Arc::new(Live(db.database_readiness()));
    let ops = Ops::new(
        Arc::new(Config::default()),
        db.main.clone(),
        reader,
        db.audit_writer.clone(),
        db.audit_witness.clone(),
    )
    .unwrap();
    let audit = ops.audit.clone();
    let audit_stop = CancellationToken::new();
    let audit_task = tokio::spawn({
        let audit = audit.clone();
        let stop = audit_stop.clone();
        async move { audit.run(stop).await }
    });
    timeout(DEADLINE, audit.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    let router = ops::routes(ops, live.clone());
    let (status, failure) = request(&router, "GET", "/api/usage", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{failure}");
    assert_eq!(failure["error"], "service_unavailable");
    assert!(failure["detail"].as_str().unwrap().contains("in WAL mode"));
    assert_eq!(live.database_ready(), Some(true));
    assert_eq!(integer(&*db.main, "SELECT 1").await, 1);

    audit_stop.cancel();
    audit_task.await.unwrap().unwrap();
    audit.shutdown().await.unwrap();
    cancel.cancel();
    thread.join().unwrap().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn actual_s8_memory_rejects_legacy_before_wal_and_enables_wal_after_validation() {
    let (dir, db) = test_db().await;
    let memory_dir = dir.path().join("memory");
    let path = memory_dir.join("memory.db");
    fs::create_dir(&memory_dir).unwrap();
    let external = Connection::open(&path).unwrap();
    external
        .execute_batch(
            "CREATE TABLE legacy(content TEXT); INSERT INTO legacy VALUES ('preserve me')",
        )
        .unwrap();
    drop(external);
    let bytes = fs::read(&path).unwrap();
    let mem = services::open_memory(
        Arc::new(Config::default()),
        db.memory.clone(),
        db.memory_reads.clone(),
    )
    .await
    .unwrap();
    let router = services::memory::routes(mem.port.clone());
    let (status, body) = request(&router, "POST", "/api/memory/list", Some(json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "memory_schema_error");
    mem.shutdown.shutdown().await.unwrap();
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let external = Connection::open(&path).unwrap();
    assert_eq!(
        external
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert_eq!(
        external
            .query_row("SELECT content FROM legacy", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "preserve me"
    );
    drop(external);

    let compatible = dir.path().join("compatible");
    let db = open(compatible.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 0);
    let cold: String = read(&*db.memory, |conn| {
        conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
    })
    .await
    .unwrap();
    assert_eq!(cold, "delete");
    let mem = services::open_memory(
        Arc::new(Config::default()),
        db.memory.clone(),
        db.memory_reads.clone(),
    )
    .await
    .unwrap();
    let router = services::memory::routes(mem.port.clone());
    let (status, note) = request(
        &router,
        "POST",
        "/api/memory",
        Some(json!({"summary":"Verified", "content":"Compatible note"})),
    )
    .await;
    assert!(status.is_success(), "{status} {note}");
    let warm: String = read(&*db.memory, |conn| {
        conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
    })
    .await
    .unwrap();
    assert_eq!(warm, "wal");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
            let metadata = fs::metadata(compatible.join("memory").join(name)).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
    }
    assert_eq!(
        integer(&*db.memory, "SELECT count(*) FROM memory_documents").await,
        1
    );
    mem.shutdown.shutdown().await.unwrap();
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_between_statements_interrupts_a_later_ops_style_query() {
    let (_dir, db) = test_db().await;
    let cancel = CancellationToken::new();
    let (at_gap, gap) = oneshot::channel();
    let (interrupted, observed) = oneshot::channel();
    let progress_token = cancel.clone();
    let mut reading = db.usage_reads.execute(
        Box::new(move |conn| {
            conn.progress_handler(1024, Some(move || progress_token.is_cancelled()))
                .map_err(sqlite_error)?;
            conn.query_row("SELECT 1", [], |_| Ok(()))
                .map_err(sqlite_error)?;
            at_gap.send(()).unwrap();
            let deadline = Instant::now() + DEADLINE;
            while !conn.is_interrupted() {
                assert!(
                    Instant::now() < deadline,
                    "first interrupt did not reach the reader"
                );
                std::thread::yield_now();
            }
            let result = conn.query_row(LONG_SQL, [], |_| Ok(()));
            interrupted
                .send(
                    result
                        .as_ref()
                        .err()
                        .and_then(rusqlite::Error::sqlite_error_code),
                )
                .unwrap();
            result.map_err(sqlite_error)
        }),
        &cancel,
    );
    assert!(poll!(&mut reading).is_pending());
    timeout(DEADLINE, gap).await.unwrap().unwrap();
    timeout(DEADLINE, db.shutdown.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        observed.await.unwrap(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    assert_eq!(reading.await.unwrap_err().kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn parent_cancel_revokes_existing_readiness_before_inflight_write_settles() {
    let dir = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let db = open(dir.path().into(), stop.clone()).await.unwrap();
    let previously_issued = db.database_readiness();
    let (entered, inside) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut writing = db.main.execute(Box::new(move |conn| transaction(conn, |tx| {
        tx.execute_batch("INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','in-flight')")?;
        entered.send(()).unwrap();
        gate.blocking_recv().unwrap();
        Ok(())
    })), &cancel);
    assert!(poll!(&mut writing).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    assert!(previously_issued.is_ready());
    stop.cancel();
    assert!(!previously_issued.is_ready());
    assert!(!db.database_ready());
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    release.send(()).unwrap();
    writing.await.unwrap();
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        1
    );
}

#[tokio::test]
async fn rollback_failure_quarantines_writer_until_hot_reader_closes() {
    let (dir, db) = test_db().await;
    sql(
        &*db.main,
        "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','committed')",
    )
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let (reader_entered, snapshot) = oneshot::channel();
    let (release_reader, reader_gate) = oneshot::channel();
    let mut reader = db.usage_reads.execute(
        Box::new(move |conn| {
            conn.execute_batch("BEGIN").map_err(sqlite_error)?;
            assert_eq!(audit_count(conn), 1);
            reader_entered.send(()).unwrap();
            reader_gate.blocking_recv().unwrap();
            Ok(())
        }),
        &cancel,
    );
    assert!(poll!(&mut reader).is_pending());
    timeout(DEADLINE, snapshot).await.unwrap().unwrap();
    let (writer_entered, pending) = oneshot::channel();
    let (release_writer, writer_gate) = oneshot::channel();
    let mut writer = db.main.execute(Box::new(move |conn| {
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(2,'2025-01-01','uncommitted')").map_err(sqlite_error)?;
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction { operation: TransactionOperation::Rollback } => Authorization::Deny,
            _ => Authorization::Allow,
        })).map_err(sqlite_error)?;
        writer_entered.send(()).unwrap();
        writer_gate.blocking_recv().unwrap();
        Ok(())
    }), &cancel);
    assert!(poll!(&mut writer).is_pending());
    timeout(DEADLINE, pending).await.unwrap().unwrap();
    let mut shutdown = db.shutdown.shutdown();
    assert!(poll!(&mut shutdown).is_pending());
    release_writer.send(()).unwrap();
    assert_eq!(
        timeout(DEADLINE, writer).await.unwrap().unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert!(poll!(&mut shutdown).is_pending());
    release_reader.send(()).unwrap();
    assert_eq!(reader.await.unwrap_err().kind, ErrorKind::Cancelled);
    timeout(DEADLINE, shutdown).await.unwrap().unwrap();
    for name in ["wing.db-wal", "wing.db-shm"] {
        assert!(!dir.path().join(name).exists(), "{name} was left behind");
    }
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        1
    );
}

#[tokio::test]
async fn memory_cold_open_keeps_sqlite_busy_source_and_can_retry() {
    let (dir, db) = test_db().await;
    let memory = dir.path().join("memory");
    fs::create_dir(&memory).unwrap();
    let lock = Connection::open(memory.join("memory.db")).unwrap();
    lock.execute_batch("CREATE TABLE existing(x); BEGIN EXCLUSIVE")
        .unwrap();
    let error = timeout(DEADLINE, sql(&*db.memory, "SELECT 1"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::TimedOut);
    let cause = error.source.unwrap();
    assert!(super::super::is_busy(
        cause.downcast_ref::<rusqlite::Error>().unwrap()
    ));
    assert!(db.database_ready());
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        integer(&*db.memory, "SELECT count(*) FROM existing").await,
        0
    );
    db.shutdown.shutdown().await.unwrap();
}

#[path = "contention.rs"]
mod contention;
