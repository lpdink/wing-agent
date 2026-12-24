use rusqlite::{Connection, params};

use crate::boundary::{
    model::{CachePart, CacheSource},
    provider::CacheObservation,
    storage::SqliteJob,
};

use super::*;

pub(super) struct TestDb(pub(super) Arc<Mutex<Connection>>);

#[async_trait]
impl Database for TestDb {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        let db = self.0.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = db.lock().unwrap();
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            job(&mut db)
        })
        .await
        .unwrap()
    }
}

pub(super) fn init(path: &std::path::Path) -> Arc<TestDb> {
    let conn = Connection::open(path).unwrap();
    let source = include_str!("../../../../../libs/core/wing/db/migrations.py");
    for (index, sql) in source.split("\"\"\"").skip(3).step_by(2).enumerate() {
        conn.execute_batch(sql).unwrap();
        conn.pragma_update(None, "user_version", index as i64 + 1)
            .unwrap();
    }
    Arc::new(TestDb(Arc::new(Mutex::new(conn))))
}

pub(super) fn cache_part(label: &str, text: &str) -> CachePart {
    fingerprint::part(label.into(), &json!(text))
}

pub(super) fn observation(
    session: &str,
    purpose: &str,
    parts: Vec<CachePart>,
    prompt: u64,
    cached: u64,
) -> CacheObservation {
    CacheObservation {
        session_id: session.into(),
        parts,
        purpose: purpose.into(),
        model: "model".into(),
        provider: "test-provider".into(),
        prompt_tokens: prompt,
        cached_tokens: cached,
        advance_head: !purpose.starts_with("aside:"),
    }
}

