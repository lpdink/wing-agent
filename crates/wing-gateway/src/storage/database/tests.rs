use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::poll;
use rusqlite::{
    Connection,
    hooks::{AuthAction, AuthContext, Authorization, TransactionOperation},
};
use tempfile::TempDir;
use tokio::{sync::oneshot, time::timeout};

use super::{Databases, open, reclaim_main, sqlite_error, transaction};
use crate::boundary::{CancellationToken, ErrorKind, Result, storage::Database};

#[path = "seams.rs"]
mod seams;

const DEADLINE: Duration = Duration::from_secs(10);
const QUEUED_JOBS: usize = 72;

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
    for (port, path, version, sync, busy, journal) in [
        (&db.main, &paths[0], 8, 1, 5000, "wal"),
        (&db.memory, &paths[1], 0, 2, 5000, "delete"),
    ] {
        assert_eq!(integer(&**port, "PRAGMA user_version").await, version);
        assert_eq!(integer(&**port, "PRAGMA synchronous").await, sync);
        assert_eq!(integer(&**port, "PRAGMA busy_timeout").await, busy);
        assert_eq!(
            read(&**port, |conn| conn.pragma_query_value::<String, _>(
                None,
                "journal_mode",
                |row| row.get(0)
            ))
            .await
            .unwrap(),
            journal
        );
        assert!(path.is_file());
    }
    assert_eq!(
        read(&*db.memory, |conn| conn.query_row(
            "PRAGMA journal_mode = WAL",
            [],
            |row| row.get::<_, String>(0)
        ))
        .await
        .unwrap(),
        "wal"
    );
    db.memory.execute(Box::new(|conn| transaction(conn, |tx| {
        tx.execute_batch("CREATE VIRTUAL TABLE example USING fts5(content); INSERT INTO example VALUES ('Unicode 世界')")
    })), &CancellationToken::new()).await.unwrap();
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
        assert_eq!(
            fs::metadata(&paths[1]).unwrap().permissions().mode() & 0o777,
            0o600
        );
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
    let (dir, db) = test_db().await;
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
          INSERT INTO audit_llm_call(ts_ms,ts,model,prompt_tokens) VALUES (1,'2025-01-01','test',123)")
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
    let reopened = Connection::open(dir.path().join("wing.db")).unwrap();
    assert_eq!(audit_count(&reopened), 1);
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
                    conn.execute_batch("INSERT INTO parent VALUES (2)")?;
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
            Box::new(|conn| transaction(conn, |conn| conn.execute_batch("ROLLBACK"))),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(ended.kind, ErrorKind::Unavailable);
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
    assert!(db.database_ready());
    let error = db.main.execute(Box::new(|conn| {
        conn.execute_batch("BEGIN; INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','test')").map_err(sqlite_error)?;
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction { operation: TransactionOperation::Rollback } => Authorization::Deny,
            _ => Authorization::Allow,
        })).map_err(sqlite_error)
    }), &CancellationToken::new()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    assert!(!db.database_ready());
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
            })
        }),
        &cancel,
    );
    assert!(poll!(&mut first).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    let mut queued = Vec::new();
    for id in 0..QUEUED_JOBS {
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
    release.send(()).unwrap();
    for job in queued {
        timeout(DEADLINE, job).await.unwrap().unwrap();
    }
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM jobs").await,
        QUEUED_JOBS as i64 + 1
    );
    stop.cancel();
    assert_eq!(
        sql(&*db.main, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        sql(&*db.memory, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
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
    assert_eq!(observed, (-1..QUEUED_JOBS as i64).collect::<Vec<_>>());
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
                )?;
                entered.send(()).unwrap();
                wait.blocking_recv().unwrap();
                conn.execute_batch("INSERT INTO missing_table VALUES (1)")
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

    let dir = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let memory = std::sync::Arc::new(super::worker::Memory::new(
        dir.path().join("memory.db"),
        stop.clone(),
    ));
    let (entered, inside) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut memory_job = memory.execute(
        Box::new(move |_| {
            entered.send(()).unwrap();
            wait.blocking_recv().unwrap();
            Ok(())
        }),
        &cancel,
    );
    assert!(poll!(&mut memory_job).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    let mut joiner = super::worker::Joiner::start().unwrap();
    joiner.main = Some(std::thread::spawn(|| {
        panic!("SQLite thread exited unexpectedly")
    }));
    let owners = super::worker::Owners::new(
        stop.clone(),
        super::DatabaseReadiness {
            ready: Default::default(),
            stop: stop.clone(),
        },
        joiner,
        memory.clone(),
    );
    let mut shutdown = owners.shutdown();
    assert!(poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    memory_job.await.unwrap();
    let error = timeout(DEADLINE, shutdown).await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(owners.shutdown().await.unwrap_err().detail, error.detail);
}

#[tokio::test]
async fn transaction_blocks_later_statements_after_rollback_or_aborted_statement() {
    let (dir, db) = test_db().await;
    let cancel = CancellationToken::new();
    for trigger in [
        "CREATE TRIGGER fail BEFORE INSERT ON guarded WHEN NEW.n = 2 BEGIN SELECT RAISE(ROLLBACK, 'test'); END",
        "CREATE TRIGGER fail BEFORE INSERT ON guarded WHEN NEW.n = 2 BEGIN SELECT RAISE(ABORT, 'test'); END",
    ] {
        sql(&*db.main, "CREATE TABLE guarded(n INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        sql(&*db.main, trigger).await.unwrap();
        let error = db
            .main
            .execute(
                Box::new(|conn| {
                    transaction(conn, |tx| {
                        tx.execute("INSERT INTO guarded VALUES (?)", [1])?;
                        assert!(tx.execute("INSERT INTO guarded VALUES (?)", [2]).is_err());
                        assert!(tx.execute("INSERT INTO guarded VALUES (?)", [3]).is_err());
                        assert!(
                            tx.query_row("SELECT count(*) FROM guarded", [], |row| row
                                .get::<_, i64>(0))
                                .is_err()
                        );
                        Ok(())
                    })
                }),
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert_eq!(integer(&*db.main, "SELECT count(*) FROM guarded").await, 0);
        let error = db.main.execute(Box::new(|conn| transaction(conn, |tx| {
            tx.execute_batch("INSERT INTO guarded VALUES (4); COMMIT; INSERT INTO guarded VALUES (5)")
        })), &cancel).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        db.main
            .execute(
                Box::new(|conn| {
                    transaction(conn, |tx| {
                        tx.execute("INSERT INTO guarded VALUES (6)", [])?;
                        assert_eq!(tx.last_insert_rowid(), 6);
                        assert_eq!(
                            tx.query_row("SELECT count(*) FROM guarded", [], |row| row
                                .get::<_, i64>(0))?,
                            1
                        );
                        assert_eq!(
                            tx.query("SELECT n FROM guarded ORDER BY n", [], |row| row
                                .get::<_, i64>(0))?,
                            [6]
                        );
                        Ok(())
                    })
                }),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(integer(&*db.main, "SELECT n FROM guarded").await, 6);
        sql(&*db.main, "DROP TABLE guarded").await.unwrap();
    }
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(
        version(&Connection::open(dir.path().join("wing.db")).unwrap()),
        8
    );
}

#[tokio::test]
async fn queued_jobs_execute_after_a_real_sqlite_busy_wait() {
    let (dir, db) = test_db().await;
    let external = Connection::open(dir.path().join("wing.db")).unwrap();
    external.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (entered, inside) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut running = db.main.execute(
        Box::new(move |conn| {
            conn.busy_timeout(Duration::from_millis(1100))
                .map_err(sqlite_error)?;
            entered.send(()).unwrap();
            wait.blocking_recv().unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").map_err(sqlite_error)
        }),
        &cancel,
    );
    assert!(poll!(&mut running).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    let mut queued = db.main.execute(
        Box::new(|conn| {
            conn.query_row("SELECT 17", [], |row| row.get::<_, i64>(0))
                .map(|value| assert_eq!(value, 17))
                .map_err(sqlite_error)
        }),
        &cancel,
    );
    assert!(poll!(&mut queued).is_pending());
    release.send(()).unwrap();
    let error = timeout(DEADLINE, running).await.unwrap().unwrap_err();
    assert!(super::is_busy(
        error.source.as_ref().unwrap().downcast_ref().unwrap()
    ));
    timeout(DEADLINE, queued).await.unwrap().unwrap();
    external.execute_batch("ROLLBACK").unwrap();
    assert_eq!(integer(&*db.main, "PRAGMA busy_timeout").await, 5000);
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_running_commit_and_rejects_unstarted_jobs() {
    let (dir, db) = test_db().await;
    let (entered, inside) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut running = db.main.execute(Box::new(move |conn| transaction(conn, |tx| {
        tx.execute_batch("INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','in-flight')")?;
        entered.send(()).unwrap();
        wait.blocking_recv().unwrap();
        Ok(())
    })), &cancel);
    assert!(poll!(&mut running).is_pending());
    timeout(DEADLINE, inside).await.unwrap().unwrap();
    let mut queued = db.main.execute(
        Box::new(|conn| {
            conn.execute_batch(
                "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (2,'2025-01-01','queued')",
            )
            .map_err(sqlite_error)
        }),
        &cancel,
    );
    assert!(poll!(&mut queued).is_pending());
    let mut shutdown = db.shutdown.shutdown();
    assert!(poll!(&mut shutdown).is_pending());
    drop(shutdown);
    assert_eq!(
        sql(&*db.memory, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    release.send(()).unwrap();
    running.await.unwrap();
    assert_eq!(queued.await.unwrap_err().kind, ErrorKind::Cancelled);
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(
        audit_count(&Connection::open(dir.path().join("wing.db")).unwrap()),
        1
    );
    assert!(!dir.path().join("memory").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_memory_jobs_share_one_owner_and_connection() {
    let (dir, db) = test_db().await;
    assert!(!dir.path().join("memory").exists());
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(3));
    let worker_id = || {
        let memory = db.memory.clone();
        let start = start.clone();
        tokio::spawn(async move {
            start.wait().await;
            read(&*memory, |_| Ok(std::thread::current().id()))
                .await
                .unwrap()
        })
    };
    let (left, right) = (worker_id(), worker_id());
    start.wait().await;
    assert_eq!(left.await.unwrap(), right.await.unwrap());
    db.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn reclaim_shrinks_main_at_non_utf8_path() {
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let core = dir.path().join(std::ffi::OsStr::from_bytes(b"core-\xff"));
    let db = open(core.clone(), CancellationToken::new()).await.unwrap();
    sql(&*db.main, "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES (1,'2025-01-01','test');
         CREATE TABLE bloat(x); INSERT INTO bloat VALUES (zeroblob(70 * 1024 * 1024)); DROP TABLE bloat;
         PRAGMA wal_checkpoint(TRUNCATE)").await.unwrap();
    let path = core.join("wing.db");
    assert!(checkpoint_size(&path) > 70 << 20);
    reclaim_main(&*db.main, &CancellationToken::new())
        .await
        .unwrap();
    assert!(checkpoint_size(&path) < 8 << 20);
    assert_eq!(
        integer(&*db.main, "SELECT count(*) FROM audit_llm_call").await,
        1
    );
    db.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn memory_reads_take_separate_snapshots_while_the_writer_waits() {
    let (dir, db) = test_db().await;
    sql(
        &*db.memory,
        "PRAGMA journal_mode=WAL; CREATE TABLE notes(value INTEGER); INSERT INTO notes VALUES (1)",
    )
    .await
    .unwrap();
    let other = Connection::open(dir.path().join("memory/memory.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (entered, started) = oneshot::channel();
    let cancel = CancellationToken::new();
    let mut writing = db.memory.execute(
        Box::new(|conn| {
            entered.send(()).unwrap();
            conn.execute_batch("INSERT INTO notes VALUES (2)")
                .map_err(sqlite_error)
        }),
        &cancel,
    );
    assert!(poll!(&mut writing).is_pending());
    timeout(DEADLINE, started).await.unwrap().unwrap();
    let readers: Vec<_> = (0..34)
        .map(|_| {
            read(&*db.memory_reads, |conn| {
                conn.query_row("SELECT sum(value) FROM notes", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
        })
        .collect();
    for observed in timeout(
        Duration::from_secs(3),
        futures_util::future::join_all(readers),
    )
    .await
    .unwrap()
    {
        assert_eq!(observed.unwrap(), 1);
    }
    assert!(poll!(&mut writing).is_pending());
    assert!(
        sql(&*db.memory_reads, "INSERT INTO notes VALUES (99)")
            .await
            .is_err()
    );
    let interrupted = CancellationToken::new();
    interrupted.cancel();
    assert_eq!(
        db.memory_reads
            .execute(Box::new(|_| panic!("cancelled read ran")), &interrupted)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    other.execute_batch("COMMIT").unwrap();
    timeout(DEADLINE, writing).await.unwrap().unwrap();
    assert_eq!(
        integer(&*db.memory_reads, "SELECT sum(value) FROM notes").await,
        3
    );
    db.shutdown.shutdown().await.unwrap();
    assert_eq!(
        sql(&*db.memory_reads, "SELECT 1").await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sqlite_join_thread_start_failure_keeps_the_os_error() {
    const CHILD: &str = "WING_SQLITE_JOIN_EAGAIN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let uid_map = fs::read_to_string("/proc/self/uid_map").unwrap();
        let initial_root =
            unsafe { libc::getuid() == 0 } && uid_map.split_whitespace().take(2).eq(["0", "0"]);
        if initial_root {
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::database::tests::sqlite_join_thread_start_failure_keeps_the_os_error",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let mut previous = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut previous) },
        0
    );
    let blocked = libc::rlimit {
        rlim_cur: 0,
        ..previous
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &blocked) }, 0);
    let result = super::worker::Joiner::start();
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &previous) }, 0);
    let error = result.err().unwrap();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert_eq!(error.detail, "Cannot start SQLite join thread");
    assert_eq!(
        error
            .source
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(libc::EAGAIN)
    );
    eprintln!("SQLite join thread startup preserved native EAGAIN");
}
