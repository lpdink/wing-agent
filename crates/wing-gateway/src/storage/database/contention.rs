use std::future::Future;

use crate::boundary::services::WakeEvents;

use super::*;

const CONTENTION: Duration = Duration::from_millis(550);

async fn under_writer_lock<T>(blocker: &Connection, operation: impl Future<Output = T>) -> T {
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut pending = std::pin::pin!(operation);
    assert!(
        timeout(CONTENTION, &mut pending).await.is_err(),
        "write settled before the external lock was released"
    );
    blocker.execute_batch("ROLLBACK").unwrap();
    timeout(DEADLINE, pending).await.unwrap()
}

fn timer(target: &str) -> Value {
    json!({"kind":"timer", "target_session_id":target, "spec":"in:1h", "prompt":"future fixture"})
}

struct ArchiveSessions;

#[async_trait]
impl WakeSessions for ArchiveSessions {
    async fn state(&self, id: &str, _: &CancellationToken) -> Result<WakeSessionState> {
        Ok(match id {
            "archive" | "survivor" | "unrelated" => WakeSessionState::Live {
                will_run_again: false,
            },
            _ => WakeSessionState::Missing,
        })
    }

    async fn deliver(&self, _: WakeDelivery, _: &CancellationToken) -> Result<()> {
        panic!("registration and cancellation must not deliver any wake")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_register_cancel_and_archive_cleanup_wait_for_external_writer() {
    let (dir, db) = test_db().await;
    let wake = services::new_wake(Arc::new(Config::default()), db.main.clone()).unwrap();
    let sessions: Arc<dyn WakeSessions> = Arc::new(ArchiveSessions);
    wake.attach_sessions(sessions.clone()).unwrap();
    let stop = CancellationToken::new();
    let run = tokio::spawn({
        let wake = wake.clone();
        let stop = stop.clone();
        async move { wake.run(stop).await }
    });
    wake.wait_started(&stop).await.unwrap();
    let routes = wake.routes();
    let blocker = Connection::open(dir.path().join("wing.db")).unwrap();
    let (status, body) = under_writer_lock(
        &blocker,
        request(&routes, "POST", "/api/wake/create", Some(timer("archive"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"], true);
    let id = body["wake"]["id"].as_i64().unwrap();
    assert_eq!(
        integer(&*db.usage_reads, "SELECT count(*) FROM wake_trigger").await,
        1
    );
    let (status, body) = under_writer_lock(
        &blocker,
        request(&routes, "POST", "/api/wake/cancel", Some(json!({"id":id}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canceled"], true);
    let (status, body) = request(&routes, "POST", "/api/wake/cancel", Some(json!({"id":id}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canceled"], false);

    for (source, target) in [("archive", "survivor"), ("survivor", "archive")] {
        let (status, body) = request(
            &routes,
            "POST",
            "/api/wake/create",
            Some(json!({
                "kind":"session", "target_session_id":target, "source_session_id":source,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = request(
        &routes,
        "POST",
        "/api/wake/create",
        Some(timer("unrelated")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        under_writer_lock(&blocker, wake.cancel_for_session("archive", &stop))
            .await
            .unwrap(),
        2
    );
    assert_eq!(wake.cancel_for_session("archive", &stop).await.unwrap(), 0);
    assert_eq!(integer(&*db.usage_reads, "SELECT count(*) FROM wake_trigger WHERE state='canceled' AND next_fire_at_ms IS NULL AND fire_count=0").await, 3);
    assert_eq!(integer(&*db.usage_reads, "SELECT count(*) FROM wake_trigger WHERE state='active' AND target_session_id='unrelated'").await, 1);
    assert_eq!(
        integer(&*db.usage_reads, "SELECT count(*) FROM wake_trigger").await,
        4
    );
    stop.cancel();
    run.await.unwrap().unwrap();
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn critical_lock_wait_is_bounded_and_does_not_hold_the_usage_reader() {
    let (dir, db) = test_db().await;
    let blocker = Connection::open(dir.path().join("wing.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cancel = CancellationToken::new();
    let (signal, entered) = oneshot::channel();
    let started = Instant::now();
    let mut write = db.main.execute(
        Box::new(move |conn| {
            signal.send(()).unwrap();
            transaction(conn, |_| {
                panic!("transaction body ran without the writer lock")
            })
        }),
        &cancel,
    );
    assert!(poll!(&mut write).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    assert_eq!(
        timeout(
            Duration::from_secs(1),
            integer(&*db.usage_reads, "PRAGMA busy_timeout")
        )
        .await
        .unwrap(),
        250
    );
    assert!(poll!(&mut write).is_pending());
    let error = timeout(DEADLINE, write).await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::TimedOut);
    assert!(super::super::super::is_busy(
        error
            .source
            .unwrap()
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
    ));
    assert!(started.elapsed() >= Duration::from_secs(4));
    println!(
        "critical writer exhausted real SQLite lock wait after {:?}; usage read completed while locked",
        started.elapsed()
    );
    blocker.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        integer(&*db.usage_reads, "SELECT count(*) FROM audit_llm_call").await,
        0
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_discards_queued_writes_and_keeps_inflight_lock_wait_result() {
    let (dir, db) = test_db().await;
    let blocker = Connection::open(dir.path().join("wing.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cancel = CancellationToken::new();
    let (signal, entered) = oneshot::channel();
    let mut write = db.main.execute(
        Box::new(move |conn| {
            signal.send(()).unwrap();
            transaction(conn, |tx| {
                tx.execute_batch(
                    "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(1,'2025-01-01','inflight')",
                )
            })
        }),
        &cancel,
    );
    assert!(poll!(&mut write).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    let queued_cancel = CancellationToken::new();
    let mut queued = db.main.execute(
        Box::new(|_| panic!("queued write escaped shutdown fence")),
        &queued_cancel,
    );
    assert!(poll!(&mut queued).is_pending());
    cancel.cancel();
    let mut closing = db.shutdown.shutdown();
    assert!(poll!(&mut closing).is_pending());
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(timeout(CONTENTION, &mut write).await.is_err());
    blocker.execute_batch("ROLLBACK").unwrap();
    write.await.unwrap();
    assert_eq!(queued.await.unwrap_err().kind, ErrorKind::Cancelled);
    timeout(DEADLINE, closing).await.unwrap().unwrap();
    assert_eq!(audit_count(&blocker), 1);
}

#[tokio::test]
async fn shutdown_cancels_first_memory_open_while_the_file_is_still_locked() {
    let (dir, db) = test_db().await;
    let memory = dir.path().join("memory");
    fs::create_dir(&memory).unwrap();
    let blocker = Connection::open(memory.join("memory.db")).unwrap();
    blocker
        .execute_batch("CREATE TABLE existing(x); BEGIN EXCLUSIVE")
        .unwrap();
    let cancel = CancellationToken::new();
    let mut opening = db.memory.execute(
        Box::new(|_| panic!("cold job began with a locked file")),
        &cancel,
    );
    assert!(timeout(CONTENTION, &mut opening).await.is_err());
    timeout(Duration::from_secs(2), db.shutdown.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opening.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert!(!blocker.is_autocommit());
}

#[tokio::test]
async fn cancelling_vacuum_preserves_rows_and_clears_its_progress_handler() {
    let (dir, db) = test_db().await;
    sql(&*db.main, "CREATE TABLE retained(n INTEGER);
        WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n < 20000)
        INSERT INTO retained SELECT n FROM seq;
        CREATE TABLE bloat(x); INSERT INTO bloat VALUES (zeroblob(70 * 1024 * 1024)); DROP TABLE bloat;
        PRAGMA wal_checkpoint(TRUNCATE)").await.unwrap();
    let path = dir.path().join("wing.db");
    let size = fs::metadata(&path).unwrap().len();
    let (signal, entered) = oneshot::channel();
    let (resume, gate) = oneshot::channel();
    let cancel = CancellationToken::new();
    db.main
        .execute(
            Box::new(move |conn| {
                let mut vacuum = Some((signal, gate));
                conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                    if matches!(ctx.action, AuthAction::Attach { .. })
                        && let Some((signal, gate)) = vacuum.take()
                    {
                        signal.send(()).unwrap();
                        gate.blocking_recv().unwrap();
                    }
                    Authorization::Allow
                }))
                .map_err(sqlite_error)
            }),
            &cancel,
        )
        .await
        .unwrap();
    let mut reclaim = Box::pin(reclaim_main(&*db.main, &cancel));
    assert!(poll!(&mut reclaim).is_pending());
    timeout(DEADLINE, entered).await.unwrap().unwrap();
    assert_eq!(
        integer(&*db.usage_reads, "SELECT count(*) FROM retained").await,
        20000
    );
    cancel.cancel();
    resume.send(()).unwrap();
    assert_eq!(
        timeout(DEADLINE, reclaim).await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), size);
    assert_eq!(
        integer(&*db.main, "SELECT sum(n) FROM retained").await,
        200010000
    );
    reclaim_main(&*db.main, &CancellationToken::new())
        .await
        .unwrap();
    assert!(fs::metadata(&path).unwrap().len() < 8 << 20);
    db.shutdown.shutdown().await.unwrap();
}
