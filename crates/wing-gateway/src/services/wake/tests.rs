use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use flate2::read::GzDecoder;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinHandle,
};
use tower::ServiceExt;

use crate::boundary::{config::ConfigSnapshot, services::WakeDelivery, storage::SqliteJob};

use super::*;

const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct NoConfig;

impl ConfigSource for NoConfig {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        panic!("Wake has no configuration switch")
    }
}

pub(in crate::services) struct FileDb {
    conn: Arc<Mutex<Connection>>,
    pub(in crate::services) offline: AtomicBool,
    drop_receipt: AtomicBool,
    drop_write_receipt: AtomicBool,
    written: Notify,
}

impl FileDb {
    pub(in crate::services) fn open(path: &Path) -> Arc<Self> {
        Self::with_flags(path, rusqlite::OpenFlags::default())
    }

    pub(in crate::services) fn read_only(path: &Path) -> Arc<Self> {
        Self::with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    }

    fn with_flags(path: &Path, flags: rusqlite::OpenFlags) -> Arc<Self> {
        let conn = Connection::open_with_flags(path, flags).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u8>(0))
                .unwrap(),
            8
        );
        Arc::new(Self {
            conn: Arc::new(Mutex::new(conn)),
            offline: AtomicBool::new(false),
            drop_receipt: AtomicBool::new(false),
            drop_write_receipt: AtomicBool::new(false),
            written: Notify::new(),
        })
    }

    pub(in crate::services) async fn sql(&self, sql: &'static str) {
        self.execute(
            Box::new(move |conn| {
                conn.execute_batch(sql).unwrap();
                Ok(())
            }),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    }

    pub(in crate::services) async fn number(&self, sql: &'static str) -> i64 {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            conn.lock()
                .unwrap()
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        })
        .await
        .unwrap()
    }
}

#[async_trait]
impl Database for FileDb {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "test DB job was canceled",
            ));
        }
        if self.offline.load(Ordering::Acquire) {
            return Err(unavailable("wing.db fixture marked offline"));
        }
        let conn = self.conn.clone();
        let written = tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock().unwrap();
            let before = conn.total_changes();
            job(&mut conn)?;
            Ok::<_, GatewayError>(conn.total_changes() != before)
        })
        .await
        .unwrap()?;
        if written {
            self.written.notify_waiters();
        }
        if self.drop_receipt.swap(false, Ordering::AcqRel)
            || (written && self.drop_write_receipt.swap(false, Ordering::AcqRel))
        {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "test DB dropped its execution receipt",
            ));
        }
        Ok(())
    }
}

pub(in crate::services) struct Gate {
    target: String,
    pub(in crate::services) entered: Notify,
    release: Semaphore,
    after_admission: bool,
}

impl Gate {
    pub(in crate::services) fn new(target: &str, after_admission: bool) -> Arc<Self> {
        Arc::new(Self {
            target: target.to_owned(),
            entered: Notify::new(),
            release: Semaphore::new(0),
            after_admission,
        })
    }
}

#[derive(Default)]
pub(in crate::services) struct Sessions {
    states: Mutex<HashMap<String, WakeSessionState>>,
    pub(in crate::services) delivered: Mutex<Vec<WakeDelivery>>,
    pub(in crate::services) gate: Mutex<Option<Arc<Gate>>>,
    state_gate: Mutex<Option<Arc<Gate>>>,
    reenter_archive: Mutex<Option<Weak<WakeService>>>,
    state_reads: AtomicU64,
    fail_states: AtomicBool,
}

impl Sessions {
    pub(in crate::services) fn standard() -> Arc<Self> {
        let sessions = Arc::new(Self::default());
        for sid in ["source", "target", "other", "leaf", "cold", "middle"] {
            sessions.set(
                sid,
                WakeSessionState::Live {
                    will_run_again: false,
                },
            );
        }
        sessions.set("archived", WakeSessionState::Archived);
        sessions
    }

    pub(in crate::services) fn set(&self, sid: &str, state: WakeSessionState) {
        self.states.lock().unwrap().insert(sid.to_owned(), state);
    }

    fn read(&self, sid: &str) -> WakeSessionState {
        self.states
            .lock()
            .unwrap()
            .get(sid)
            .copied()
            .unwrap_or(WakeSessionState::Missing)
    }

    fn contents(&self) -> Vec<String> {
        self.delivered
            .lock()
            .unwrap()
            .iter()
            .map(|wake| wake.content.clone())
            .collect()
    }
}

#[async_trait]
impl WakeSessions for Sessions {
    async fn state(&self, sid: &str, cancel: &CancellationToken) -> Result<WakeSessionState> {
        self.state_reads.fetch_add(1, Ordering::Relaxed);
        if self.fail_states.load(Ordering::Acquire) {
            return Err(unavailable("test state port unavailable"));
        }
        let state = self.read(sid);
        let gate = self
            .state_gate
            .lock()
            .unwrap()
            .clone()
            .filter(|gate| gate.target == sid);
        if let Some(gate) = gate {
            gate.entered.notify_one();
            tokio::select! {
                permit = gate.release.acquire() => permit.unwrap().forget(),
                () = cancel.cancelled() => return Err(GatewayError::new(ErrorKind::Cancelled, "test state read canceled")),
            }
        }
        Ok(state)
    }

    async fn deliver(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
        let gate = self
            .gate
            .lock()
            .unwrap()
            .clone()
            .filter(|gate| gate.target == wake.session_id);
        let reenter = self
            .reenter_archive
            .lock()
            .unwrap()
            .take()
            .and_then(|wake| wake.upgrade());
        if let Some(service) = reenter {
            self.set(&wake.session_id, WakeSessionState::Archived);
            service.cancel_for_session(&wake.session_id, cancel).await?;
        }
        if let Some(gate) = &gate
            && !gate.after_admission
        {
            gate.entered.notify_one();
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(GatewayError::new(ErrorKind::Cancelled, "test admission canceled")),
                permit = gate.release.acquire() => permit.unwrap().forget(),
            }
        }
        if cancel.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "test admission canceled",
            ));
        }
        match self.read(&wake.session_id) {
            WakeSessionState::Missing => return Err(not_found("session disappeared")),
            WakeSessionState::Archived => {
                return Err(GatewayError::new(
                    ErrorKind::SessionArchived,
                    "session archived",
                ));
            }
            WakeSessionState::Live { .. } => self.delivered.lock().unwrap().push(wake),
        }
        if let Some(gate) = &gate
            && gate.after_admission
        {
            gate.entered.notify_one();
            gate.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

struct Running {
    service: Arc<WakeService>,
    stop: CancellationToken,
    task: JoinHandle<Result<()>>,
}

impl Running {
    async fn launch(db: Arc<FileDb>, sessions: &Arc<Sessions>) -> Self {
        let service = new_wake(Arc::new(NoConfig), db).unwrap();
        service.attach_sessions(sessions.clone()).unwrap();
        Self::start(service).await
    }

    async fn start(service: Arc<WakeService>) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn({
            let service = service.clone();
            let stop = stop.clone();
            async move { service.run(stop).await }
        });
        tokio::time::timeout(TIMEOUT, service.wait_started(&stop))
            .await
            .unwrap()
            .unwrap();
        Self {
            service,
            stop,
            task,
        }
    }

    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(TIMEOUT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!self.service.running.load(Ordering::Acquire));
    }
}

fn file_fixture() -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wing.db");
    let mut bytes = Vec::new();
    GzDecoder::new(&include_bytes!("fixtures/wing.db.gz")[..])
        .read_to_end(&mut bytes)
        .unwrap();
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    (dir, path)
}

pub(super) async fn empty_db() -> (TempDir, Arc<FileDb>) {
    let (dir, path) = file_fixture();
    let db = FileDb::open(&path);
    db.sql("DELETE FROM wake_trigger").await;
    (dir, db)
}

pub(in crate::services) fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/wire.json")).unwrap()
}

pub(in crate::services) fn signal(key: &str, sid: &str) -> WakeSignal {
    let mut fields = fixture()[key].as_object().unwrap().clone();
    let take = |name, fields: &mut crate::boundary::Document| {
        fields
            .shift_remove(name)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    };
    let event = Event {
        kind: take("type", &mut fields),
        session_id: Some(sid.to_owned()),
        request_id: take("request_id", &mut fields),
        created_at: take("created_at", &mut fields).parse().unwrap(),
        uuid: fields
            .shift_remove("uuid")
            .map(|value| value.as_str().unwrap().to_owned()),
        fields: {
            fields.shift_remove("session_id");
            fields
        },
    };
    if key == "ask" {
        WakeSignal::Ask(event)
    } else {
        WakeSignal::TurnResult(event)
    }
}

async fn emit(service: &WakeService, key: &str, sid: &str) {
    service
        .accept(signal(key, sid), &CancellationToken::new())
        .await
        .unwrap();
}

async fn request(
    service: &Arc<WakeService>,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = match body {
        Some(body) => Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => Request::get(path).body(Body::empty()),
    }
    .unwrap();
    let response = tokio::time::timeout(TIMEOUT, service.routes().oneshot(req))
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 32 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn create(service: &Arc<WakeService>, body: Value) -> Value {
    let (status, response) = request(service, "/api/wake/create", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    response
}

pub(in crate::services) fn session(source: &str, target: &str) -> Value {
    json!({"kind":"session", "source_session_id":source, "target_session_id":target})
}

async fn row(service: &Arc<WakeService>, id: i64) -> Value {
    let (status, listing) = request(service, "/api/wake/list?all=true", None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    listing["wakes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

async fn until_row(
    service: &Arc<WakeService>,
    id: i64,
    condition: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let row = row(service, id).await;
            if condition(&row) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

fn id(wake: &Value) -> i64 {
    wake["wake"]["id"].as_i64().unwrap()
}

fn run_in_timezone(test: &str, zone: &str) -> bool {
    if std::env::var("TZ").ok().as_deref() == Some(zone) {
        return false;
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("services::wake::tests::{test}")])
        .env("TZ", zone)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    true
}

#[test]
fn spec_and_envelopes_match_base_serialization() {
    if run_in_timezone("spec_and_envelopes_match_base_serialization", "UTC") {
        return;
    }
    let base = fixture();
    assert_eq!(
        envelope::session(signal("ask", "source")).unwrap(),
        base["ask_envelope"]
    );
    assert_eq!(
        envelope::session(signal("done", "source")).unwrap(),
        base["done_envelope"]
    );
    assert_eq!(
        envelope::timer("in:1s", 1, "cold one-shot"),
        base["timer_envelope"]
    );
    for (raw, expected) in base["specs"].as_object().unwrap() {
        assert_eq!(
            spec::Spec::parse(raw).unwrap().text().unwrap(),
            *expected,
            "{raw}"
        );
    }
    for raw in [
        "every:0s",
        "at:2027-03-01T09:70",
        "at:2027-03-01T9:00",
        "daily:24:00",
        "in:2h 15m",
        "In:1s",
        "in:999999999999999999d",
    ] {
        let result = spec::Spec::parse(raw).and_then(|spec| spec.schedule(spec::now_ms()));
        assert!(result.is_err(), "{raw}");
    }
    assert_eq!(
        spec::Spec::parse("daily:7:05")
            .unwrap()
            .schedule(1_767_251_100_000)
            .unwrap(),
        1_767_337_500_000
    );
}

#[tokio::test]
async fn base_migrated_file_reopens_compensates_and_realigns() {
    if run_in_timezone("base_migrated_file_reopens_compensates_and_realigns", "UTC") {
        return;
    }
    let (_dir, path) = file_fixture();
    let db = FileDb::open(&path);
    let sessions = Sessions::standard();
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    assert!(service.run(CancellationToken::new()).await.is_err());
    service.attach_sessions(sessions.clone()).unwrap();
    assert!(service.attach_sessions(sessions.clone()).is_err());
    assert_eq!(
        request(&service, "/api/wake/list?all=true", None).await.1,
        fixture()["list"]
    );
    assert!(sessions.contents().is_empty());
    assert_eq!(sessions.state_reads.load(Ordering::Relaxed), 0);
    let start = spec::now_ms();
    let run = Running::start(service).await;
    let done = until_row(&run.service, 2, |row| row["state"] == "done").await;
    assert_eq!(done["fire_count"], 1);
    assert!(done["next_fire_at"].is_null());
    let recurring = until_row(&run.service, 3, |row| {
        row["next_fire_at"].as_str().unwrap()
            >= spec::local_iso(start + 3_600_000).unwrap().as_str()
    })
    .await;
    assert_eq!(recurring["fire_count"], 0);
    assert_eq!(
        sessions.contents(),
        vec![fixture()["timer_envelope"].as_str().unwrap()]
    );
    {
        let deliveries = sessions.delivered.lock().unwrap();
        assert_eq!(deliveries[0].session_id, "cold");
        assert!(deliveries[0].origin_session_id.is_none());
        assert_eq!(deliveries[0].request_id.len(), 32);
    }
    assert_eq!(sessions.state_reads.load(Ordering::Relaxed), 0);
    assert_eq!(
        db.number("SELECT remaining_done FROM wake_trigger WHERE id=2")
            .await,
        0
    );
    run.stop().await;
    drop(db);
    let reopened = FileDb::open(&path);
    let run = Running::launch(reopened, &sessions).await;
    assert_eq!(row(&run.service, 2).await, done);
    assert_eq!(row(&run.service, 3).await, recurring);
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
    if let Some(path_out) = std::env::var_os("WING_WAKE_EXPORT_DB") {
        std::fs::copy(path, path_out).unwrap();
    }
}

#[tokio::test]
async fn schema_errors_conflicts_and_idempotent_cancel_match_base() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    let base = &fixture();
    let first = create(service, session("source", "target")).await;
    let keys: Vec<_> = first["wake"].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        base["first"]["wake"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    for (path, body, code, sample) in [
        (
            "/api/wake/create",
            Some(session("source", "source")),
            400,
            "self",
        ),
        (
            "/api/wake/create",
            Some(
                json!({"kind":"session","source_session_id":"target","target_session_id":"source","cycle_guard":true}),
            ),
            409,
            "cycle",
        ),
        ("/api/wake/cancel", Some(json!({"id":500})), 404, "missing"),
        (
            "/api/wake/create",
            Some(session("source", "archived")),
            404,
            "archived",
        ),
        (
            "/api/wake/create",
            Some(json!({"kind":"bogus","target_session_id":"target"})),
            422,
            "kind",
        ),
        ("/api/wake/list?all=unknown", None, 422, "all"),
    ] {
        assert_eq!(
            request(service, path, body).await,
            (
                StatusCode::from_u16(code).unwrap(),
                base["errors"][sample].clone()
            )
        );
    }
    for (body, error_part) in [
        (
            json!({"kind":"session","target_session_id":"target"}),
            "source_session_id",
        ),
        (
            json!({"kind":"session","target_session_id":"target","source_session_id":"source","spec":"in:5m"}),
            "spec only",
        ),
        (
            json!({"kind":"session","target_session_id":"target","source_session_id":"source","on_events":""}),
            "must not be empty",
        ),
        (
            json!({"kind":"session","target_session_id":"target","source_session_id":"source","on_events":"done,no"}),
            "unknown on_events",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","prompt":"p"}),
            "requires a spec",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","spec":"in:1s"}),
            "requires a prompt",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","spec":"in:1s","prompt":"p","times":1}),
            "times only",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","spec":"every:1s","prompt":"p","times":0}),
            "times must",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","spec":"daily:07:05","prompt":"p","cycle_guard":true}),
            "cycle_guard",
        ),
        (
            json!({"kind":"timer","target_session_id":"target","source_session_id":"source","spec":"every:1d","prompt":"p"}),
            "does not take source",
        ),
    ] {
        let (status, error) = request(service, "/api/wake/create", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert!(
            error["detail"].as_str().unwrap().contains(error_part),
            "{error}"
        );
    }
    let create = request(
        service,
        "/api/wake/create",
        Some(json!({"kind":"timer","target_session_id":"target","times":"many"})),
    )
    .await;
    assert_eq!(create.0, StatusCode::UNPROCESSABLE_ENTITY);
    for expected in [&base["cancel"], &base["noop"]] {
        assert_eq!(
            request(service, "/api/wake/cancel", Some(json!({"id":id(&first)}))).await,
            (StatusCode::OK, expected.clone())
        );
    }
    assert_eq!(
        request(service, "/api/wake/list?all=off", None).await.1,
        json!({"wakes":[]})
    );
    assert_eq!(db.number("SELECT count(*) FROM wake_trigger").await, 1);
    run.stop().await;
}

#[tokio::test]
async fn refresh_deduplicates_without_erasing_prompt_or_done_budget() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    let created = create(service, json!({"kind":"session","source_session_id":"source","target_session_id":"target","times":"2.0","on_events":"ASK, done,,ask","prompt":"  verbatim  "})).await;
    let (left, right) = tokio::join!(
        create(service, session("source", "target")),
        create(service, session("source", "target"))
    );
    let wake_id = id(&created);
    assert_eq!(left, right);
    assert_eq!(id(&left), wake_id);
    assert_eq!(left["created"], false);
    assert_eq!(left["wake"]["on_events"], "done,ask");
    assert_eq!(left["wake"]["prompt"], "  verbatim  ");
    emit(service, "ask", "source").await;
    emit(service, "done", "source").await;
    emit(service, "done", "source").await;
    emit(service, "done", "source").await;
    let done = until_row(service, wake_id, |row| row["state"] == "done").await;
    assert_eq!(done["fire_count"], 3);
    assert_eq!(
        db.number("SELECT remaining_done FROM wake_trigger").await,
        0
    );
    run.stop().await;
    let messages = sessions.delivered.lock().unwrap();
    assert_eq!(messages.len(), 3);
    let ids: HashSet<_> = messages.iter().map(|message| &message.request_id).collect();
    assert_eq!(ids.len(), 3);
    for message in messages.iter() {
        assert_eq!(message.origin_session_id.as_deref(), Some("source"));
        assert_eq!(message.content, "  verbatim  ");
    }
}

#[tokio::test]
async fn ask_bypasses_quiescence_and_reverse_graph_uses_only_active_done_edges() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let service = &run.service;
    let wake = create(service, session("source", "target")).await;
    let child = create(service, session("middle", "source")).await;
    create(service, session("leaf", "middle")).await;
    create(service, json!({"kind":"session","source_session_id":"other","target_session_id":"source","on_events":"ask"})).await;
    for sid in ["leaf", "other"] {
        sessions.set(
            sid,
            WakeSessionState::Live {
                will_run_again: true,
            },
        );
    }
    emit(service, "done", "source").await;
    emit(service, "ask", "source").await;
    let active = until_row(service, id(&wake), |row| row["fire_count"] == 1).await;
    assert_eq!(active["state"], "active");
    assert_eq!(
        sessions.contents(),
        vec![fixture()["ask_envelope"].as_str().unwrap()]
    );
    sessions.set(
        "source",
        WakeSessionState::Live {
            will_run_again: true,
        },
    );
    emit(service, "done", "source").await;
    emit(service, "ask", "source").await;
    until_row(service, id(&wake), |row| row["fire_count"] == 2).await;
    let mut metrics = String::new();
    service.write_metrics(&mut metrics);
    assert!(metrics.contains("wing_wake_held_total 2"), "{metrics}");
    let _ = request(service, "/api/wake/cancel", Some(json!({"id":id(&child)}))).await;
    sessions.set(
        "source",
        WakeSessionState::Live {
            will_run_again: false,
        },
    );
    emit(service, "done", "source").await;
    let done = until_row(service, id(&wake), |row| row["state"] == "done").await;
    assert_eq!(done["fire_count"], 3);
    assert_eq!(
        sessions.contents().last().unwrap(),
        fixture()["done_envelope"].as_str().unwrap()
    );
    run.stop().await;
}

#[tokio::test]
async fn guarded_edges_follow_ask_transitively_but_explicit_cycles_converge() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let service = &run.service;
    let ask = create(service, json!({"kind":"session","source_session_id":"source","target_session_id":"middle","on_events":"ask"})).await;
    create(service, session("middle", "target")).await;
    let guarded = json!({"kind":"session","source_session_id":"target","target_session_id":"source","cycle_guard":true});
    assert_eq!(
        request(service, "/api/wake/create", Some(guarded.clone()))
            .await
            .0,
        StatusCode::CONFLICT
    );
    let reverse = create(service, session("target", "source")).await;
    let (_, conflict) = request(service, "/api/wake/create", Some(guarded.clone())).await;
    assert!(
        conflict["detail"]
            .as_str()
            .unwrap()
            .ends_with("existing subscription stays armed")
    );
    create(service, session("source", "target")).await;
    emit(service, "done", "target").await;
    until_row(service, id(&reverse), |row| row["state"] == "done").await;
    let _ = request(service, "/api/wake/cancel", Some(json!({"id":id(&ask)}))).await;
    let other = request(service, "/api/wake/create", Some(guarded)).await;
    assert_eq!(other.0, StatusCode::CONFLICT);
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
}

#[tokio::test]
async fn cancel_revokes_pending_admission_and_preserves_already_accepted_count() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    for after_admission in [false, true] {
        let gate = Gate::new("target", after_admission);
        *sessions.gate.lock().unwrap() = Some(gate.clone());
        let wake = create(&run.service, session("source", "target")).await;
        emit(&run.service, "done", "source").await;
        tokio::time::timeout(TIMEOUT, gate.entered.notified())
            .await
            .unwrap();
        let canceled = request(
            &run.service,
            "/api/wake/cancel",
            Some(json!({"id":id(&wake)})),
        )
        .await;
        assert_eq!(
            canceled,
            (StatusCode::OK, json!({"ok":true,"canceled":true}))
        );
        gate.release.add_permits(1);
        until_row(&run.service, id(&wake), |row| {
            row["fire_count"] == i64::from(after_admission)
        })
        .await;
        assert_eq!(row(&run.service, id(&wake)).await["state"], "canceled");
    }
    run.stop().await;
    assert_eq!(sessions.contents().len(), 1);
}

#[tokio::test]
async fn archive_in_delivery_does_not_wait_on_it_and_cancels_both_directions() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let incoming = create(&run.service, session("source", "target")).await;
    let outgoing = create(&run.service, session("target", "other")).await;
    let timer = create(
        &run.service,
        json!({"kind":"timer","target_session_id":"target","spec":"in:1d","prompt":"later"}),
    )
    .await;
    *sessions.reenter_archive.lock().unwrap() = Some(Arc::downgrade(&run.service));
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&incoming), |row| {
        row["state"] == "canceled"
    })
    .await;
    for wake in [incoming, outgoing, timer] {
        let row = row(&run.service, id(&wake)).await;
        assert_eq!(row["state"], "canceled");
        assert_eq!(row["fire_count"], 0);
        assert!(row["next_fire_at"].is_null());
    }
    run.stop().await;
    assert!(sessions.contents().is_empty());
}