#[tokio::test]
async fn cache_observations_survive_reopen_and_explain_branches() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("wing.db");
    let db = init(&path);
    let ledger = cache_ledger(db.clone());
    let cancel = CancellationToken::new();
    let system = cache_part("system:base", "instruction");
    let mut first = cache_part("rules:/rules.md", "first rule");
    first.source = Some(CacheSource {
        path: "/rules.md".into(),
        mtime: Some("2026-01-01T12:00:00".into()),
        size: Some(10),
    });
    assert!(
        ledger
            .record(
                observation("s", "aside:btw", vec![system.clone()], 1100, 0),
                &cancel
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        ledger
            .record(observation("s", "main", vec![], 0, 0), &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let mut main = vec![system.clone(), first.clone()];
    let cold = ledger
        .record(observation("s", "main", main.clone(), 1200, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cold["verdict"], "cold");
    let mut leaf = main.clone();
    leaf.push(cache_part("history:-:user", "aside"));
    for _ in 0..2 {
        let row = ledger
            .record(
                observation("s", "aside:btw", leaf.clone(), 1300, 1200),
                &cancel,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row["expected"], 1200);
    }
    main.push(cache_part("history:new:user", "question"));
    let row = ledger
        .record(observation("s", "main", main.clone(), 1500, 1000), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "block_granularity");
    assert_eq!(row["expected"], 1200);
    let row = ledger
        .record(observation("s", "main", main.clone(), 1500, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "provider_underdelivered");
    let mut changed = cache_part("rules:/rules.md", "different rule");
    changed.source = first.source.clone();
    main[1] = changed;
    let row = ledger
        .record(observation("s", "main", main.clone(), 1500, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "prefix_broken");
    assert_eq!(row["diverged"], "rules:/rules.md");
    assert_eq!(
        ledger.report("different", 20, &cancel).await.unwrap()["summary"]["actual_rate"],
        Value::Null
    );
    let whole = ledger.report("s", 100, &cancel).await.unwrap();
    assert_eq!(whole["summary"]["calls"], 6);
    let summary = ledger.report("s", 1, &cancel).await.unwrap();
    assert_eq!(summary["summary"], whole["summary"]);
    assert_eq!(summary["calls"].as_array().unwrap().len(), 1);
    let fork = &summary["forks"][0];
    assert_eq!(fork["blame"], "external");
    assert_eq!(fork["kind"], "modify");
    assert_eq!(fork["avoidable"], true);
    assert_eq!(fork["detail"]["path"], "/rules.md");
    assert_ne!(fork["detail"]["sha_before"], fork["detail"]["sha_after"]);
    drop(ledger);
    drop(db);
    let db = Arc::new(TestDb(Arc::new(Mutex::new(
        Connection::open(path).unwrap(),
    ))));
    let ledger = cache_ledger(db.clone());
    assert_eq!(ledger.report("s", 100, &cancel).await.unwrap(), whole);
    db.0.lock()
        .unwrap()
        .execute("UPDATE cache_call SET ts_ms=1 WHERE session_id='s'", [])
        .unwrap();
    let row = ledger
        .record(observation("s", "main", main, 1500, 1500), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "cold_expired");
    ledger.clear("s", &cancel).await.unwrap();
    assert_eq!(
        ledger.report("s", 20, &cancel).await.unwrap()["summary"]["calls"],
        0
    );
}

#[tokio::test]
async fn cache_head_survives_leaf_window_and_corrupt_snapshot_recovers() {
    let temp = tempfile::tempdir().unwrap();
    let db = init(&temp.path().join("wing.db"));
    let ledger = cache_ledger(db.clone());
    let cancel = CancellationToken::new();
    let initial = cache_part("history:u:user", "original");
    let first = vec![initial.clone()];
    ledger
        .record(observation("s", "main", first.clone(), 700, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    let leaf = vec![initial, cache_part("history:-:user", "leaf")];
    for _ in 0..202 {
        ledger
            .record(
                observation("s", "aside:btw", leaf.clone(), 900, 700),
                &cancel,
            )
            .await
            .unwrap()
            .unwrap();
    }
    let count: i64 =
        db.0.lock()
            .unwrap()
            .query_row("SELECT count(*) FROM cache_call", [], |row| row.get(0))
            .unwrap();
    assert_eq!(count, 201);
    let report = ledger.report("s", 250, &cancel).await.unwrap();
    assert_eq!(report["calls"][200]["purpose"], "main");
    let row = ledger
        .record(observation("s", "main", first.clone(), 700, 700), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "hit");
    db.0.lock()
        .unwrap()
        .execute("UPDATE cache_head SET segments=x'006768'", [])
        .unwrap();
    let different = vec![cache_part("history:new:user", "change")];
    let row = ledger
        .record(observation("s", "main", different.clone(), 1, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "prefix_broken");
    assert_eq!(row["diverged"], "");
    let row = ledger
        .record(observation("s", "main", different, 1, 1), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "hit");
    db.0.lock()
        .unwrap()
        .execute(
            "UPDATE cache_call SET cached=? WHERE id=(SELECT max(id) FROM cache_call)",
            params!["corrupt"],
        )
        .unwrap();
    let report = ledger.report("s", 10, &cancel).await.unwrap();
    assert_eq!(report["summary"]["calls"], 199);
}

#[tokio::test]
async fn cache_record_and_clear_only_acknowledge_after_commit() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("wing.db");
    let db = init(&path);
    let ledger = cache_ledger(db.clone());
    let cancel = CancellationToken::new();
    db.0.lock().unwrap().execute_batch("PRAGMA foreign_keys=ON;
        CREATE TABLE parents (id INTEGER PRIMARY KEY);
        CREATE TABLE children (parent INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER failing_commit AFTER INSERT ON cache_call BEGIN INSERT INTO children VALUES (2); END;").unwrap();
    let sample = || {
        observation(
            "s",
            "main",
            vec![cache_part("system:base", "prompt")],
            300,
            0,
        )
    };
    assert!(ledger.record(sample(), &cancel).await.is_err());
    let conn = Connection::open(&path).unwrap();
    for table in ["cache_call", "cache_head", "children"] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
    db.0.lock().unwrap().execute_batch("DROP TRIGGER failing_commit;
        CREATE TRIGGER failing_head BEFORE INSERT ON cache_head BEGIN SELECT RAISE(ABORT, 'head failed'); END;").unwrap();
    assert!(ledger.record(sample(), &cancel).await.is_err());
    assert_eq!(
        ledger.report("s", 20, &cancel).await.unwrap()["summary"]["calls"],
        0
    );
    db.0.lock().unwrap().execute_batch("DROP TRIGGER failing_head;
        CREATE TRIGGER failing_clear BEFORE DELETE ON cache_head BEGIN SELECT RAISE(ABORT, 'clear failed'); END;").unwrap();
    assert!(ledger.record(sample(), &cancel).await.unwrap().is_some());
    assert!(ledger.clear("s", &cancel).await.is_err());
    assert_eq!(
        ledger.report("s", 20, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    cancel.cancel();
    assert_eq!(
        ledger.report("s", 20, &cancel).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn cache_fork_retains_removed_source_and_known_prefix_cost() {
    let temp = tempfile::tempdir().unwrap();
    let db = init(&temp.path().join("wing.db"));
    let ledger = cache_ledger(db.clone());
    let cancel = CancellationToken::new();
    let root = cache_part("history:root:user", "root");
    let child = cache_part("history:suffix:user", "suffix");
    let mut script = cache_part("rules:/old", "rule");
    script.source = Some(CacheSource {
        path: "/old".into(),
        mtime: None,
        size: None,
    });
    let stable = vec![root.clone(), child.clone()];
    ledger
        .record(observation("s", "main", stable.clone(), 1000, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    ledger
        .record(
            observation("s", "compact", vec![root.clone()], 0, 0),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
    let result = ledger
        .record(observation("s", "main", stable.clone(), 2000, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["verdict"], "prefix_broken");
    assert_eq!(result["diverged"], child.label);
    let report = ledger.report("s", 20, &cancel).await.unwrap();
    assert_eq!(report["forks"][0]["kind"], "insert");
    assert_eq!(report["forks"][0]["blame"], "compact");
    assert_eq!(report["forks"][0]["tokens_lost"], 571);
    ledger
        .record(
            observation("remove", "main", vec![root.clone(), script], 1, 0),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
    ledger
        .record(observation("remove", "main", vec![root], 1, 0), &cancel)
        .await
        .unwrap()
        .unwrap();
    let report = ledger.report("remove", 20, &cancel).await.unwrap();
    assert_eq!(report["forks"][0]["kind"], "remove");
    assert_eq!(report["forks"][0]["detail"]["path"], "/old");
    assert_eq!(report["forks"][0]["detail"]["sha_after"], Value::Null);
    assert_eq!(
        ledger
            .record(observation("s", "main", stable, u64::MAX, 0), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
}

#[tokio::test]
async fn cache_report_degrades_only_when_database_is_known_unavailable() {
    struct Unreadable {
        readiness: Option<bool>,
        latched: Option<ErrorKind>,
    }

    #[async_trait]
    impl Database for Unreadable {
        fn readiness(&self) -> Option<bool> {
            self.readiness
        }

        async fn execute(&self, _: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let mut failure = GatewayError::new(ErrorKind::Unavailable, "cache query failed");
            failure.source = self
                .latched
                .map(|kind| Arc::new(GatewayError::new(kind, "latched database failure")).into());
            Err(failure)
        }
    }

    let cancel = CancellationToken::new();
    let ledger = cache_ledger(Arc::new(Unreadable {
        readiness: Some(false),
        latched: Some(ErrorKind::Unavailable),
    }));
    let empty = ledger.report("degraded", 20, &cancel).await.unwrap();
    assert_eq!(empty["session_id"], "degraded");
    assert_eq!(empty["summary"]["calls"], 0);
    for field in ["theory_rate", "actual_rate", "provider_debt_rate"] {
        assert_eq!(empty["summary"][field], Value::Null);
    }
    assert_eq!(empty["calls"], json!([]));
    assert_eq!(empty["forks"], json!([]));

    for (readiness, latched) in [
        (None, None),
        (Some(true), None),
        (Some(false), None),
        (Some(false), Some(ErrorKind::WriteUncertain)),
    ] {
        let ledger = cache_ledger(Arc::new(Unreadable { readiness, latched }));
        let failure = ledger.report("unreadable", 20, &cancel).await.unwrap_err();
        assert_eq!(failure.kind, ErrorKind::Unavailable);
        assert_eq!(failure.detail, "cache query failed");
    }
    cancel.cancel();
    assert_eq!(
        ledger
            .report("cancelled", 20, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn large_cache_record_serializes_clear_and_recovers_a_corrupt_stored_blob() {
    use crate::storage::database;

    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let stores = database::open(temp.path().into(), cancel.child_token())
        .await
        .unwrap();
    let ledger = cache_ledger(stores.main.clone());
    let mut parts: Vec<_> = (0..17_000)
        .map(|n| cache_part(&format!("history:{n}:user"), "context for projection"))
        .collect();
    parts[1].label.push_str(&"x".repeat(32 << 20));
    let large = observation("long", "main", parts.clone(), 50_000, 0);
    ledger.record(large, &cancel).await.unwrap().unwrap();
    let changed = {
        let mut changed = parts.clone();
        changed[0] = cache_part("system:changed", "different source");
        observation("long", "main", changed, 50_000, 0)
    };
    let (updated, short) = tokio::join!(
        ledger.record(changed, &cancel),
        stores.main.execute(
            Box::new(|conn| {
                assert!(
                    conn.query_row("SELECT count(*) FROM cache_call", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap()
                        > 0
                );
                Ok(())
            }),
            &cancel
        )
    );
    assert_eq!(updated.unwrap().unwrap()["diverged"], "system:changed");
    short.unwrap();
    stores
        .main
        .execute(
            Box::new(|conn| {
                conn.execute(
                    "UPDATE cache_head SET segments=zeroblob(34000000) WHERE session_id='long'",
                    [],
                )
                .unwrap();
                Ok(())
            }),
            &cancel,
        )
        .await
        .unwrap();
    let recovered = ledger
        .record(
            observation("long", "main", parts.clone(), 50_000, 0),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered["verdict"], "prefix_broken");
    assert_eq!(recovered["diverged"], "");
    let (cleared, rerecorded) = tokio::join!(
        ledger.clear("long", &cancel),
        ledger.record(observation("long", "main", parts, 50_000, 0), &cancel)
    );
    cleared.unwrap();
    assert_eq!(rerecorded.unwrap().unwrap()["verdict"], "cold");
    assert_eq!(
        ledger.report("long", 2, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    stores.shutdown.shutdown().await.unwrap();
    let restored = database::open(temp.path().into(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        cache_ledger(restored.main)
            .report("long", 2, &cancel)
            .await
            .unwrap()["summary"]["calls"],
        1
    );
    restored.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cache_optimistic_revision_does_not_commit_stale_attribution() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct IndependentWrite {
        database: Arc<TestDb>,
        jobs: AtomicUsize,
    }
    #[async_trait]
    impl Database for IndependentWrite {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            if self.jobs.fetch_add(1, Ordering::SeqCst) == 1 {
                self.database.execute(Box::new(|db| {
                    db.execute_batch("INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count) VALUES('race','2026-01-01T00:00:00','other','main','m','p',40,0,'cold',1)").unwrap();
                    Ok(())
                }), cancel).await?;
            }
            self.database.execute(job, cancel).await
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let native = init(&temp.path().join("wing.db"));
    let ledger = cache_ledger(Arc::new(IndependentWrite {
        database: native.clone(),
        jobs: AtomicUsize::new(0),
    }));
    let cancel = CancellationToken::new();
    let data = observation(
        "race",
        "main",
        vec![cache_part("system:base", "content")],
        100,
        0,
    );
    let error = ledger.record(data, &cancel).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    let report = cache_ledger(native)
        .report("race", 10, &cancel)
        .await
        .unwrap();
    assert_eq!(report["summary"]["calls"], 1);
    assert_eq!(report["calls"][0]["fp"], "other");
}

#[tokio::test]
async fn independent_cache_observation_commits_with_four_records_between_prepare_and_read() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct GateDb {
        db: Arc<dyn Database>,
        calls: AtomicUsize,
        entered: mpsc::UnboundedSender<()>,
        release: CancellationToken,
    }

    #[async_trait]
    impl Database for GateDb {
        async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
            if self.calls.fetch_add(1, Ordering::Relaxed) < 4 {
                self.entered.send(()).unwrap();
                self.release.cancelled().await;
            }
            self.db.execute(job, cancel).await
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let stores = crate::storage::database::open(temp.path().into(), cancel.child_token())
        .await
        .unwrap();
    let (entered, mut blocked) = mpsc::unbounded_channel();
    let release = CancellationToken::new();
    let ledger = cache_ledger(Arc::new(GateDb {
        db: stores.main.clone(),
        calls: AtomicUsize::new(0),
        entered,
        release: release.clone(),
    }));
    let record = |sid: String| {
        let (ledger, cancel) = (ledger.clone(), cancel.clone());
        tokio::spawn(async move {
            ledger
                .record(
                    observation(&sid, "main", vec![cache_part("system", &sid)], 100, 0),
                    &cancel,
                )
                .await
        })
    };
    let held: Vec<_> = (0..4)
        .map(|index| record(format!("held-{index}")))
        .collect();
    for _ in 0..4 {
        timeout(WAIT, blocked.recv()).await.unwrap().unwrap();
    }
    let mut same_session_clear = std::pin::pin!(ledger.clear("held-0", &cancel));
    assert!(futures_util::poll!(&mut same_session_clear).is_pending());
    assert_eq!(
        timeout(WAIT, record("independent".into()))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .unwrap()["verdict"],
        "cold"
    );
    assert_eq!(
        ledger.report("independent", 1, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    assert!(held.iter().all(|job| !job.is_finished()));
    release.cancel();
    for job in held {
        assert_eq!(job.await.unwrap().unwrap().unwrap()["verdict"], "cold");
    }
    timeout(WAIT, same_session_clear).await.unwrap().unwrap();
    assert_eq!(
        ledger.report("held-0", 1, &cancel).await.unwrap()["summary"]["calls"],
        0
    );
    assert_eq!(
        ledger.report("held-1", 1, &cancel).await.unwrap()["summary"]["calls"],
        1
    );
    stores.shutdown.shutdown().await.unwrap();
}
