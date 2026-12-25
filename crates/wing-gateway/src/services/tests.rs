use std::{path::PathBuf, sync::atomic::Ordering, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tokio::{sync::Semaphore, task::JoinHandle, time::timeout};
use tower::ServiceExt;

use crate::boundary::{
    BackgroundService, Managed, Shutdown,
    services::{MemoryAccess, SessionMaintenance, WakeEvents, WakeSessionState},
    storage::{Database, SqliteJob},
};

use super::{
    memory::tests as memory_fixtures, ops::tests as ops_fixtures, wake::tests as wake_fixtures, *,
};

const DEADLINE: Duration = Duration::from_secs(5);

struct Assembly {
    services: Arc<Services>,
    config: Arc<dyn crate::boundary::config::ConfigSource>,
    main: Arc<wake_fixtures::FileDb>,
    reads: Arc<wake_fixtures::FileDb>,
    ops: Arc<Ops>,
    events: Arc<dyn WakeEvents>,
    sessions: Arc<wake_fixtures::Sessions>,
    maintenance: Arc<ops_fixtures::MaintenanceSessions>,
    memory: Managed<dyn MemoryAccess>,
    memory_path: PathBuf,
    main_file: Arc<ops_fixtures::FileDb>,
    memory_directory: tempfile::TempDir,
}

impl Assembly {
    async fn new() -> Self {
        let mut config = ops_fixtures::config(true)
            .snapshot()
            .unwrap()
            .effective()
            .clone();
        config.insert(
            "sessions".into(),
            json!({"archive":{"startup_delay_seconds":0}}),
        );
        let config = ops_fixtures::config_from(config);
        let main_file = ops_fixtures::FileDb::fixture();
        let main = wake_fixtures::FileDb::open(&main_file.path());
        main.sql("PRAGMA journal_mode = WAL; DELETE FROM wake_trigger")
            .await;
        let reads = wake_fixtures::FileDb::read_only(&main_file.path());
        let ops = Ops::new(
            config.clone(),
            main.clone(),
            reads.clone(),
            main_file.clone(),
            wake_fixtures::FileDb::read_only(&main_file.path()),
        )
        .unwrap();
        let memory_directory = tempfile::tempdir().unwrap();
        let memory_path = memory_directory.path().join("memory.db");
        memory_fixtures::fixture(&memory_path);
        let memory = open_memory(
            config.clone(),
            memory_fixtures::FileDb::open(&memory_path),
            memory_fixtures::FileDb::open(&memory_path),
        )
        .await
        .unwrap();
        let wake = new_wake(config.clone(), main.clone()).unwrap();
        let events: Arc<dyn WakeEvents> = wake.clone();
        let sessions = wake_fixtures::Sessions::standard();
        let maintenance = Arc::new(ops_fixtures::MaintenanceSessions {
            evicted: Semaphore::new(0),
            archived: Semaphore::new(0),
            flushed: false.into(),
        });
        let services = new(
            ServiceDependencies {
                config: config.clone(),
                database: main.clone(),
                history: Arc::new(ops_fixtures::History),
                provider: Arc::new(ops_fixtures::UnusedPorts),
                wake_sessions: sessions.clone(),
                maintenance: maintenance.clone(),
                memory: memory.port.clone(),
            },
            wake.clone(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(services.wake(), &wake));
        Self {
            services,
            config,
            main,
            reads,
            ops,
            events,
            sessions,
            maintenance,
            memory,
            memory_path,
            main_file,
            memory_directory,
        }
    }

    fn bind(&self, ops: Arc<Ops>) -> Result<()> {
        self.services
            .bind_ops(ops, fixture_store(), ops_fixtures::live())
    }

    fn dependencies(&self) -> ServiceDependencies {
        ServiceDependencies {
            config: self.config.clone(),
            database: self.main.clone(),
            history: Arc::new(ops_fixtures::History),
            provider: Arc::new(ops_fixtures::UnusedPorts),
            wake_sessions: self.sessions.clone(),
            maintenance: self.maintenance.clone(),
            memory: self.memory.port.clone(),
        }
    }
}

fn fixture_store() -> Arc<dyn SessionStore> {
    Arc::new(ops_fixtures::Store {
        directory: tempfile::tempdir().unwrap(),
        refuse: false.into(),
    })
}

pub(super) struct Worker {
    stop: CancellationToken,
    task: JoinHandle<Result<()>>,
}

impl Worker {
    pub(super) fn start(worker: Arc<dyn BackgroundService>) -> Self {
        let stop = CancellationToken::new();
        let run_stop = stop.clone();
        let task = tokio::spawn(async move { worker.run(run_stop).await });
        Self { stop, task }
    }

    pub(super) async fn join(self) {
        timeout(DEADLINE, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    pub(super) async fn stop(self) {
        self.stop.cancel();
        self.join().await;
    }
}

pub(super) async fn request(
    router: &Router,
    method: &str,
    path: &str,
    json: Option<Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(path);
    let body = if let Some(json) = json {
        req = req.header("content-type", "application/json");
        Body::from(json.to_string())
    } else {
        Body::empty()
    };
    let response = timeout(DEADLINE, router.clone().oneshot(req.body(body).unwrap()))
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = timeout(DEADLINE, to_bytes(response.into_body(), 256 * 1024))
        .await
        .unwrap()
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

pub(super) async fn wire(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    status: StatusCode,
) -> Value {
    let (actual, body) = request(router, method, path, body).await;
    assert_eq!(actual, status, "{method} {path}: {body}");
    serde_json::from_str(&body).unwrap()
}

pub(super) async fn subscribe(router: &Router) -> i64 {
    let result = wire(
        router,
        "POST",
        "/api/wake/create",
        Some(wake_fixtures::session("source", "target")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result["created"], true);
    result["wake"]["id"].as_i64().unwrap()
}

pub(super) async fn settled(router: &Router, id: i64) -> Value {
    timeout(DEADLINE, async {
        loop {
            let result = wire(
                router,
                "GET",
                "/api/wake/list?all=true",
                None,
                StatusCode::OK,
            )
            .await;
            let row = result["wakes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap();
            if row["state"] != "active" {
                return row.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn merged_services_confirm_base_wire_and_drain_before_reopening() {
    let assembly = Assembly::new().await;
    let app = routes(assembly.services.clone());
    let cancel = CancellationToken::new();
    let mut wrong_database = assembly.dependencies();
    wrong_database.database = assembly.reads.clone();
    assert_eq!(
        new(wrong_database, assembly.services.wake().clone())
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(
        new(assembly.dependencies(), assembly.services.wake().clone())
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        assembly
            .services
            .wait_ready(&cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    for path in ["/api/usage", "/metrics"] {
        let result = wire(&app, "GET", path, None, StatusCode::SERVICE_UNAVAILABLE).await;
        assert_eq!(result["error"], "service_unavailable");
        assert!(result["detail"].as_str().unwrap().contains("dependencies"));
    }
    let base: Value = serde_json::from_str(include_str!("memory/fixtures/wire.json")).unwrap();
    for case in base.as_array().unwrap().iter().take(9) {
        let body = case
            .get("request")
            .filter(|value| !value.is_null())
            .cloned();
        let status =
            StatusCode::from_u16(case["status"].as_u64().unwrap().try_into().unwrap()).unwrap();
        assert_eq!(
            wire(
                &app,
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
                body,
                status
            )
            .await,
            case["response"]
        );
    }
    assert_eq!(assembly.maintenance.archived.available_permits(), 0);
    assert!(
        assembly
            .ops
            .audit
            .submit(ops_fixtures::message("root", None), &cancel)
            .is_err()
    );
    let wrong_config = Ops::new(
        ops_fixtures::config(false),
        assembly.main.clone(),
        assembly.reads.clone(),
        assembly.main_file.clone(),
        wake_fixtures::FileDb::read_only(&assembly.main_file.path()),
    )
    .unwrap();
    assert_eq!(
        assembly.bind(wrong_config).unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assembly.bind(assembly.ops.clone()).unwrap();
    assert_eq!(
        assembly.bind(assembly.ops.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    let bound = assembly.services.operational().unwrap();
    assert!(Arc::ptr_eq(&bound.ops, &assembly.ops));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        assembly
            .services
            .wait_ready(&cancelled)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(
        wire(
            &app,
            "GET",
            "/api/usage",
            None,
            StatusCode::SERVICE_UNAVAILABLE
        )
        .await["detail"]
            .as_str()
            .unwrap()
            .contains("has not started")
    );

    let wake = Worker::start(assembly.services.wake().clone());
    let audit = Worker::start(bound.ops.audit.clone());
    timeout(DEADLINE, assembly.services.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    let baseline = ops_fixtures::fixture();
    let case = &baseline["usage"]["day-window"];
    let usage_path = ops_fixtures::uri(&case["params"]);
    assert_eq!(
        wire(&app, "GET", &usage_path, None, StatusCode::OK).await,
        case["wire"]
    );
    let detail = wire(&app, "GET", "/api/memory/1", None, StatusCode::OK).await;
    assert_eq!(detail["source"], "explicit");
    let (_, text) = request(&app, "GET", "/metrics", None).await;
    assert_eq!(
        text.lines()
            .filter(|line| *line == "wing_memory_reads_total{source=\"explicit\"} 2")
            .count(),
        1
    );
    assert_eq!(
        text.lines()
            .filter(|line| *line == "# TYPE wing_memory_reads_total counter")
            .count(),
        1
    );
    let maintenance = Worker::start(bound.maintenance.clone());
    timeout(DEADLINE, assembly.maintenance.archived.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let id = subscribe(&app).await;
    assembly
        .events
        .accept(wake_fixtures::signal("done", "source"), &cancel)
        .await
        .unwrap();
    let row = settled(&app, id).await;
    assert_eq!(row["state"], "done");
    assert_eq!(row["fire_count"], 1);
    {
        let deliveries = assembly.sessions.delivered.lock().unwrap();
        let [delivered] = deliveries.as_slice() else {
            panic!("expected a single wake delivery")
        };
        assert_eq!(delivered.origin_session_id.as_deref(), Some("source"));
        assert_eq!(delivered.session_id, "target");
        assert_eq!(
            delivered.content,
            wake_fixtures::fixture()["done_envelope"].as_str().unwrap()
        );
        assert!(!delivered.request_id.is_empty());
    }
    let (status, metrics) = request(&app, "GET", "/metrics", None).await;
    assert_eq!(status, StatusCode::OK);
    for family in [
        "wing_wake_held_total",
        "wing_wake_cycles_rejected_total",
        "wing_wake_deliveries_total",
    ] {
        assert_eq!(
            metrics
                .lines()
                .filter(|line| *line == format!("# TYPE {family} counter"))
                .count(),
            1
        );
    }
    assert!(
        metrics.contains("wing_wake_deliveries_total{kind=\"session\",outcome=\"delivered\"} 1\n")
    );
    assert!(metrics.contains("wing_db_ready 1\n"));
    assert!(metrics.contains("wing_background_job_failures_total{job=\"session-archive\"} 1\n"));
    let audit_receipt = assembly
        .ops
        .audit
        .submit(ops_fixtures::message("root", None), &cancel)
        .unwrap();
    let current = wire(&app, "GET", &usage_path, None, StatusCode::OK).await;
    audit_receipt.committed().await.unwrap();
    assert_eq!(current["totals"]["user_messages"], 4);
    assert_eq!(
        current["totals"]["llm_calls"],
        case["wire"]["totals"]["llm_calls"]
    );
    let created = wire(
        &app,
        "POST",
        "/api/memory",
        Some(json!({"summary":"Unique assembly note","content":"Persist through gateway drain"})),
        StatusCode::CREATED,
    )
    .await;
    let note = created["id"].as_i64().unwrap();
    assert_eq!(
        assembly
            .memory
            .port
            .query(json!({"id":note}).as_object().unwrap().clone(), &cancel)
            .await
            .unwrap()["content"],
        "Persist through gateway drain"
    );

    let other_id = subscribe(&app).await;
    assert_eq!(
        wire(
            &app,
            "POST",
            "/api/wake/cancel",
            Some(json!({"id":other_id})),
            StatusCode::OK
        )
        .await,
        wake_fixtures::fixture()["cancel"]
    );
    maintenance.stop().await;
    wake.stop().await;
    bound
        .maintenance
        .flush_session_usage(&cancel)
        .await
        .unwrap();
    assert!(assembly.maintenance.flushed.load(Ordering::SeqCst));
    let last_audit = assembly
        .ops
        .audit
        .submit(
            ops_fixtures::message("root", Some("shutdown-fact")),
            &cancel,
        )
        .unwrap();
    timeout(DEADLINE, assembly.ops.audit.shutdown())
        .await
        .unwrap()
        .unwrap();
    last_audit.committed().await.unwrap();
    audit.join().await;
    assembly.memory.shutdown.shutdown().await.unwrap();
    assert_eq!(
        request(&app, "GET", &format!("/api/memory/{note}"), None)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let main_path = assembly.main_file.path();
    let config = assembly.config.clone();
    let memory_path = assembly.memory_path.clone();
    let file_guard = (assembly.main_file.clone(), assembly.memory_directory);
    drop(app);
    drop((
        assembly.services,
        assembly.ops,
        assembly.main,
        assembly.reads,
        assembly.events,
        assembly.memory,
    ));
    let reopened = wake_fixtures::FileDb::read_only(&main_path);
    assert_eq!(
        reopened
            .number("SELECT count(*) FROM audit_user_message WHERE tool_call_id = 'shutdown-fact'")
            .await,
        1
    );
    assert_eq!(
        reopened
            .number("SELECT sum(fire_count) FROM wake_trigger WHERE state = 'done'")
            .await,
        1
    );
    let memory = open_memory(
        config,
        memory_fixtures::FileDb::open(&memory_path),
        memory_fixtures::FileDb::open(&memory_path),
    )
    .await
    .unwrap();
    let records = memory
        .port
        .query(
            json!({"text":"assembly"}).as_object().unwrap().clone(),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(records["items"][0]["id"], note);
    memory.shutdown.shutdown().await.unwrap();
    drop(file_guard);
}

#[tokio::test]
async fn usage_failure_and_wake_cancellation_are_independent_of_memory_and_audit() {
    let assembly = Assembly::new().await;
    assembly.bind(assembly.ops.clone()).unwrap();
    let app = routes(assembly.services.clone());
    let cancel = CancellationToken::new();
    let bound = assembly.services.operational().unwrap();
    let wake = Worker::start(assembly.services.wake().clone());
    let audit = Worker::start(bound.ops.audit.clone());
    timeout(DEADLINE, assembly.services.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    let maintenance = Worker::start(bound.maintenance.clone());
    assembly.reads.offline.store(true, Ordering::Release);
    assert_eq!(
        request(&app, "GET", "/api/usage", None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assembly
        .ops
        .audit
        .submit(ops_fixtures::message("root", None), &cancel)
        .unwrap()
        .committed()
        .await
        .unwrap();
    let id = subscribe(&app).await;
    let gate = wake_fixtures::Gate::new("target", false);
    *assembly.sessions.gate.lock().unwrap() = Some(gate.clone());
    assembly
        .events
        .accept(wake_fixtures::signal("done", "source"), &cancel)
        .await
        .unwrap();
    timeout(DEADLINE, gate.entered.notified()).await.unwrap();
    maintenance.stop().await;
    wake.stop().await;
    assert!(assembly.sessions.delivered.lock().unwrap().is_empty());
    let lost = settled(&app, id).await;
    assert_eq!(lost["state"], "failed");
    assert_eq!(lost["fire_count"], 0);
    assert_eq!(
        request(&app, "GET", "/api/memory/1", None).await.0,
        StatusCode::OK
    );
    assert!(
        assembly
            .events
            .accept(wake_fixtures::signal("done", "source"), &cancel)
            .await
            .is_err()
    );
    assembly.main.sql("CREATE TRIGGER fail_audit BEFORE INSERT ON audit_user_message BEGIN SELECT RAISE(ABORT, 'test'); END").await;
    let failure = assembly
        .ops
        .audit
        .submit(ops_fixtures::message("root", Some("failed")), &cancel)
        .unwrap();
    assert_eq!(
        timeout(DEADLINE, assembly.ops.audit.shutdown())
            .await
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    assert!(failure.committed().await.is_err());
    audit.join().await;
    assembly.memory.shutdown.shutdown().await.unwrap();
}

struct StartingDb {
    main: Arc<dyn Database>,
    reached: Semaphore,
    release: Semaphore,
}

#[async_trait::async_trait]
impl Database for StartingDb {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        self.reached.add_permits(1);
        tokio::select! {
            () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "test startup cancelled")),
            permit = self.release.acquire() => {
                permit.unwrap().forget();
                self.main.execute(job, cancel).await
            }
        }
    }
}

#[tokio::test]
async fn readiness_rechecks_audit_after_wake_settles() {
    let assembly = Assembly::new().await;
    let database = Arc::new(StartingDb {
        main: assembly.main.clone(),
        reached: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let mut deps = assembly.dependencies();
    deps.database = database.clone();
    let wake = new_wake(deps.config.clone(), deps.database.clone()).unwrap();
    let ops = Ops::new(
        deps.config.clone(),
        deps.database.clone(),
        assembly.reads.clone(),
        assembly.main_file.clone(),
        wake_fixtures::FileDb::read_only(&assembly.main_file.path()),
    )
    .unwrap();
    let services = new(deps, wake.clone()).unwrap();
    services
        .bind_ops(ops.clone(), fixture_store(), ops_fixtures::live())
        .unwrap();
    let wake = Worker::start(wake);
    let audit = Worker::start(ops.audit.clone());
    let startup = CancellationToken::new();
    timeout(DEADLINE, database.reached.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    timeout(DEADLINE, ops.audit.wait_ready(&startup))
        .await
        .unwrap()
        .unwrap();
    let mut ready = std::pin::pin!(services.wait_ready(&startup));
    assert!(futures_util::poll!(&mut ready).is_pending());
    audit.stop().await;
    database.release.add_permits(1);
    let error = timeout(DEADLINE, ready).await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.detail.contains("audit writer stopped"));
    wake.stop().await;
    assembly.memory.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn readiness_rechecks_wake_after_audit_starts() {
    let assembly = Assembly::new().await;
    assembly.bind(assembly.ops.clone()).unwrap();
    let wake = Worker::start(assembly.services.wake().clone());
    let startup = CancellationToken::new();
    timeout(DEADLINE, assembly.services.wake().wait_started(&startup))
        .await
        .unwrap()
        .unwrap();
    let mut ready = std::pin::pin!(assembly.services.wait_ready(&startup));
    assert!(futures_util::poll!(&mut ready).is_pending());
    wake.stop().await;
    let audit = Worker::start(assembly.ops.audit.clone());
    let error = timeout(DEADLINE, ready).await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.detail.contains("dispatcher is stopped"));
    timeout(DEADLINE, assembly.ops.audit.shutdown())
        .await
        .unwrap()
        .unwrap();
    audit.join().await;
    assembly.memory.shutdown.shutdown().await.unwrap();
}

struct ArchiveWhileDraining {
    events: Arc<dyn WakeEvents>,
    sessions: Arc<wake_fixtures::Sessions>,
    entered: Semaphore,
    draining: Semaphore,
    commit: Semaphore,
}

#[async_trait::async_trait]
impl SessionMaintenance for ArchiveWhileDraining {
    async fn evict_idle(&self, _: &CancellationToken) -> Result<Vec<String>> {
        unreachable!()
    }

    async fn archive_stale(&self, stop: &CancellationToken) -> Result<Vec<String>> {
        self.entered.add_permits(1);
        stop.cancelled().await;
        self.draining.add_permits(1);
        self.commit.acquire().await.unwrap().forget();
        self.sessions.set("target", WakeSessionState::Archived);
        let count = self
            .events
            .cancel_for_session("target", &CancellationToken::new())
            .await?;
        assert_eq!(count, 2);
        Ok(vec!["target".into()])
    }

    async fn compress_archived(&self, _: &CancellationToken) -> Result<usize> {
        unreachable!()
    }

    async fn flush_usage(&self, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }
}

#[tokio::test]
async fn archive_finishing_during_maintenance_drain_cancels_both_wake_directions() {
    let assembly = Assembly::new().await;
    let wake = new_wake(assembly.config.clone(), assembly.main.clone()).unwrap();
    let archive = Arc::new(ArchiveWhileDraining {
        events: wake.clone(),
        sessions: assembly.sessions.clone(),
        entered: Semaphore::new(0),
        draining: Semaphore::new(0),
        commit: Semaphore::new(0),
    });
    let mut deps = assembly.dependencies();
    deps.maintenance = archive.clone();
    let services = new(deps, wake.clone()).unwrap();
    services
        .bind_ops(assembly.ops.clone(), fixture_store(), ops_fixtures::live())
        .unwrap();
    let app = routes(services.clone());
    let wake = Worker::start(wake);
    let audit = Worker::start(assembly.ops.audit.clone());
    timeout(DEADLINE, services.wait_ready(&CancellationToken::new()))
        .await
        .unwrap()
        .unwrap();
    subscribe(&app).await;
    wire(
        &app,
        "POST",
        "/api/wake/create",
        Some(wake_fixtures::session("target", "other")),
        StatusCode::OK,
    )
    .await;
    let maintenance = Worker::start(services.operational().unwrap().maintenance.clone());
    timeout(DEADLINE, archive.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    maintenance.stop.cancel();
    timeout(DEADLINE, archive.draining.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(!maintenance.task.is_finished());
    assert_eq!(
        assembly
            .reads
            .number("SELECT count(*) FROM wake_trigger WHERE state = 'active'")
            .await,
        2
    );
    archive.commit.add_permits(1);
    maintenance.join().await;
    wake.stop().await;
    assert_eq!(
        assembly
            .reads
            .number("SELECT count(*) FROM wake_trigger WHERE state = 'canceled'")
            .await,
        2
    );
    assert_eq!(
        assembly
            .reads
            .number("SELECT count(*) FROM wake_trigger WHERE state = 'active'")
            .await,
        0
    );
    timeout(DEADLINE, assembly.ops.audit.shutdown())
        .await
        .unwrap()
        .unwrap();
    audit.join().await;
    assembly.memory.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabled_memory_workers_need_no_history_root_and_cannot_be_assembled_twice() {
    let temp = tempfile::tempdir().unwrap();
    let paths = crate::boundary::config::Paths {
        core: temp.path().join("core"),
        sessions: temp.path().join("sessions"),
    };
    let stop = CancellationToken::new();
    let config = ops_fixtures::config_from(
        json!({"memory":{"index_history":false,"dream_idle_seconds":null}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let owned = open_service_storage(config.clone(), paths.clone(), stop.clone())
        .await
        .unwrap();
    let storage = owned.storage();
    let memory = owned.memory();
    tokio::fs::remove_dir(&paths.sessions).await.unwrap();
    let reads = wake_fixtures::FileDb::read_only(&paths.core.join("wing.db"));
    let ops = Ops::new(
        config.clone(),
        storage.db.clone(),
        reads,
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let sessions = wake_fixtures::Sessions::standard();
    let dependencies = || ServiceDependencies {
        config: config.clone(),
        database: storage.db.clone(),
        history: storage.history.clone(),
        provider: Arc::new(ops_fixtures::UnusedPorts),
        wake_sessions: sessions.clone(),
        maintenance: Arc::new(ops_fixtures::MaintenanceSessions {
            evicted: Semaphore::new(0),
            archived: Semaphore::new(0),
            flushed: false.into(),
        }),
        memory: memory.port.clone(),
    };
    let terminal = Arc::new(UnusedTerminal);
    let assembly = || ServiceAssembly {
        storage: owned.clone(),
        cache: crate::provider::cache_ledger(storage.db.clone()),
        ops: ops.clone(),
        metrics_source: ops_fixtures::live(),
        terminals: Some(terminal.clone()),
    };
    let wake = new_wake(config.clone(), storage.db.clone()).unwrap();
    let taken = new_wake(config.clone(), storage.db.clone()).unwrap();
    taken.attach_sessions(sessions.clone()).unwrap();
    let result = assemble(dependencies(), taken, assembly()).await;
    assert_eq!(result.err().unwrap().kind, ErrorKind::Conflict);
    let services = assemble(dependencies(), wake, assembly()).await.unwrap();
    let bound = services.operational().unwrap();
    assert_eq!(
        bound
            .maintenance
            .bind_terminals(terminal.clone())
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let other_wake = new_wake(config.clone(), storage.db.clone()).unwrap();
    let result = assemble(dependencies(), other_wake, assembly()).await;
    assert_eq!(result.err().unwrap().kind, ErrorKind::Conflict);
    let workers = services.memory_workers().unwrap();
    assert!(workers.trace().is_none());
    let sample = request(&routes(services.clone()), "GET", "/metrics", None).await;
    assert_eq!(sample.0, StatusCode::OK);
    assert!(
        !sample
            .1
            .lines()
            .any(|line| line.starts_with("wing_memory_trace_attribution_ratio{"))
    );
    assert!(
        sample
            .1
            .lines()
            .any(|line| line == "wing_dream_started_total 0")
    );
    let stop_workers = CancellationToken::new();
    let task = tokio::spawn({
        let stop = stop_workers.clone();
        async move { services.memory_workers().unwrap().run(stop).await }
    });
    assert!(!task.is_finished());
    stop_workers.cancel();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

struct UnusedTerminal;

#[async_trait]
impl TerminalReaper for UnusedTerminal {
    async fn reap(&self, _: Duration, _: &CancellationToken) -> Result<()> {
        panic!("construction must leave terminal maintenance stopped")
    }
}

#[tokio::test]
async fn trace_only_services_stop_reporting_admission_ready_after_join() {
    let temp = tempfile::tempdir().unwrap();
    let paths = crate::boundary::config::Paths {
        core: temp.path().join("core"),
        sessions: temp.path().join("sessions"),
    };
    let config = ops_fixtures::config_from(
        json!({"memory":{"index_history":true,"dream_idle_seconds":null}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let cancel = CancellationToken::new();
    let owned = open_service_storage(config.clone(), paths.clone(), cancel.child_token())
        .await
        .unwrap();
    let storage = owned.storage();
    let reads = wake_fixtures::FileDb::read_only(&paths.core.join("wing.db"));
    let ops = Ops::new(
        config.clone(),
        storage.db.clone(),
        reads,
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let wake = new_wake(config.clone(), storage.db.clone()).unwrap();
    let sessions = wake_fixtures::Sessions::standard();
    let deps = ServiceDependencies {
        config,
        database: storage.db.clone(),
        history: storage.history.clone(),
        provider: Arc::new(ops_fixtures::UnusedPorts),
        wake_sessions: sessions,
        maintenance: Arc::new(ops_fixtures::MaintenanceSessions {
            evicted: Semaphore::new(0),
            archived: Semaphore::new(0),
            flushed: false.into(),
        }),
        memory: owned.memory().port.clone(),
    };
    let binding = ServiceAssembly {
        storage: owned.clone(),
        cache: crate::provider::cache_ledger(storage.db.clone()),
        ops: ops.clone(),
        metrics_source: ops_fixtures::live(),
        terminals: None,
    };
    let services = assemble(deps, wake.clone(), binding).await.unwrap();
    let wake = Worker::start(wake);
    let audit = Worker::start(ops.audit.clone());
    let trace_stop = CancellationToken::new();
    let trace = tokio::spawn({
        let services = services.clone();
        let stop = trace_stop.clone();
        async move { services.memory_workers().unwrap().run(stop).await }
    });
    timeout(DEADLINE, services.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    trace_stop.cancel();
    timeout(DEADLINE, trace).await.unwrap().unwrap().unwrap();
    let unavailable = timeout(DEADLINE, services.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(unavailable.kind, ErrorKind::Unavailable);
    assert!(unavailable.detail.contains("Trace"));
    wake.stop().await;
    ops.audit.shutdown().await.unwrap();
    audit.join().await;
    owned.memory().shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}
