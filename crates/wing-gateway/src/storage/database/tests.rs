use std::{
    fs,
    path::{Path, PathBuf},
    task::Poll,
    time::Duration,
};

use futures_util::poll;
use rusqlite::{
    Connection,
    hooks::{AuthAction, AuthContext, Authorization, TransactionOperation},
};
use tempfile::TempDir;
use tokio::{sync::oneshot, time::timeout};

use super::{
    Databases, connection::STEADY_BUSY, open, reclaim_main, sqlite_error, transaction,
    worker::QUEUE_CAPACITY,
};
use crate::boundary::{CancellationToken, ErrorKind, Result, storage::Database};

const DEADLINE: Duration = Duration::from_secs(10);

async fn test_db() -> (TempDir, Databases) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    (dir, db)
}

async fn read<T: Send + 'static>(
    db: &dyn Database,
    query: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T> {
    let (send, recv) = oneshot::channel();
    db.execute(
        Box::new(move |conn| {
            let result = query(conn).map_err(sqlite_error)?;
            send.send(result).ok();
            Ok(())
        }),
        &CancellationToken::new(),
    )
    .await?;
    Ok(recv.await.unwrap())
}

async fn sql(db: &dyn Database, script: &'static str) -> Result<()> {
    db.execute(
        Box::new(move |conn| conn.execute_batch(script).map_err(sqlite_error)),
        &CancellationToken::new(),
    )
    .await
}

async fn integer(db: &dyn Database, query: &'static str) -> i64 {
    read(db, move |conn| conn.query_row(query, [], |row| row.get(0)))
        .await
        .unwrap()
}

fn version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

fn audit_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM audit_llm_call", [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn new_main_and_lazy_memory_keep_distinct_paths_pragmas_and_schema() {
    let (dir, db) = test_db().await;
    let memory_dir = dir.path().join("memory");
    assert!(!memory_dir.exists());
    let paths = [dir.path().join("wing.db"), memory_dir.join("memory.db")];
    for (port, path, version, sync) in [(&db.main, &paths[0], 8, 1), (&db.memory, &paths[1], 0, 2)]
    {
        assert_eq!(integer(&**port, "PRAGMA user_version").await, version);
        assert_eq!(integer(&**port, "PRAGMA synchronous").await, sync);
        assert_eq!(
            integer(&**port, "PRAGMA busy_timeout").await as u128,
            STEADY_BUSY.as_millis()
        );
        assert_eq!(
            read(&**port, |conn| conn.pragma_query_value::<String, _>(
                None,
                "journal_mode",
                |row| row.get(0)
            ))
            .await
            .unwrap(),
            "wal"
        );
        assert!(path.is_file());
    }
    sql(&*db.memory, "CREATE VIRTUAL TABLE example USING fts5(content); INSERT INTO example VALUES ('Unicode 世界')").await.unwrap();
    assert_eq!(
        integer(
            &*db.memory,
            "SELECT count(*) FROM example WHERE example MATCH '世界'"
        )
        .await,
        1
    );
    assert_eq!(
        integer(
            &*db.main,
            "SELECT count(*) FROM sqlite_schema WHERE name='example'"
        )
        .await,
        0
    );
    assert_eq!(
        integer(
            &*db.memory,
            "SELECT count(*) FROM sqlite_schema WHERE name='audit_llm_call'"
        )
        .await,
        0
    );
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM usage_rollup_meta").await,
        0
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&memory_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
            assert_eq!(
                fs::metadata(memory_dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    db.shutdown.shutdown().await.unwrap();
    let reopened = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        integer(&*reopened.memory, "SELECT count(*) FROM example").await,
        1
    );
    reopened.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_startup_migrates_each_version_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let (first, second) = tokio::join!(
        open(path.clone(), CancellationToken::new()),
        open(path, CancellationToken::new())
    );
    for db in [first.unwrap(), second.unwrap()] {
        assert_eq!(integer(&*db.main, "PRAGMA user_version").await, 8);
        assert_eq!(
            integer(
                &*db.main,
                "SELECT count(*) FROM sqlite_schema WHERE name = 'cache_head'"
            )
            .await,
            1
        );
        db.shutdown.shutdown().await.unwrap();
    }
}

const V1: &str = include_str!("v1.sql");
const V2: &str = include_str!("v2.sql");
const V3: &str = include_str!("v3.sql");

