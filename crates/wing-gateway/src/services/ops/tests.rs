use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::{sync::Semaphore, task::JoinHandle};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

use crate::boundary::{
    BackgroundService, Document, ResultStream, Shutdown,
    config::{AgentTemplate, ConfigSnapshot, ModelBinding, ProviderConfig},
    event::Event,
    message::MessageSender,
    provider::Usage,
    storage::{
        HistoryLog, HistoryReader, HistorySource, SessionFiles, SessionStore, SqliteJob,
        StorageArea, StoredSession, StoredSummary,
    },
};

use super::*;

const BASE_DB: &str = include_str!("fixtures/base-db.sql");
const BASE_WIRE: &str = include_str!("fixtures/base-wire.json");

pub(in crate::services) struct FileDb {
    directory: Arc<tempfile::TempDir>,
    before_write: Option<Arc<Gate>>,
    read_only: bool,
    fail_after_job: AtomicBool,
    veto_commit: AtomicBool,
}

struct Gate {
    started: Semaphore,
    proceed: Semaphore,
}

impl FileDb {
    pub(super) fn empty() -> Arc<Self> {
        let db = Self::fixture();
        db.open().execute_batch("DELETE FROM audit_llm_call; DELETE FROM audit_tool_call;
            DELETE FROM audit_user_message; DELETE FROM audit_compaction; DELETE FROM session_catalog;
            DELETE FROM usage_rollup; DELETE FROM usage_rollup_meta;").unwrap();
        db
    }

    pub(in crate::services) fn fixture() -> Arc<Self> {
        let db = Self::new(None);
        db.open().execute_batch(BASE_DB).unwrap();
        db
    }

    fn new(before_write: Option<Arc<Gate>>) -> Arc<Self> {
        Arc::new(Self {
            directory: Arc::new(tempfile::tempdir().unwrap()),
            before_write,
            read_only: false,
            fail_after_job: AtomicBool::new(false),
            veto_commit: false.into(),
        })
    }

    fn read_lane(&self, gate: Option<Arc<Gate>>) -> Arc<Self> {
        self.lane(true, gate)
    }

    fn write_lane(&self) -> Arc<Self> {
        self.lane(false, None)
    }

    fn lane(&self, read_only: bool, gate: Option<Arc<Gate>>) -> Arc<Self> {
        Arc::new(Self {
            directory: self.directory.clone(),
            before_write: gate,
            read_only,
            fail_after_job: false.into(),
            veto_commit: false.into(),
        })
    }

    pub(in crate::services) fn path(&self) -> PathBuf {
        self.directory.path().join("wing.db")
    }
    fn open(&self) -> Connection {
        Connection::open(self.path()).unwrap()
    }
    fn count(&self, table: &str) -> i64 {
        self.open()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

#[async_trait]
impl Database for FileDb {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        cancelled(cancel)?;
        if let Some(gate) = &self.before_write {
            gate.started.add_permits(1);
            gate.proceed.acquire().await.unwrap().forget();
        }
        let path = self.path();
        let fail = self.fail_after_job.swap(false, Ordering::SeqCst);
        let read_only = self.read_only;
        let veto_commit = self.veto_commit.swap(false, Ordering::SeqCst);
        tokio::task::spawn_blocking(move || {
            let mut conn = if read_only {
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            } else {
                Connection::open(path)
            }
            .map_err(sql)?;
            if veto_commit {
                conn.commit_hook(Some(|| true)).map_err(sql)?;
            }
            job(&mut conn)?;
            if fail {
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "injected loss of commit acknowledgement",
                ));
            }
            Ok(())
        })
        .await
        .unwrap()
    }
}

struct Config(Arc<ConfigValues>);
struct ConfigValues(Document);

impl ConfigSource for Config {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.0.clone())
    }
}

impl ConfigSnapshot for ConfigValues {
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
        None
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

pub(in crate::services) fn config_from(values: Document) -> Arc<dyn ConfigSource> {
    Arc::new(Config(Arc::new(ConfigValues(values))))
}

pub(in crate::services) fn config(enabled: bool) -> Arc<dyn ConfigSource> {
    config_from(json!({
        "providers": [{"name":"provider-one", "models":[
            {"name":"model-one", "display_name":"Model One"}, {"name":"model-two", "display_name":"Model Two"}
        ]}], "gateway": {"metrics": {"enabled":enabled}}
    }).as_object().unwrap().clone())
}

pub(super) fn new_ops(db: Arc<FileDb>) -> Arc<Ops> {
    Ops::new(
        config(true),
        db.write_lane(),
        db.read_lane(None),
        db.clone(),
        db.read_lane(None),
    )
    .unwrap()
}

pub(in crate::services) struct Live {
    ready: bool,
    setup: bool,
    core: Option<PathBuf>,
}

impl MetricsSource for Live {
    fn snapshot(&self) -> RuntimeMetrics {
        RuntimeMetrics {
            setup_mode: self.setup,
            core_path: self.core.clone(),
            ws_clients: Some(2),
            live_sessions: Some([1, 2, 3]),
            open_asks: Some(3),
            provider_inflight: vec![("provider-one".into(), 2)],
            ..Default::default()
        }
    }
    fn in_setup_mode(&self) -> bool {
        self.setup
    }
    fn database_ready(&self) -> Option<bool> {
        Some(self.ready)
    }
}

pub(in crate::services) fn live() -> Arc<Live> {
    Arc::new(Live {
        ready: true,
        setup: false,
        core: None,
    })
}

async fn start(audit: &Arc<Audit>) -> (CancellationToken, JoinHandle<Result<()>>) {
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let audit = audit.clone();
        async move { audit.run(stop).await }
    });
    audit.wait_ready(&stop).await.unwrap();
    (stop, worker)
}

fn at() -> chrono::NaiveDateTime {
    "2026-02-02T11:22:33.123456".parse().unwrap()
}

pub(in crate::services) fn message(sid: &str, ask: Option<&str>) -> AuditFact {
    AuditFact::UserMessage {
        at: at(),
        session_id: sid.into(),
        origin_session_id: Some("root".into()),
        sender: Some(MessageSender::User),
        tool_call_id: ask.map(str::to_owned),
    }
}

pub(in crate::services) fn fixture() -> Value {
    serde_json::from_str(BASE_WIRE).unwrap()
}