#[tokio::test]
async fn archive_invalidates_registration_with_a_pre_archive_state_snapshot() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let gate = Gate::new("target", false);
    *sessions.state_gate.lock().unwrap() = Some(gate.clone());
    let create = tokio::spawn({
        let service = run.service.clone();
        async move {
            request(
                &service,
                "/api/wake/create",
                Some(session("source", "target")),
            )
            .await
        }
    });
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    sessions.set("target", WakeSessionState::Archived);
    assert_eq!(
        run.service
            .cancel_for_session("target", &CancellationToken::new())
            .await
            .unwrap(),
        0
    );
    gate.release.add_permits(1);
    assert_eq!(create.await.unwrap().0, StatusCode::NOT_FOUND);
    assert_eq!(db.number("SELECT count(*) FROM wake_trigger").await, 0);
    run.stop().await;
}

#[tokio::test]
async fn rejected_targets_fail_without_charging_and_do_not_block_other_targets() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let blocked = create(&run.service, session("source", "target")).await;
    let sibling = create(&run.service, session("source", "other")).await;
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    sessions.set("target", WakeSessionState::Missing);
    sessions.fail_states.store(true, Ordering::Release);
    emit(&run.service, "done", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    until_row(&run.service, id(&sibling), |row| row["state"] == "done").await;
    gate.release.add_permits(1);
    let failed = until_row(&run.service, id(&blocked), |row| row["state"] == "failed").await;
    assert_eq!(failed["fire_count"], 0);
    assert_eq!(failed["last_error"], "LookupError: session disappeared");
    run.stop().await;
}