#[tokio::test]
async fn v3_upgrade_retains_source_data_and_rebuilds_derived_cache_schema() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = Connection::open(dir.path().join("wing.db")).unwrap();
    for migration in [V1, V2, V3] {
        legacy.execute_batch(migration).unwrap();
    }
    legacy.execute_batch("PRAGMA user_version=3;
      INSERT INTO audit_llm_call(ts_ms,ts,model,prompt_tokens) VALUES (1,'2025-01-01','base',123);
      INSERT INTO wake_trigger(kind,target_session_id,created_at_ms) VALUES ('timer','session',1);
      INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count)
        VALUES ('session','2025-01-01','old','turn','model','provider',1,0,'cold',0);").unwrap();
    drop(legacy);
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(integer(&*db.main, "PRAGMA user_version").await, 8);
    assert_eq!(
        integer(&*db.main, "SELECT prompt_tokens FROM audit_llm_call").await,
        123
    );
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM wake_trigger").await,
        1
    );
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM cache_call").await,
        0
    );
    assert_eq!(
        integer(
            &*db.main,
            "SELECT count(*) FROM sqlite_schema WHERE name='cache_segment'"
        )
        .await,
        0
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn failing_migration_rolls_back_its_sql_and_keeps_last_confirmed_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wing.db");
    let before = Connection::open(&path).unwrap();
    before
        .execute_batch(
            "CREATE TABLE wake_trigger (marker TEXT); INSERT INTO wake_trigger VALUES ('keep')",
        )
        .unwrap();
    drop(before);
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    let error = sql(&*db.main, "DROP TABLE wake_trigger").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.detail.contains("migration 2"), "{error:?}");
    db.shutdown.shutdown().await.unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(version(&conn), 1);
    assert_eq!(
        conn.query_row("SELECT marker FROM wake_trigger", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
    drop(conn);

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE wake_trigger; CREATE INDEX idx_wake_source ON audit_llm_call(ts_ms)",
    )
    .unwrap();
    drop(conn);
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    db.shutdown.shutdown().await.unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(version(&conn), 1);
    assert!(!conn.table_exists(None, "wake_trigger").unwrap());
    conn.execute_batch("DROP INDEX idx_wake_source").unwrap();
    drop(conn);
    let restored = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(integer(&*restored.main, "PRAGMA user_version").await, 8);
    restored.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn future_version_and_invalid_main_do_not_prevent_memory_use() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wing.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA user_version=999; CREATE TABLE future_table(x); INSERT INTO future_table VALUES (1)").unwrap();
    drop(conn);
    let before = fs::read(&path).unwrap();
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    let error = sql(&*db.main, "CREATE TABLE bogus(x)").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.detail.contains("999"));
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 0);
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    fs::write(&path, b"invalid sqlite bytes").unwrap();
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 0);
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(fs::read(path).unwrap(), b"invalid sqlite bytes");
}