async fn get(router: &axum::Router, uri: &str) -> Response {
    router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn body(response: Response) -> bytes::Bytes {
    response.into_body().collect().await.unwrap().to_bytes()
}

pub(in crate::services) fn uri(params: &Value) -> String {
    let mut pairs = url::form_urlencoded::Serializer::new(String::from("/api/usage?"));
    for (key, value) in params.as_object().unwrap() {
        let value = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        pairs.append_pair(key, &value);
    }
    pairs.finish()
}

#[tokio::test]
async fn routes_match_base_python_wire_using_both_usage_sources() {
    let db = FileDb::fixture();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    let base = fixture();
    let cases = base["usage"].as_object().unwrap();
    for (name, case) in cases {
        let url = uri(&case["params"]);
        let response = get(&router, &url).await;
        let status = response.status();
        let bytes = body(response).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{name} {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            case["wire"],
            "{name}"
        );
    }
    let conn = db.open();
    conn.execute("DELETE FROM usage_rollup_meta", []).unwrap();
    for (name, case) in cases {
        let request = usage::Query::parse(Some(uri(&case["params"])["/api/usage?".len()..].into()))
            .unwrap()
            .validate()
            .unwrap();
        let mut conn = db.open();
        let config = ops.config.snapshot().unwrap();
        let actual = usage::report(&mut conn, request, config.effective()).unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            case["wire"],
            "raw {name}"
        );
    }
    let response = get(&router, "/api/usage?since=all&group_by=day").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!rollup::built(&db.open()).unwrap());
    let (_, rebuilt) = tokio::join!(ops.rollup.requested.notified(), async {
        ops.rollup.advance(16, &cancel).await
    });
    assert!(rebuilt.unwrap());
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn usage_query_errors_and_confirmed_degraded_database() {
    let db = FileDb::empty();
    let ops = new_ops(db);
    let (_, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    let whole = get(&router, "/api/usage?since=all&limit=20.00").await;
    assert_eq!(whole.status(), StatusCode::OK);
    let errors = get(&router, "/api/usage?limit=0&tree=maybe").await;
    assert_eq!(errors.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = serde_json::from_slice(&body(errors).await).unwrap();
    assert_eq!(
        error["detail"],
        "Input should be a valid boolean, unable to interpret input; Input should be greater than or equal to 1"
    );

    for (query, status, detail) in [
        ("group_by=wrong", 400, "unknown group_by"),
        ("tree=yes", 400, "tree requires session_id"),
        ("until=wrong", 400, "invalid until"),
        ("since=2025-12-31&until=2025-12-30", 400, "is after until"),
        ("session_id=..%2Foutside", 400, "invalid session id"),
        ("session_id=missing", 404, "session not found"),
        ("limit=0", 422, "greater than or equal to 1"),
        ("limit=201", 422, "less than or equal to 200"),
        ("limit=two", 422, "valid integer"),
        ("tree=maybe", 422, "valid boolean"),
    ] {
        let response = get(&router, &format!("/api/usage?{query}")).await;
        assert_eq!(response.status().as_u16(), status, "{query}");
        let actual: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert!(
            actual["detail"].as_str().unwrap().contains(detail),
            "{actual}"
        );
    }
    let router = routes(
        ops.clone(),
        Arc::new(Live {
            ready: false,
            setup: false,
            core: None,
        }),
    );
    for group in ["day", "session", "origin", "tool"] {
        let response = get(
            &router,
            &format!("/api/usage?since=all&session_id=unseen&group_by={group}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let actual: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(actual["totals"]["llm_calls"], 0);
    }
    assert!(
        !ops.metrics
            .render(live().as_ref())
            .contains("wing_errors_total{component=\"db\",kind=\"degraded\"}")
    );
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn audit_batches_include_only_real_tool_and_message_contributions_and_drain() {
    let db = FileDb::fixture();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let cancel = CancellationToken::new();
    let call = AuditFact::Llm {
        at: at(),
        session_id: Some("root".into()),
        request_id: Some("rust-1".into()),
        model: "model-one".into(),
        provider: Some("provider-one".into()),
        prompt_tokens: 7,
        completion_tokens: 3,
        cached_tokens: 2,
        first_chunk_rt_ms: 2.5,
        tokens_per_sec: 1.2,
        duration_ms: 5,
        stop_reason: Some("stop".into()),
    };
    let facts = [
        call,
        AuditFact::Tool {
            at: at(),
            session_id: Some("root".into()),
            request_id: None,
            name: "Read".into(),
            call_id: Some("actual-tool".into()),
            success: true,
            duration_ms: 1,
        },
        AuditFact::Compaction {
            at: at(),
            session_id: "root".into(),
            model: None,
            original_tokens: 300u64.into(),
            compressed_tokens: 50u64.into(),
        },
        message("root", Some("ask-rust")),
        message("root", None),
    ];
    let receipts: Vec<_> = facts
        .into_iter()
        .map(|fact| ops.audit.submit(fact, &cancel).unwrap())
        .collect();
    stop.cancel();
    for receipt in receipts {
        receipt.committed().await.unwrap();
    }
    worker.await.unwrap().unwrap();
    ops.audit.shutdown().await.unwrap();
    assert_eq!(db.count("audit_llm_call"), 5);
    assert_eq!(db.count("audit_tool_call"), 3);
    assert_eq!(db.count("audit_compaction"), 1);
    assert_eq!(db.count("audit_user_message"), 6);
    let conn = db.open();
    let get = |column: &str| {
        conn.query_row(
            &format!("SELECT SUM({column}) FROM usage_rollup"),
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(get("llm_calls"), 5);
    assert_eq!(get("tool_calls"), 3);
    assert_eq!(get("user_messages"), 4);
    assert_eq!(get("human_messages"), 2);
    let seen: (String, String, Option<String>) = conn
        .query_row(
            "SELECT ts, sender_kind, origin_session_id
        FROM audit_user_message WHERE tool_call_id='ask-rust'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        seen,
        (
            "2026-02-02T11:22:33.123456".into(),
            "user".into(),
            Some("root".into())
        )
    );
}

#[tokio::test]
async fn complete_audit_fact_and_metric_label_cross_previous_byte_caps() {
    let db = FileDb::fixture();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let name = "雪".repeat(6_000);
    let receipt = ops
        .audit
        .submit(
            AuditFact::Tool {
                at: at(),
                session_id: Some("root".into()),
                request_id: None,
                name: name.clone(),
                call_id: Some("long-tool".into()),
                success: true,
                duration_ms: 1,
            },
            &cancel,
        )
        .unwrap();
    receipt.committed().await.unwrap();
    let stored: String = db
        .open()
        .query_row(
            "SELECT tool_name FROM audit_tool_call WHERE tool_call_id = 'long-tool'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, name);
    ops.metrics.event_published(&name);
    let scrape = ops.metrics.render(live().as_ref());
    assert!(scrape.contains(&format!(
        "wing_event_bus_events_total{{type=\"{name}\"}} 1\n"
    )));
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn capacity_includes_in_flight_and_shutdown_waits_for_all_batches() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let cancel = CancellationToken::new();
    let mut receipts = Vec::new();
    for _ in 0..128 {
        receipts.push(ops.audit.submit(message("root", None), &cancel).unwrap());
    }
    gate.started.acquire().await.unwrap().forget();
    for _ in 128..4096 {
        receipts.push(ops.audit.submit(message("root", None), &cancel).unwrap());
    }
    assert!(
        matches!(ops.audit.submit(message("root", None), &cancel), Err(e) if e.kind == ErrorKind::Overloaded)
    );
    cancel.cancel();
    assert!(
        matches!(ops.audit.submit(message("root", None), &cancel), Err(e) if e.kind == ErrorKind::Cancelled)
    );
    let mut shutdown = Box::pin(ops.audit.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert!(
        matches!(ops.audit.submit(message("root", None), &stop), Err(e) if e.kind == ErrorKind::Unavailable)
    );
    gate.proceed.add_permits(32);
    shutdown.await.unwrap();
    for receipt in receipts {
        receipt.committed().await.unwrap();
    }
    worker.await.unwrap().unwrap();
    assert_eq!(db.count("audit_user_message"), 4100);
}

#[tokio::test]
async fn queued_audit_and_healthy_split_rows_survive_the_flush_timeout() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    db.open()
        .execute_batch(
            "CREATE TRIGGER reject_one BEFORE INSERT ON audit_user_message
         WHEN NEW.session_id = 'bad' BEGIN SELECT RAISE(ABORT, 'audit row failure'); END;",
        )
        .unwrap();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let first = ops.audit.submit(message("first", None), &stop).unwrap();
    let bad = ops.audit.submit(message("bad", None), &stop).unwrap();
    let last = ops.audit.submit(message("last", None), &stop).unwrap();
    let mut flush = std::pin::pin!(ops.audit.flush(&stop));
    assert!(futures_util::poll!(&mut flush).is_pending());
    gate.started.acquire().await.unwrap().forget();
    assert_eq!(flush.await.unwrap_err().kind, ErrorKind::Unavailable);
    assert_eq!(db.count("audit_user_message"), 4);

    let mut shutdown = std::pin::pin!(ops.audit.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    gate.proceed.add_permits(5);
    first.committed().await.unwrap();
    assert_eq!(
        bad.committed().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    last.committed().await.unwrap();
    assert!(shutdown.await.is_err());
    worker.await.unwrap().unwrap();

    let conn = db.open();
    let rows = conn
        .prepare("SELECT session_id FROM audit_user_message WHERE id > 4 ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, ["first", "last"]);
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains("wing_errors_total{component=\"db\",kind=\"audit_unavailable\"} 1")
    );
}

#[tokio::test]
async fn audit_reports_each_saturation_and_recovers_at_half_capacity() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    let ops = new_ops(db.clone());
    let output = LogBuffer::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    async {
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let audit = ops.audit.clone();
            let stop = stop.clone();
            async move { audit.run(stop).await }.with_current_subscriber()
        });
        ops.audit.wait_ready(&stop).await.unwrap();
        let log = || String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        for (cycle, dropped) in [(1, 2), (2, 3)] {
            let mut receipts = Vec::new();
            for i in 0..4096 {
                let id = format!("cycle-{cycle}-row-{i}");
                receipts.push(ops.audit.submit(message(&id, None), &stop).unwrap());
                if i == 127 {
                    gate.started.acquire().await.unwrap().forget();
                }
            }
            for _ in 0..dropped {
                assert!(matches!(ops.audit.submit(message("rejected", None), &stop), Err(e) if e.kind == ErrorKind::Overloaded));
            }
            assert_eq!(log().matches("audit queue unavailable, dropping rows").count(), cycle);
            gate.proceed.add_permits(15);
            for receipt in receipts.drain(..15 * 128) {
                receipt.committed().await.unwrap();
            }
            assert_eq!(log().matches("audit queue recovered").count(), cycle - 1);
            gate.proceed.add_permits(1);
            for receipt in receipts.drain(..128) {
                receipt.committed().await.unwrap();
            }
            let log = log();
            assert_eq!(log.matches("audit queue recovered").count(), cycle);
            assert!(log.contains(&format!("audit queue recovered dropped={dropped}")), "{log}");

            gate.proceed.add_permits(16);
            for receipt in receipts {
                receipt.committed().await.unwrap();
            }
            gate.started.acquire_many(31).await.unwrap().forget();
        }
        ops.audit.shutdown().await.unwrap();
        worker.await.unwrap().unwrap();
    }.with_subscriber(subscriber).await;
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains("wing_errors_total{component=\"db\",kind=\"audit_dropped\"} 5")
    );
    let conn = db.open();
    let rows = conn
        .prepare("SELECT session_id FROM audit_user_message WHERE id > 4 ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        (1..=2)
            .flat_map(|cycle| (0..4096).map(move |i| format!("cycle-{cycle}-row-{i}")))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn audit_rollback_and_lost_acknowledgement_are_visible() {
    let db = FileDb::fixture();
    db.open()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON audit_user_message
        WHEN NEW.session_id = 'bad' BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END;",
        )
        .unwrap();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let one = ops.audit.submit(message("root", None), &cancel).unwrap();
    let two = ops.audit.submit(message("bad", None), &cancel).unwrap();
    assert_eq!(
        ops.audit.flush(&cancel).await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    one.committed().await.unwrap();
    assert_eq!(
        two.committed().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(db.count("audit_user_message"), 5);
    db.fail_after_job.store(true, Ordering::SeqCst);
    let recovered = ops.audit.submit(message("root", None), &cancel).unwrap();
    recovered.committed().await.unwrap();
    assert_eq!(db.count("audit_user_message"), 6);
    assert!(ops.audit.shutdown().await.is_err());
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn projection_failure_preserves_audit_then_small_pages_rebuild_across_new_writes() {
    let db = FileDb::fixture();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    db.open()
        .execute_batch(
            "CREATE TRIGGER refuse_rollup BEFORE INSERT ON usage_rollup
        BEGIN SELECT RAISE(ROLLBACK, 'injected rollup failure'); END;",
        )
        .unwrap();
    let receipt = ops.audit.submit(message("root", None), &cancel).unwrap();
    receipt.committed().await.unwrap();
    assert_eq!(db.count("audit_user_message"), 5);
    assert!(!rollup::built(&db.open()).unwrap());
    db.open()
        .execute_batch("DROP TRIGGER refuse_rollup")
        .unwrap();
    for _ in 0..3 {
        assert!(!ops.rollup.advance(1, &cancel).await.unwrap());
    }
    let another = ops.audit.submit(message("root", None), &cancel).unwrap();
    another.committed().await.unwrap();
    assert!(ops.rollup.advance(8, &cancel).await.unwrap());
    let conn = db.open();
    let messages: i64 = conn
        .query_row("SELECT SUM(user_messages) FROM usage_rollup", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(messages, 5);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn catalog_is_idempotent_and_reopens_actual_base_sample() {
    let db = FileDb::new(None);
    let sample = std::env::var_os("OPS_REAL_DB").map(PathBuf::from);
    let sid = if let Some(path) = sample {
        std::fs::copy(&path, db.path()).unwrap();
        println!("Opening BASE Probe SQLite copy from {}", path.display());
        "s2-store-roundtrip"
    } else {
        db.open().execute_batch(BASE_DB).unwrap();
        "root"
    };
    let before = db.count("audit_llm_call");
    assert!(before > 0);
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let old: String = db
        .open()
        .query_row(
            "SELECT created_ts FROM session_catalog WHERE session_id=?",
            [sid],
            |row| row.get(0),
        )
        .unwrap();
    let candidate = |id: &str| CatalogEntry {
        session_id: id.into(),
        created_at: at(),
        parent_session_id: Some(sid.into()),
        forked_from: None,
        workspace: Some("/fixture/reopen".into()),
        template_name: None,
        model_id: None,
    };
    assert!(!ops.catalog.record(candidate(sid), &cancel).await.unwrap());
    assert!(
        ops.catalog
            .record(candidate("rust-created"), &cancel)
            .await
            .unwrap()
    );
    assert!(
        !ops.catalog
            .record(candidate("rust-created"), &cancel)
            .await
            .unwrap()
    );
    ops.audit
        .submit(message("rust-created", None), &cancel)
        .unwrap()
        .committed()
        .await
        .unwrap();
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    let conn = db.open();
    let created: String = conn
        .query_row(
            "SELECT created_ts FROM session_catalog WHERE session_id=?",
            [sid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(created, old);
    let fresh: String = conn
        .query_row(
            "SELECT parent_session_id FROM session_catalog WHERE session_id='rust-created'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fresh, sid);
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        8
    );
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn metrics_bounds_labels_and_preserves_large_token_integers() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    let metrics = &ops.metrics;
    let provider = "provider-one";
    let mut usage = Usage {
        prompt_tokens: 1 << 53,
        completion_tokens: 7,
        first_chunk_rt_ms: 120.,
        ..Default::default()
    };
    for count in [1 << 53, 1, 1, 1] {
        usage.prompt_tokens = count;
        metrics.llm_usage(provider, "model-one", &usage, Duration::from_secs(1));
    }
    metrics.llm_usage(
        provider,
        "raw-model-from-metadata",
        &usage,
        Duration::from_secs(1),
    );
    metrics.llm_usage(
        "unknown-provider",
        "private-model",
        &usage,
        Duration::from_secs(1),
    );
    metrics.event_published("turn_result");
    metrics.event_published("escaped\"\n\\name");
    for n in 0..600 {
        metrics.event_published(&format!("synthetic-{n}"));
    }
    metrics.event_published("turn_result");
    metrics.turn_completed("success", Some(Duration::from_secs(1)), 1);
    metrics.tool_finished("Bash", true, Some(Duration::ZERO));
    metrics.tool_finished("external-tool", false, None);
    metrics.http_completed("GET", Some("/api/health"), 200, Duration::from_millis(6));
    metrics.http_completed("GET", Some("/metrics"), 200, Duration::from_millis(6));
    metrics.http_completed("GET", Some("/api/usage"), 200, Duration::from_millis(6));
    metrics.error(ErrorSignal::InvalidWsFrame);
    let router = routes(
        ops,
        Arc::new(Live {
            ready: true,
            setup: false,
            core: Some(db.directory.path().into()),
        }),
    );
    let response = get(&router, "/metrics").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let scrape = String::from_utf8(body(response).await.into()).unwrap();
    for expected in [
        "# TYPE wing_llm_calls_total counter",
        "# TYPE wing_event_loop_stall_dumps_total counter",
        "wing_llm_tokens_total{provider=\"provider-one\",model=\"model-one\",kind=\"prompt\"} 9007199254740995",
        "wing_llm_calls_total{provider=\"provider-one\",model=\"other\"} 1",
        "wing_llm_calls_total{provider=\"other\",model=\"other\"} 1",
        "wing_llm_first_chunk_seconds_bucket{provider=\"provider-one\",model=\"model-one\",le=\"0.2\"} 4",
        "wing_tool_calls_total{tool=\"Bash\",outcome=\"ok\"} 1",
        "wing_tool_calls_total{tool=\"other\",outcome=\"not_executed\"} 1",
        "wing_event_bus_events_total{type=\"turn_result\"} 2",
        "wing_metrics_series_dropped_total{family=\"wing_event_bus_events_total\"} 90",
        "wing_event_bus_events_total{type=\"escaped\\\"\\n\\\\name\"} 1",
        "wing_turns_total{subtype=\"success\"} 1",
        "wing_errors_total{component=\"ws\",kind=\"invalid_frame\"} 1",
        "wing_sessions_live{status=\"waiting\"} 3",
        "wing_http_request_duration_seconds_count{route=\"/api/usage\"} 1",
        "wing_build_info{version=",
        "wing_db_size_bytes ",
        "wing_db_ready 1",
    ] {
        assert!(scrape.contains(expected), "missing {expected}");
    }
    assert_eq!(
        scrape
            .lines()
            .filter(|line| line.starts_with("wing_event_bus_events_total{"))
            .count(),
        512
    );
    assert!(!scrape.contains("raw-model-from-metadata"));
    assert!(!scrape.contains("route=\"/metrics\""));
    assert!(!scrape.contains("wing_http_request_duration_seconds_count{route=\"/api/health\"}"));
}

#[tokio::test]
async fn metrics_toggle_setup_and_nonfile_db_path() {
    let db = FileDb::new(None);
    std::fs::create_dir(db.path()).unwrap();
    let ops = Ops::new(
        config(false),
        db.clone(),
        db.read_lane(None),
        db.write_lane(),
        db.read_lane(None),
    )
    .unwrap();
    let router = routes(ops.clone(), live());
    assert_eq!(
        get(&router, "/metrics").await.status(),
        StatusCode::NOT_FOUND
    );
    let router = routes(
        ops,
        Arc::new(Live {
            ready: false,
            setup: true,
            core: Some(db.directory.path().into()),
        }),
    );
    let response = get(&router, "/metrics").await;
    assert_eq!(response.status(), StatusCode::OK);
    let scrape = String::from_utf8(body(response).await.into()).unwrap();
    assert!(scrape.contains("wing_db_ready 0\n"));
    assert!(scrape.contains("wing_gateway_setup_mode 1\n"));
    assert!(
        !scrape
            .lines()
            .any(|line| line.starts_with("wing_db_size_bytes ")
                || line.starts_with("wing_sessions_live{"))
    );
    assert_eq!(
        get(&router, "/api/usage").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_correlates_concurrent_turns_and_session_only_tasks() {
    use tracing::Instrument;
    let output = LogBuffer::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::registry().with(CorrelationLayer).with(
        tracing_subscriber::fmt::layer()
            .event_format(CorrelationFormat)
            .with_ansi(false)
            .with_writer(move || writer.clone()),
    );
    let (headers_1, headers_2, turn_line, compact, release, outside) = async {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let turn = |sid, request| {
            let barrier = barrier.clone();
            let span = session_span(sid, Some(request));
            tokio::spawn(
                async move {
                    barrier.wait().await;
                    let line = line!() + 1;
                    ops_log!(openai_stream_headers);
                    line
                }
                .instrument(span)
                .with_current_subscriber(),
            )
        };
        let one = turn("one", "request-1");
        let two = turn("two", "request-2");
        let headers_1 = one.await.unwrap();
        let headers_2 = two.await.unwrap();
        let turn_line = session_span("one", Some("request-1")).in_scope(|| {
            let line = line!() + 1;
            tracing::info!("run with message, turn 1");
            line
        });
        let (compact, release) = async {
            let compact = async {
                tokio::task::yield_now().await;
                let line = line!() + 1;
                ops_log!(openai_sync_completed);
                line
            }
            .instrument(session_span("one", None))
            .await;
            let release = {
                let span = session_span("one", None);
                let dispatch = tracing::dispatcher::get_default(Clone::clone);
                tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        span.in_scope(|| {
                            let line = line!() + 1;
                            ops_log!(session_evicted, "one", "released");
                            line
                        })
                    })
                })
                .await
                .unwrap()
            };
            (compact, release)
        }
        .instrument(session_span("one", Some("must-not-leak")))
        .await;
        let outside = line!() + 1;
        tracing::info!("outside any session");
        (headers_1, headers_2, turn_line, compact, release, outside)
    }
    .with_subscriber(subscriber)
    .await;
    let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    for (correlation, line, message) in [
        (
            "[one request-1] - ",
            headers_1,
            "[DONE] openai_compat response header received",
        ),
        (
            "[two request-2] - ",
            headers_2,
            "[DONE] openai_compat response header received",
        ),
        ("[one request-1] - ", turn_line, "run with message, turn 1"),
        ("[one] - ", compact, "[DONE] openai_compat sync call"),
        ("[one] - ", release, "Session evicted: one (released)"),
        ("", outside, "outside any session"),
    ] {
        let suffix =
            format!(" - INFO - {correlation}wing/services/ops/tests.rs:{line} - {message}");
        assert!(
            text.lines().any(|line| line.ends_with(&suffix)),
            "expected {suffix} in {text}"
        );
    }
    assert_eq!(text.lines().count(), 6);
    assert!(!text.contains(''));
}

pub(in crate::services) struct Store {
    pub(in crate::services) directory: tempfile::TempDir,
    pub(in crate::services) refuse: AtomicBool,
}

#[async_trait]
impl SessionStore for Store {
    async fn resolve(&self, _: &str, _: &CancellationToken) -> Result<Option<StoredSession>> {
        unreachable!()
    }
    async fn claim(&self, _: &str, _: &CancellationToken) -> Result<StoredSession> {
        unreachable!()
    }
    async fn metadata(&self, _: &StoredSession, _: &CancellationToken) -> Result<Option<Document>> {
        unreachable!()
    }
    async fn save_metadata(
        &self,
        _: &StoredSession,
        data: Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        cancelled(cancel)?;
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "injected metadata failure",
            ));
        }
        let path = self.directory.path().join("metadata.json");
        std::fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
        Ok(())
    }
    async fn summaries(
        &self,
        area: StorageArea,
        _: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let entries = match area {
            StorageArea::Live => vec![
                (
                    "root",
                    json!({"creation":{"created_at":"2026-01-01T00:00:00"}}),
                ),
                (
                    "copied",
                    json!({"creation":{"created_at":"2026-02-02T11:22:33.123456","workspace":"/original","template_name":"initial"},
                    "workspace":"/new", "parent_session_id":"root"}),
                ),
                (
                    "20260104-020304-prefix",
                    json!({"last_interaction":"2026-03-01T00:00:00"}),
                ),
                ("legacy", json!({"last_interaction":"2026-02-03T00:00:00"})),
                ("no-facts", json!({})),
                (
                    "unconfirmed-fork",
                    json!({"forked_from":"root","creation":{"created_at":"2026-01-02T00:00:00"}}),
                ),
            ],
            StorageArea::Archived => vec![(
                "archived",
                json!({"last_interaction":"2025-12-31T00:00:00"}),
            )],
        };
        let offset = if area == StorageArea::Live {
            offset_fixture()
                .as_object()
                .unwrap()
                .iter()
                .map(|(sid, case)| (sid.clone(), case["metadata"].clone()))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        Ok(Box::pin(futures_util::stream::iter(
            entries
                .into_iter()
                .map(|(sid, metadata)| (sid.into(), metadata))
                .chain(offset)
                .map(move |(id, metadata)| {
                    Ok(StoredSummary {
                        session: StoredSession {
                            id,
                            area,
                            generation: 1,
                        },
                        metadata: metadata.as_object().unwrap().clone(),
                        first_user_message: None,
                    })
                }),
        )))
    }
    async fn open_log(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>> {
        cancelled(cancel)?;
        Ok(Arc::new(FixtureLog(
            offset_fixture()[&session.id]["record"].as_object().cloned(),
        )))
    }
    async fn files(
        &self,
        _: &StoredSession,
        _: &CancellationToken,
    ) -> Result<Arc<dyn SessionFiles>> {
        unreachable!()
    }
    async fn archive(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }
    async fn restore(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }
    async fn compress_archived(
        &self,
        _: crate::boundary::storage::ArchiveBudget,
        _: &CancellationToken,
    ) -> Result<usize> {
        unreachable!()
    }
}

fn offset_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/base-offset-times.json")).unwrap()
}

struct FixtureLog(Option<Document>);

#[async_trait]
impl HistoryLog for FixtureLog {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        cancelled(&cancel)?;
        Ok(Box::pin(futures_util::stream::iter(
            self.0.clone().into_iter().map(|row| Ok(row.into())),
        )))
    }
    async fn append_records(
        &self,
        _: Vec<crate::boundary::storage::HistoryRecord>,
        _: &CancellationToken,
    ) -> Result<()> {
        unreachable!()
    }
    async fn read_aux(
        &self,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        unreachable!()
    }
    async fn write_aux_owned(
        &self,
        _: &str,
        _: crate::boundary::json::OwnedDocument,
        _: &CancellationToken,
    ) -> Result<()> {
        unreachable!()
    }
    async fn delete_aux(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }
    async fn seal(&self) -> Result<()> {
        unreachable!()
    }
}

pub(in crate::services) struct History;

#[async_trait]
impl HistorySource for History {
    async fn directory_version(
        &self,
        _: StorageArea,
        _: &CancellationToken,
    ) -> Result<Option<String>> {
        unreachable!()
    }
    async fn sessions(&self, _: StorageArea, _: CancellationToken) -> Result<ResultStream<String>> {
        unreachable!()
    }
    async fn open_reader(
        &self,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>> {
        Ok(None)
    }
}

#[tokio::test]
async fn catalog_backfill_keeps_base_rows_and_creation_sources() {
    let db = FileDb::fixture();
    let ops = new_ops(db.clone());
    let stores: Vec<Arc<dyn SessionStore>> = vec![Arc::new(Store {
        directory: tempfile::tempdir().unwrap(),
        refuse: false.into(),
    })];
    let cancel = CancellationToken::new();
    for _ in 0..2 {
        let error = ops.catalog.backfill(&stores, &cancel).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert!(
            error
                .detail
                .contains("requires confirmed storage enumeration")
        );
        assert_eq!(db.count("session_catalog"), 10);
    }
    let conn = db.open();
    for (sid, source, at) in [
        ("root", "create", "2026-02-01T04:05:06.654321"),
        ("archived", "meta", "2025-12-31T00:00:00"),
        ("legacy", "meta", "2026-02-03T00:00:00"),
        ("20260104-020304-prefix", "id", "2026-01-04T02:03:04"),
        ("copied", "create", "2026-02-02T11:22:33.123456"),
    ] {
        let actual: (String, String) = conn
            .query_row(
                "SELECT created_source, created_ts FROM session_catalog WHERE session_id = ?",
                [sid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(actual, (source.into(), at.into()));
    }
    for (sid, case) in offset_fixture().as_object().unwrap() {
        let actual: (String, i64, String) = conn.query_row("SELECT created_source, created_at_ms, created_ts FROM session_catalog WHERE session_id=?",
            [sid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(
            json!({"source":actual.0,"stamp":[actual.1,actual.2]}),
            json!({"source":case["source"],"stamp":case["stamp"]})
        );
    }
    let workspace: String = conn
        .query_row(
            "SELECT workspace FROM session_catalog WHERE session_id='copied'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(workspace, "/original");
    cancel.cancel();
    assert_eq!(
        ops.catalog
            .backfill(&stores, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn per_session_usage_loads_base_metadata_and_retains_failed_flush() {
    let before = fixture()["session_usage"].clone();
    let loaded = serde_json::from_value::<SessionUsage>(before.clone()).unwrap();
    assert_eq!(serde_json::to_value(&loaded).unwrap(), before);
    assert_eq!(
        serde_json::from_value::<SessionUsage>(json!({"llm_calls": 1}))
            .unwrap()
            .human_messages,
        0
    );
    let store = Store {
        directory: tempfile::tempdir().unwrap(),
        refuse: true.into(),
    };
    let session = StoredSession {
        id: "usage-owner".into(),
        area: StorageArea::Live,
        generation: 1,
    };
    let mut metadata = json!({"usage": before, "last_turn_subtype":"success"})
        .as_object()
        .unwrap()
        .clone();
    let mut tracker = UsageTracker::new(loaded.clone());
    tracker.accepted(Some(MessageSender::User));
    tracker.accepted(Some(MessageSender::Agent));
    tracker.llm(
        &Usage {
            prompt_tokens: 12,
            completion_tokens: 4,
            cached_tokens: 2,
            ..Default::default()
        },
        51,
    );
    tracker.tool(None);
    tracker.tool(Some(3));
    tracker.turn();
    let cancel = CancellationToken::new();
    assert!(!tracker.due());
    assert!(
        tracker
            .flush(&store, &session, &mut metadata, &cancel)
            .await
            .is_err()
    );
    assert_eq!(metadata["usage"], before);
    assert!(
        tracker
            .flush(&store, &session, &mut metadata, &cancel)
            .await
            .unwrap()
    );
    let reopened: Value = serde_json::from_slice(
        &std::fs::read(store.directory.path().join("metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(reopened["usage"], metadata["usage"]);
    assert_eq!(reopened["last_turn_subtype"], "success");
    assert_eq!(tracker.snapshot().human_messages, loaded.human_messages + 1);
    assert_eq!(tracker.snapshot().user_messages, loaded.user_messages + 2);
    assert_eq!(tracker.snapshot().llm_calls, loaded.llm_calls + 1);
    assert_eq!(tracker.snapshot().tool_calls, loaded.tool_calls + 1);
    assert_eq!(tracker.snapshot().turns, loaded.turns + 1);
    assert!(
        !tracker
            .flush(&store, &session, &mut metadata, &cancel)
            .await
            .unwrap()
    );
    tracker.turn();
    tracker.seal();
    assert!(
        !tracker
            .flush(&store, &session, &mut metadata, &cancel)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn metrics_records_domain_signals_and_keeps_failed_job_timestamp() {
    use ErrorSignal::*;
    let ops = new_ops(FileDb::empty());
    let m = &ops.metrics;
    m.interrupted();
    m.user_message_accepted();
    m.ask_settled("expired");
    m.llm_finished("tool_calls");
    m.llm_finished("private-reason");
    m.cache_observed("hit", Some(53));
    m.cache_observed("cold", None);
    m.llm_retry("generation");
    m.llm_failed("total_timeout");
    m.compaction_started(false);
    m.compaction_started(true);
    m.compaction_generation(
        false,
        "generated",
        Duration::from_millis(874),
        Some(&Usage {
            prompt_tokens: 31,
            completion_tokens: 7,
            cached_tokens: (1 << 53) + 1,
            ..Default::default()
        }),
    );
    m.compaction_generation(true, "provider_error", Duration::from_millis(20), None);
    m.compaction_output(false, "valid");
    m.compaction_finished(false, "applied");
    m.aside_started("btw");
    m.aside_finished("btw", "success");
    m.ws_recycled("backlog_exceeded");
    m.auth_rejected("missing_key");
    m.stall_dumped();
    m.event_fanout(Duration::from_millis(3), 1);
    m.session_evicted("archived");
    m.session_archived(true);
    m.session_hydrated_with_duration(Duration::from_millis(10));
    m.history_appended(420, Duration::from_millis(9));
    m.media_uploaded(900);
    m.terminal_reaped(true);
    m.terminal_reaped(false);
    m.ws_frame_sent(6);
    m.ws_frame_sent(20);
    m.ws_event_chunked();
    m.ws_event_delivered(Duration::from_millis(6));
    for signal in [
        OversizedWsFrame,
        DatabaseBusy,
        DatabaseReclaimFailed,
        WakeWriteLost,
        WakeDispatchFailed,
        Tool("invalid_args"),
        Store("sealed_drop"),
        Worker("died"),
    ] {
        m.error(signal);
    }
    m.heartbeat(Duration::from_millis(14));
    m.heartbeat(Duration::from_millis(4));
    m.job_finished("job-test", Duration::from_millis(103), true);
    m.job_finished("job-test", Duration::from_millis(51), false);
    let scrape = m.render(live().as_ref());
    for expected in [
        "wing_interrupts_total 1",
        "wing_user_messages_total 1",
        "wing_asks_settled_total{state=\"expired\"} 1",
        "wing_llm_stop_reasons_total{reason=\"other\"} 1",
        "wing_cache_verdicts_total{verdict=\"hit\"} 1",
        "wing_llm_cache_expected_tokens_total 53",
        "wing_llm_errors_total{class=\"total_timeout\"} 1",
        "wing_llm_retries_total{stage=\"generation\"} 1",
        "wing_compaction_started_total{mode=\"manual\"} 1",
        "wing_compaction_started_total{mode=\"auto\"} 1",
        "wing_compaction_generation_total{mode=\"auto\",outcome=\"provider_error\"} 1",
        "wing_compaction_tokens_total{mode=\"manual\",kind=\"prompt\"} 31",
        "wing_compaction_output_total{mode=\"manual\",format=\"valid\"} 1",
        "wing_compactions_total{mode=\"manual\",outcome=\"applied\"} 1",
        "wing_aside_started_total{purpose=\"btw\"} 1",
        "wing_aside_finished_total{purpose=\"btw\",outcome=\"success\"} 1",
        "wing_ws_clients_recycled_total{reason=\"backlog_exceeded\"} 1",
        "wing_auth_rejections_total{reason=\"missing_key\"} 1",
        "wing_event_loop_stall_dumps_total 1",
        "wing_event_bus_fanout_seconds_count 1",
        "wing_event_bus_subscriber_errors_total 1",
        "wing_sessions_evicted_total{reason=\"archived\"} 1",
        "wing_sessions_archived_total{trigger=\"auto\"} 1",
        "wing_session_hydrations_total 1",
        "wing_session_hydration_seconds_count 1",
        "wing_store_written_bytes_total 420",
        "wing_store_append_seconds_count 1",
        "wing_media_uploads_total 1",
        "wing_media_upload_bytes_total 900",
        "wing_terminals_reaped_total{reason=\"exited\"} 1",
        "wing_terminals_reaped_total{reason=\"idle\"} 1",
        "wing_ws_outbound_bytes_total 26",
        "wing_ws_outbound_frames_total 2",
        "wing_ws_events_chunked_total 1",
        "wing_ws_delivery_seconds_bucket{le=\"0.005\"} 0",
        "wing_ws_delivery_seconds_bucket{le=\"0.01\"} 1",
        "wing_ws_delivery_seconds_count 1",
        "wing_errors_total{component=\"wake\",kind=\"dispatch_failed\"} 1",
        "wing_event_loop_lag_seconds 0.004",
        "wing_event_loop_lag_max_seconds 0.014",
        "wing_background_job_failures_total{job=\"job-test\"} 1",
        "wing_background_job_last_success_timestamp_seconds{job=\"job-test\"} ",
    ] {
        assert!(scrape.contains(expected), "missing {expected}");
    }
    let next = m.render(live().as_ref());
    assert!(next.contains("wing_event_loop_lag_max_seconds 0\n"));
    assert!(next.contains("wing_metrics_scrape_duration_seconds "));
    assert!(!scrape.contains("private-reason"));
    assert!(!scrape.contains("wing_compaction_tokens_total{mode=\"manual\",kind=\"cached\"}"));
}

#[tokio::test]
async fn provisional_usage_audits_attempts_but_only_provider_completion_counts_a_stop() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let mut sample = Event {
        kind: "llm_call_metrics".into(),
        created_at: at(),
        session_id: Some("retry-session".into()),
        request_id: "retry-request".into(),
        uuid: None,
        fields: json!({
            "provider": "provider-one", "model": "model-one", "stop_reason": "length",
            "prompt_tokens": 17, "completion_tokens": 1, "cached_tokens": 0,
            "first_chunk_rt_ms": 1.0, "tokens_per_sec": 2.0, "duration_ms": 5,
            "cache_verdict": "cold", "cache_expected_tokens": 0,
        })
        .as_object()
        .unwrap()
        .clone(),
    };
    ops.observe_agent_event(&sample, true);
    let early = ops.metrics.render(live().as_ref());
    assert!(!early.contains("wing_llm_stop_reasons_total{reason="));

    sample.fields.shift_remove("stop_reason");
    sample.fields.insert("prompt_tokens".into(), json!(18));
    sample.fields.insert("completion_tokens".into(), json!(2));
    sample.fields.insert("cache_verdict".into(), json!(""));
    sample.fields.shift_remove("cache_expected_tokens");
    ops.observe_agent_event(&sample, true);
    ops.metrics.llm_usage(
        "provider-one",
        "model-one",
        &Usage {
            prompt_tokens: 18,
            completion_tokens: 2,
            stop_reason: Some("stop".into()),
            ..Usage::default()
        },
        Duration::from_millis(6),
    );

    ops.metrics.llm_finished("stop");

    sample.fields.insert("prompt_tokens".into(), json!(1e30));
    ops.observe_agent_event(&sample, true);
    sample
        .fields
        .insert("prompt_tokens".into(), json!(1_u64 << 63));
    ops.observe_agent_event(&sample, true);
    ops.metrics.cache_observed("hit", Some(1_u64 << 53));
    ops.metrics.cache_observed("hit", Some((1_u64 << 53) + 1));
    ops.audit.wait_for_usage(&stop).await.unwrap();
    let conn = db.open();
    let rows = conn
        .prepare(
            "SELECT prompt_tokens, completion_tokens, stop_reason FROM audit_llm_call ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<(i64, i64, Option<String>)>>>()
        .unwrap();
    assert_eq!(rows, [(17, 1, Some("length".into())), (18, 2, None)]);

    let scrape = ops.metrics.render(live().as_ref());
    for line in [
        "wing_llm_stop_reasons_total{reason=\"stop\"} 1\n",
        "wing_llm_cache_expected_tokens_total 18014398509481985\n",
        "wing_cache_verdicts_total{verdict=\"cold\"} 1\n",
        "wing_cache_verdicts_total{verdict=\"hit\"} 2\n",
        "wing_errors_total{component=\"db\",kind=\"audit_dropped\"} 2\n",
    ] {
        assert!(scrape.contains(line), "missing {line}");
    }
    assert!(!scrape.contains("wing_llm_stop_reasons_total{reason=\"length\"}"));
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn audit_cancels_waiters_without_dropping_accepted_writes() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    let ops = new_ops(db.clone());
    let never_started = CancellationToken::new();
    never_started.cancel();
    assert_eq!(
        ops.audit.wait_ready(&never_started).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        ops.audit
            .flush(&CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    let (cancel, worker) = start(&ops.audit).await;
    assert_eq!(
        ops.audit.run(cancel.clone()).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    let bad = AuditFact::Compaction {
        at: at(),
        session_id: String::new(),
        model: None,
        original_tokens: 1u64.into(),
        compressed_tokens: 1u64.into(),
    };
    assert!(
        matches!(ops.audit.submit(bad, &cancel), Err(err) if err.kind == ErrorKind::InvalidInput)
    );
    let first = ops.audit.submit(message("root", None), &cancel).unwrap();
    let second = ops.audit.submit(message("child", None), &cancel).unwrap();
    drop(first);
    let caller = cancel.child_token();
    let mut flush = Box::pin(ops.audit.flush(&caller));
    assert!(futures_util::poll!(&mut flush).is_pending());
    gate.started.acquire().await.unwrap().forget();
    caller.cancel();
    assert_eq!(flush.await.unwrap_err().kind, ErrorKind::Cancelled);
    gate.proceed.add_permits(1);
    second.committed().await.unwrap();
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    assert_eq!(db.count("audit_user_message"), 6);
}

#[tokio::test]
async fn usage_admits_parallel_reads_and_reports_unconfirmed_writes() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    db.open()
        .execute_batch(
            "CREATE TRIGGER refuse_unknown BEFORE INSERT ON audit_user_message
        BEGIN SELECT RAISE(ABORT, 'refused audit write'); END;",
        )
        .unwrap();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    let uncommitted = ops.audit.submit(message("root", None), &cancel).unwrap();
    let mut requests: Vec<_> = (0..4)
        .map(|_| Box::pin(get(&router, "/api/usage?since=all")))
        .collect();
    for request in &mut requests {
        assert!(futures_util::poll!(request).is_pending());
    }
    let mut extra = Box::pin(get(&router, "/api/usage?since=all"));
    assert!(futures_util::poll!(&mut extra).is_pending());
    drop(requests);
    gate.started.acquire().await.unwrap().forget();
    db.fail_after_job.store(true, Ordering::SeqCst);
    gate.proceed.add_permits(1);
    assert_eq!(
        uncommitted.committed().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    let failure = extra.await;
    assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        String::from_utf8(body(failure).await.into())
            .unwrap()
            .contains("audit flush")
    );
    assert!(ops.audit.shutdown().await.is_err());
    worker.await.unwrap().unwrap();
}

pub(in crate::services) struct MaintenanceSessions {
    pub(in crate::services) evicted: Semaphore,
    pub(in crate::services) archived: Semaphore,
    pub(in crate::services) flushed: AtomicBool,
}

#[async_trait]
impl crate::boundary::services::SessionMaintenance for MaintenanceSessions {
    async fn evict_idle(&self, _: &CancellationToken) -> Result<Vec<String>> {
        self.evicted.add_permits(1);
        Ok(vec!["evicted".into()])
    }
    async fn archive_stale(&self, _: &CancellationToken) -> Result<Vec<String>> {
        self.archived.add_permits(1);
        Err(GatewayError::new(
            ErrorKind::Internal,
            "injected archive failure",
        ))
    }
    async fn compress_archived(&self, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
    async fn flush_usage(&self, cancel: &CancellationToken) -> Result<()> {
        cancelled(cancel)?;
        self.flushed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

pub(in crate::services) struct UnusedPorts;

#[async_trait]
impl crate::boundary::services::MemoryAccess for UnusedPorts {
    async fn write(&self, _: &str, _: Document, _: &CancellationToken) -> Result<Value> {
        unreachable!()
    }
    async fn query(&self, _: Document, _: &CancellationToken) -> Result<Document> {
        unreachable!()
    }
}

#[async_trait]
impl crate::boundary::provider::ModelProvider for UnusedPorts {
    async fn generate(
        &self,
        _: crate::boundary::provider::ModelRequest,
        _: CancellationToken,
    ) -> Result<crate::boundary::provider::ModelCall> {
        unreachable!()
    }
}

#[async_trait]
impl crate::boundary::services::WakeSessions for UnusedPorts {
    async fn state(
        &self,
        _: &str,
        _: &CancellationToken,
    ) -> Result<crate::boundary::services::WakeSessionState> {
        unreachable!()
    }
    async fn deliver(
        &self,
        _: crate::boundary::services::WakeDelivery,
        _: &CancellationToken,
    ) -> Result<()> {
        unreachable!()
    }
}

#[tokio::test]
async fn maintenance_runs_storage_and_session_callbacks_only_under_supervision() {
    let db = FileDb::fixture();
    let sessions = Arc::new(MaintenanceSessions {
        evicted: Semaphore::new(0),
        archived: Semaphore::new(0),
        flushed: false.into(),
    });
    let config: Arc<dyn ConfigSource> = Arc::new(Config(Arc::new(ConfigValues(
        json!({
            "sessions":{"eviction":{"sweep_interval_seconds":0.001},"archive":{
                "sweep_interval_seconds":0.5,"startup_delay_seconds":0}}
        })
        .as_object()
        .unwrap()
        .clone(),
    ))));
    let ops = Ops::new(
        config.clone(),
        db.clone(),
        db.read_lane(None),
        db.write_lane(),
        db.read_lane(None),
    )
    .unwrap();
    let ports = Arc::new(UnusedPorts);
    let dependencies = crate::boundary::services::ServiceDependencies {
        config,
        database: db.clone(),
        history: Arc::new(History),
        provider: ports.clone(),
        wake_sessions: ports.clone(),
        maintenance: sessions.clone(),
        memory: ports,
    };
    let stores: Vec<Arc<dyn SessionStore>> = vec![Arc::new(Store {
        directory: tempfile::tempdir().unwrap(),
        refuse: false.into(),
    })];
    let maintenance = Maintenance::new(ops.clone(), &dependencies, stores).unwrap();
    assert_eq!(sessions.evicted.available_permits(), 0);
    assert_eq!(sessions.archived.available_permits(), 0);
    assert_eq!(db.count("session_catalog"), 3);
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let stop = stop.clone();
        let maintenance = maintenance.clone();
        async move { maintenance.run(stop).await }
    });
    sessions.evicted.acquire().await.unwrap().forget();
    sessions.archived.acquire().await.unwrap().forget();
    assert_eq!(
        maintenance
            .run(CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    stop.cancel();
    task.await.unwrap().unwrap();
    assert!(!sessions.flushed.load(Ordering::SeqCst));
    maintenance
        .flush_session_usage(&CancellationToken::new())
        .await
        .unwrap();
    assert!(sessions.flushed.load(Ordering::SeqCst));
    let text = ops.metrics.render(live().as_ref());
    assert!(text.contains("wing_background_job_failures_total{job=\"session-archive\"} 1"));
    assert!(
        text.contains(
            "wing_background_job_last_success_timestamp_seconds{job=\"session-eviction\"}"
        )
    );
}

#[tokio::test]
async fn cancelling_periodic_work_waits_for_callback_cleanup() {
    let ops = new_ops(FileDb::empty());
    let stop = CancellationToken::new();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    maintenance::periodic(
        &ops.metrics,
        &stop,
        "test",
        Duration::ZERO,
        Duration::from_secs(1),
        || async {
            calls.fetch_add(1, Ordering::Relaxed);
            stop.cancel();
            tokio::task::yield_now().await;
            calls.fetch_add(1, Ordering::Relaxed);
            cancelled(&stop)
        },
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn usage_reads_confirmed_facts_after_a_definite_rollback() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    db.open()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON audit_user_message
        WHEN NEW.session_id='bad' BEGIN SELECT RAISE(ROLLBACK, 'bad audit row'); END;",
        )
        .unwrap();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let first = ops.audit.submit(message("root", None), &cancel).unwrap();
    let mut first_only = Box::pin(ops.audit.flush(&cancel));
    assert!(futures_util::poll!(&mut first_only).is_pending());
    gate.started.acquire().await.unwrap().forget();
    gate.proceed.add_permits(1);
    first.committed().await.unwrap();
    let late = ops.audit.submit(message("bad", None), &cancel).unwrap();
    gate.started.acquire().await.unwrap().forget();
    gate.proceed.add_permits(1);
    gate.started.acquire().await.unwrap().forget();
    let failure = "wing_errors_total{component=\"db\",kind=\"write_failed\"}";
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains(&format!("{failure} 1\n"))
    );
    assert_eq!(db.count("audit_user_message"), 5);
    gate.proceed.add_permits(1);
    late.committed().await.unwrap_err();
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains(&format!("{failure} 2\n"))
    );
    assert!(rollup::built(&db.open()).unwrap());
    first_only.await.unwrap();
    let healthy = ops.audit.submit(message("child", None), &cancel).unwrap();
    gate.started.acquire().await.unwrap().forget();
    gate.proceed.add_permits(1);
    healthy.committed().await.unwrap();
    let router = routes(ops.clone(), live());
    let response = get(&router, "/api/usage?since=all").await;
    assert_eq!(response.status(), StatusCode::OK);
    let report: Value = serde_json::from_slice(&body(response).await).unwrap();
    let committed: i64 = db
        .open()
        .query_row(
            "SELECT COUNT(*) FROM audit_user_message WHERE tool_call_id IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(report["totals"]["user_messages"], committed);
    assert_eq!(db.count("audit_user_message"), 6);
    assert!(ops.audit.shutdown().await.is_err());
    worker.await.unwrap().unwrap();
}

#[test]
fn sqlite_commit_constraint_definitively_rolls_back() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;
        CREATE TABLE parent (id INTEGER PRIMARY KEY);
        CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute("INSERT INTO child VALUES (3)", []).unwrap();
    let error = commit_write(tx).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(conn.is_autocommit());
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM child", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn http_disconnect_interrupts_an_entered_usage_query_and_reuses_the_real_reader() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::oneshot;

    struct QueryGate {
        entered: oneshot::Sender<CancellationToken>,
        release: std::sync::mpsc::Receiver<()>,
        settled: oneshot::Sender<Option<ErrorKind>>,
    }

    struct GatedReads {
        inner: Arc<dyn Database>,
        gate: Mutex<Option<QueryGate>>,
    }

    #[async_trait]
    impl Database for GatedReads {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            let gate = self.gate.lock().unwrap().take();
            let Some(QueryGate {
                entered,
                release,
                settled,
            }) = gate
            else {
                return self.inner.execute(job, cancel).await;
            };
            let active = cancel.clone();
            self.inner
                .execute(
                    Box::new(move |conn| {
                        let mut entered = Some(entered);
                        conn.authorizer(Some(move |context: AuthContext<'_>| {
                            if matches!(
                                context.action,
                                AuthAction::Read {
                                    table_name: "audit_user_message",
                                    ..
                                }
                            ) && let Some(entered) = entered.take()
                            {
                                let _ = entered.send(active.clone());
                                release.recv_timeout(Duration::from_secs(3)).unwrap();
                            }
                            Authorization::Allow
                        }))
                        .map_err(sql)?;
                        let result = job(conn);
                        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
                            .map_err(sql)?;
                        let _ = settled.send(result.as_ref().err().map(|error| error.kind));
                        result
                    }),
                    cancel,
                )
                .await
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let storage =
        crate::storage::database::open(temp.path().to_path_buf(), CancellationToken::new())
            .await
            .unwrap();
    let (entered, started) = oneshot::channel();
    let (release, ready) = std::sync::mpsc::channel();
    let (settled, finished) = oneshot::channel();
    let reads = Arc::new(GatedReads {
        inner: storage.usage_reads.clone(),
        gate: Mutex::new(None),
    });
    let ops = Ops::new(
        config(true),
        storage.main.clone(),
        reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let (stop, audit) = start(&ops.audit).await;
    ops.audit
        .submit(message("retained", None), &stop)
        .unwrap()
        .committed()
        .await
        .unwrap();
    *reads.gate.lock().unwrap() = Some(QueryGate {
        entered,
        release: ready,
        settled,
    });
    let router = routes(ops.clone(), live());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let listen_stop = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(tcp, router)
            .with_graceful_shutdown(listen_stop.clone().cancelled_owned())
            .into_future(),
    );
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET /api/usage?since=all HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let active = tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    drop(client);
    let cancelled_in_http = tokio::time::timeout(Duration::from_secs(2), active.cancelled()).await;
    release.send(()).unwrap();
    cancelled_in_http.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), finished)
            .await
            .unwrap()
            .unwrap(),
        Some(ErrorKind::Cancelled)
    );
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{address}/api/usage?since=all"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let data: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(data["totals"]["user_messages"], 1);
    listen_stop.cancel();
    server.await.unwrap().unwrap();
    ops.audit.shutdown().await.unwrap();
    audit.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn slow_usage_lane_does_not_delay_audit_and_cancelled_read_releases_slot() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::fixture();
    assert!(
        matches!(Ops::new(config(true), db.clone(), db.clone(), db.write_lane(), db.read_lane(None)), Err(err) if err.kind == ErrorKind::InvalidInput)
    );
    let ops = Ops::new(
        config(true),
        db.clone(),
        db.read_lane(Some(gate.clone())),
        db.write_lane(),
        db.read_lane(None),
    )
    .unwrap();
    let (cancel, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    let reads = tokio::spawn(async move { get(&router, "/api/usage?since=all").await });
    gate.started.acquire().await.unwrap().forget();
    let receipt = ops.audit.submit(message("root", None), &cancel).unwrap();
    ops.audit.flush(&cancel).await.unwrap();
    receipt.committed().await.unwrap();
    assert!(!reads.is_finished());
    reads.abort();
    assert!(reads.await.unwrap_err().is_cancelled());
    assert_eq!(db.count("audit_user_message"), 5);
    let request = usage::Query::parse(Some("since=all".into()))
        .unwrap()
        .validate()
        .unwrap();
    let snapshot = config(true).snapshot().unwrap();
    let error = usage::read_until(
        &mut db.open(),
        cancel.clone(),
        std::time::Instant::now(),
        |conn| usage::report(conn, request, snapshot.effective()),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind, ErrorKind::TimedOut);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn metrics_preserves_healthy_samples_when_one_collector_fails() {
    struct Faulty(PathBuf);
    impl MetricsSource for Faulty {
        fn snapshot(&self) -> RuntimeMetrics {
            RuntimeMetrics {
                core_path: Some(self.0.clone()),
                ws_clients: Some(7),
                ws_backlog: Some((10, 7)),
                collector_failures: vec![CollectorFailure::WsBacklog],
                ..Default::default()
            }
        }
        fn in_setup_mode(&self) -> bool {
            false
        }
        fn database_ready(&self) -> Option<bool> {
            Some(true)
        }
    }
    let db = FileDb::fixture();
    std::os::unix::fs::symlink("wing.db-wal", db.directory.path().join("wing.db-wal")).unwrap();
    let router = routes(
        new_ops(db.clone()),
        Arc::new(Faulty(db.directory.path().into())),
    );
    let response = get(&router, "/metrics").await;
    assert_eq!(response.status(), StatusCode::OK);
    let scrape = String::from_utf8(body(response).await.into()).unwrap();
    assert!(scrape.contains("wing_gateway_ws_clients 7\n"));
    for failed in [
        "wing_db_size_bytes",
        "wing_ws_send_backlog_bytes",
        "wing_ws_send_backlog_max_bytes",
    ] {
        assert!(scrape.contains(&format!(
            "wing_metrics_collector_errors_total{{collector=\"{failed}\"}} 1"
        )));
        assert!(
            !scrape
                .lines()
                .any(|line| line.starts_with(&format!("{failed} ")))
        );
    }
}

#[tokio::test]
async fn warn_filter_retains_log_correlation() {
    use tracing::Instrument;
    let output = LogBuffer::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::registry().with(CorrelationLayer).with(
        tracing_subscriber::fmt::layer()
            .event_format(CorrelationFormat)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                keep_correlation(meta, tracing::Level::WARN)
            })),
    );
    async {
        async {
            tracing::info!("below threshold");
            tracing::warn!("warning for owner");
        }
        .instrument(session_span("s\r", Some("r")))
        .await;
    }
    .with_subscriber(subscriber)
    .await;
    let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(!text.contains("below threshold"));
    assert!(
        text.contains(" - WARN - [s\\r r] - wing/services/ops/tests.rs:"),
        "{text}"
    );
}

#[test]
fn usage_deadline_interrupts_running_sql_and_clears_handler() {
    let mut conn = Connection::open_in_memory().unwrap();
    let cancel = CancellationToken::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(100);
    let mut code = None;
    let failure = usage::read_until(&mut conn, cancel, deadline, |conn| {
        conn.query_row("WITH RECURSIVE huge(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM huge WHERE n < 1000000000)
            SELECT COUNT(*) FROM huge", [], |row| row.get::<_, i64>(0)).map_err(|error| {
                code = error.sqlite_error_code();
                sql(error)
            })
    }).unwrap_err();
    assert_eq!(failure.kind, ErrorKind::TimedOut);
    assert_eq!(code, Some(rusqlite::ErrorCode::OperationInterrupted));
    let continued = conn
        .query_row(
            "WITH RECURSIVE short(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM short WHERE n < 2000)
        SELECT COUNT(*) FROM short",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(continued, 2000);
}

#[tokio::test]
async fn real_wal_write_lock_times_out_without_commit_or_deadlock() {
    let db = FileDb::fixture();
    let storage =
        crate::storage::database::open(db.directory.path().to_path_buf(), CancellationToken::new())
            .await
            .unwrap();
    let writer = db.open();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ops = Ops::new(
        config(true),
        storage.main.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let (cancel, worker) = start(&ops.audit).await;
    let began = std::time::Instant::now();
    let receipt = ops.audit.submit(message("root", None), &cancel).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(7), receipt.committed())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::TimedOut);
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains("wing_errors_total{component=\"db\",kind=\"busy\"} 1")
    );
    assert!(began.elapsed() >= Duration::from_secs(4));
    assert!(!writer.is_autocommit());
    assert_eq!(db.count("audit_user_message"), 4);
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(ops.audit.shutdown().await.is_err());
    worker.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn audit_waits_for_a_real_sqlite_lock_in_one_database_job() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    let writer = db.open();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ops = new_ops(db.clone());
    let (cancel, worker) = start(&ops.audit).await;
    let receipt = ops.audit.submit(message("root", None), &cancel).unwrap();
    gate.started.acquire().await.unwrap().forget();
    gate.proceed.add_permits(1);
    let mut commit = std::pin::pin!(receipt.committed());
    assert!(
        tokio::time::timeout(Duration::from_millis(400), &mut commit)
            .await
            .is_err()
    );
    writer.execute_batch("ROLLBACK").unwrap();
    tokio::time::timeout(Duration::from_secs(2), commit)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gate.started.available_permits(), 0);
    assert_eq!(db.count("audit_user_message"), 5);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn long_day_window_matches_base_with_unconsumed_and_cancelled_responses() {
    let db = FileDb::fixture();
    db.open()
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    let ops = new_ops(db);
    let (stop, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/base-day-summary.json")).unwrap();
    let url = uri(&expected["params"]);

    let mut parked = Vec::new();
    for _ in 0..2 {
        let response = get(&router, &url).await;
        assert_eq!(response.status(), StatusCode::OK);
        parked.push(response);
    }
    let response = get(&router, &url).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        get(&router, "/api/usage?since=all").await.status(),
        StatusCode::OK
    );
    drop(parked.pop());
    assert_eq!(
        body(parked.pop().unwrap()).await,
        body(get(&router, &url).await).await
    );
    let mut current: Value = serde_json::from_slice(&body(response).await).unwrap();
    let rows = current.as_object_mut().unwrap().remove("rows").unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), expected["count"].as_u64().unwrap() as usize);
    assert_eq!(rows.first().unwrap(), &expected["first"]);
    assert_eq!(rows.last().unwrap(), &expected["last"]);
    assert_eq!(
        rows.iter()
            .filter(|row| row["sessions"] != 0)
            .collect::<Vec<_>>(),
        expected["activity"]
            .as_array()
            .unwrap()
            .iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(current, expected["wire"]);
    stop.cancel();
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

fn real_dependencies(
    storage: &crate::storage::Storage,
    config: Arc<dyn ConfigSource>,
) -> crate::boundary::services::ServiceDependencies {
    let ports = Arc::new(UnusedPorts);
    crate::boundary::services::ServiceDependencies {
        config,
        database: storage.db.clone(),
        history: storage.history.clone(),
        provider: ports.clone(),
        wake_sessions: ports.clone(),
        maintenance: Arc::new(MaintenanceSessions {
            evicted: Semaphore::new(0),
            archived: Semaphore::new(0),
            flushed: false.into(),
        }),
        memory: ports,
    }
}

async fn wait_for_metric(ops: &Ops, sample: &str, budget: Duration) {
    tokio::time::timeout(budget, async {
        while !ops
            .metrics
            .render(live().as_ref())
            .lines()
            .any(|line| line.starts_with(sample))
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("did not observe {sample}"));
}

fn seed_reclaim(db: &FileDb) {
    db.open()
        .execute_batch(
            "CREATE TABLE reclaimed (value BLOB);
        INSERT INTO reclaimed VALUES(zeroblob(71303168));
        DELETE FROM reclaimed;",
        )
        .unwrap();
}

#[tokio::test]
async fn maintenance_uses_s2_spill_retention_and_reclaim_on_base_database() {
    use crate::boundary::config::Paths;
    let db = FileDb::fixture();
    let core = db.directory.path().to_owned();
    let sessions = core.join("sessions");
    let tmp = core.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let old = std::fs::File::create(tmp.join("wing_truncated_old.txt")).unwrap();
    let old_time = std::time::SystemTime::now() - Duration::from_secs(8 * 86_400);
    old.set_times(std::fs::FileTimes::new().set_modified(old_time))
        .unwrap();
    let oldest_retained = tmp.join("wing_truncated_yesterday.txt");
    let fresh = tmp.join("wing_truncated_fresh.txt");
    for (path, size) in [(&oldest_retained, 129 << 20), (&fresh, 128 << 20)] {
        std::fs::File::create(path).unwrap().set_len(size).unwrap();
    }
    std::fs::File::open(&oldest_retained)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)),
        )
        .unwrap();
    let foreign = tmp.join("unrelated.txt");
    std::fs::write(&foreign, "keep").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign, tmp.join("wing_truncated_link.txt")).unwrap();
    seed_reclaim(&db);
    let before = std::fs::metadata(db.path()).unwrap().len();
    assert!(before > 64 << 20);
    let stop = CancellationToken::new();
    let paths = Paths { core, sessions };
    let storage = Arc::new(
        crate::storage::open(paths.clone(), stop.clone())
            .await
            .unwrap(),
    );
    let deps = real_dependencies(&storage, config(true));
    let ops = Ops::new(
        deps.config.clone(),
        storage.db.clone(),
        db.read_lane(None),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let maintenance = Maintenance::new(ops.clone(), &deps, vec![storage.file.clone()]).unwrap();
    assert!(oldest_retained.exists());
    maintenance.bind_storage(storage.clone()).unwrap();
    assert_eq!(
        maintenance.bind_storage(storage.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    assert_eq!(std::fs::metadata(db.path()).unwrap().len(), before);
    let (audit_stop, audit_task) = start(&ops.audit).await;
    let maintenance_stop = CancellationToken::new();
    let began = std::time::Instant::now();
    let task = tokio::spawn({
        let cancel = maintenance_stop.clone();
        async move { maintenance.run(cancel).await }
    });
    wait_for_metric(
        &ops,
        "wing_background_job_last_success_timestamp_seconds{job=\"spill-retention\"}",
        Duration::from_secs(2),
    )
    .await;
    assert!(!tmp.join("wing_truncated_old.txt").exists());
    assert!(!oldest_retained.exists());
    assert!(fresh.exists());
    assert_eq!(std::fs::read(&foreign).unwrap(), b"keep");
    #[cfg(unix)]
    assert!(tmp.join("wing_truncated_link.txt").is_symlink());
    assert!(
        !ops.metrics
            .render(live().as_ref())
            .contains("last_success_timestamp_seconds{job=\"db-reclaim\"}")
    );

    let receipt = ops
        .audit
        .submit(message("root", None), &audit_stop)
        .unwrap();
    receipt.committed().await.unwrap();
    wait_for_metric(
        &ops,
        "wing_background_job_last_success_timestamp_seconds{job=\"db-reclaim\"}",
        Duration::from_secs(18),
    )
    .await;
    assert!(began.elapsed() >= Duration::from_secs(15));
    assert!(std::fs::metadata(db.path()).unwrap().len() < before / 4);
    assert_eq!(db.count("audit_user_message"), 5);
    maintenance_stop.cancel();
    task.await.unwrap().unwrap();
    ops.audit.shutdown().await.unwrap();
    audit_task.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let restarted = crate::storage::open(paths, CancellationToken::new())
        .await
        .unwrap();
    let sessions = query(&*restarted.db, &CancellationToken::new(), |conn| {
        conn.query_row("SELECT COUNT(*) FROM session_catalog", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(sql)
    })
    .await
    .unwrap();
    assert_eq!(sessions, 3);
    let restarted_ops = Ops::new(
        config(true),
        restarted.db.clone(),
        db.read_lane(None),
        restarted.audit_writer.clone(),
        restarted.audit_witness.clone(),
    )
    .unwrap();
    let (_, restarted_audit) = start(&restarted_ops.audit).await;
    let router = routes(restarted_ops.clone(), live());
    let value: Value = serde_json::from_slice(
        &body(
            get(
                &router,
                "/api/usage?since=2026-02-01&until=2026-02-02&group_by=origin",
            )
            .await,
        )
        .await,
    )
    .unwrap();
    assert_eq!(value["totals"]["user_messages"], 4);
    assert_eq!(value["totals"]["human_messages"], 2);
    restarted_ops.audit.shutdown().await.unwrap();
    restarted_audit.await.unwrap().unwrap();
    restarted.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn failed_maintenance_is_visible_while_other_storage_work_continues() {
    use crate::boundary::config::Paths;
    let db = FileDb::fixture();
    let core = db.directory.path().to_owned();
    std::os::unix::fs::symlink("tmp", core.join("tmp")).unwrap();
    seed_reclaim(&db);
    let paths = Paths {
        sessions: core.join("sessions"),
        core,
    };
    let cancel = CancellationToken::new();
    let storage = Arc::new(crate::storage::open(paths, cancel.clone()).await.unwrap());
    let deps = real_dependencies(&storage, config(true));
    let read_lane = db.read_lane(None);
    let ops = Ops::new(
        deps.config.clone(),
        storage.db.clone(),
        read_lane.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let maintenance = Maintenance::new(ops.clone(), &deps, vec![storage.file.clone()]).unwrap();
    maintenance.bind_storage(storage.clone()).unwrap();
    let stop = CancellationToken::new();
    let owner = tokio::spawn({
        let maintenance = maintenance.clone();
        let stop = stop.clone();
        async move { maintenance.run(stop).await }
    });
    wait_for_metric(
        &ops,
        "wing_background_job_failures_total{job=\"spill-retention\"} 1",
        Duration::from_secs(2),
    )
    .await;
    assert!(
        !ops.metrics
            .render(live().as_ref())
            .contains("last_success_timestamp_seconds{job=\"spill-retention\"}")
    );

    let writer = db.open();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let reclaim = tokio::spawn({
        let request = cancel.child_token();
        async move { maintenance.reclaim(&request).await }
    });
    tokio::time::sleep(Duration::from_millis(35)).await;
    assert!(!reclaim.is_finished());
    let responsive = std::time::Instant::now();
    let (loaded, rows, ()) = tokio::time::timeout(Duration::from_millis(175), async {
        tokio::join!(
            storage.file.claim("responsive", &cancel),
            query(&*read_lane, &cancel, |conn| {
                conn.query_row("SELECT COUNT(*) FROM audit_llm_call", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map_err(sql)
            }),
            tokio::time::sleep(Duration::from_millis(10)),
        )
    })
    .await
    .unwrap();
    assert_eq!(loaded.unwrap().id, "responsive");
    assert_eq!(rows.unwrap(), 4);
    eprintln!(
        "file session, independent WAL query and Tokio timer elapsed {:?} during SQLite lock",
        responsive.elapsed()
    );
    assert_eq!(
        reclaim.await.unwrap().unwrap_err().kind,
        ErrorKind::TimedOut
    );
    assert!(
        ops.metrics
            .render(live().as_ref())
            .contains("wing_errors_total{component=\"db\",kind=\"busy\"} 1")
    );
    writer.execute_batch("ROLLBACK").unwrap();
    stop.cancel();
    owner.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn real_audit_commit_and_lost_receipt_settle_while_main_and_usage_are_in_flight() {
    struct LostReceipt {
        writer: Arc<dyn Database>,
        lose: AtomicBool,
    }

    #[async_trait]
    impl Database for LostReceipt {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            self.writer.execute(job, cancel).await?;
            if self.lose.swap(false, Ordering::SeqCst) {
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "lost real commit receipt",
                ));
            }
            Ok(())
        }
    }

    async fn hold(
        database: Arc<dyn Database>,
        snapshot: bool,
    ) -> (std::sync::mpsc::Sender<()>, JoinHandle<Result<()>>) {
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            database
                .execute(
                    Box::new(move |conn| {
                        if snapshot {
                            conn.execute_batch("BEGIN").map_err(sql)?;
                            let count = |conn: &Connection| {
                                conn.query_row("SELECT COUNT(*) FROM audit_user_message", [], |r| {
                                    r.get::<_, i64>(0)
                                })
                                .map_err(sql)
                            };
                            let before = count(conn)?;
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(8)).unwrap();
                            assert_eq!(count(conn)?, before);
                            conn.execute_batch("COMMIT").map_err(sql)?;
                        } else {
                            assert!(conn.is_autocommit());
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(8)).unwrap();
                        }
                        Ok(())
                    }),
                    &CancellationToken::new(),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        (release, task)
    }

    let temp = tempfile::tempdir().unwrap();
    let storage =
        crate::storage::database::open(temp.path().to_path_buf(), CancellationToken::new())
            .await
            .unwrap();
    let writer = Arc::new(LostReceipt {
        writer: storage.audit_writer.clone(),
        lose: AtomicBool::new(false),
    });
    let ops = Ops::new(
        config(true),
        storage.main.clone(),
        storage.usage_reads.clone(),
        writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    ops.verify_database_ports().await.unwrap();
    let (stop, worker) = start(&ops.audit).await;
    let (release_main, main) = hold(storage.main.clone(), false).await;
    let (release_usage, usage) = hold(storage.usage_reads.clone(), true).await;

    let proof = async {
        ops.audit
            .submit(message("ordinary", None), &stop)
            .unwrap()
            .committed()
            .await
            .unwrap();
        writer.lose.store(true, Ordering::SeqCst);
        ops.audit
            .submit(message("committed-without-ack", None), &stop)
            .unwrap()
            .committed()
            .await
            .unwrap();
        ops.audit
            .submit(message("after-witness", None), &stop)
            .unwrap()
            .committed()
            .await
            .unwrap();
        ops.audit.flush(&stop).await.unwrap();
        assert!(!main.is_finished());
        assert!(!usage.is_finished());
    };
    let outcome = tokio::time::timeout(Duration::from_secs(2), proof).await;
    release_main.send(()).unwrap();
    release_usage.send(()).unwrap();
    main.await.unwrap().unwrap();
    usage.await.unwrap().unwrap();
    outcome.expect("Audit waited for the Main or Usage owner");

    let report = get(&routes(ops.clone(), live()), "/api/usage?since=all").await;
    assert_eq!(report.status(), StatusCode::OK);
    let report: Value = serde_json::from_slice(&body(report).await).unwrap();
    assert_eq!(report["totals"]["user_messages"], 3);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();

    let db = Connection::open(temp.path().join("wing.db")).unwrap();
    let mut rows = db
        .prepare("SELECT session_id FROM audit_user_message ORDER BY id")
        .unwrap();
    let ids = rows
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ids, ["ordinary", "committed-without-ack", "after-witness"]);
}

#[tokio::test]
async fn usage_reads_warm_and_cold_wal_while_main_owner_is_blocked() {
    use crate::boundary::config::Paths;
    let db = FileDb::fixture();
    let core = db.directory.path().to_owned();
    let storage = Arc::new(
        crate::storage::open(
            Paths {
                sessions: core.join("sessions"),
                core,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    );
    let deps = real_dependencies(&storage, config(true));
    let ops = Ops::new(
        deps.config.clone(),
        storage.db.clone(),
        db.read_lane(None),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let maintenance = Maintenance::new(ops.clone(), &deps, vec![storage.file.clone()]).unwrap();
    maintenance.bind_storage(storage.clone()).unwrap();
    let (audit_stop, audit) = start(&ops.audit).await;
    ops.audit
        .submit(message("root", None), &audit_stop)
        .unwrap()
        .committed()
        .await
        .unwrap();
    let (started, holding) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let database = storage.db.clone();
    let disk = tokio::spawn(async move {
        database
            .execute(
                Box::new(move |_| {
                    started.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(4)).unwrap();
                    Ok(())
                }),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
    });
    holding.await.unwrap();
    let router = routes(ops.clone(), live());
    let stop = CancellationToken::new();
    let maintenance_task = tokio::spawn({
        let stop = stop.clone();
        async move { maintenance.run(stop).await }
    });
    let url = "/api/usage?since=all&until=2026-02-03&group_by=origin";
    let compare = async {
        let warm = body(get(&router, url).await).await;
        db.open()
            .execute("DELETE FROM usage_rollup_meta", [])
            .unwrap();
        let cold = body(get(&router, url).await).await;
        (warm, cold)
    };
    let pair = tokio::time::timeout(Duration::from_millis(350), compare).await;
    release.send(()).unwrap();
    disk.await.unwrap();
    let (warm, cold) = pair.expect("usage read waited for the main writer");
    assert_eq!(warm, cold);
    let value: Value = serde_json::from_slice(&cold).unwrap();
    assert_eq!(value["totals"]["user_messages"], 4);
    wait_for_metric(
        &ops,
        "wing_background_job_last_success_timestamp_seconds{job=\"usage-rollup\"}",
        Duration::from_secs(2),
    )
    .await;
    assert!(rollup::built(&db.open()).unwrap());
    stop.cancel();
    maintenance_task.await.unwrap().unwrap();
    ops.audit.shutdown().await.unwrap();
    audit.await.unwrap().unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_usage_skips_unattributable_buckets_without_losing_totals() {
    let db = FileDb::fixture();
    db.open()
        .execute_batch(
            "DELETE FROM usage_rollup_meta;
        UPDATE audit_llm_call SET provider=X'0112' WHERE id=1;
        UPDATE audit_llm_call SET model=X'0203', session_id=X'0405' WHERE id=2;
        UPDATE audit_tool_call SET tool_name=X'0607' WHERE id=1;",
        )
        .unwrap();
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/base-legacy-usage.json")).unwrap();
    for build in [false, true] {
        let ops = new_ops(db.clone());
        let (cancel, audit) = start(&ops.audit).await;
        let router = routes(ops.clone(), live());
        if build {
            assert!(ops.rollup.advance(16, &cancel).await.unwrap());
        }
        for (group, expected) in expected.as_object().unwrap() {
            let response = get(
                &router,
                &format!("/api/usage?since=all&until=2026-02-03&group_by={group}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{group}");
            let value: Value = serde_json::from_slice(&body(response).await).unwrap();
            assert_eq!(&value, expected, "{group} built={build}");
        }
        ops.audit.shutdown().await.unwrap();
        audit.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn database_queue_timeout_does_not_increment_sqlite_busy() {
    struct ExpiredQueue;
    #[async_trait]
    impl Database for ExpiredQueue {
        async fn execute(&self, _: SqliteJob, _: &CancellationToken) -> Result<()> {
            Err(GatewayError::new(
                ErrorKind::TimedOut,
                "SQLite job expired in the main queue before it started",
            ))
        }
    }
    let db = FileDb::empty();
    let ops = Ops::new(
        config(true),
        Arc::new(ExpiredQueue),
        db.read_lane(None),
        Arc::new(ExpiredQueue),
        db.read_lane(None),
    )
    .unwrap();
    let (cancel, audit) = start(&ops.audit).await;
    assert_eq!(
        ops.audit
            .submit(message("root", None), &cancel)
            .unwrap()
            .committed()
            .await
            .unwrap_err()
            .kind,
        ErrorKind::TimedOut
    );
    let scrape = ops.metrics.render(live().as_ref());
    assert!(scrape.contains("wing_errors_total{component=\"db\",kind=\"write_failed\"} 1"));
    assert!(!scrape.contains("wing_errors_total{component=\"db\",kind=\"busy\"}"));
    assert!(ops.audit.shutdown().await.is_err());
    audit.await.unwrap().unwrap();
}

#[tokio::test]
async fn degraded_usage_builds_on_the_shared_worker_while_metrics_can_render() {
    use crate::platform::default_executor;

    let source = Arc::new(Live {
        ready: false,
        setup: false,
        core: None,
    });
    let ops = new_ops(FileDb::empty());
    let (cancel, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), source);
    let mut holders = Vec::new();
    for _ in 0..default_executor::workers() {
        holders.push(default_executor::borrow(&cancel).await.unwrap());
    }
    let usage = get(&router, "/api/usage?since=2026-02-01&until=2026-02-02");
    let semantic = get(&router, "/api/usage?group_by=unknown");
    tokio::pin!(usage, semantic);
    assert!(futures_util::poll!(usage.as_mut()).is_pending());
    assert!(futures_util::poll!(semantic.as_mut()).is_pending());
    let shape = get(
        &router,
        "/api/usage?group_by=unknown&tree=invalid&limit=201",
    );
    tokio::pin!(shape);
    let std::task::Poll::Ready(shape) = futures_util::poll!(shape.as_mut()) else {
        panic!("shape validation waited for a shared worker");
    };
    assert_eq!(shape.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = tokio::time::timeout(Duration::from_secs(3), get(&router, "/metrics"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(futures_util::poll!(usage.as_mut()).is_pending());
    drop(holders);
    assert_eq!(semantic.await.status(), StatusCode::BAD_REQUEST);
    let response = usage.await;
    assert_eq!(response.status(), StatusCode::OK);
    let report: Value = serde_json::from_slice(&body(response).await).unwrap();
    assert_eq!(report["totals"]["user_messages"], 0);
    assert_eq!(report["rows"].as_array().unwrap().len(), 2);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn independent_scrapes_enter_collector_and_worker_panic_is_visible() {
    struct ScrapeGate {
        started: Semaphore,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl MetricsSource for ScrapeGate {
        fn snapshot(&self) -> RuntimeMetrics {
            self.started.add_permits(1);
            let (done, signal) = &*self.release;
            let guard = done.lock().unwrap();
            drop(signal.wait_while(guard, |done| !*done).unwrap());
            panic!("injected collector failure");
        }
        fn in_setup_mode(&self) -> bool {
            false
        }
        fn database_ready(&self) -> Option<bool> {
            Some(true)
        }
    }

    let source = Arc::new(ScrapeGate {
        started: Semaphore::new(0),
        release: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
    });
    let router = routes(new_ops(FileDb::empty()), source.clone());
    let a = tokio::spawn({
        let router = router.clone();
        async move { get(&router, "/metrics").await }
    });
    let b = tokio::spawn({
        let router = router.clone();
        async move { get(&router, "/metrics").await }
    });
    source.started.acquire_many(2).await.unwrap().forget();
    let c = tokio::spawn({
        let router = router.clone();
        async move { get(&router, "/metrics").await }
    });
    tokio::time::timeout(Duration::from_secs(3), source.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let (done, signal) = &*source.release;
    *done.lock().unwrap() = true;
    signal.notify_all();
    for request in [a, b, c] {
        assert_eq!(
            request.await.unwrap().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    let head = router
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/api/usage")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(head.headers()[axum::http::header::ALLOW], "GET");
}

#[tokio::test]
async fn maintenance_rejects_wrong_storage_and_duplicate_terminal_binding() {
    struct Terminals;
    #[async_trait]
    impl TerminalReaper for Terminals {
        async fn reap(&self, _: Duration, _: &CancellationToken) -> Result<()> {
            panic!("a stopped owner must not reap terminals")
        }
    }
    let db = FileDb::fixture();
    let open = || {
        crate::storage::open(
            crate::boundary::config::Paths {
                core: db.directory.path().to_path_buf(),
                sessions: db.directory.path().join("sessions"),
            },
            CancellationToken::new(),
        )
    };
    let storage = Arc::new(open().await.unwrap());
    let another = FileDb::empty();
    let wrong = Arc::new(
        crate::storage::open(
            crate::boundary::config::Paths {
                core: another.directory.path().to_path_buf(),
                sessions: another.directory.path().join("sessions"),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    );
    let invalid_config = config_from(
        json!({"sessions":{"eviction":{"sweep_interval_seconds":0}}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let invalid = real_dependencies(&storage, invalid_config);
    let deps = real_dependencies(&storage, config(true));
    let ops = Ops::new(
        deps.config.clone(),
        deps.database.clone(),
        db.read_lane(None),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    assert!(
        matches!(Maintenance::new(ops.clone(), &invalid, vec![]), Err(e) if e.kind == ErrorKind::InvalidInput)
    );
    let maintenance = Maintenance::new(ops, &deps, vec![]).unwrap();
    assert_eq!(
        maintenance.bind_storage(wrong.clone()).unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    maintenance.bind_terminals(Arc::new(Terminals)).unwrap();
    assert_eq!(
        maintenance
            .bind_terminals(Arc::new(Terminals))
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let stop = CancellationToken::new();
    stop.cancel();
    maintenance.run(stop).await.unwrap();
    wrong.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn aside_snapshot_uses_owner_totals_once_on_each_scrape() {
    struct AsideOwner;
    impl MetricsSource for AsideOwner {
        fn snapshot(&self) -> RuntimeMetrics {
            RuntimeMetrics::default()
        }
        fn in_setup_mode(&self) -> bool {
            false
        }
        fn database_ready(&self) -> Option<bool> {
            Some(true)
        }
        fn aside_counts(&self) -> Option<[AsideCounts; 2]> {
            Some([
                AsideCounts {
                    started: 5,
                    success: 2,
                    error: 1,
                    cancelled: 1,
                },
                AsideCounts {
                    started: 1,
                    success: 0,
                    error: 0,
                    cancelled: 1,
                },
            ])
        }
    }
    let ops = new_ops(FileDb::fixture());
    ops.metrics.aside_started("btw");
    ops.metrics.aside_finished("btw", "success");
    let app = routes(ops, Arc::new(AsideOwner));
    for _ in 0..2 {
        let response = get(&app, "/metrics").await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = String::from_utf8(body(response).await.to_vec()).unwrap();
        for sample in [
            "wing_aside_started_total{purpose=\"btw\"} 5",
            "wing_aside_finished_total{purpose=\"btw\",outcome=\"success\"} 2",
            "wing_aside_finished_total{purpose=\"other\",outcome=\"cancelled\"} 1",
            "wing_aside_started_total{purpose=\"dream\"} 0",
            "# TYPE wing_aside_finished_total counter",
        ] {
            assert_eq!(
                text.lines().filter(|line| *line == sample).count(),
                1,
                "{sample}"
            );
        }
    }
}

struct PublishedCatalog;

fn initial_fork() -> Document {
    json!({
        "creation":{"created_at":"2026-01-02T09:10:11.123456+03:00","workspace":"/initial",
            "template_name":"initial-agent","model_id":"initial-model"},
        "workspace":"/edited", "template_name":"edited-agent", "model_id":"edited-model",
        "parent_session_id":"parent", "forked_from":"root"
    })
    .as_object()
    .unwrap()
    .clone()
}

#[async_trait]
impl CatalogSource for PublishedCatalog {
    async fn confirmed_sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        cancelled(&cancel)?;
        let (id, metadata) = match area {
            StorageArea::Live => (
                "external-empty",
                json!({"creation":{"created_at":"2026-01-01T08:09:10"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            StorageArea::Archived => ("fork", initial_fork()),
        };
        Ok(Box::pin(futures_util::stream::iter([Ok(StoredSummary {
            session: StoredSession {
                id: id.into(),
                area,
                generation: 1,
            },
            metadata,
            first_user_message: None,
        })])))
    }
}

#[tokio::test]
async fn catalog_replays_only_confirmed_creations_and_preserves_initial_attributes() {
    let db = FileDb::empty();
    let cancel = CancellationToken::new();
    let ops = new_ops(db.clone());
    ops.catalog.bind_source(Arc::new(PublishedCatalog)).unwrap();
    assert_eq!(
        ops.catalog
            .bind_source(Arc::new(PublishedCatalog))
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let stores: Vec<Arc<dyn SessionStore>> = vec![Arc::new(Store {
        directory: tempfile::tempdir().unwrap(),
        refuse: false.into(),
    })];
    db.open()
        .execute_batch(
            "CREATE TRIGGER fail_catalog BEFORE INSERT ON session_catalog
         BEGIN SELECT RAISE(ROLLBACK, 'catalog write failed'); END;",
        )
        .unwrap();
    assert!(ops.catalog.backfill(&stores, &cancel).await.is_err());
    assert_eq!(db.count("session_catalog"), 0);
    db.open()
        .execute_batch("DROP TRIGGER fail_catalog")
        .unwrap();
    drop(ops);
    let ops = new_ops(db.clone());
    ops.catalog.bind_source(Arc::new(PublishedCatalog)).unwrap();
    assert_eq!(ops.catalog.backfill(&stores, &cancel).await.unwrap(), 2);
    assert_eq!(ops.catalog.backfill(&stores, &cancel).await.unwrap(), 0);
    assert!(
        !ops.catalog
            .record_confirmed_creation("fork".into(), &initial_fork(), &cancel)
            .await
            .unwrap()
    );
    assert!(
        ops.catalog
            .record_confirmed_creation("direct".into(), &initial_fork(), &cancel)
            .await
            .unwrap()
    );
    assert_eq!(
        ops.catalog
            .record_confirmed_creation("invalid".into(), &Document::new(), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let conn = db.open();
    let mut statement = conn
        .prepare(
            "SELECT session_id, created_source, created_ts, workspace, template_name, model_id,
         forked_from, parent_session_id FROM session_catalog ORDER BY session_id",
        )
        .unwrap();
    let rows: Vec<Vec<Option<String>>> = statement
        .query_map([], |row| (0..8).map(|index| row.get(index)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let strings = |columns: &[&str]| {
        columns
            .iter()
            .map(|column| Some((*column).into()))
            .collect::<Vec<_>>()
    };
    for (index, id) in [(0, "direct"), (2, "fork")] {
        assert_eq!(
            rows[index],
            strings(&[
                id,
                "create",
                "2026-01-02T09:10:11.123456+03:00",
                "/initial",
                "initial-agent",
                "initial-model",
                "root",
                "parent"
            ])
        );
    }
    assert_eq!(
        &rows[1][..3],
        strings(&["external-empty", "create", "2026-01-01T08:09:10"])
    );
    assert!(rows[1][3..].iter().all(Option::is_none));
}

#[test]
fn log_loss_and_compaction_counters_keep_their_labels() {
    let metrics = Metrics::new(config(true));
    let before = LogSink::drops();
    LogSink::ConfigWarnings.record_drop();
    LogSink::DailyFile.record_drop();
    LogSink::DailyFile.record_drop();
    LogSink::Stderr.record_drop();
    for prompt_tokens in [45, u64::MAX, 1 << 63] {
        let usage = Usage {
            prompt_tokens,
            completion_tokens: 7,
            ..Usage::default()
        };
        metrics.compaction_generation(false, "generated", Duration::from_secs(1), Some(&usage));
    }
    let gateway = metrics.render_gateway(live().as_ref(), None);
    assert_eq!(gateway.matches("# TYPE wing_log_dropped_total ").count(), 1);
    let scrape = metrics.render(live().as_ref());
    for (index, (label, added)) in [("config_warnings", 1), ("daily_file", 2), ("stderr", 1)]
        .into_iter()
        .enumerate()
    {
        let key = format!("wing_log_dropped_total{{sink=\"{label}\"}} ");
        for output in [&gateway, &scrape] {
            let mut values = output.lines().filter_map(|line| line.strip_prefix(&key));
            let observed: u64 = values.next().unwrap().parse().unwrap();
            assert!(
                observed >= before[index] + added,
                "missing drops from {label}"
            );
            assert!(values.next().is_none(), "duplicate {label} sample");
        }
    }
    for sample in [
        "wing_compaction_tokens_total{mode=\"manual\",kind=\"prompt\"} 45\n",
        "wing_compaction_tokens_total{mode=\"manual\",kind=\"completion\"} 21\n",
    ] {
        assert!(scrape.contains(sample), "missing {sample}");
        assert!(
            gateway.contains(sample),
            "missing from gateway scrape {sample}"
        );
    }
}

#[tokio::test]
async fn audit_preserves_facts_when_projection_is_ignored_or_cannot_commit() {
    let guards = [
        "CREATE TRIGGER projection_fault BEFORE INSERT ON usage_rollup
         BEGIN SELECT RAISE(IGNORE); END;",
        "CREATE TABLE projection_parent (id INTEGER PRIMARY KEY);
         CREATE TABLE projection_child (parent INT REFERENCES projection_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER projection_fault BEFORE INSERT ON usage_rollup
         BEGIN INSERT INTO projection_child VALUES (100); END;",
    ];
    for injection in guards {
        let db = FileDb::fixture();
        assert!(rollup::built(&db.open()).unwrap());
        db.open().execute_batch(injection).unwrap();
        let ops = new_ops(db.clone());
        let (stop, worker) = start(&ops.audit).await;
        ops.audit
            .submit(message("root", None), &stop)
            .unwrap()
            .committed()
            .await
            .unwrap();
        assert_eq!(db.count("audit_user_message"), 5);
        assert!(!rollup::built(&db.open()).unwrap());
        assert!(ops.rollup.advance(8, &stop).await.is_err());
        assert!(!rollup::built(&db.open()).unwrap());
        db.open()
            .execute_batch("DROP TRIGGER projection_fault")
            .unwrap();
        assert!(ops.rollup.advance(8, &stop).await.unwrap());
        let report = get(&routes(ops.clone(), live()), "/api/usage?since=all").await;
        assert_eq!(report.status(), StatusCode::OK);
        let content: Value = serde_json::from_slice(&body(report).await).unwrap();
        assert_eq!(content["totals"]["user_messages"], 4);
        ops.audit.shutdown().await.unwrap();
        worker.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn usage_reports_the_same_explicit_overflow_with_or_without_rollup() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    assert!(ops.rollup.advance(8, &stop).await.unwrap());
    let router = routes(ops.clone(), live());
    for prompt_tokens in [i64::MAX as u64, 1] {
        let fact = AuditFact::Llm {
            at: at(),
            session_id: Some("large-usage".into()),
            request_id: None,
            model: "model-one".into(),
            provider: Some("provider-one".into()),
            prompt_tokens,
            completion_tokens: 0,
            cached_tokens: 0,
            first_chunk_rt_ms: 0.,
            tokens_per_sec: 0.,
            duration_ms: 1,
            stop_reason: None,
        };
        ops.audit
            .submit(fact, &stop)
            .unwrap()
            .committed()
            .await
            .unwrap();
        if prompt_tokens == i64::MAX as u64 {
            let response = get(&router, "/api/usage?since=all&group_by=model").await;
            assert_eq!(response.status(), StatusCode::OK);
            let value: Value = serde_json::from_slice(&body(response).await).unwrap();
            assert_eq!(value["totals"]["prompt_tokens"], json!(i64::MAX));
            assert_eq!(value["rows"][0]["key"], "provider-one/model-one");
        }
    }
    assert_eq!(db.count("audit_llm_call"), 2);
    for built in [true, false] {
        assert_eq!(rollup::built(&db.open()).unwrap(), built);
        let response = get(&router, "/api/usage?since=all&group_by=model").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(
            value["detail"],
            "usage aggregate exceeds the signed 64-bit range"
        );
        if built {
            db.open()
                .execute_batch("DELETE FROM usage_rollup_meta")
                .unwrap();
        }
    }
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn catalog_cancellation_before_a_queued_transaction_preserves_the_old_database() {
    let gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let db = FileDb::new(Some(gate.clone()));
    db.open().execute_batch(BASE_DB).unwrap();
    let ops = Ops::new(
        config(true),
        db.clone(),
        db.read_lane(None),
        db.write_lane(),
        db.read_lane(None),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let metadata = initial_fork();
    let request =
        ops.catalog
            .record_confirmed_creation("cancelled-fork".into(), &metadata, &cancel);
    tokio::pin!(request);
    assert!(futures_util::poll!(request.as_mut()).is_pending());
    gate.started.acquire().await.unwrap().forget();
    cancel.cancel();
    gate.proceed.add_permits(1);
    assert_eq!(request.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(db.count("session_catalog"), 3);
}

struct CancelledCatalog;

#[async_trait]
impl CatalogSource for CancelledCatalog {
    async fn confirmed_sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let entries = futures_util::stream::poll_fn(move |_| {
            if area == StorageArea::Archived {
                cancel.cancel();
            }
            std::task::Poll::Ready(None)
        });
        Ok(Box::pin(entries))
    }
}

#[tokio::test]
async fn catalog_checks_cancellation_when_the_last_stream_ends() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    ops.catalog.bind_source(Arc::new(CancelledCatalog)).unwrap();
    let stop = CancellationToken::new();
    assert_eq!(
        ops.catalog.backfill(&[], &stop).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(db.count("session_catalog"), 0);
}

#[tokio::test]
async fn audit_recovers_lost_commit_and_rollback_receipts_after_read_outage() {
    for committed in [true, false] {
        let db = FileDb::empty();
        let read_gate = Arc::new(Gate {
            started: Semaphore::new(0),
            proceed: Semaphore::new(0),
        });
        let ops = Ops::new(
            config(true),
            db.write_lane(),
            db.read_lane(None),
            db.clone(),
            db.read_lane(Some(read_gate.clone())),
        )
        .unwrap();
        let (stop, worker) = start(&ops.audit).await;
        let router = routes(ops.clone(), live());
        db.fail_after_job.store(committed, Ordering::SeqCst);
        db.veto_commit.store(!committed, Ordering::SeqCst);
        let first = ops.audit.submit(message("unknown", None), &stop).unwrap();
        read_gate.started.acquire().await.unwrap().forget();
        let later = ops.audit.submit(message("later", None), &stop).unwrap();
        let response =
            tokio::time::timeout(Duration::from_secs(2), get(&router, "/api/usage?since=all"))
                .await
                .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(db.count("audit_user_message"), i64::from(committed));
        read_gate.proceed.add_permits(8);
        if committed {
            first.committed().await.unwrap();
        } else {
            assert_eq!(
                first.committed().await.unwrap_err().kind,
                ErrorKind::Unavailable
            );
        }
        later.committed().await.unwrap();
        let response = get(&router, "/api/usage?since=all").await;
        assert_eq!(response.status(), StatusCode::OK);
        let data: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(data["totals"]["user_messages"], 1 + i64::from(committed));
        let conn = db.open();
        let id: i64 = conn
            .query_row(
                "SELECT id FROM audit_user_message WHERE session_id='later'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(id, 1 + i64::from(committed));
        assert_eq!(ops.audit.shutdown().await.is_ok(), committed);
        worker.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn audit_shutdown_settles_unreadable_witness_without_replaying() {
    let db = FileDb::empty();
    let read_gate = Arc::new(Gate {
        started: Semaphore::new(0),
        proceed: Semaphore::new(0),
    });
    let ops = Ops::new(
        config(true),
        db.write_lane(),
        db.read_lane(None),
        db.clone(),
        db.read_lane(Some(read_gate.clone())),
    )
    .unwrap();
    let (stop, worker) = start(&ops.audit).await;
    db.fail_after_job.store(true, Ordering::SeqCst);
    let receipt = ops.audit.submit(message("unknown", None), &stop).unwrap();
    read_gate.started.acquire().await.unwrap().forget();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ops.audit.shutdown())
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(
        receipt.committed().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    worker.await.unwrap().unwrap();
    assert_eq!(db.count("audit_user_message"), 1);
}

#[tokio::test]
async fn rollup_requires_empty_old_projection_and_a_visible_built_marker() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let router = routes(ops.clone(), live());
    db.open()
        .execute_batch(
            "WITH RECURSIVE input(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM input WHERE n < 300)
         INSERT INTO audit_user_message(ts_ms, ts, session_id, sender_kind)
         SELECT 1770031353123, '2026-02-02T11:22:33.123', 'old-root', 'user' FROM input;
         INSERT INTO usage_rollup (day,session_id,provider,model,tool_name,user_messages)
         VALUES ('2026-02-02','old-root','','','',1000);
         CREATE TRIGGER block_clear BEFORE DELETE ON usage_rollup BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    async fn totals(router: &axum::Router) -> Value {
        let response = get(router, "/api/usage?since=all").await;
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice::<Value>(&body(response).await).unwrap()["totals"].clone()
    }
    let cold = totals(&router).await;
    assert_eq!(cold["user_messages"], 300);
    assert!(ops.rollup.advance(16, &stop).await.is_err());
    assert!(!rollup::built(&db.open()).unwrap());
    assert_eq!(totals(&router).await, cold);
    db.open()
        .execute_batch(
            "DROP TRIGGER block_clear;
         CREATE TRIGGER drop_ready AFTER INSERT ON usage_rollup_meta
         BEGIN DELETE FROM usage_rollup_meta WHERE id=NEW.id; END;",
        )
        .unwrap();
    assert!(ops.rollup.advance(16, &stop).await.is_err());
    assert!(!rollup::built(&db.open()).unwrap());
    assert_eq!(totals(&router).await, cold);
    db.open().execute_batch("DROP TRIGGER drop_ready;").unwrap();
    assert!(!ops.rollup.advance(4, &stop).await.unwrap());
    ops.audit
        .submit(message("later", None), &stop)
        .unwrap()
        .committed()
        .await
        .unwrap();
    assert!(ops.rollup.advance(16, &stop).await.unwrap());
    let warm = totals(&router).await;
    assert_eq!(warm["user_messages"], 301);
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    let reopened = new_ops(db);
    let (_, worker) = start(&reopened.audit).await;
    assert_eq!(totals(&routes(reopened.clone(), live())).await, warm);
    reopened.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn catalog_maintenance_waits_for_the_next_period_and_keeps_initial_fields() {
    let db = FileDb::empty();
    let config = config(true);
    let ops = Ops::new(
        config.clone(),
        db.clone(),
        db.read_lane(None),
        db.write_lane(),
        db.read_lane(None),
    )
    .unwrap();
    ops.catalog.bind_source(Arc::new(PublishedCatalog)).unwrap();
    let ports = Arc::new(UnusedPorts);
    let deps = crate::boundary::services::ServiceDependencies {
        config,
        database: db.clone(),
        history: Arc::new(History),
        provider: ports.clone(),
        wake_sessions: ports.clone(),
        memory: ports,
        maintenance: Arc::new(MaintenanceSessions {
            evicted: Semaphore::new(0),
            archived: Semaphore::new(0),
            flushed: false.into(),
        }),
    };
    let worker = Maintenance::new(ops.clone(), &deps, vec![]).unwrap();
    let stop = CancellationToken::new();
    let initial = tokio::time::Instant::now();
    let day = Duration::from_secs(86_400);
    let mut jobs = [maintenance::SharedJob::catalog(initial)];
    let failure_metric = |count| {
        assert!(ops.metrics.render(live().as_ref()).lines().any(|line| line
            == format!("wing_background_job_failures_total{{job=\"session-catalog\"}} {count}")));
    };
    let blocked = |enabled| {
        db.open().execute_batch(if enabled {
            "CREATE TRIGGER block_catalog BEFORE INSERT ON session_catalog BEGIN SELECT RAISE(IGNORE); END;"
        } else {
            "DROP TRIGGER block_catalog"
        }).unwrap();
    };
    blocked(true);
    assert!(
        worker
            .run_due_callbacks(&stop, &mut jobs, initial, false)
            .await
    );
    failure_metric(1);
    assert_eq!(db.count("session_catalog"), 0);
    blocked(false);
    for early in [Duration::from_secs(64), day - Duration::from_secs(1)] {
        assert!(
            worker
                .run_due_callbacks(&stop, &mut jobs, initial + early, false)
                .await
        );
        failure_metric(1);
        assert_eq!(db.count("session_catalog"), 0);
    }
    assert!(
        worker
            .run_due_callbacks(&stop, &mut jobs, initial + day, false)
            .await
    );
    assert!(
        ops.metrics.render(live().as_ref()).contains(
            "wing_background_job_last_success_timestamp_seconds{job=\"session-catalog\"}"
        )
    );
    assert_eq!(db.count("session_catalog"), 2);

    db.open()
        .execute("DELETE FROM session_catalog WHERE session_id='fork'", [])
        .unwrap();
    blocked(true);
    let later = initial + 2 * day;
    assert!(
        worker
            .run_due_callbacks(&stop, &mut jobs, later, false)
            .await
    );
    failure_metric(2);
    assert_eq!(db.count("session_catalog"), 1);
    blocked(false);
    for early in [Duration::from_secs(64), day - Duration::from_secs(1)] {
        assert!(
            worker
                .run_due_callbacks(&stop, &mut jobs, later + early, false)
                .await
        );
        failure_metric(2);
        assert_eq!(db.count("session_catalog"), 1);
    }
    assert!(
        worker
            .run_due_callbacks(&stop, &mut jobs, later + day, false)
            .await
    );
    assert_eq!(db.count("session_catalog"), 2);
    let fork: (String, String) = db
        .open()
        .query_row(
            "SELECT workspace,model_id FROM session_catalog WHERE session_id='fork'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(fork, ("/initial".into(), "initial-model".into()));
    assert_eq!(ops.catalog.backfill(&[], &stop).await.unwrap(), 0);
    stop.cancel();
    assert!(
        !worker
            .run_due_callbacks(&stop, &mut jobs, later + 2 * day, false)
            .await
    );
    worker.run(stop).await.unwrap();
}

#[tokio::test]
async fn catalog_storage_source_covers_all_areas_and_ignores_unpublished_forks() {
    use crate::{boundary::config::Paths, storage::SessionBackend};
    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let stop = CancellationToken::new();
    let storage = Arc::new(
        crate::storage::open(paths.clone(), stop.clone())
            .await
            .unwrap(),
    );
    let ops = Ops::new(
        config(true),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    ops.catalog.bind_source(storage.clone()).unwrap();
    let metadata = initial_fork();
    for (sid, port) in [
        ("file-empty", &storage.file),
        ("memory-empty", &storage.memory),
        ("archive-entry", &storage.file),
    ] {
        let session = port.claim(sid, &stop).await.unwrap();
        port.save_metadata(&session, metadata.clone(), &stop)
            .await
            .unwrap();
    }
    storage.file.archive("archive-entry", &stop).await.unwrap();
    let staged = storage
        .begin_fork(SessionBackend::File, "abandoned-fork", &stop)
        .await
        .unwrap();
    staged.save_metadata(metadata.clone(), &stop).await.unwrap();
    let published = storage
        .begin_fork(SessionBackend::File, "published-fork", &stop)
        .await
        .unwrap();
    published
        .save_metadata(metadata.clone(), &stop)
        .await
        .unwrap();
    let legacy_path = paths.sessions.join("legacy-log-time");
    std::fs::create_dir(&legacy_path).unwrap();
    let content = json!({"ts":"2024-04-03T02:01:00", "text":"x".repeat(256 * 1024)});
    std::fs::write(legacy_path.join("history.jsonl"), format!("{content}\n")).unwrap();
    assert_eq!(
        ops.catalog
            .backfill(&[storage.file.clone(), storage.memory.clone()], &stop)
            .await
            .unwrap(),
        4
    );
    staged.discard().await.unwrap();
    let child = published.publish(&stop).await.unwrap();
    let mut changed = metadata.clone();
    changed.insert("workspace".into(), json!("/new-workspace"));
    changed.insert("model_id".into(), json!("new-model"));
    storage
        .file
        .save_metadata(&child, changed, &stop)
        .await
        .unwrap();
    assert_eq!(
        ops.catalog
            .backfill(&[storage.file.clone(), storage.memory.clone()], &stop)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        ops.catalog
            .backfill(&[storage.file.clone(), storage.memory.clone()], &stop)
            .await
            .unwrap(),
        0
    );
    let conn = Connection::open(paths.core.join("wing.db")).unwrap();
    let creations = conn.prepare("SELECT session_id, workspace, model_id FROM session_catalog WHERE created_source='create' ORDER BY session_id").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))
        .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
    assert_eq!(
        creations,
        [
            "archive-entry",
            "file-empty",
            "memory-empty",
            "published-fork"
        ]
        .map(|sid| (
            sid.to_owned(),
            "/initial".to_owned(),
            "initial-model".to_owned()
        ))
    );
    assert_eq!(conn.query_row("SELECT created_ts,created_source FROM session_catalog WHERE session_id='legacy-log-time'", [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).unwrap(), ("2024-04-03T02:01:00".into(), "log".into()));
    drop(conn);
    let neighbor = storage
        .memory
        .claim("memory-neighbor", &stop)
        .await
        .unwrap();
    storage
        .memory
        .save_metadata(&neighbor, metadata, &stop)
        .await
        .unwrap();
    std::fs::rename(&paths.sessions, root.path().join("held-sessions")).unwrap();
    std::fs::write(&paths.sessions, "file area cannot be scanned").unwrap();
    assert!(
        ops.catalog
            .backfill(&[storage.file.clone(), storage.memory.clone()], &stop)
            .await
            .is_err()
    );
    let conn = Connection::open(paths.core.join("wing.db")).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM session_catalog WHERE session_id='memory-neighbor'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    drop(conn);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn out_of_range_compaction_keeps_representable_metrics_without_fabricating_audit() {
    let db = FileDb::empty();
    let ops = new_ops(db.clone());
    let (stop, worker) = start(&ops.audit).await;
    let outlier = 1_u64 << 63;
    ops.metrics.compaction_generation(
        false,
        "generated",
        Duration::from_secs(1),
        Some(&Usage {
            prompt_tokens: outlier,
            completion_tokens: 7,
            ..Usage::default()
        }),
    );
    let fact = |original_tokens: u64| AuditFact::Compaction {
        at: at(),
        session_id: "compaction".into(),
        model: Some("model-one".into()),
        original_tokens: original_tokens.into(),
        compressed_tokens: 7u64.into(),
    };
    assert!(
        matches!(ops.audit.submit(fact(outlier), &stop), Err(error) if error.kind == ErrorKind::InvalidInput)
    );
    ops.audit
        .submit(fact(outlier - 1), &stop)
        .unwrap()
        .committed()
        .await
        .unwrap();
    let metrics = ops.metrics.render(live().as_ref());
    assert!(
        metrics.contains("wing_compaction_tokens_total{mode=\"manual\",kind=\"completion\"} 7\n")
    );
    assert!(!metrics.contains("wing_compaction_tokens_total{mode=\"manual\",kind=\"prompt\"}"));
    let conn = db.open();
    let rows: (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*),MAX(original_tokens),MAX(compressed_tokens) FROM audit_compaction",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(rows, (1, i64::MAX, 7));
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
}