#[tokio::test]
async fn lost_fire_write_stalls_then_explicit_refresh_rearms() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    db.sql("CREATE TRIGGER fail_fire BEFORE UPDATE OF fire_count ON wake_trigger BEGIN SELECT RAISE(ABORT,'write blocked'); END").await;
    let wake = create(service, session("source", "target")).await;
    emit(service, "done", "source").await;
    tokio::time::timeout(TIMEOUT, async {
        while !service.local().stalled.contains(&id(&wake)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    emit(service, "done", "source").await;
    emit(service, "ask", "source").await;
    assert_eq!(row(service, id(&wake)).await["fire_count"], 0);
    assert_eq!(sessions.contents().len(), 1);
    db.sql("DROP TRIGGER fail_fire").await;
    let refreshed = create(service, session("source", "target")).await;
    assert_eq!(id(&refreshed), id(&wake));
    assert_eq!(refreshed["created"], false);
    emit(service, "done", "source").await;
    until_row(service, id(&wake), |row| row["state"] == "done").await;
    run.stop().await;
    assert_eq!(sessions.contents().len(), 2);
}

#[tokio::test]
async fn failed_archive_write_leaves_a_visible_failure_and_blocks_timer() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    let timer = create(
        service,
        json!({"kind":"timer","target_session_id":"target","spec":"in:1s","prompt":"deny"}),
    )
    .await;
    db.sql("CREATE TRIGGER deny_cancel BEFORE UPDATE OF state ON wake_trigger WHEN NEW.state='canceled' BEGIN SELECT RAISE(ABORT,'deny'); END").await;
    let failed = request(service, "/api/wake/cancel", Some(json!({"id":id(&timer)}))).await;
    assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(service.error_counts()[0], ("write_lost", 1));
    assert_eq!(row(service, id(&timer)).await["state"], "active");
    assert!(
        service
            .cancel_for_session("target", &CancellationToken::new())
            .await
            .is_err()
    );
    assert!(service.local().archives.contains_key("target"));
    db.sql("UPDATE wake_trigger SET next_fire_at_ms=0 WHERE kind='timer'")
        .await;
    let excluded = HashSet::from(["target".to_owned()]);
    assert!(
        service
            .store
            .timer_batch(HashSet::new(), excluded, &CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    db.sql("DROP TRIGGER deny_cancel").await;
    assert_eq!(
        service
            .cancel_for_session("target", &CancellationToken::new())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(service, id(&timer)).await["state"], "canceled");
    run.stop().await;
    assert!(sessions.contents().is_empty());
}

#[tokio::test]
async fn unavailable_and_unconfirmed_db_operations_stay_distinct_from_absence() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    db.offline.store(true, Ordering::Release);
    let (status, error) = request(
        &run.service,
        "/api/wake/create",
        Some(session("source", "target")),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(error["detail"].as_str().unwrap().contains("wing.db"));
    assert_eq!(
        request(&run.service, "/api/wake/cancel", Some(json!({"id":101})))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(&run.service, "/api/wake/list", None).await,
        (StatusCode::OK, json!({"wakes":[]}))
    );
    run.stop().await;
    db.offline.store(false, Ordering::Release);
    db.drop_receipt.store(true, Ordering::Release);
    let store = Store::new(db);
    let error = store
        .cancel(101, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
}

#[tokio::test]
async fn concentrated_asks_cross_handoff_count_bytes_and_depth_in_order() {
    let (_dir, db) = empty_db().await;
    db.sql("INSERT INTO wake_trigger(kind,target_session_id,source_session_id,remaining_done,created_at_ms)
            VALUES('session','target','source',1,1),('session','other','leaf',1,1)").await;
    let sessions = Sessions::standard();
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let mut questions = Vec::new();
    let mut nested = Value::Null;
    for _ in 0..40 {
        nested = Value::Array(vec![nested]);
    }
    for index in 0..270 {
        let WakeSignal::Ask(mut event) = signal("ask", "source") else {
            unreachable!()
        };
        let size = if index == 0 { 600 * 1024 } else { 64 * 1024 };
        let text = format!("question {index} {}", "x".repeat(size));
        event
            .fields
            .insert("tool_call_id".into(), json!(format!("call-{index}")));
        event.fields.insert(
            "questions".into(),
            json!([{"question": &text, "metadata": &nested}]),
        );
        questions.push(text);
        service
            .accept(WakeSignal::Ask(event), &CancellationToken::new())
            .await
            .unwrap();
    }
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::start(service).await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    emit(&run.service, "done", "leaf").await;
    until_row(&run.service, 2, |row| row["state"] == "done").await;
    assert_eq!(row(&run.service, 1).await["fire_count"], 0);
    assert_eq!(sessions.delivered.lock().unwrap().len(), 1);
    gate.release.add_permits(questions.len());
    committed_writes(
        &db,
        "SELECT fire_count FROM wake_trigger WHERE id=1",
        questions.len() as i64,
    )
    .await;
    assert_eq!(row(&run.service, 1).await["fire_count"], questions.len());
    assert_eq!(
        db.number("SELECT remaining_done FROM wake_trigger WHERE id=1")
            .await,
        1
    );
    {
        let deliveries = sessions.delivered.lock().unwrap();
        assert_eq!(deliveries.len(), questions.len() + 1);
        let mut requests = HashSet::new();
        for (index, (wake, question)) in deliveries[1..].iter().zip(questions).enumerate() {
            assert_eq!(wake.origin_session_id.as_deref(), Some("source"));
            assert!(requests.insert(&wake.request_id));
            assert!(
                wake.content
                    .contains(&format!("tool_call_id=call-{index})"))
            );
            assert!(wake.content.contains(&question));
        }
    }
    run.stop().await;
}

#[tokio::test]
async fn concentrated_live_events_each_consume_quota_once() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let mut registrations = Vec::new();
    for idx in 0..24 {
        let source = format!("load-{idx}");
        sessions.set(
            &source,
            WakeSessionState::Live {
                will_run_again: false,
            },
        );
        let wake = create(&run.service, session(&source, "target")).await;
        registrations.push((source, id(&wake)));
    }
    for (source, _) in &registrations {
        emit(&run.service, "done", source).await;
        emit(&run.service, "done", source).await;
    }
    for (_, wake) in &registrations {
        let done = until_row(&run.service, *wake, |row| row["state"] == "done").await;
        assert_eq!(done["fire_count"], 1);
    }
    run.stop().await;
    let messages = sessions.delivered.lock().unwrap();
    assert_eq!(messages.len(), registrations.len());
    let originals: HashSet<_> = messages
        .iter()
        .map(|message| message.origin_session_id.as_deref().unwrap())
        .collect();
    assert_eq!(originals.len(), registrations.len());
}

#[tokio::test]
async fn recurring_timer_exhausts_quota_and_stops_after_storage_failure() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let timer = create(&run.service, json!({"kind":"timer","target_session_id":"cold","spec":"every:1s","times":2,"prompt":"recur"})).await;
    let done = until_row(&run.service, id(&timer), |row| row["state"] == "done").await;
    assert_eq!(done["fire_count"], 2);
    assert!(done["next_fire_at"].is_null());
    db.sql("CREATE TRIGGER fail_fire BEFORE UPDATE OF fire_count ON wake_trigger BEGIN SELECT RAISE(ABORT,'no commit'); END").await;
    let stalled = create(
        &run.service,
        json!({"kind":"timer","target_session_id":"cold","spec":"at:2000-01-01","prompt":"stall"}),
    )
    .await;
    tokio::time::timeout(TIMEOUT, async {
        while !run.service.local().stalled.contains(&id(&stalled)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row(&run.service, id(&stalled)).await["fire_count"], 0);
    run.stop().await;
    assert_eq!(
        sessions.contents(),
        vec![
            "[wing] scheduled wake (every:1s, #1)\n\nrecur",
            "[wing] scheduled wake (every:1s, #2)\n\nrecur",
            "[wing] scheduled wake (at:2000-01-01T00:00:00, #1)\n\nstall",
        ]
    );
}

#[test]
fn empty_and_incomplete_envelopes_do_not_invent_results() {
    let WakeSignal::TurnResult(mut done) = signal("done", "source") else {
        panic!()
    };
    done.fields.insert("result".to_owned(), json!("  \n"));
    assert!(
        envelope::session(WakeSignal::TurnResult(done.clone()))
            .unwrap()
            .contains("Last message:\n(no text)")
    );
    done.fields.shift_remove("duration_ms");
    assert!(envelope::session(WakeSignal::TurnResult(done)).is_err());
    let WakeSignal::Ask(mut ask) = signal("ask", "source") else {
        panic!()
    };
    ask.fields.insert("questions".to_owned(), json!([]));
    assert!(
        envelope::session(WakeSignal::Ask(ask.clone()))
            .unwrap()
            .contains("Question:\n- (no text)")
    );
    ask.fields.insert(
        "questions".to_owned(),
        json!([{"id":"topic","question":"What topic?"}]),
    );
    assert!(
        envelope::session(WakeSignal::Ask(ask.clone()))
            .unwrap()
            .contains("-p \"topic: <answer>\"")
    );
    ask.fields.shift_remove("tool_call_id");
    assert!(envelope::session(WakeSignal::Ask(ask)).is_err());
}

#[tokio::test]
async fn canceled_handoff_stays_suppressed_when_failed_state_write_is_rejected() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    db.sql("CREATE TRIGGER deny_failure BEFORE UPDATE OF state ON wake_trigger WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT,'deny failure'); END").await;
    let token = CancellationToken::new();
    token.cancel();
    let canceled = run
        .service
        .accept(signal("done", "source"), &token)
        .await
        .unwrap_err();
    assert_eq!(canceled.kind, ErrorKind::Cancelled);
    let again = run
        .service
        .accept(signal("done", "source"), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(again.kind, ErrorKind::Unavailable);
    assert_eq!(row(&run.service, id(&wake)).await["state"], "active");
    db.sql("DROP TRIGGER deny_failure").await;
    let failure = until_row(&run.service, id(&wake), |row| row["state"] == "failed").await;
    assert_eq!(failure["last_error"], "wake signal handoff canceled");
    run.stop().await;
    assert!(sessions.contents().is_empty());
}

#[tokio::test]
async fn malformed_signal_and_corrupt_persisted_schedule_settle_independently() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    let wake = create(service, session("source", "target")).await;
    let WakeSignal::Ask(mut ask) = signal("ask", "source") else {
        panic!()
    };
    ask.fields.shift_remove("tool_call_id");
    service
        .accept(WakeSignal::Ask(ask), &CancellationToken::new())
        .await
        .unwrap();
    let failure = until_row(service, id(&wake), |row| row["state"] == "failed").await;
    assert_eq!(
        failure["last_error"],
        "wake signal has incomplete envelope fields"
    );
    let timer = create(
        service,
        json!({"kind":"timer","target_session_id":"target","spec":"in:99m","prompt":"test"}),
    )
    .await;
    db.sql("UPDATE wake_trigger SET spec='bad', next_fire_at_ms=0 WHERE kind='timer'")
        .await;
    service.timers_changed.notify_one();
    let failure = until_row(service, id(&timer), |row| row["state"] == "failed").await;
    assert!(
        failure["last_error"]
            .as_str()
            .unwrap()
            .contains("invalid wake spec")
    );
    assert!(failure["next_fire_at"].is_null());
    run.stop().await;
    assert!(sessions.contents().is_empty());
}

#[tokio::test]
async fn stopping_scheduler_cancels_pending_timer_without_denying_restart() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("cold", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db.clone(), &sessions).await;
    let timer = create(&run.service, json!({"kind":"timer","target_session_id":"cold","spec":"at:2000-01-01","prompt":"after restart"})).await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    let service = run.service.clone();
    run.stop().await;
    assert_eq!(row(&service, id(&timer)).await["state"], "active");
    assert!(sessions.contents().is_empty());
    assert_eq!(
        request(&service, "/api/wake/cancel", Some(json!({"id":id(&timer)})))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        service
            .accept(signal("ask", "source"), &CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    *sessions.gate.lock().unwrap() = None;
    let run = Running::launch(db, &sessions).await;
    let done = until_row(&run.service, id(&timer), |row| row["state"] == "done").await;
    assert_eq!(done["fire_count"], 1);
    run.stop().await;
    assert_eq!(sessions.contents().len(), 1);
}

#[tokio::test]
async fn wire_rejects_malformed_bodies_and_keeps_base_coercions() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let service = &run.service;
    for (body, status, detail) in [
        ("".to_owned(), 422, "Field required"),
        ("{".to_owned(), 422, "JSON decode error"),
        (
            "[]".to_owned(),
            422,
            "Input should be a valid dictionary or object to extract fields from",
        ),
        (
            r#"{"kind":"session","target_session_id":5}"#.to_owned(),
            422,
            "Input should be a valid string",
        ),
        ("x".repeat(513 * 1024), 422, "JSON decode error"),
    ] {
        let request = Request::post("/api/wake/create")
            .body(Body::from(body))
            .unwrap();
        let response = service.routes().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), status);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(value["detail"], detail, "{value}");
    }
    let prompt = "x".repeat(2 * 1024 * 1024 + 1);
    let large = create(
        service,
        json!({"kind":"timer","target_session_id":"target","spec":"in:5m","prompt":prompt}),
    )
    .await;
    assert_eq!(large["wake"]["prompt"], prompt);
    let wake = create(service, json!({"kind":"session","source_session_id":"source","target_session_id":"target","cycle_guard":"yes","times":1.0})).await;
    let cancel = request(
        service,
        "/api/wake/cancel",
        Some(json!({"id":id(&wake).to_string()})),
    )
    .await;
    assert_eq!(cancel, (StatusCode::OK, json!({"ok":true,"canceled":true})));
    let request = request(
        service,
        "/api/wake/create",
        Some(json!({"kind":"session","target_session_id":"target","cycle_guard":null})),
    )
    .await;
    assert_eq!(request.0, StatusCode::UNPROCESSABLE_ENTITY);
    run.stop().await;
}

async fn wait_for(check: impl Fn() -> bool) {
    tokio::time::timeout(TIMEOUT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    })
    .await
    .unwrap();
}

async fn result_text(service: &WakeService, sid: &str, text: &str) {
    let WakeSignal::TurnResult(mut event) = signal("done", sid) else {
        unreachable!()
    };
    event.fields.insert("result".to_owned(), json!(text));
    let mut transferred = false;
    service
        .accept_done(event, &CancellationToken::new(), &mut || transferred = true)
        .await
        .unwrap();
    assert!(transferred);
}

#[tokio::test]
async fn latest_same_source_done_wins_before_first_dispatch_and_respects_activation() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("other", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db, &sessions).await;
    create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"other","on_events":"ask"})).await;
    let first = create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"target","on_events":"done"})).await;
    let recurring = create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"leaf","on_events":"done","times":2})).await;
    emit(&run.service, "ask", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    let first_claim = run
        .service
        .try_operation(&[Resource::Trigger(id(&first))])
        .unwrap();
    result_text(&run.service, "source", "obsolete done").await;
    let middle = create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"middle","on_events":"done"})).await;
    result_text(&run.service, "source", "latest done").await;
    let late = create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"cold","on_events":"done"})).await;
    drop(first_claim);
    gate.release.add_permits(1);
    for wake in [first, middle] {
        let row = until_row(&run.service, id(&wake), |row| row["state"] == "done").await;
        assert_eq!(row["fire_count"], 1);
    }
    assert_eq!(row(&run.service, id(&late)).await["fire_count"], 0);
    let row = until_row(&run.service, id(&recurring), |row| row["state"] == "done").await;
    assert_eq!(row["fire_count"], 2);
    let messages = sessions.contents();
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages
            .iter()
            .filter(|body| body.contains("latest done"))
            .count(),
        3,
        "{messages:?}"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|body| body.contains("obsolete done"))
            .count(),
        1,
        "{messages:?}"
    );
    run.stop().await;
}

#[tokio::test]
async fn latest_same_source_done_wins_while_the_claim_reads_sqlite() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let entered = Arc::new(Notify::new());
    let (release, wait) = std::sync::mpsc::channel();
    let reply = entered.clone();
    db.execute(
        Box::new(move |conn| {
            let mut wait = Some(wait);
            conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(
                    ctx.action,
                    AuthAction::Read {
                        table_name: "wake_trigger",
                        column_name: "created_at_ms"
                    }
                ) && let Some(wait) = wait.take()
                {
                    reply.notify_one();
                    if wait.recv_timeout(TIMEOUT).is_err() {
                        return Authorization::Deny;
                    }
                }
                Authorization::Allow
            }))
            .unwrap();
            Ok(())
        }),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    result_text(&run.service, "source", "obsolete claim").await;
    tokio::time::timeout(TIMEOUT, entered.notified())
        .await
        .unwrap();
    result_text(&run.service, "source", "latest claim").await;
    release.send(()).unwrap();
    let final_row = until_row(&run.service, id(&wake), |row| row["state"] == "done").await;
    assert_eq!(final_row["fire_count"], 1);
    let messages = sessions.contents();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("latest claim"), "{messages:?}");
    run.stop().await;
}

#[tokio::test]
async fn pending_downstream_admission_holds_done_until_integrated_or_revoked() {
    for downstream_accepted in [true, false] {
        let (_dir, db) = empty_db().await;
        let sessions = Sessions::standard();
        let gate = Gate::new("middle", false);
        *sessions.gate.lock().unwrap() = Some(gate.clone());
        let run = Running::launch(db, &sessions).await;
        let root = create(&run.service, session("middle", "target")).await;
        let child = create(&run.service, session("leaf", "middle")).await;
        result_text(&run.service, "leaf", "child complete").await;
        tokio::time::timeout(TIMEOUT, gate.entered.notified())
            .await
            .unwrap();
        result_text(&run.service, "middle", "middle early").await;
        wait_for(|| run.service.metrics.held.load(Ordering::Acquire) != 0).await;
        assert_eq!(row(&run.service, id(&root)).await["fire_count"], 0);
        assert!(sessions.contents().is_empty());
        if downstream_accepted {
            sessions.set(
                "middle",
                WakeSessionState::Live {
                    will_run_again: true,
                },
            );
            gate.release.add_permits(1);
            until_row(&run.service, id(&child), |row| row["state"] == "done").await;
            sessions.set(
                "middle",
                WakeSessionState::Live {
                    will_run_again: false,
                },
            );
            result_text(&run.service, "middle", "middle integrated").await;
        } else {
            let (_, cancel) = request(
                &run.service,
                "/api/wake/cancel",
                Some(json!({"id":id(&child)})),
            )
            .await;
            assert_eq!(cancel["canceled"], true);
        }
        let final_row = until_row(&run.service, id(&root), |row| row["state"] == "done").await;
        assert_eq!(final_row["fire_count"], 1);
        run.stop().await;
        let messages = sessions.delivered.lock().unwrap();
        let upstream = messages
            .iter()
            .filter(|wake| wake.session_id == "target")
            .collect::<Vec<_>>();
        assert_eq!(upstream.len(), 1);
        let latest = if downstream_accepted {
            "middle integrated"
        } else {
            "middle early"
        };
        assert!(
            upstream[0].content.contains(latest),
            "{}",
            upstream[0].content
        );
    }
}

#[tokio::test]
async fn pending_done_work_in_an_explicit_cycle_converges() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let first = create(&run.service, session("source", "target")).await;
    let second = create(&run.service, session("target", "source")).await;
    emit(&run.service, "done", "source").await;
    emit(&run.service, "done", "target").await;
    for wake in [first, second] {
        until_row(&run.service, id(&wake), |row| row["state"] == "done").await;
    }
    run.stop().await;
    assert_eq!(sessions.contents().len(), 2);
}

#[tokio::test]
async fn stopping_session_dispatch_revokes_unaccepted_work_and_settles_admitted_work() {
    for accepted in [false, true] {
        let (_dir, db) = empty_db().await;
        let sessions = Sessions::standard();
        let gate = Gate::new("target", accepted);
        *sessions.gate.lock().unwrap() = Some(gate.clone());
        let run = Running::launch(db, &sessions).await;
        let wake = create(&run.service, session("source", "target")).await;
        emit(&run.service, "done", "source").await;
        tokio::time::timeout(TIMEOUT, gate.entered.notified())
            .await
            .unwrap();
        emit(&run.service, "done", "source").await;
        let later = create(&run.service, session("source", "other")).await;
        let service = run.service.clone();
        let close = tokio::spawn(run.stop());
        wait_for(|| service.signals.is_closed()).await;
        if accepted {
            assert!(!close.is_finished());
            assert_eq!(sessions.contents().len(), 1);
            gate.release.add_permits(1);
        }
        tokio::time::timeout(TIMEOUT, close).await.unwrap().unwrap();
        let lost = row(&service, id(&wake)).await;
        assert_eq!(lost["state"], "failed");
        assert_eq!(lost["fire_count"], i64::from(accepted));
        assert_eq!(sessions.contents().len(), usize::from(accepted));
        assert_eq!(row(&service, id(&later)).await["state"], "active");
    }
}

#[tokio::test]
async fn lost_signal_revokes_combined_claim_and_old_loss_cannot_fail_new_registration() {
    for (pending, lost) in [("ask", "done"), ("done", "ask")] {
        let (_dir, db) = empty_db().await;
        let sessions = Sessions::standard();
        let gate = Gate::new("target", false);
        *sessions.gate.lock().unwrap() = Some(gate.clone());
        let run = Running::launch(db.clone(), &sessions).await;
        let old = create(&run.service, session("source", "target")).await;
        db.sql("CREATE TRIGGER deny_lost BEFORE UPDATE OF state ON wake_trigger WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT,'deny lost'); END").await;
        emit(&run.service, pending, "source").await;
        tokio::time::timeout(TIMEOUT, gate.entered.notified())
            .await
            .unwrap();
        match signal(lost, "source") {
            WakeSignal::Ask(_) => run.service.report_rejected_ask("source").unwrap(),
            WakeSignal::TurnResult(event) => run.service.report_rejected_done(&event).unwrap(),
        }
        wait_for(|| run.service.local().in_flight.is_empty()).await;
        assert_eq!(row(&run.service, id(&old)).await["state"], "active");
        assert!(sessions.contents().is_empty());
        let blocked = request(
            &run.service,
            "/api/wake/create",
            Some(session("source", "target")),
        )
        .await;
        assert_eq!(blocked.0, StatusCode::SERVICE_UNAVAILABLE);
        db.sql("DROP TRIGGER deny_lost").await;
        let new = create(&run.service, session("source", "target")).await;
        assert!(id(&new) > id(&old));
        assert_eq!(row(&run.service, id(&old)).await["state"], "failed");
        assert_eq!(row(&run.service, id(&new)).await["state"], "active");
        run.stop().await;
        assert!(sessions.contents().is_empty());
    }
}

#[tokio::test]
async fn late_subscription_sees_only_asks_accepted_after_its_activation() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db, &sessions).await;
    let old = create(&run.service, session("source", "target")).await;
    emit(&run.service, "ask", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    emit(&run.service, "ask", "source").await;
    let new = create(&run.service, session("source", "other")).await;
    gate.release.add_permits(2);
    until_row(&run.service, id(&old), |row| row["fire_count"] == 2).await;
    assert_eq!(row(&run.service, id(&new)).await["fire_count"], 0);
    *sessions.gate.lock().unwrap() = None;
    emit(&run.service, "ask", "source").await;
    until_row(&run.service, id(&new), |row| row["fire_count"] == 1).await;
    run.stop().await;
    assert_eq!(
        sessions
            .delivered
            .lock()
            .unwrap()
            .iter()
            .filter(|delivery| delivery.session_id == "other")
            .count(),
        1
    );
}