#[cfg(unix)]
#[tokio::test]
async fn memory_rejects_symlinks_and_repairs_permissions_on_retry() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (dir, db) = test_db().await;
    let memory_dir = dir.path().join("memory");
    fs::create_dir(&memory_dir).unwrap();
    let target = dir.path().join("untouched");
    fs::write(&target, "outside").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    let memory = memory_dir.join("memory.db");
    let side = memory_dir.join("memory.db-journal");
    for link in [&memory, &side] {
        symlink(&target, link).unwrap();
        assert_eq!(
            sql(&*db.memory, "SELECT 1").await.unwrap_err().kind,
            ErrorKind::Unavailable
        );
        assert_eq!(integer(&*db.main, "PRAGMA user_version").await, 8);
        fs::remove_file(link).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "outside");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    fs::set_permissions(&memory, fs::Permissions::from_mode(0o664)).unwrap();
    sql(&*db.memory, "CREATE TABLE accepted_after_repair(x)")
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(memory).unwrap().permissions().mode() & 0o777,
        0o600
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_writer_lock_reports_busy_and_other_database_stays_available() {
    let (dir, db) = test_db().await;
    let blocker = Connection::open(dir.path().join("wing.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cancel = CancellationToken::new();
    let write = db.main.execute(
        Box::new(|conn| {
            conn.busy_timeout(Duration::from_millis(100))
                .map_err(sqlite_error)?;
            transaction(conn, |_| {
                panic!("operation must not run without writer lock")
            })
        }),
        &cancel,
    );
    let (blocked, _) = tokio::join!(write, async {
        timeout(DEADLINE, sql(&*db.memory, "CREATE TABLE unrelated(x)"))
            .await
            .unwrap()
            .unwrap();
    });
    assert_eq!(blocked.unwrap_err().kind, ErrorKind::TimedOut);
    assert_eq!(integer(&*db.main, "PRAGMA busy_timeout").await, 5000);
    blocker.execute_batch("ROLLBACK").unwrap();
    sql(&*db.main, "CREATE TABLE resumed(x)").await.unwrap();
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_lock_budget_degrades_and_reopen_after_lock_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = Connection::open(dir.path().join("wing.db")).unwrap();
    blocker
        .execute_batch("CREATE TABLE existing(x); BEGIN IMMEDIATE")
        .unwrap();
    let db = timeout(DEADLINE, open(dir.path().into(), CancellationToken::new()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 0);
    blocker.execute_batch("ROLLBACK").unwrap();
    db.shutdown.shutdown().await.unwrap();
    let db = open(dir.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(integer(&*db.main, "PRAGMA user_version").await, 8);
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn audit_rollback_preserves_usage_and_connection_can_commit_the_next_job() {
    let (_, db) = test_db().await;
    sql(
        &*db.main,
        "CREATE TRIGGER fail_audit BEFORE INSERT ON audit_llm_call
         BEGIN SELECT RAISE(ROLLBACK, 'forced audit rollback'); END",
    )
    .await
    .unwrap();
    let record = |conn: &mut Connection| {
        transaction(conn, |conn| {
            conn.execute_batch("INSERT INTO usage_rollup(day, prompt_tokens) VALUES ('2025-01-01',123);
          INSERT INTO audit_llm_call(ts_ms,ts,model,prompt_tokens) VALUES (1,'2025-01-01','test',123)").map_err(sqlite_error)
        })
    };
    let cancel = CancellationToken::new();
    assert_eq!(
        db.main
            .execute(Box::new(record), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM audit_llm_call").await,
        0
    );
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM usage_rollup").await,
        0
    );
    sql(&*db.main, "DROP TRIGGER fail_audit").await.unwrap();
    db.main.execute(Box::new(record), &cancel).await.unwrap();
    assert_eq!(
        integer(&*db.main, "SELECT prompt_tokens FROM audit_llm_call").await,
        123
    );
    assert_eq!(
        integer(&*db.main, "SELECT prompt_tokens FROM usage_rollup").await,
        123
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn unfinished_sql_panic_and_failed_commit_settle_without_leaking_transaction() {
    let (_dir, db) = test_db().await;
    sql(
        &*db.main,
        "PRAGMA foreign_keys=ON; CREATE TABLE parent(id PRIMARY KEY);
      CREATE TABLE child(id REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let hang = sql(&*db.main, "BEGIN IMMEDIATE; INSERT INTO parent VALUES (1)")
        .await
        .unwrap_err();
    assert_eq!(hang.kind, ErrorKind::Internal);
    let panic = db
        .main
        .execute(
            Box::new(|conn| {
                transaction(conn, |conn| {
                    conn.execute_batch("INSERT INTO parent VALUES (2)")
                        .map_err(sqlite_error)?;
                    panic!("in-flight job panic")
                })
            }),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(panic.kind, ErrorKind::WriteUncertain);
    let commit = db
        .main
        .execute(
            Box::new(|conn| {
                transaction(conn, |conn| {
                    conn.execute_batch("INSERT INTO child VALUES (99)")
                        .map_err(sqlite_error)
                })
            }),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(commit.kind, ErrorKind::Unavailable);
    let abort = db
        .main
        .execute(
            Box::new(|conn| {
                transaction(conn, |conn| {
                    conn.execute_batch(
                        "INSERT INTO parent VALUES (3); INSERT INTO parent VALUES (3)",
                    )
                    .map_err(sqlite_error)
                })
            }),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(abort.kind, ErrorKind::Unavailable);
    let commit = db
        .main
        .execute(
            Box::new(|conn| {
                conn.commit_hook(Some(|| true)).map_err(sqlite_error)?;
                let result = transaction(conn, |conn| {
                    conn.execute_batch("INSERT INTO parent VALUES (4)")
                        .map_err(sqlite_error)
                });
                conn.commit_hook(None::<fn() -> bool>)
                    .map_err(sqlite_error)?;
                result
            }),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(commit.kind, ErrorKind::WriteUncertain);
    let ended = db
        .main
        .execute(
            Box::new(|conn| {
                transaction(conn, |conn| {
                    conn.execute_batch("ROLLBACK").map_err(sqlite_error)
                })
            }),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(ended.kind, ErrorKind::WriteUncertain);
    assert_eq!(integer(&*db.main, "SELECT count(*) FROM parent").await, 0);
    assert_eq!(integer(&*db.main, "SELECT count(*) FROM child").await, 0);
    sql(&*db.main, "INSERT INTO parent VALUES (1)")
        .await
        .unwrap();
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_rollback_disables_the_connection() {
    let (dir, db) = test_db().await;
    let error = db.main.execute(Box::new(|conn| {
        conn.execute_batch("BEGIN; INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','test')").map_err(sqlite_error)?;
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction { operation: TransactionOperation::Rollback } => Authorization::Deny,
            _ => Authorization::Allow,
        })).map_err(sqlite_error)
    }), &CancellationToken::new()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        0
    );
}

#[tokio::test]
async fn accepted_jobs_drain_in_fifo_order_even_if_callers_disappear() {
    let dir = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let db = open(dir.path().into(), stop.clone()).await.unwrap();
    sql(
        &*db.main,
        "CREATE TABLE jobs(id INTEGER PRIMARY KEY, payload INTEGER)",
    )
    .await
    .unwrap();
    let (entered, inside) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut first = db.main.execute(
        Box::new(move |conn| {
            transaction(conn, |conn| {
                entered.send(()).unwrap();
                wait.blocking_recv().unwrap();
                conn.execute_batch("INSERT INTO jobs(payload) VALUES (-1)")
                    .map_err(sqlite_error)
            })
        }),
        &cancel,
    );
    assert!(poll!(&mut first).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    let mut queued = Vec::new();
    for id in 0..QUEUE_CAPACITY {
        let mut next = db.main.execute(
            Box::new(move |conn| {
                conn.execute("INSERT INTO jobs(payload) VALUES (?)", [id as i64])
                    .map(|_| ())
                    .map_err(sqlite_error)
            }),
            &cancel,
        );
        assert!(poll!(&mut next).is_pending());
        queued.push(next);
    }
    assert_eq!(
        sql(&*db.main, "INSERT INTO jobs(payload) VALUES (999)")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Overloaded
    );
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 0);
    cancel.cancel();
    assert_eq!(
        db.main
            .execute(Box::new(|_| panic!("already cancelled")), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    drop(first);
    drop(queued.pop());
    stop.cancel();
    let mut shutdown = db.shutdown.shutdown();
    assert!(matches!(poll!(&mut shutdown), Poll::Pending));
    drop(shutdown);
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        sql(&*db.memory, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    release.send(()).unwrap();
    for job in queued {
        timeout(DEADLINE, job).await.unwrap().unwrap();
    }
    let (one, two) = tokio::join!(db.shutdown.shutdown(), db.shutdown.shutdown());
    one.unwrap();
    two.unwrap();
    let conn = Connection::open(dir.path().join("wing.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT payload FROM jobs ORDER BY id")
        .unwrap();
    let observed = stmt
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(observed, (-1..QUEUE_CAPACITY as i64).collect::<Vec<_>>());
}

#[tokio::test]
async fn cancelling_startup_closes_both_owners() {
    let dir = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let gate = Connection::open(dir.path().join("wing.db")).unwrap();
    gate.execute_batch("CREATE TABLE existing(x); BEGIN IMMEDIATE")
        .unwrap();
    let mut opening = Box::pin(open(dir.path().into(), stop.clone()));
    assert!(poll!(&mut opening).is_pending());
    stop.cancel();
    assert!(
        matches!(timeout(DEADLINE, opening).await.unwrap(), Err(error) if error.kind == ErrorKind::Cancelled)
    );
    assert!(!dir.path().join("memory").exists());
    assert!(
        matches!(open(dir.path().into(), stop).await, Err(error) if error.kind == ErrorKind::Cancelled)
    );
}

fn checkpoint_size(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[tokio::test]
async fn reclaim_respects_thresholds_and_retries_checkpoint_after_reader_leaves() {
    let (dir, db) = test_db().await;
    let cancel = CancellationToken::new();
    reclaim_main(&*db.main, &cancel).await.unwrap();
    sql(&*db.main, "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','test');
         CREATE TABLE bloat(x); INSERT INTO bloat VALUES (zeroblob(70 * 1024 * 1024)); DROP TABLE bloat;
         PRAGMA wal_checkpoint(TRUNCATE)").await.unwrap();
    let path: PathBuf = dir.path().join("wing.db");
    let bloated = checkpoint_size(&path);
    assert!(bloated > 70 << 20);
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(audit_count(&reader), 1);
    assert_eq!(
        reclaim_main(&*db.main, &cancel).await.unwrap_err().kind,
        ErrorKind::TimedOut
    );
    assert_eq!(integer(&*db.main, "PRAGMA freelist_count").await, 0);
    assert_eq!(checkpoint_size(&path), bloated);
    reader.execute_batch("ROLLBACK").unwrap();
    reclaim_main(&*db.main, &cancel).await.unwrap();
    assert!(checkpoint_size(&path) < 8 << 20);
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM audit_llm_call").await,
        1
    );
    assert_eq!(integer(&*db.main, "PRAGMA user_version").await, 8);
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn non_directory_core_reports_open_failures_without_running_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let core = dir.path().join("core");
    fs::write(&core, b"keep").unwrap();
    let db = open(core.clone(), CancellationToken::new()).await.unwrap();
    for port in [db.main, db.memory] {
        let error = port
            .execute(
                Box::new(|_| panic!("job ran without a database")),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert!(
            error.detail.contains("create SQLite directory")
                || error.detail.contains("prepare Memory database files")
        );
    }
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(fs::read(core).unwrap(), b"keep");
}

#[cfg(unix)]
#[tokio::test]
async fn memory_resolves_existing_directory_alias_and_preserves_its_version() {
    use std::os::unix::fs::symlink;

    let (dir, db) = test_db().await;
    let actual = dir.path().join("actual-memory");
    fs::create_dir(&actual).unwrap();
    symlink(&actual, dir.path().join("memory")).unwrap();
    let original = Connection::open(actual.join("memory.db")).unwrap();
    original.execute_batch("PRAGMA user_version=4000000; CREATE TABLE service_owned(value); INSERT INTO service_owned VALUES (7)").unwrap();
    drop(original);
    assert_eq!(integer(&*db.memory, "PRAGMA user_version").await, 4000000);
    assert_eq!(
        integer(&*db.memory, "SELECT value FROM service_owned").await,
        7
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn abandoned_failing_job_rolls_back_and_shutdown_is_local() {
    let dir = tempfile::tempdir().unwrap();
    let parent_stop = CancellationToken::new();
    let db = open(dir.path().into(), parent_stop.clone()).await.unwrap();
    let (entered, inside) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut job = db.main.execute(
        Box::new(move |conn| {
            transaction(conn, |conn| {
                conn.execute_batch(
                    "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','test')",
                )
                .map_err(sqlite_error)?;
                entered.send(()).unwrap();
                wait.blocking_recv().unwrap();
                conn.execute_batch("INSERT INTO missing_table VALUES (1)")
                    .map_err(sqlite_error)
            })
        }),
        &cancel,
    );
    assert!(poll!(&mut job).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    drop(job);
    release.send(()).unwrap();
    db.shutdown.shutdown().await.unwrap();
    assert!(!parent_stop.is_cancelled());
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        0
    );
}

#[tokio::test]
async fn shutdown_surfaces_owner_panic_after_joining_both_threads() {
    use crate::boundary::Shutdown;

    let (release, wait) = oneshot::channel();
    let failed = std::thread::spawn(|| panic!("SQLite thread exited unexpectedly"));
    let other = std::thread::spawn(move || {
        wait.blocking_recv().unwrap();
        Ok(())
    });
    let owners = super::worker::Owners::new(CancellationToken::new(), failed, other);
    let mut shutdown = owners.shutdown();
    assert!(poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    let error = timeout(DEADLINE, shutdown).await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(owners.shutdown().await.unwrap_err().detail, error.detail);
}