#[test]
fn daylight_saving_gap_and_both_folds_match_base() {
    if run_in_timezone(
        "daylight_saving_gap_and_both_folds_match_base",
        "America/New_York",
    ) {
        return;
    }
    let base = fixture();
    for row in base["dst"]["daily"].as_array().unwrap() {
        let spec = spec::Spec::parse(row[0].as_str().unwrap()).unwrap();
        assert_eq!(
            spec.schedule(row[1].as_i64().unwrap()).unwrap(),
            row[2].as_i64().unwrap(),
            "{row}"
        );
    }
    for row in base["dst"]["at"].as_array().unwrap() {
        let spec = spec::Spec::parse(row[0].as_str().unwrap()).unwrap();
        assert_eq!(spec.schedule(0).unwrap(), row[1].as_i64().unwrap(), "{row}");
    }
}

#[tokio::test]
async fn unrelated_large_graph_preserves_quiescence_of_a_small_branch() {
    let (_dir, db) = empty_db().await;
    db.sql("WITH RECURSIVE range(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM range WHERE n<17000)
        INSERT INTO wake_trigger(id,kind,source_session_id,target_session_id,created_at_ms)
        SELECT 100+n,'session','unrelated-source-'||n,'unrelated-target-'||n,0 FROM range;
        INSERT INTO wake_trigger(id,kind,source_session_id,target_session_id,remaining_done,created_at_ms)
        VALUES(1,'session','middle','target',1,0),(2,'session','leaf','middle',1,0);").await;
    let sessions = Sessions::standard();
    sessions.set(
        "leaf",
        WakeSessionState::Live {
            will_run_again: true,
        },
    );
    let run = Running::launch(db.clone(), &sessions).await;
    emit(&run.service, "done", "middle").await;
    wait_for(|| run.service.metrics.held.load(Ordering::Acquire) > 0).await;
    assert_eq!(
        db.number("SELECT fire_count FROM wake_trigger WHERE id=1")
            .await,
        0
    );
    assert!(sessions.contents().is_empty());
    run.stop().await;
}

#[tokio::test]
async fn list_all_returns_full_history_including_an_oversized_row() {
    let (_dir, db) = empty_db().await;
    db.sql(
        "WITH RECURSIVE range(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM range WHERE n<4300)
        INSERT INTO wake_trigger(kind,target_session_id,state,prompt,created_at_ms)
        SELECT 'timer','target','canceled',replace(hex(zeroblob(CASE WHEN n=4300 THEN 600000 ELSE 1150 END)),'0','a'),0 FROM range;",
    )
    .await;
    let service = new_wake(Arc::new(NoConfig), db).unwrap();
    let (status, history) = request(&service, "/api/wake/list?all=true", None).await;
    assert_eq!(status, StatusCode::OK);
    let history = history["wakes"].as_array().unwrap();
    assert_eq!(history.len(), 4300);
    for (offset, wake) in history.iter().enumerate() {
        assert_eq!(wake["id"], 4300 - offset as u64);
        assert_eq!(
            wake["prompt"].as_str().unwrap().len(),
            if offset == 0 { 1_200_000 } else { 2300 }
        );
    }
    assert_eq!(
        request(&service, "/api/wake/list", None).await.1,
        json!({"wakes":[]})
    );
}

#[tokio::test]
async fn uncertain_committed_cancel_revokes_inflight_admission_and_retry_is_idempotent() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    emit(&run.service, "done", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    db.drop_write_receipt.store(true, Ordering::Release);
    let first = request(
        &run.service,
        "/api/wake/cancel",
        Some(json!({"id":id(&wake)})),
    )
    .await;
    assert_eq!(first.0, StatusCode::SERVICE_UNAVAILABLE);
    wait_for(|| run.service.local().in_flight.is_empty()).await;
    gate.release.add_permits(1);
    let retry = request(
        &run.service,
        "/api/wake/cancel",
        Some(json!({"id":id(&wake)})),
    )
    .await;
    assert_eq!(retry, (StatusCode::OK, json!({"ok":true,"canceled":false})));
    let canceled = row(&run.service, id(&wake)).await;
    assert_eq!(canceled["state"], "canceled");
    assert_eq!(canceled["fire_count"], 0);
    run.stop().await;
    assert!(sessions.contents().is_empty());
}

#[tokio::test]
async fn startup_with_a_directory_for_wing_db_leaves_wake_disarmed() {
    struct DirectoryDb(std::path::PathBuf);
    #[async_trait]
    impl Database for DirectoryDb {
        async fn execute(&self, job: SqliteJob, _cancel: &CancellationToken) -> Result<()> {
            let path = self.0.clone();
            tokio::task::spawn_blocking(move || {
                let mut conn = Connection::open(path).map_err(|error| GatewayError {
                    source: Some(error.into()),
                    ..unavailable("wing.db path is unusable")
                })?;
                job(&mut conn)
            })
            .await
            .unwrap()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wing.db");
    std::fs::create_dir(&path).unwrap();
    let sessions = Sessions::standard();
    let service = new_wake(Arc::new(NoConfig), Arc::new(DirectoryDb(path.clone()))).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(service).await;
    assert!(run.service.local().disabled);
    let cancel = CancellationToken::new();
    assert_eq!(
        run.service
            .accept(signal("done", "source"), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    run.service
        .accept(signal("ask", "source"), &cancel)
        .await
        .unwrap();
    run.service.report_rejected_ask("source").unwrap();
    assert!(sessions.contents().is_empty());
    assert_eq!(
        run.service.error_counts(),
        [("write_lost", 0), ("dispatch_failed", 0)]
    );
    assert_eq!(
        request(
            &run.service,
            "/api/wake/create",
            Some(session("source", "target"))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(&run.service, "/api/wake/cancel", Some(json!({"id":1})))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(&run.service, "/api/wake/list", None).await.1,
        json!({"wakes":[]})
    );
    assert!(run.service.local().losses.is_empty());
    assert!(path.is_dir());
    run.stop().await;
}

#[tokio::test]
async fn missing_fields_and_non_json_media_match_base_errors() {
    let (_dir, db) = empty_db().await;
    let service = new_wake(Arc::new(NoConfig), db).unwrap();
    let (status, missing) = request(&service, "/api/wake/create", Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(missing, fixture()["errors"]["required"]);
    let request = Request::post("/api/wake/cancel")
        .header("content-type", "text/plain")
        .body(Body::from(r#"{"id":1}"#))
        .unwrap();
    let response = service.routes().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let media: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(media, fixture()["errors"]["media"]);
}

#[tokio::test]
async fn queued_downstream_done_holds_its_parent_before_any_claim() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let parent = create(&run.service, json!({"kind":"session","source_session_id":"middle","target_session_id":"target","on_events":"done"})).await;
    let child = create(&run.service, json!({"kind":"session","source_session_id":"leaf","target_session_id":"middle","on_events":"done"})).await;
    let ask = create(&run.service, json!({"kind":"session","source_session_id":"middle","target_session_id":"cold","on_events":"ask"})).await;
    let child_claim = run
        .service
        .try_operation(&[Resource::Trigger(id(&child))])
        .unwrap();
    emit(&run.service, "done", "leaf").await;
    result_text(&run.service, "middle", "premature result").await;
    wait_for(|| run.service.metrics.held.load(Ordering::Acquire) == 1).await;
    emit(&run.service, "ask", "middle").await;
    let notified = until_row(&run.service, id(&ask), |row| row["fire_count"] == 1).await;
    assert_eq!(notified["state"], "active");
    assert!(sessions.contents()[0].contains("waiting for your answer"));
    assert!(!run.service.local().in_flight.contains_key(&id(&child)));
    assert_eq!(row(&run.service, id(&parent)).await["fire_count"], 0);
    sessions.set(
        "middle",
        WakeSessionState::Live {
            will_run_again: true,
        },
    );
    drop(child_claim);
    until_row(&run.service, id(&child), |row| row["state"] == "done").await;
    sessions.set(
        "middle",
        WakeSessionState::Live {
            will_run_again: false,
        },
    );
    result_text(&run.service, "middle", "latest result").await;
    until_row(&run.service, id(&parent), |row| row["state"] == "done").await;
    run.stop().await;
    let deliveries = sessions.delivered.lock().unwrap();
    let root: Vec<_> = deliveries
        .iter()
        .filter(|wake| wake.session_id == "target")
        .collect();
    assert_eq!(root.len(), 1);
    assert!(root[0].content.contains("latest result"));
}

#[tokio::test]
async fn rejected_ask_revokes_pending_delivery_and_settles_before_shutdown() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db.clone(), &sessions).await;
    let combined = create(&run.service, session("source", "target")).await;
    let done_only = create(
        &run.service,
        json!({
            "kind":"session", "target_session_id":"other", "source_session_id":"source", "on_events":"done"
        }),
    )
    .await;
    emit(&run.service, "ask", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    let rejected = run.service.clone();
    rejected.report_rejected_ask("source").unwrap();
    run.stop().await;
    assert_eq!(
        rejected.report_rejected_ask("source").unwrap_err().kind,
        ErrorKind::Unavailable
    );
    let reopened = Running::launch(db, &sessions).await;
    let failed = row(&reopened.service, id(&combined)).await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["last_error"], "Ask rejected before Wake handoff");
    assert_eq!(failed["fire_count"], 0);
    assert_eq!(
        row(&reopened.service, id(&done_only)).await["state"],
        "active"
    );
    let late = create(&reopened.service, session("source", "other")).await;
    let WakeSignal::Ask(stale) = signal("ask", "source") else {
        unreachable!()
    };
    assert_eq!(
        reopened
            .service
            .accept_ask(stale, &CancellationToken::new(), &|| false)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert_eq!(row(&reopened.service, id(&late)).await["state"], "active");
    assert!(sessions.contents().is_empty());
    reopened.stop().await;
}

#[tokio::test]
async fn stalled_wake_admission_allows_another_source_and_reports_loss_write_on_stop() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", false);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db.clone(), &sessions).await;
    let slow = create(&run.service, session("source", "target")).await;
    let peer = create(&run.service, session("leaf", "other")).await;
    emit(&run.service, "ask", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    let start = Instant::now();
    emit(&run.service, "done", "leaf").await;
    let peer = until_row(&run.service, id(&peer), |row| row["state"] == "done").await;
    assert_eq!(peer["fire_count"], 1);
    assert_eq!(row(&run.service, id(&slow)).await["fire_count"], 0);
    eprintln!(
        "Wake peer settled in {:?} with first admission held",
        start.elapsed()
    );
    db.sql("CREATE TRIGGER denied BEFORE UPDATE OF state ON wake_trigger WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT,'denied'); END").await;
    assert_eq!(
        run.service.report_rejected_ask("").unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    run.service.report_rejected_ask("source").unwrap();
    run.stop.cancel();
    let failure = tokio::time::timeout(TIMEOUT, run.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert!(run.service.error_counts()[0].1 > 0);
    assert_eq!(sessions.contents().len(), 1);
}

#[tokio::test]
async fn archive_with_lost_committed_receipt_allows_registration_after_restore() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let incoming = create(&run.service, session("source", "target")).await;
    let outgoing = create(&run.service, session("target", "other")).await;
    sessions.set("target", WakeSessionState::Archived);
    db.drop_write_receipt.store(true, Ordering::Release);
    let already_cancelled = CancellationToken::new();
    already_cancelled.cancel();
    assert_eq!(
        run.service
            .cancel_for_session("target", &already_cancelled)
            .await
            .unwrap(),
        2
    );
    assert_eq!(row(&run.service, id(&incoming)).await["state"], "canceled");
    assert_eq!(row(&run.service, id(&outgoing)).await["state"], "canceled");
    assert_eq!(run.service.error_counts()[0].1, 1);
    sessions.set(
        "target",
        WakeSessionState::Live {
            will_run_again: false,
        },
    );
    let active = create(&run.service, session("source", "target")).await;
    assert_ne!(id(&incoming), id(&active));
    emit(&run.service, "done", "source").await;
    assert_eq!(
        until_row(&run.service, id(&active), |row| row["state"] == "done").await["fire_count"],
        1
    );
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
}

#[tokio::test]
async fn cold_archive_receipt_fences_only_affected_wakes_without_consuming_unverified_work() {
    let (directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let first = Running::launch(db.clone(), &sessions).await;
    let incoming = create(&first.service, session("source", "target")).await;
    let outgoing = create(&first.service, session("target", "other")).await;
    let timer = create(
        &first.service,
        json!({"kind":"timer","target_session_id":"target","spec":"in:1d","prompt":"old"}),
    )
    .await;
    let sibling = create(&first.service, session("source", "other")).await;
    db.sql(
        "CREATE TRIGGER rollback_archive BEFORE UPDATE OF state ON wake_trigger
        WHEN NEW.state='canceled' BEGIN SELECT RAISE(ROLLBACK, 'archive rollback'); END",
    )
    .await;
    sessions.set("target", WakeSessionState::Archived);
    assert!(first.service.cancel_session_wakes("target").await.is_err());
    first.stop().await;
    drop(db);

    let db = FileDb::open(&directory.path().join("wing.db"));
    db.sql("DROP TRIGGER rollback_archive; UPDATE wake_trigger SET next_fire_at_ms=0 WHERE kind='timer'").await;
    let restarted = Running::launch(db.clone(), &sessions).await;
    assert!(!restarted.service.local().disabled);
    assert!(matches!(
        restarted.service.local().archives.get("target"),
        Some(ArchiveFence::Unverified)
    ));
    assert_eq!(restarted.service.error_counts()[1], ("dispatch_failed", 1));
    emit(&restarted.service, "done", "source").await;
    until_row(&restarted.service, id(&sibling), |value| {
        value["state"] == "done"
    })
    .await;
    for wake in [incoming, outgoing, timer] {
        let pending = row(&restarted.service, id(&wake)).await;
        assert_eq!(pending["state"], "active");
        assert_eq!(pending["fire_count"], 0);
    }
    assert!(
        restarted
            .service
            .cancel_session_wakes("target")
            .await
            .is_err()
    );
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation")
            .await,
        1
    );
    assert_eq!(sessions.contents().len(), 1);
    restarted.stop().await;
}

#[tokio::test]
async fn corrupted_archive_cutoff_disarms_wake_and_preserves_the_receipt() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let first = Running::launch(db.clone(), &sessions).await;
    let wake = create(&first.service, session("source", "target")).await;
    first.stop().await;
    let store = Store::new(db.clone());
    store
        .remember_archive(&ArchiveCancellation::new("target", Uuid::new_v4()))
        .await
        .unwrap();
    db.sql(
        "PRAGMA ignore_check_constraints=ON;
        UPDATE wake_archive_cancellation SET through_id=-1;
        PRAGMA ignore_check_constraints=OFF",
    )
    .await;
    let restarted = Running::launch(db.clone(), &sessions).await;
    assert!(restarted.service.local().startup_disabled);
    assert_eq!(row(&restarted.service, id(&wake)).await["state"], "active");
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation")
            .await,
        1
    );
    restarted.stop().await;
}

#[tokio::test]
async fn startup_does_not_invent_archive_receipts_in_a_legacy_database() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let first = Running::launch(db.clone(), &sessions).await;
    let wake = create(&first.service, session("source", "target")).await;
    first.stop().await;
    sessions.set("source", WakeSessionState::Archived);
    sessions.set("target", WakeSessionState::Missing);
    let restarted = Running::launch(db.clone(), &sessions).await;
    assert!(!restarted.service.local().disabled);
    assert_eq!(row(&restarted.service, id(&wake)).await["state"], "active");
    assert_eq!(
        db.number("SELECT count(*) FROM sqlite_schema WHERE name='wake_archive_cancellation'")
            .await,
        0
    );
    restarted.stop().await;
}

#[tokio::test]
async fn stale_archive_command_does_not_touch_a_later_registration() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let first = create(&run.service, session("source", "target")).await;
    let generation = Uuid::new_v4();
    run.service
        .local()
        .archives
        .insert("target".into(), ArchiveFence::Confirmed(generation));
    assert_eq!(
        run.service
            .commit_archive("target".into(), generation)
            .await
            .unwrap(),
        1
    );
    let next = create(&run.service, session("source", "target")).await;
    assert_ne!(id(&first), id(&next));
    assert_eq!(
        run.service
            .commit_archive("target".into(), generation)
            .await
            .unwrap(),
        0
    );
    assert_eq!(row(&run.service, id(&next)).await["state"], "active");
    run.stop().await;
}

#[tokio::test]
async fn ignored_cancellation_update_does_not_remove_durable_receipt() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    db.sql(
        "CREATE TRIGGER ignore_cancel BEFORE UPDATE OF state ON wake_trigger
        WHEN NEW.state='canceled' BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    assert!(run.service.cancel_session_wakes("target").await.is_err());
    assert_eq!(row(&run.service, id(&wake)).await["state"], "active");
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation")
            .await,
        1
    );
    run.stop().await;
}

#[tokio::test]
async fn ignored_receipt_insert_or_delete_keeps_the_archive_fenced() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let store = Store::new(db.clone());
    store
        .remember_archive(&ArchiveCancellation::new("other", Uuid::new_v4()))
        .await
        .unwrap();
    db.sql(
        "CREATE TRIGGER ignore_archive_insert BEFORE INSERT ON wake_archive_cancellation
        BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    assert!(run.service.cancel_session_wakes("target").await.is_err());
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation WHERE session_id='target'")
            .await,
        0
    );
    db.sql(
        "DROP TRIGGER ignore_archive_insert;
        CREATE TRIGGER ignore_archive_delete BEFORE DELETE ON wake_archive_cancellation
        BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    assert!(run.service.cancel_session_wakes("target").await.is_err());
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation WHERE session_id='target'")
            .await,
        1
    );
    assert_eq!(row(&run.service, id(&wake)).await["state"], "active");
    db.sql("DROP TRIGGER ignore_archive_delete").await;
    assert_eq!(run.service.cancel_session_wakes("target").await.unwrap(), 1);
    assert_eq!(row(&run.service, id(&wake)).await["state"], "canceled");
    run.stop().await;
}

#[tokio::test]
async fn uncertain_wake_update_is_confirmed_with_the_original_cutoff() {
    let (_directory, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let first = create(&run.service, session("source", "target")).await;
    let generation = Uuid::new_v4();
    run.service
        .store
        .remember_archive(&ArchiveCancellation::new("target", generation))
        .await
        .unwrap();
    let later = create(&run.service, session("other", "target")).await;
    run.service
        .local()
        .archives
        .insert("target".into(), ArchiveFence::Confirmed(generation));
    db.drop_write_receipt.store(true, Ordering::Release);
    assert_eq!(
        run.service
            .commit_archive("target".into(), generation)
            .await
            .unwrap(),
        1
    );
    assert_eq!(run.service.error_counts()[0], ("write_lost", 1));
    assert_eq!(row(&run.service, id(&first)).await["state"], "canceled");
    assert_eq!(row(&run.service, id(&later)).await["state"], "active");
    run.stop().await;
}

#[tokio::test]
async fn verified_archive_replays_an_exact_legacy_receipt_and_keeps_completion_after_reopen() {
    let (dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let first = Running::launch(db.clone(), &sessions).await;
    let incoming = create(&first.service, session("source", "target")).await;
    let outgoing = create(&first.service, session("target", "other")).await;
    let cutoff = first
        .service
        .archive_wake_cutoff(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(cutoff, id(&outgoing));
    let operation = Uuid::new_v4();
    let legacy = ArchiveCancellation::new("target", operation);
    assert_eq!(
        first.service.store.remember_archive(&legacy).await.unwrap(),
        cutoff
    );
    let later = create(&first.service, session("leaf", "target")).await;
    first.stop().await;
    drop(db);

    let db = FileDb::open(&dir.path().join("wing.db"));
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let stop = CancellationToken::new();
    let startup = service.prepare_start(&stop).await.unwrap();
    assert!(matches!(
        service.local().archives.get("target"),
        Some(ArchiveFence::Unverified)
    ));
    for (sid, op, through) in [
        ("target", Uuid::new_v4(), cutoff),
        ("other", operation, cutoff),
        ("target", operation, cutoff - 1),
    ] {
        assert_eq!(
            service
                .replay_verified_archive(sid, op, through)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict
        );
    }
    assert_eq!(
        db.number("SELECT count(*) FROM wake_trigger WHERE state='active'")
            .await,
        3
    );
    assert_eq!(
        service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        2
    );
    assert!(!service.local().archives.contains_key("target"));
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation")
            .await,
        0
    );
    let ready = tokio::spawn({
        let service = service.clone();
        let stop = stop.clone();
        async move { service.run_prepared(stop, startup).await }
    });
    tokio::time::timeout(TIMEOUT, service.wait_started(&stop))
        .await
        .unwrap()
        .unwrap();
    for canceled in [incoming, outgoing] {
        assert_eq!(row(&service, id(&canceled)).await["state"], "canceled");
    }
    assert_eq!(row(&service, id(&later)).await["state"], "active");
    stop.cancel();
    tokio::time::timeout(TIMEOUT, ready)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(service);
    drop(db);

    let db = FileDb::open(&dir.path().join("wing.db"));
    let restarted = Running::launch(db, &sessions).await;
    let fresh = create(&restarted.service, session("source", "target")).await;
    assert_eq!(
        restarted
            .service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        restarted
            .service
            .cancel_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        restarted
            .service
            .replay_verified_archive("target", Uuid::new_v4(), cutoff)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        restarted
            .service
            .cancel_verified_archive("target", operation, id(&fresh))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(row(&restarted.service, id(&fresh)).await["state"], "active");
    assert_eq!(row(&restarted.service, id(&later)).await["state"], "active");
    restarted.stop().await;
}

#[tokio::test]
async fn verified_archive_retries_first_write_failure_from_the_caller_cutoff() {
    let (dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let first = Running::launch(db.clone(), &sessions).await;
    assert_eq!(first.service.cancel_session_wakes("cold").await.unwrap(), 0);
    let old = create(&first.service, session("source", "target")).await;
    let cutoff = first
        .service
        .archive_wake_cutoff(&CancellationToken::new())
        .await
        .unwrap();
    let later = create(&first.service, session("other", "target")).await;
    let operation = Uuid::new_v4();
    db.sql(
        "CREATE TRIGGER first_write_fails BEFORE INSERT ON wake_archive_cancellation
        BEGIN SELECT RAISE(ROLLBACK, 'receipt insert rolled back'); END",
    )
    .await;
    assert!(
        first
            .service
            .cancel_verified_archive("target", operation, cutoff)
            .await
            .is_err()
    );
    assert_eq!(
        first
            .service
            .cancel_verified_archive("target", Uuid::new_v4(), cutoff)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    for (sid, through) in [("target", id(&later)), ("other", cutoff)] {
        assert_eq!(
            first
                .service
                .cancel_verified_archive(sid, operation, through)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict,
        );
    }
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation")
            .await,
        0
    );
    assert_eq!(row(&first.service, id(&old)).await["state"], "active");
    first.stop().await;
    drop(db);

    let db = FileDb::open(&dir.path().join("wing.db"));
    db.sql("DROP TRIGGER first_write_fails").await;
    let restarted = Running::launch(db, &sessions).await;
    assert_eq!(
        restarted
            .service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        restarted
            .service
            .cancel_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(&restarted.service, id(&old)).await["state"], "canceled");
    assert_eq!(row(&restarted.service, id(&later)).await["state"], "active");
    restarted.stop().await;
}

#[tokio::test]
async fn verified_archive_settlement_requires_completion_and_recovers_a_lost_write_receipt() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let operation = Uuid::new_v4();
    let cutoff = run
        .service
        .archive_wake_cutoff(&CancellationToken::new())
        .await
        .unwrap();
    let archive = ArchiveCancellation::new("target", operation);
    assert!(matches!(
        run.service
            .store
            .remember_verified_archive(&archive, cutoff)
            .await
            .unwrap(),
        store::VerifiedArchive::Pending
    ));
    let seed = create(&run.service, session("source", "cold")).await;
    let seed_cutoff = run
        .service
        .archive_wake_cutoff(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        run.service
            .cancel_verified_archive("cold", Uuid::new_v4(), seed_cutoff)
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(&run.service, id(&seed)).await["state"], "canceled");
    db.sql(
        "CREATE TRIGGER ignore_completed BEFORE INSERT ON wake_archive_completed
        BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    assert!(
        run.service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .is_err()
    );
    assert_eq!(row(&run.service, id(&wake)).await["state"], "active");
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_cancellation WHERE session_id='target'")
            .await,
        1
    );
    db.sql("DROP TRIGGER ignore_completed").await;
    db.drop_write_receipt.store(true, Ordering::Release);
    assert_eq!(
        run.service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        1
    );
    assert_eq!(run.service.error_counts()[0], ("write_lost", 2));
    assert_eq!(row(&run.service, id(&wake)).await["state"], "canceled");
    run.stop().await;
}

#[tokio::test]
async fn verified_archive_concurrent_settlement_observes_one_completion() {
    let (dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let archive = ArchiveCancellation::new("target", Uuid::new_v4());
    let cutoff = run
        .service
        .archive_wake_cutoff(&CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(
        run.service
            .store
            .remember_verified_archive(&archive, cutoff)
            .await
            .unwrap(),
        store::VerifiedArchive::Pending
    ));
    let reopened = Store::new(FileDb::open(&dir.path().join("wing.db")));
    let (first, second) = tokio::join!(
        run.service.store.settle_archive(&archive, cutoff, true),
        reopened.settle_archive(&archive, cutoff, true),
    );
    assert_eq!((first.0.unwrap(), second.0.unwrap()), (1, 1));
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_completed")
            .await,
        1
    );
    assert_eq!(row(&run.service, id(&wake)).await["state"], "canceled");
    run.stop().await;
}

#[tokio::test]
async fn archive_freeze_revokes_both_prevalidated_registrations_and_keeps_the_cutoff() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let old = create(&run.service, session("source", "target")).await;
    let gate = Gate::new("target", false);
    *sessions.state_gate.lock().unwrap() = Some(gate.clone());
    let waiting = [("other", "target"), ("target", "leaf")].map(|(source, target)| {
        let service = run.service.clone();
        tokio::spawn(async move {
            request(&service, "/api/wake/create", Some(session(source, target))).await
        })
    });
    wait_for(|| run.service.local().checking.len() == 2).await;
    let cancel = CancellationToken::new();
    let operation = Uuid::new_v4();
    let cutoff = run
        .service
        .freeze_archive_registrations("target", operation, &cancel)
        .await
        .unwrap();
    assert_eq!(cutoff, id(&old));
    let unaffected = create(&run.service, session("source", "other")).await;
    assert!(id(&unaffected) > cutoff);
    assert_eq!(
        run.service
            .freeze_archive_registrations("target", operation, &cancel)
            .await
            .unwrap(),
        cutoff
    );
    assert_eq!(
        request(
            &run.service,
            "/api/wake/create",
            Some(session("target", "other"))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    gate.release.add_permits(2);
    for task in waiting {
        assert_eq!(task.await.unwrap().0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        run.service
            .release_rolled_back_archive("target", Uuid::new_v4(), cutoff)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        run.service
            .cancel_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(&run.service, id(&old)).await["state"], "canceled");
    assert_eq!(row(&run.service, id(&unaffected)).await["state"], "active");
    *sessions.state_gate.lock().unwrap() = None;
    let rolled_back = Uuid::new_v4();
    let bound = run
        .service
        .freeze_archive_registrations("target", rolled_back, &cancel)
        .await
        .unwrap();
    run.service
        .release_rolled_back_archive("target", rolled_back, bound)
        .await
        .unwrap();
    assert!(id(&create(&run.service, session("target", "other")).await) > bound);
    run.stop().await;
}

#[tokio::test]
async fn ignored_or_reverted_registration_and_cancel_writes_surface_errors() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let created = create(&run.service, session("source", "target")).await;
    db.sql("CREATE TRIGGER ignored_new BEFORE INSERT ON wake_trigger BEGIN SELECT RAISE(IGNORE); END;
        CREATE TRIGGER ignored_refresh BEFORE UPDATE OF prompt ON wake_trigger BEGIN SELECT RAISE(IGNORE); END;
        CREATE TRIGGER reverted_cancel AFTER UPDATE OF state ON wake_trigger WHEN NEW.state='canceled'
        BEGIN UPDATE wake_trigger SET state='active' WHERE id=NEW.id; END").await;
    for (path, body) in [
        ("/api/wake/create", session("other", "target")),
        ("/api/wake/create", session("source", "target")),
        ("/api/wake/cancel", json!({"id":id(&created)})),
    ] {
        assert_eq!(
            request(&run.service, path, Some(body)).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(
        db.number("SELECT count(*) FROM wake_trigger WHERE state='active'")
            .await,
        1
    );
    db.sql("DROP TRIGGER ignored_new; DROP TRIGGER ignored_refresh; DROP TRIGGER reverted_cancel")
        .await;
    let response = request(
        &run.service,
        "/api/wake/cancel",
        Some(json!({"id":id(&created)})),
    )
    .await;
    assert_eq!(
        response,
        (StatusCode::OK, json!({"ok":true,"canceled":true}))
    );
    assert_eq!(row(&run.service, id(&created)).await["state"], "canceled");
    run.stop().await;
}

#[tokio::test]
async fn ignored_failure_and_realign_leave_due_timers_stalled_while_neighbor_fires() {
    let (_dir, db) = empty_db().await;
    db.sql("INSERT INTO wake_trigger(kind,target_session_id,spec,next_fire_at_ms,prompt,remaining_done,created_at_ms)
        VALUES ('timer','target','in:1s',1,'one',1,0), ('timer','other','every:1h',2,'two',NULL,0),
               ('timer','cold','in:1s',3,'three',1,0);
        CREATE TRIGGER ignore_failed BEFORE UPDATE OF state ON wake_trigger WHEN OLD.id=1 AND NEW.state='failed'
          BEGIN SELECT RAISE(IGNORE); END;
        CREATE TRIGGER ignore_realign BEFORE UPDATE OF next_fire_at_ms ON wake_trigger WHEN OLD.id=2
          BEGIN SELECT RAISE(IGNORE); END").await;
    let sessions = Sessions::standard();
    sessions.set("target", WakeSessionState::Missing);
    let run = Running::launch(db.clone(), &sessions).await;
    until_row(&run.service, 3, |row| row["state"] == "done").await;
    wait_for(|| run.service.local().stalled.len() == 2).await;
    assert_eq!(run.service.metrics.timer_failed.load(Ordering::Relaxed), 1);
    assert_eq!(
        db.number("SELECT sum(next_fire_at_ms) FROM wake_trigger WHERE state='active'")
            .await,
        3
    );
    assert_eq!(sessions.contents().len(), 1);
    db.sql("DROP TRIGGER ignore_failed; DROP TRIGGER ignore_realign")
        .await;
    for wake in [1, 2] {
        assert_eq!(
            request(&run.service, "/api/wake/cancel", Some(json!({"id":wake})))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(row(&run.service, wake).await["state"], "canceled");
    }
    run.stop().await;
}

#[tokio::test]
async fn ignored_loss_retains_fence_until_matching_sqlite_rows_settle() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let unaffected = create(&run.service, session("other", "target")).await;
    db.sql(
        "CREATE TRIGGER ignore_loss BEFORE UPDATE OF state ON wake_trigger WHEN NEW.state='failed'
        BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    run.service.report_rejected_ask("source").unwrap();
    wait_for(|| run.service.metrics.write_lost.load(Ordering::Relaxed) > 0).await;
    assert_eq!(row(&run.service, id(&wake)).await["state"], "active");
    assert!(
        run.service
            .local()
            .losses
            .keys()
            .any(|scope| scope.source == "source")
    );
    emit(&run.service, "done", "other").await;
    until_row(&run.service, id(&unaffected), |row| row["state"] == "done").await;
    db.sql("DROP TRIGGER ignore_loss").await;
    until_row(&run.service, id(&wake), |row| row["state"] == "failed").await;
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
}

#[tokio::test]
async fn large_wake_neighborhoods_preserve_cycle_guard_and_quiescence() {
    let (_dir, db) = empty_db().await;
    db.sql("WITH RECURSIVE range(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM range WHERE n<4200)
        INSERT INTO wake_trigger(kind,source_session_id,target_session_id,created_at_ms)
        SELECT 'session','target','n-'||n,0 FROM range UNION ALL SELECT 'session','m-'||n,'middle',0 FROM range;").await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let guarded = request(&run.service, "/api/wake/create", Some(json!({"kind":"session","source_session_id":"source","target_session_id":"target","cycle_guard":true}))).await;
    assert_eq!(guarded.0, StatusCode::OK);
    assert_eq!(db.number("SELECT count(*) FROM wake_trigger").await, 8401);
    db.sql(
        "INSERT INTO wake_trigger(kind,source_session_id,target_session_id,created_at_ms)
            VALUES('session','n-1','source',0)",
    )
    .await;
    let cycle = request(&run.service, "/api/wake/create", Some(json!({"kind":"session","source_session_id":"source","target_session_id":"target","cycle_guard":true}))).await;
    assert_eq!(cycle.0, StatusCode::CONFLICT);
    assert_eq!(cycle.1["error"], "wake_cycle");
    assert_eq!(db.number("SELECT count(*) FROM wake_trigger").await, 8402);
    let excessive = create(&run.service, session("middle", "other")).await;
    let healthy = create(&run.service, session("source", "cold")).await;
    emit(&run.service, "done", "middle").await;
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&excessive), |row| row["state"] == "done").await;
    until_row(&run.service, id(&healthy), |row| row["state"] == "done").await;
    assert_eq!(sessions.contents().len(), 3);
    run.stop().await;
}

#[tokio::test]
async fn timers_refill_across_busy_target_pages_and_drain_the_admitted_claim() {
    let (_dir, db) = empty_db().await;
    db.sql("WITH RECURSIVE range(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM range WHERE n<70)
        INSERT INTO wake_trigger(kind,target_session_id,spec,next_fire_at_ms,prompt,remaining_done,created_at_ms)
        SELECT 'timer',CASE WHEN n<=34 THEN 'target' ELSE 'timer-'||n END,'in:1s',n,'ready',1,0 FROM range").await;
    let sessions = Sessions::standard();
    for n in 35..=70 {
        sessions.set(
            &format!("timer-{n}"),
            WakeSessionState::Live {
                will_run_again: false,
            },
        );
    }
    let gate = Gate::new("target", true);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db, &sessions).await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    until_row(&run.service, 70, |row| row["state"] == "done").await;
    let newer = create(
        &run.service,
        json!({"kind":"timer","target_session_id":"other","spec":"in:1s","prompt":"new timer"}),
    )
    .await;
    until_row(&run.service, id(&newer), |row| row["state"] == "done").await;
    assert_eq!(row(&run.service, 1).await["fire_count"], 0);
    let service = run.service.clone();
    let close = tokio::spawn(run.stop());
    wait_for(|| service.signals.is_closed()).await;
    assert!(!close.is_finished());
    gate.release.add_permits(1);
    tokio::time::timeout(TIMEOUT, close).await.unwrap().unwrap();
    assert_eq!(row(&service, 1).await["fire_count"], 1);
    assert_eq!(row(&service, 2).await["fire_count"], 0);
}

#[tokio::test]
async fn confirmed_done_after_dispatch_stop_is_settled_before_receipt_lane_closes() {
    let (dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    run.service.stop_dispatch();
    wait_for(|| run.service.signals.is_closed()).await;
    result_text(&run.service, "source", "confirmed during shutdown").await;
    let settled = until_row(&run.service, id(&wake), |row| row["state"] == "failed").await;
    assert_eq!(settled["fire_count"], 0);
    let service = run.service.clone();
    run.stop().await;
    assert!(
        service
            .accept(signal("done", "source"), &CancellationToken::new())
            .await
            .is_err()
    );
    drop(service);
    drop(db);
    let reopened = Running::launch(FileDb::open(&dir.path().join("wing.db")), &sessions).await;
    assert_eq!(row(&reopened.service, id(&wake)).await["state"], "failed");
    assert!(sessions.contents().is_empty());
    reopened.stop().await;
}

#[tokio::test]
async fn uncertain_committed_realign_is_read_back_without_a_second_claim() {
    let (_dir, db) = empty_db().await;
    db.sql(
        "INSERT INTO wake_trigger(kind,target_session_id,spec,next_fire_at_ms,prompt,created_at_ms)
        VALUES ('timer','target','every:1h',1,'later',0)",
    )
    .await;
    db.drop_write_receipt.store(true, Ordering::Release);
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    wait_for(|| run.service.metrics.write_lost.load(Ordering::Relaxed) == 1).await;
    let deadline = db.number("SELECT next_fire_at_ms FROM wake_trigger").await;
    assert!(deadline > spec::now_ms());
    assert!(!run.service.local().stalled.contains(&1));
    assert!(sessions.contents().is_empty());
    assert_eq!(row(&run.service, 1).await["fire_count"], 0);
    run.stop().await;
}

#[tokio::test]
async fn unconfirmed_done_is_rejected_before_normal_or_shutdown_handoff() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    let late = create(&run.service, session("other", "target")).await;
    let cancel = CancellationToken::new();
    for (sid, uuid) in [("source", None), ("other", Some(String::new()))] {
        let WakeSignal::TurnResult(mut event) = signal("done", sid) else {
            unreachable!()
        };
        event.uuid = uuid;
        let mut transferred = false;
        assert_eq!(
            run.service
                .accept_done(event.clone(), &cancel, &mut || transferred = true)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(
            run.service
                .accept(WakeSignal::TurnResult(event.clone()), &cancel)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(
            run.service.report_rejected_done(&event).unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        assert!(!transferred);
        assert_eq!(
            run.service.error_counts(),
            [("write_lost", 0), ("dispatch_failed", 0)]
        );
        if sid == "source" {
            assert_eq!(row(&run.service, id(&wake)).await["fire_count"], 0);
            result_text(&run.service, "source", "confirmed failed turn").await;
            until_row(&run.service, id(&wake), |row| row["fire_count"] == 1).await;
            run.service.stop_dispatch();
        }
    }
    assert_eq!(row(&run.service, id(&late)).await["state"], "active");
    assert_eq!(row(&run.service, id(&late)).await["fire_count"], 0);
    let WakeSignal::TurnResult(confirmed) = signal("done", "other") else {
        unreachable!()
    };
    run.service.report_rejected_done(&confirmed).unwrap();
    assert_eq!(
        until_row(&run.service, id(&late), |row| row["state"] == "failed").await["fire_count"],
        0
    );
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
}

#[tokio::test]
async fn cold_archive_freeze_defers_both_endpoints_and_resumes_only_undelivered_fanout() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let outgoing = create(&run.service, session("target", "leaf")).await;
    let paused = create(&run.service, session("source", "target")).await;
    let healthy = create(&run.service, session("source", "other")).await;
    let timer = create(&run.service, json!({"kind":"timer","target_session_id":"target","spec":"in:30m","prompt":"paused timer"})).await;
    let operation = Uuid::new_v4();
    let cancel = CancellationToken::new();
    let through = run
        .service
        .freeze_archive_registrations("target", operation, &cancel)
        .await
        .unwrap();
    assert_eq!(through, id(&timer));
    run.stop().await;
    db.sql("UPDATE wake_trigger SET next_fire_at_ms=1 WHERE kind='timer'")
        .await;
    let run = Running::launch(db, &sessions).await;
    assert_eq!(
        run.service
            .archive_operation_cutoff("target", operation, &cancel)
            .await
            .unwrap(),
        Some(through)
    );
    emit(&run.service, "done", "target").await;
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&healthy), |row| row["fire_count"] == 1).await;
    for wake in [&paused, &outgoing, &timer] {
        assert_eq!(row(&run.service, id(wake)).await["fire_count"], 0);
    }
    run.service
        .release_rolled_back_archive("target", operation, through)
        .await
        .unwrap();
    for wake in [&paused, &outgoing, &timer] {
        until_row(&run.service, id(wake), |row| row["fire_count"] == 1).await;
    }
    wait_for(|| run.service.local().pending_sequences.is_empty()).await;
    assert_eq!(row(&run.service, id(&healthy)).await["fire_count"], 1);
    assert_eq!(sessions.contents().len(), 4);
    run.stop().await;
}

#[tokio::test]
async fn archive_cannot_freeze_either_endpoint_of_an_admitted_claim() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", true);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db, &sessions).await;
    let wake = create(&run.service, session("source", "target")).await;
    emit(&run.service, "done", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let operation = Uuid::new_v4();
    for sid in ["source", "target"] {
        assert_eq!(
            run.service
                .freeze_archive_registrations(sid, operation, &cancel)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Unavailable
        );
        assert_eq!(
            run.service
                .archive_operation_cutoff(sid, operation, &cancel)
                .await
                .unwrap(),
            None
        );
    }
    gate.release.add_permits(1);
    until_row(&run.service, id(&wake), |row| row["fire_count"] == 1).await;
    wait_for(|| run.service.local().in_flight.is_empty()).await;
    assert_eq!(
        run.service
            .freeze_archive_registrations("target", operation, &cancel)
            .await
            .unwrap(),
        id(&wake)
    );
    run.stop().await;
}

#[tokio::test]
async fn archive_freeze_rechecks_writes_and_restores_many_prepared_operations() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let cancel = CancellationToken::new();
    let operation = Uuid::new_v4();
    run.service
        .freeze_archive_registrations("other", Uuid::new_v4(), &cancel)
        .await
        .unwrap();
    db.sql("CREATE TRIGGER ignore_freeze BEFORE INSERT ON wake_archive_freezes BEGIN SELECT RAISE(IGNORE); END").await;
    assert!(
        run.service
            .freeze_archive_registrations("target", operation, &cancel)
            .await
            .is_err()
    );
    assert_eq!(
        run.service
            .archive_operation_cutoff("target", operation, &cancel)
            .await
            .unwrap(),
        None
    );
    db.sql("DROP TRIGGER ignore_freeze").await;
    db.drop_write_receipt.store(true, Ordering::Release);
    let through = run
        .service
        .freeze_archive_registrations("target", operation, &cancel)
        .await
        .unwrap();
    assert_eq!(
        run.service
            .archive_operation_cutoff("target", operation, &cancel)
            .await
            .unwrap(),
        Some(through)
    );
    assert_eq!(
        run.service
            .freeze_archive_registrations("leaf", operation, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    db.sql(
        "CREATE TRIGGER revert_release AFTER UPDATE ON wake_archive_freezes WHEN NEW.released=1
        BEGIN UPDATE wake_archive_freezes SET released=0 WHERE operation=NEW.operation; END",
    )
    .await;
    assert!(
        run.service
            .release_rolled_back_archive("target", operation, through)
            .await
            .is_err()
    );
    assert!(run.service.local().archive_preparing("target"));
    db.sql("DROP TRIGGER revert_release").await;
    db.drop_write_receipt.store(true, Ordering::Release);
    run.service
        .release_rolled_back_archive("target", operation, through)
        .await
        .unwrap();
    assert!(!run.service.local().archive_preparing("target"));
    assert_eq!(
        run.service
            .freeze_archive_registrations("target", operation, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let next = Uuid::new_v4();
    run.service
        .freeze_archive_registrations("target", next, &cancel)
        .await
        .unwrap();
    assert_eq!(
        run.service
            .replay_verified_archive("target", operation, through)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    run.service
        .release_rolled_back_archive("target", operation, through)
        .await
        .unwrap();
    assert!(run.service.local().archive_preparing("target"));
    for i in 2..260 {
        run.service
            .freeze_archive_registrations(&format!("frozen-{i}"), Uuid::new_v4(), &cancel)
            .await
            .unwrap();
    }
    let leaf = Uuid::new_v4();
    assert_eq!(
        run.service
            .freeze_archive_registrations("leaf", leaf, &cancel)
            .await
            .unwrap(),
        through
    );
    run.stop().await;
    let run = Running::launch(db, &sessions).await;
    assert_eq!(run.service.local().archive_registrations.len(), 261);
    assert_eq!(
        run.service
            .archive_operation_cutoff("leaf", leaf, &cancel)
            .await
            .unwrap(),
        Some(through)
    );
    run.service
        .release_rolled_back_archive("target", next, through)
        .await
        .unwrap();
    let wake = create(&run.service, session("source", "target")).await;
    emit(&run.service, "done", "source").await;
    assert_eq!(
        until_row(&run.service, id(&wake), |row| row["state"] == "done").await["fire_count"],
        1
    );
    assert!(run.service.local().archive_preparing("leaf"));
    run.stop().await;
}

#[tokio::test]
async fn wake_replays_a_real_s2_archive_ticket_across_cold_open_and_lost_ack() {
    use crate::{
        boundary::config::Paths,
        storage::{self, MoveDirection},
    };

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: dir.path().join("core"),
        sessions: dir.path().join("sessions"),
    };
    let cancel = CancellationToken::new();
    let sessions = Sessions::standard();
    let disk = storage::open(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    let service = new_wake(Arc::new(NoConfig), disk.db.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(service).await;
    let live = disk.file.claim("target", &cancel).await.unwrap();
    disk.file
        .save_metadata(
            &live,
            serde_json::from_value(
                json!({"session_name":"target", "creation":{"created_at":"2020-01-01T00:00:00"}}),
            )
            .unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    let old = create(&run.service, session("source", "target")).await;
    let move_ticket = disk
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let cutoff = run
        .service
        .prepare_archive_move(&move_ticket, &cancel)
        .await
        .unwrap();
    assert_eq!(cutoff, id(&old));
    let later = create(&run.service, session("source", "other")).await;
    run.stop().await;
    disk.shutdown.shutdown().await.unwrap();
    drop(disk);

    let disk = storage::open(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    let service = new_wake(Arc::new(NoConfig), disk.db.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(service).await;
    let cold_ticket = disk.pending_move("target", &cancel).await.unwrap().unwrap();
    assert_eq!(cold_ticket, move_ticket);
    disk.settle_move(&cold_ticket, &cancel).await.unwrap();
    assert_eq!(
        run.service
            .replay_archive_move(&cold_ticket, &cancel)
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(&run.service, id(&old)).await["state"], "canceled");
    assert_eq!(row(&run.service, id(&later)).await["state"], "active");
    run.stop().await;
    disk.shutdown.shutdown().await.unwrap();
    drop(disk);

    let disk = storage::open(paths, CancellationToken::new())
        .await
        .unwrap();
    let service = new_wake(Arc::new(NoConfig), disk.db.clone()).unwrap();
    service.attach_sessions(sessions).unwrap();
    let cold_ticket = disk.pending_move("target", &cancel).await.unwrap().unwrap();
    assert_eq!(cold_ticket, move_ticket);
    let archived = disk
        .settle_move(&cold_ticket, &cancel)
        .await
        .unwrap()
        .session;
    assert_eq!(
        service
            .replay_archive_move(&cold_ticket, &cancel)
            .await
            .unwrap(),
        1
    );
    assert!(disk.acknowledge_move(&cold_ticket, &cancel).await.unwrap());
    let reverse = disk
        .begin_move(&archived, MoveDirection::Restore, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .prepare_archive_move(&reverse, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(
        service
            .replay_archive_move(&reverse, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    disk.cancel_move(&reverse, &cancel).await.unwrap();
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn prepared_archive_recovers_a_rolled_back_first_receipt_after_restart() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let cancel = CancellationToken::new();
    let old = create(&run.service, session("source", "target")).await;
    let operation = Uuid::new_v4();
    let through = run
        .service
        .freeze_archive_registrations("target", operation, &cancel)
        .await
        .unwrap();
    run.service
        .cancel_verified_archive("other", Uuid::new_v4(), through)
        .await
        .unwrap();
    db.sql(
        "CREATE TRIGGER refuse_pending BEFORE INSERT ON wake_archive_cancellation
        BEGIN SELECT RAISE(ROLLBACK, 'first receipt failed'); END;
        INSERT INTO wake_trigger(kind,target_session_id,source_session_id,created_at_ms)
        VALUES ('session','target','leaf',0)",
    )
    .await;
    let later = db.number("SELECT max(id) FROM wake_trigger").await;
    assert!(later > through);
    assert!(
        run.service
            .replay_verified_archive("target", operation, through)
            .await
            .is_err()
    );
    assert_eq!(
        run.service
            .release_rolled_back_archive("target", operation, through)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(row(&run.service, id(&old)).await["state"], "active");
    run.stop().await;
    db.sql("DROP TRIGGER refuse_pending").await;
    let run = Running::launch(db.clone(), &sessions).await;
    assert_eq!(
        run.service
            .archive_operation_cutoff("target", operation, &cancel)
            .await
            .unwrap(),
        Some(through)
    );
    assert_eq!(
        run.service
            .replay_verified_archive("target", operation, later)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        run.service
            .replay_verified_archive("target", operation, through)
            .await
            .unwrap(),
        1
    );
    assert_eq!(row(&run.service, id(&old)).await["state"], "canceled");
    assert_eq!(row(&run.service, later).await["state"], "active");
    assert_eq!(
        db.number("SELECT count(*) FROM wake_archive_freezes WHERE released=0")
            .await,
        0
    );
    run.stop().await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptFault {
    Nominal,
    BeforeWrite,
    HoldCommitted,
    LoseCommitted,
}

struct ReceiptWriter {
    owner: Arc<dyn Database>,
    next: Mutex<ReceiptFault>,
    offline: AtomicBool,
    entered: Notify,
    release: Semaphore,
}

impl ReceiptWriter {
    fn new(owner: Arc<dyn Database>) -> Arc<Self> {
        Arc::new(Self {
            owner,
            next: Mutex::new(ReceiptFault::Nominal),
            offline: AtomicBool::new(false),
            entered: Notify::new(),
            release: Semaphore::new(0),
        })
    }

    fn arm(&self, next: ReceiptFault) {
        *self.next.lock().unwrap() = next;
    }
}

#[async_trait]
impl Database for ReceiptWriter {
    fn readiness(&self) -> Option<bool> {
        self.owner.readiness()
    }

    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        if self.offline.load(Ordering::Acquire) {
            return Err(unavailable("test owner offline"));
        }
        let fault = std::mem::replace(&mut *self.next.lock().unwrap(), ReceiptFault::Nominal);
        if fault == ReceiptFault::BeforeWrite {
            return Err(GatewayError::new(
                ErrorKind::TimedOut,
                "test queue expired before the job started",
            ));
        }
        self.owner.execute(job, cancel).await?;
        match fault {
            ReceiptFault::HoldCommitted => {
                self.entered.notify_one();
                self.release.acquire().await.unwrap().forget();
            }
            ReceiptFault::LoseCommitted => {
                self.offline.store(true, Ordering::Release);
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "test receipt and verification connection lost",
                ));
            }
            ReceiptFault::Nominal | ReceiptFault::BeforeWrite => {}
        }
        Ok(())
    }
}

#[tokio::test]
async fn archive_waiting_for_a_real_commit_receipt_does_not_block_other_sources() {
    use crate::{boundary::config::Paths, storage};

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: dir.path().join("core"),
        sessions: dir.path().join("sessions"),
    };
    let cancel = CancellationToken::new();
    let disk = storage::open(paths, cancel.clone()).await.unwrap();
    let writer = ReceiptWriter::new(disk.db.clone());
    let sessions = Sessions::standard();
    let wake = new_wake(Arc::new(NoConfig), writer.clone()).unwrap();
    wake.bind_reads(disk.usage_reads.clone()).unwrap();
    wake.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(wake).await;
    let related = create(&run.service, session("target", "leaf")).await;
    let independent = create(&run.service, session("source", "other")).await;
    let operation = Uuid::new_v4();
    writer.arm(ReceiptFault::HoldCommitted);
    let waiting = tokio::spawn({
        let service = run.service.clone();
        let cancel = cancel.clone();
        async move {
            service
                .freeze_archive_registrations("target", operation, &cancel)
                .await
        }
    });
    tokio::time::timeout(TIMEOUT, writer.entered.notified())
        .await
        .unwrap();
    assert!(!waiting.is_finished());
    writer.arm(ReceiptFault::BeforeWrite);
    emit(&run.service, "done", "target").await;
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&independent), |row| row["fire_count"] == 1).await;
    assert_eq!(row(&run.service, id(&related)).await["fire_count"], 0);
    assert!(!waiting.is_finished());
    writer.release.add_permits(1);
    let cutoff = waiting.await.unwrap().unwrap();
    assert_eq!(cutoff, id(&independent));
    run.service
        .release_rolled_back_archive("target", operation, cutoff)
        .await
        .unwrap();
    until_row(&run.service, id(&related), |row| row["fire_count"] == 1).await;
    assert_eq!(sessions.contents().len(), 2);
    run.stop().await;
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_cancel_distinguishes_unstarted_freeze_from_unknown_past_a_cold_open() {
    use crate::{
        boundary::config::Paths,
        storage::{self, MoveDirection},
    };

    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let cancel = CancellationToken::new();
    let disk = storage::open(paths.clone(), cancel.clone()).await.unwrap();
    let writer = ReceiptWriter::new(disk.db.clone());
    let sessions = Sessions::standard();
    let service = new_wake(Arc::new(NoConfig), writer.clone()).unwrap();
    service.bind_reads(disk.usage_reads.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    service.prepare_start(&cancel).await.unwrap();
    let live = disk.file.claim("target", &cancel).await.unwrap();
    disk.file
        .save_metadata(
            &live,
            serde_json::from_value(
                json!({"session_name":"target", "creation":{"created_at":"2020-01-01T00:00:00"}}),
            )
            .unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    let reservation = service
        .reserve_archive_preparation("target", &cancel)
        .await
        .unwrap();
    let receipt = disk
        .begin_move_with_operation(
            &live,
            MoveDirection::Archive,
            reservation.operation(),
            false,
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
    reservation.retain();
    writer.arm(ReceiptFault::BeforeWrite);
    assert_eq!(
        service
            .prepare_archive_move(&receipt, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::TimedOut
    );
    writer.offline.store(true, Ordering::Release);
    assert_eq!(
        service
            .rollback_archive_cutoff(&receipt, &cancel)
            .await
            .unwrap(),
        None
    );
    writer.offline.store(false, Ordering::Release);
    writer.arm(ReceiptFault::LoseCommitted);
    assert_eq!(
        service
            .prepare_archive_move(&receipt, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    service.clear_archive_preparation("target", receipt.operation());
    assert!(service.local().archive_preparing("target"));
    assert!(
        service
            .rollback_archive_cutoff(&receipt, &cancel)
            .await
            .is_err()
    );
    drop(service);
    drop(writer);
    disk.shutdown.shutdown().await.unwrap();
    drop(disk);

    let disk = storage::open(paths, cancel.clone()).await.unwrap();
    let service = new_wake(Arc::new(NoConfig), disk.db.clone()).unwrap();
    service.bind_reads(disk.usage_reads.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    service.prepare_start(&cancel).await.unwrap();
    let cold = disk.pending_move("target", &cancel).await.unwrap().unwrap();
    assert_eq!(cold, receipt);
    let cutoff = service
        .rollback_archive_cutoff(&cold, &cancel)
        .await
        .unwrap()
        .unwrap();
    disk.retain_move_cancellation(&cold, &cancel).await.unwrap();
    service
        .release_rolled_back_archive("target", cold.operation(), cutoff)
        .await
        .unwrap();
    disk.acknowledge_move_cancellation(&cold, &cancel)
        .await
        .unwrap();
    assert!(
        disk.file
            .resolve("target", &cancel)
            .await
            .unwrap()
            .is_some()
    );
    assert!(!service.local().archive_preparing("target"));
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn uncertain_fire_receipt_uses_persisted_count_and_next_signal_charges_once() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let wake = create(&run.service, json!({"kind":"session","source_session_id":"source","target_session_id":"target","times":2})).await;
    db.drop_write_receipt.store(true, Ordering::Release);
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&wake), |row| row["fire_count"] == 1).await;
    wait_for(|| run.service.local().in_flight.is_empty()).await;
    assert!(!run.service.local().stalled.contains(&id(&wake)));
    emit(&run.service, "done", "source").await;
    let settled = until_row(&run.service, id(&wake), |row| row["state"] == "done").await;
    assert_eq!(settled["fire_count"], 2);
    assert_eq!(sessions.contents().len(), 2);
    run.stop().await;
}

#[tokio::test]
async fn intersecting_scope_wait_does_not_reserve_a_free_endpoint_or_block_other_readers() {
    let (_dir, db) = empty_db().await;
    let service = new_wake(Arc::new(NoConfig), db).unwrap();
    let read = [Resource::ReadSession("source")];
    let first = service.try_operation(&read).unwrap();
    let second = service.try_operation(&read).unwrap();
    let cancel = CancellationToken::new();
    let endpoints = [Resource::Session("source"), Resource::Session("target")];
    let waiter = service.operation(&endpoints, &cancel);
    tokio::pin!(waiter);
    assert!(futures_util::poll!(&mut waiter).is_pending());
    assert!(service.try_operation(&read).is_none());
    let independent = service
        .try_operation(&[Resource::Session("target"), Resource::Trigger(42)])
        .unwrap();
    let mut ids = HashSet::new();
    let mut targets = HashSet::new();
    service.operations.exclude_timers(&mut ids, &mut targets);
    assert_eq!(ids, HashSet::from([42]));
    assert_eq!(targets, HashSet::from(["source".into(), "target".into()]));
    cancel.cancel();
    assert!(matches!(waiter.await, Err(error) if error.kind == ErrorKind::Cancelled));
    drop(independent);
    drop(first);
    drop(second);
    assert!(service.try_operation(&endpoints).is_some());
}

#[tokio::test]
async fn legacy_archive_isolation_releases_only_after_its_database_obligations_are_clear() {
    let (_root, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db, &sessions).await;
    let cancel = CancellationToken::new();
    let old = create(&run.service, session("source", "target")).await;
    run.service.quarantine_archive("target").await.unwrap();
    assert_eq!(
        run.service
            .verify_legacy_archive_idle("target", &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let (status, _) = request(
        &run.service,
        "/api/wake/cancel",
        Some(json!({"id":id(&old)})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let operation = Uuid::new_v4();
    let receipt = ArchiveCancellation::new("target", operation);
    let cutoff = run.service.store.remember_archive(&receipt).await.unwrap();
    assert_eq!(
        run.service
            .verify_legacy_archive_idle("target", &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        run.service
            .replay_verified_archive("target", operation, cutoff)
            .await
            .unwrap(),
        0
    );
    run.service
        .verify_legacy_archive_idle("target", &cancel)
        .await
        .unwrap();
    let fresh = create(&run.service, session("source", "other")).await;
    run.service.release_archive_quarantine("target");
    assert!(id(&create(&run.service, session("source", "target")).await) > id(&fresh));
    run.stop().await;
}

#[tokio::test]
async fn waiting_for_target_history_releases_workers_and_keeps_unconfirmed_counts() {
    struct CommitSessions {
        sessions: Arc<Sessions>,
        entered: mpsc::Sender<String>,
        finish: Arc<Semaphore>,
    }

    #[async_trait]
    impl WakeSessions for CommitSessions {
        async fn state(&self, sid: &str, cancel: &CancellationToken) -> Result<WakeSessionState> {
            self.sessions.state(sid, cancel).await
        }

        async fn deliver(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
            let target = wake.session_id.clone();
            self.sessions.deliver(wake, cancel).await?;
            if target.starts_with("held-target-") {
                assert!(WakeService::expects_done_receipt());
                let finish = self.finish.clone();
                let cancel = cancel.clone();
                WakeService::install_done_receipt(Box::pin(async move {
                    tokio::select! {
                        permit = finish.acquire() => { permit.unwrap().forget(); Ok(()) }
                        () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "target receipt canceled")),
                    }
                }));
                self.entered.try_send(target).unwrap();
            }
            Ok(())
        }
    }

    let (_dir, db) = empty_db().await;
    let (entered, mut waiting) = mpsc::channel(32);
    let finish = Arc::new(Semaphore::new(0));
    let sessions = Sessions::standard();
    let port = Arc::new(CommitSessions {
        sessions: sessions.clone(),
        entered,
        finish: finish.clone(),
    });
    let wake = new_wake(Arc::new(NoConfig), db).unwrap();
    wake.attach_sessions(port.clone()).unwrap();
    let run = Running::start(wake).await;
    let mut delayed = Vec::new();
    for n in 0..18 {
        let target = format!("held-target-{n}");
        let source = if n < 5 {
            "shared-source".into()
        } else {
            format!("source-{n}")
        };
        sessions.set(
            &source,
            WakeSessionState::Live {
                will_run_again: false,
            },
        );
        sessions.set(
            &target,
            WakeSessionState::Live {
                will_run_again: false,
            },
        );
        delayed.push((
            create(&run.service, session(&source, &target)).await,
            source,
        ));
    }
    let sibling = create(&run.service, session("shared-source", "other")).await;
    emit(&run.service, "done", "shared-source").await;
    for (_, source) in &delayed[5..] {
        emit(&run.service, "done", source).await;
    }
    for _ in &delayed {
        tokio::time::timeout(TIMEOUT, waiting.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let peer = create(&run.service, session("source", "leaf")).await;
    emit(&run.service, "done", "source").await;
    until_row(&run.service, id(&peer), |row| row["state"] == "done").await;
    until_row(&run.service, id(&sibling), |row| row["state"] == "done").await;
    for (wake, _) in &delayed {
        assert_eq!(row(&run.service, id(wake)).await["fire_count"], 0);
    }
    finish.add_permits(delayed.len());
    for (wake, _) in &delayed {
        assert_eq!(
            until_row(&run.service, id(wake), |row| row["state"] == "done").await["fire_count"],
            1
        );
    }
    assert_eq!(sessions.contents().len(), delayed.len() + 2);
    run.stop().await;
}

#[tokio::test]
async fn wake_list_waits_only_for_a_matching_history_write_and_releases_admission() {
    use crate::session::wake_write::WakeWrite;

    let (_root, db) = empty_db().await;
    let sessions = Sessions::standard();
    let run = Running::launch(db.clone(), &sessions).await;
    let service = &run.service;
    let watched = id(&create(service, session("source", "target")).await);
    let write = Arc::<WakeWrite>::default();
    service.local().in_flight.insert(
        watched,
        InFlight {
            write: Some(write.clone()),
            source: Some("source".into()),
            target: "target".into(),
            events: "done".into(),
            cancel: CancellationToken::new(),
        },
    );
    assert_eq!(row(service, watched).await["fire_count"], 0);
    let failed = write.begin().unwrap();
    let first = write.pending().unwrap();
    drop(failed);
    assert!(first.is_cancelled() && write.pending().is_none());
    write.begin().unwrap().retain();
    db.offline.store(true, Ordering::Release);
    assert_eq!(
        request(service, "/api/wake/list?all=true", None).await,
        (StatusCode::OK, json!({"wakes": []}))
    );
    db.offline.store(false, Ordering::Release);

    let mut abandoned = Box::pin(request(service, "/api/wake/list?all=true", None));
    assert!(futures_util::poll!(&mut abandoned).is_pending());
    drop(abandoned);

    let mut reading = Box::pin(row(service, watched));
    assert!(futures_util::poll!(&mut reading).is_pending());
    let unrelated = id(&create(service, session("other", "leaf")).await);
    let (code, canceled) = request(service, "/api/wake/cancel", Some(json!({"id":watched}))).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(canceled["canceled"], true);
    let (code, active) = request(service, "/api/wake/list", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(active["wakes"].as_array().unwrap().len(), 1);
    assert_eq!(active["wakes"][0]["id"], unrelated);
    assert!(futures_util::poll!(&mut reading).is_pending());
    service
        .store
        .fired(watched, spec::now_ms(), 1, None)
        .await
        .unwrap();
    write.close();
    assert!(write.begin().is_none());
    let confirmed = tokio::time::timeout(TIMEOUT, reading).await.unwrap();
    assert_eq!(confirmed["fire_count"], 1);
    assert_eq!(confirmed["state"], "canceled");
    service.local().in_flight.remove(&watched);
    run.stop().await;
}

struct BlockedWriter {
    db: Arc<FileDb>,
    remaining: AtomicU64,
    entered: mpsc::UnboundedSender<()>,
    release: Semaphore,
}

#[async_trait]
impl Database for BlockedWriter {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        if self
            .remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            self.entered.send(()).unwrap();
            self.release.acquire().await.unwrap().forget();
        }
        self.db.execute(job, cancel).await
    }
}

#[tokio::test]
async fn independent_control_writes_and_settlements_enter_while_earlier_writes_wait() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let (entered, mut entries) = mpsc::unbounded_channel();
    let writer = Arc::new(BlockedWriter {
        db: db.clone(),
        remaining: AtomicU64::new(0),
        entered,
        release: Semaphore::new(0),
    });
    let service = new_wake(Arc::new(NoConfig), writer.clone()).unwrap();
    service.bind_reads(db).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(service.clone()).await;
    let peer = create(&service, session("leaf", "cold")).await;
    let done_peer = create(&service, session("source", "other")).await;
    let count = 70;
    writer.remaining.store(count, Ordering::Relaxed);
    let mut creating = tokio::task::JoinSet::new();
    for n in 0..count {
        let source = format!("source-{n}");
        let target = format!("target-{n}");
        for sid in [&source, &target] {
            sessions.set(
                sid,
                WakeSessionState::Live {
                    will_run_again: false,
                },
            );
        }
        let service = service.clone();
        creating.spawn(async move { create(&service, session(&source, &target)).await });
    }
    for _ in 0..count {
        tokio::time::timeout(TIMEOUT, entries.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert!(creating.try_join_next().is_none());
    assert_eq!(
        request(&service, "/api/wake/cancel", Some(json!({"id":id(&peer)}))).await,
        (StatusCode::OK, json!({"ok":true,"canceled":true}))
    );
    assert_eq!(row(&service, id(&peer)).await["state"], "canceled");
    writer.release.add_permits(count as usize);
    let registrations = creating.join_all().await;
    assert_eq!(
        registrations.iter().map(id).collect::<HashSet<_>>().len(),
        count as usize
    );

    writer.remaining.store(count, Ordering::Relaxed);
    for wake in &registrations {
        emit(
            &service,
            "done",
            wake["wake"]["source_session_id"].as_str().unwrap(),
        )
        .await;
    }
    for _ in 0..count {
        tokio::time::timeout(TIMEOUT, entries.recv())
            .await
            .unwrap()
            .unwrap();
    }
    emit(&service, "done", "source").await;
    assert_eq!(
        until_row(&service, id(&done_peer), |row| row["state"] == "done").await["fire_count"],
        1
    );
    assert_eq!(sessions.delivered.lock().unwrap().len(), count as usize + 1);
    let (_, listing) = request(&service, "/api/wake/list", None).await;
    assert_eq!(listing["wakes"].as_array().unwrap().len(), count as usize);
    assert!(
        listing["wakes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["fire_count"] == 0)
    );
    writer.release.add_permits(count as usize);
    wait_for(|| service.local().pending_sequences.is_empty()).await;
    let (_, listing) = request(&service, "/api/wake/list?all=true", None).await;
    let rows = listing["wakes"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row["state"] == "done" && row["fire_count"] == 1)
            .count(),
        count as usize + 1
    );
    run.stop().await;
}

struct AdmissionBarrier {
    sessions: Arc<Sessions>,
    entered: mpsc::UnboundedSender<String>,
    release: Semaphore,
}

#[async_trait]
impl WakeSessions for AdmissionBarrier {
    async fn state(&self, sid: &str, cancel: &CancellationToken) -> Result<WakeSessionState> {
        self.sessions.state(sid, cancel).await
    }

    async fn deliver(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
        if wake.session_id.starts_with("blocked-") {
            self.entered.send(wake.session_id.clone()).unwrap();
            tokio::select! {
                () = cancel.cancelled() => return Err(GatewayError::new(ErrorKind::Cancelled, "test admission canceled")),
                release = self.release.acquire() => release.unwrap().forget(),
            }
        }
        self.sessions.deliver(wake, cancel).await
    }
}

#[tokio::test]
async fn fanout_and_timers_enter_beyond_old_worker_counts_before_any_admission_settles() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    for n in 1..=70 {
        sessions.set(
            &format!("blocked-{n}"),
            WakeSessionState::Live {
                will_run_again: false,
            },
        );
    }
    db.sql("WITH RECURSIVE targets(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM targets WHERE n<70)
        INSERT INTO wake_trigger(kind,target_session_id,source_session_id,remaining_done,created_at_ms)
        SELECT 'session','blocked-'||n,'source',1,1 FROM targets;
        INSERT INTO wake_trigger(kind,target_session_id,source_session_id,remaining_done,created_at_ms)
        VALUES('session','target','source',1,1),('session','other','leaf',1,1)").await;
    let (entered, mut entries) = mpsc::unbounded_channel();
    let port = Arc::new(AdmissionBarrier {
        sessions: sessions.clone(),
        entered,
        release: Semaphore::new(0),
    });
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    service.attach_sessions(port.clone()).unwrap();
    let run = Running::start(service.clone()).await;
    emit(&service, "done", "source").await;
    let mut waiting = HashSet::new();
    for _ in 0..70 {
        assert!(
            waiting.insert(
                tokio::time::timeout(TIMEOUT, entries.recv())
                    .await
                    .unwrap()
                    .unwrap()
            )
        );
    }
    emit(&service, "done", "leaf").await;
    for id in [71, 72] {
        assert_eq!(
            until_row(&service, id, |row| row["state"] == "done").await["fire_count"],
            1
        );
    }
    assert_eq!(sessions.delivered.lock().unwrap().len(), 2);
    port.release.add_permits(70);
    wait_for(|| service.local().pending_sequences.is_empty()).await;
    assert_eq!(
        db.number("SELECT count(*) FROM wake_trigger WHERE state='done' AND fire_count=1")
            .await,
        72
    );
    run.stop().await;

    db.sql("WITH RECURSIVE targets(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM targets WHERE n<40)
        INSERT INTO wake_trigger(kind,target_session_id,spec,next_fire_at_ms,prompt,remaining_done,created_at_ms)
        SELECT 'timer','blocked-'||n,'in:1s',n,'overdue',1,0 FROM targets;
        INSERT INTO wake_trigger(kind,target_session_id,spec,next_fire_at_ms,prompt,remaining_done,created_at_ms)
        VALUES('timer','target','in:1s',50,'peer overdue',1,0)").await;
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    service.attach_sessions(port.clone()).unwrap();
    let run = Running::start(service.clone()).await;
    waiting.clear();
    for _ in 0..40 {
        assert!(
            waiting.insert(
                tokio::time::timeout(TIMEOUT, entries.recv())
                    .await
                    .unwrap()
                    .unwrap()
            )
        );
    }
    assert_eq!(
        until_row(&service, 113, |row| row["state"] == "done").await["fire_count"],
        1
    );
    assert_eq!(
        db.number("SELECT count(*) FROM wake_trigger WHERE kind='timer' AND fire_count=0")
            .await,
        40
    );
    port.release.add_permits(40);
    for id in 73..113 {
        assert_eq!(
            until_row(&service, id, |row| row["state"] == "done").await["fire_count"],
            1
        );
    }
    let contents = sessions.contents();
    assert_eq!(
        contents
            .iter()
            .filter(|text| text.ends_with("\n\noverdue"))
            .count(),
        40
    );
    assert_eq!(
        contents
            .iter()
            .filter(|text| text.ends_with("\n\npeer overdue"))
            .count(),
        1
    );
    run.stop().await;
}

#[tokio::test]
async fn matching_list_readers_all_wait_for_accounting_without_blocking_unrelated_reads() {
    use crate::session::wake_write::WakeWrite;

    struct ObservedReader(Arc<FileDb>, mpsc::UnboundedSender<()>);

    #[async_trait]
    impl Database for ObservedReader {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            let result = self.0.execute(job, cancel).await;
            self.1.send(()).unwrap();
            result
        }
    }

    let (_dir, db) = empty_db().await;
    db.sql(
        "INSERT INTO wake_trigger(kind,target_session_id,source_session_id,state,created_at_ms)
        VALUES('session','target','source','canceled',1),('session','cold','leaf','active',1)",
    )
    .await;
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    let (queried, mut queries) = mpsc::unbounded_channel();
    service
        .bind_reads(Arc::new(ObservedReader(db, queried)))
        .unwrap();
    let write = Arc::<WakeWrite>::default();
    write.begin().unwrap().retain();
    service.local().in_flight.insert(
        1,
        InFlight {
            write: Some(write.clone()),
            source: Some("source".into()),
            target: "target".into(),
            events: "done".into(),
            cancel: CancellationToken::new(),
        },
    );
    let mut reading = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let service = service.clone();
        reading.spawn(async move {
            let request = Request::get("/api/wake/list?all=true")
                .body(Body::empty())
                .unwrap();
            let response = service.routes().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        });
    }
    for _ in 0..40 {
        tokio::time::timeout(TIMEOUT, queries.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert!(reading.try_join_next().is_none());
    let (status, active) = request(&service, "/api/wake/list", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(active["wakes"].as_array().unwrap().len(), 1);
    assert_eq!(active["wakes"][0]["id"], 2);
    assert!(
        tokio::time::timeout(Duration::from_secs(11), reading.join_next())
            .await
            .is_err(),
        "a matching list finished while its history receipt was still held"
    );
    service
        .store
        .fired(1, spec::now_ms(), 1, None)
        .await
        .unwrap();
    write.close();
    for (status, history) in reading.join_all().await {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(history["wakes"][1]["fire_count"], 1);
        assert_eq!(history["wakes"][1]["state"], "canceled");
    }
}

#[tokio::test]
async fn rejected_signal_ledger_settles_independent_sources_while_a_conflicting_scope_waits() {
    let (_dir, db) = empty_db().await;
    db.sql("WITH RECURSIVE sources(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM sources WHERE n<270)
        INSERT INTO wake_trigger(kind,target_session_id,source_session_id,remaining_done,created_at_ms)
        SELECT 'session','target','lost-'||n,1,1 FROM sources;
        INSERT INTO wake_trigger(kind,target_session_id,source_session_id,remaining_done,created_at_ms)
        VALUES('session','cold','leaf',1,1)").await;
    let sessions = Sessions::standard();
    let (entered, mut entries) = mpsc::unbounded_channel();
    let writer = Arc::new(BlockedWriter {
        db: db.clone(),
        remaining: AtomicU64::new(0),
        entered,
        release: Semaphore::new(0),
    });
    let service = new_wake(Arc::new(NoConfig), writer.clone()).unwrap();
    service.bind_reads(db.clone()).unwrap();
    service.attach_sessions(sessions.clone()).unwrap();
    let run = Running::start(service).await;
    writer.remaining.store(1, Ordering::Relaxed);
    run.service.report_rejected_ask("lost-1").unwrap();
    tokio::time::timeout(TIMEOUT, entries.recv())
        .await
        .unwrap()
        .unwrap();
    for index in 2..=270 {
        run.service
            .report_rejected_ask(&format!("lost-{index}"))
            .unwrap();
    }
    assert_eq!(run.service.local().losses.len(), 270);
    emit(&run.service, "done", "leaf").await;
    committed_writes(&db, "SELECT fire_count FROM wake_trigger WHERE id=271", 1).await;
    assert_eq!(row(&run.service, 271).await["state"], "done");
    committed_writes(
        &db,
        "SELECT count(*) FROM wake_trigger WHERE state='failed' AND fire_count=0",
        269,
    )
    .await;
    assert_eq!(row(&run.service, 1).await["state"], "active");
    writer.release.add_permits(1);
    committed_writes(
        &db,
        "SELECT count(*) FROM wake_trigger WHERE state='failed' AND fire_count=0",
        270,
    )
    .await;
    assert_eq!(
        row(&run.service, 1).await["last_error"],
        "Ask rejected before Wake handoff"
    );
    assert_eq!(sessions.contents().len(), 1);
    run.stop().await;
}

async fn committed_writes(db: &FileDb, query: &'static str, expected: i64) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let changed = db.written.notified();
            if db.number(query).await == expected {
                return;
            }
            changed.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("SQLite did not reach {expected} for {query}"));
}

#[tokio::test]
async fn same_source_only_waits_for_the_target_with_an_older_delivery() {
    let (_dir, db) = empty_db().await;
    let sessions = Sessions::standard();
    let gate = Gate::new("target", true);
    *sessions.gate.lock().unwrap() = Some(gate.clone());
    let run = Running::launch(db, &sessions).await;
    let mut registration = session("source", "target");
    registration["on_events"] = json!("done");
    let done = id(&create(&run.service, registration).await);
    let mut registration = session("source", "target");
    registration["on_events"] = json!("ask");
    let ordered = id(&create(&run.service, registration.clone()).await);
    registration["target_session_id"] = json!("other");
    let peer = id(&create(&run.service, registration).await);
    emit(&run.service, "done", "source").await;
    tokio::time::timeout(TIMEOUT, gate.entered.notified())
        .await
        .unwrap();
    emit(&run.service, "ask", "source").await;
    assert_eq!(
        until_row(&run.service, peer, |row| row["fire_count"] == 1).await["state"],
        "active"
    );
    assert_eq!(row(&run.service, done).await["fire_count"], 0);
    assert_eq!(row(&run.service, ordered).await["fire_count"], 0);
    assert_eq!(sessions.delivered.lock().unwrap().len(), 2);
    gate.release.add_permits(2);
    assert_eq!(
        until_row(&run.service, done, |row| row["fire_count"] == 1).await["state"],
        "done"
    );
    assert_eq!(
        until_row(&run.service, ordered, |row| row["fire_count"] == 1).await["state"],
        "active"
    );
    let content = sessions.contents();
    assert_eq!(content.len(), 3);
    assert!(content[0].contains("finished"));
    assert!(content[1].contains("waiting for your answer"));
    assert_eq!(content[2], content[1]);
    run.stop().await;
}

#[tokio::test]
async fn wake_list_distinguishes_a_bad_historical_row_from_an_unavailable_database() {
    let (_dir, db) = empty_db().await;
    db.sql(
        "INSERT INTO wake_trigger(kind,target_session_id,state,prompt,created_at_ms)
        VALUES('timer','target','canceled',X'FF',0);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<35)
        INSERT INTO wake_trigger(kind,target_session_id,state,prompt,created_at_ms)
        SELECT 'timer','target','canceled','old',0 FROM n",
    )
    .await;
    let service = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    assert_eq!(
        request(&service, "/api/wake/list", None).await,
        (StatusCode::OK, json!({"wakes":[]}))
    );
    let failure = request(&service, "/api/wake/list?all=true", None).await;
    assert_eq!(failure.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failure.1["error"], "service_unavailable");
    db.offline.store(true, Ordering::Release);
    assert_eq!(
        request(&service, "/api/wake/list?all=true", None).await,
        (StatusCode::OK, json!({"wakes":[]}))
    );
}
