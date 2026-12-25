use std::io::Write;
use std::os::unix::fs::symlink;

use flate2::{Compression, write::GzEncoder};

use super::*;
use crate::boundary::CancellationToken;
use crate::storage::{MoveDirection, open, tests::fixture};

fn controls(paths: &Paths) {
    fs::write(paths.core.join("config.yaml"), "gateway: {}\n").unwrap();
    drop(InstanceLock::acquire(paths, "fixture", 0).unwrap());
}

fn refused(paths: &Paths, message: &str) {
    let error = check(paths).unwrap_err();
    assert!(
        matches!(error, CutbackError::Refused(_)) && error.to_string().contains(message),
        "{error}"
    );
}

#[tokio::test]
async fn cutback_uses_both_real_locks_and_never_initializes_missing_data() {
    let (root, paths, storage, _) = fixture().await;
    storage.shutdown.shutdown().await.unwrap();
    refused(&paths, "gateway.lock");
    controls(&paths);
    let before = fs::read(paths.core.join("wing.db")).unwrap();
    assert_eq!(check(&paths).unwrap().sessions, paths.sessions);
    assert_eq!(fs::read(paths.core.join("wing.db")).unwrap(), before);
    let holder = InstanceLock::acquire(&paths, "fixture", 0).unwrap();
    assert!(matches!(check(&paths), Err(CutbackError::Locked(_))));
    let other_core = root.path().join("elsewhere");
    fs::create_dir(&other_core).unwrap();
    for name in ["config.yaml", "gateway.lock", "wing.db"] {
        fs::copy(paths.core.join(name), other_core.join(name)).unwrap();
    }
    let alternate = Paths {
        core: other_core,
        sessions: paths.sessions.clone(),
    };
    assert!(matches!(check(&alternate), Err(CutbackError::Locked(_))));
    drop(holder);
    assert!(check(&alternate).is_ok());
    let missing = root.path().join("mistyped");
    refused(
        &Paths {
            core: paths.core.clone(),
            sessions: missing.clone(),
        },
        "resolve",
    );
    assert!(!missing.exists());
    symlink(&paths.sessions, &missing).unwrap();
    refused(
        &Paths {
            core: paths.core.clone(),
            sessions: missing,
        },
        "without links",
    );
    let overlap = Paths {
        core: paths.core.clone(),
        sessions: paths.core.clone(),
    };
    refused(&overlap, "overlap");
    fs::remove_file(paths.core.join("config.yaml")).unwrap();
    refused(&paths, "config.yaml is missing");
}

#[tokio::test]
async fn cutback_handles_committed_and_pending_session_proofs() {
    let (_root, paths, storage, cancel) = fixture().await;
    controls(&paths);
    let entry = storage.file.claim("good", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(
            &entry,
            serde_json::json!({"session_name":"ready"})
                .as_object()
                .unwrap()
                .clone(),
            &cancel,
        )
        .await
        .unwrap();
    let history = storage.file.open_log(&entry, &cancel).await.unwrap();
    history
        .append(
            vec![
                serde_json::json!({"uuid":"one","role":"user","content":"ready"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
            &cancel,
        )
        .await
        .unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let live = paths.sessions.join("good");
    assert!(live.join(".wing-publication-settled.json").exists() && check(&paths).is_ok());
    let mut marker = fs::OpenOptions::new()
        .append(true)
        .open(live.join(".wing-publication-settled.json"))
        .unwrap();
    marker.write_all(&[b' '; 4096]).unwrap();
    assert!(check(&paths).is_ok());
    for (name, message) in [
        (".append-pending.json", "history append intent"),
        (".wing-publication.json", "storage publication"),
        (".wing-first-append", "initial history marker"),
        (".wing-unpack-sync", "archive replacement"),
        (".wing-compress-sync", "archive replacement"),
        ("owner_inbox.json", "recovery guard"),
        ("owner_tool_settings.json", "recovery guard"),
        ("pending_compact_apply.json", "recovery guard"),
        (".wing-write-orphan", "private session entry"),
        ("unknown.json", "invalid session document"),
    ] {
        fs::write(live.join(name), b"bad").unwrap();
        refused(&paths, message);
        assert_eq!(fs::read(live.join(name)).unwrap(), b"bad");
        fs::remove_file(live.join(name)).unwrap();
    }
    fs::write(live.join(".wing-first-append"), b"wing-first-append-v1\n").unwrap();
    refused(&paths, "first history append");
    fs::remove_file(live.join(".wing-first-append")).unwrap();
    let broken = live.join("metadata.json");
    let metadata = fs::read(&broken).unwrap();
    fs::remove_file(&broken).unwrap();
    refused(&paths, "publication outcome");
    fs::write(&broken, metadata).unwrap();
    let log = live.join("history.jsonl");
    let bytes = fs::read(&log).unwrap();
    fs::write(&log, b"{\n").unwrap();
    refused(&paths, "invalid history line");
    fs::write(&log, &bytes).unwrap();
    fs::write(live.join("history.jsonl.gz"), b"x").unwrap();
    refused(&paths, "competing plain and gzip");
    fs::remove_file(live.join("history.jsonl.gz")).unwrap();
    for (folder, name) in [("media", "a".repeat(64)), ("files", "attached.txt".into())] {
        let dir = live.join(folder);
        fs::create_dir(&dir).unwrap();
        let target = dir.join(&name);
        symlink(&log, &target).unwrap();
        refused(&paths, "regular file");
        fs::remove_file(&target).unwrap();
        fs::write(&target, b"ok").unwrap();
        assert!(check(&paths).is_ok());
    }
    fs::create_dir(paths.sessions.join(".fork-staging")).unwrap();
    let staging = paths.sessions.join(".fork-staging/child");
    fs::create_dir(&staging).unwrap();
    refused(&paths, "unsettled storage staging");
    fs::remove_dir(&staging).unwrap();
    let names = staging.with_file_name("names");
    fs::create_dir(&names).unwrap();
    assert!(check(&paths).is_ok());
    fs::create_dir(names.join("reserved")).unwrap();
    refused(&paths, "unsettled storage staging");
    fs::remove_dir(names.join("reserved")).unwrap();
    assert!(check(&paths).is_ok());
}

#[tokio::test]
async fn cutback_distinguishes_archive_stamps_legacy_proofs_and_acknowledgments() {
    let (_root, paths, storage, cancel) = fixture().await;
    controls(&paths);
    let entry = storage.file.claim("arch", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(
            &entry,
            serde_json::json!({"session_name":"named"})
                .as_object()
                .unwrap()
                .clone(),
            &cancel,
        )
        .await
        .unwrap();
    let ticket = storage
        .begin_move(&entry, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    storage.shutdown.shutdown().await.unwrap();
    refused(&paths, "move requires settlement");
    let storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
    let active = storage
        .pending_move("arch", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active, ticket);
    storage.settle_move(&ticket, &cancel).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    refused(&paths, "move requires settlement");
    let storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
    storage.acknowledge_move(&ticket, &cancel).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert!(check(&paths).is_ok());
    let archived = paths.sessions.join(".archive/arch");
    let mut zip = GzEncoder::new(
        File::create(archived.join("history.jsonl.gz")).unwrap(),
        Compression::default(),
    );
    zip.write_all(b"{\"uuid\":\"old\",\"role\":\"user\"}")
        .unwrap();
    zip.finish().unwrap();
    assert!(check(&paths).is_ok());
    fs::write(archived.join("history.jsonl.gz"), b"bad gzip").unwrap();
    refused(&paths, "gzip");
    fs::remove_file(archived.join("history.jsonl.gz")).unwrap();
    let index = paths.sessions.join(".archive/index.json");
    let bytes = fs::read(&index).unwrap();
    fs::write(&index, b"bad").unwrap();
    refused(&paths, "invalid rows");
    fs::write(&index, b"{\"sessions\":[]}").unwrap();
    refused(&paths, "missing from the BASE index");
    fs::write(&index, &bytes).unwrap();
    fs::create_dir(paths.sessions.join("arch")).unwrap();
    refused(&paths, "both storage areas");
    fs::remove_dir(paths.sessions.join("arch")).unwrap();
    let storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
    storage.file.restore("arch", &cancel).await.unwrap();
    storage.file.archive("arch", &cancel).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert!(check(&paths).is_ok());
    fs::write(paths.sessions.join(".wing-moves/arch"), b"bad journal").unwrap();
    refused(&paths, "header");
}

#[tokio::test]
async fn cutback_checks_wake_obligations_and_sqlite_without_recovery() {
    let (_root, paths, storage, _) = fixture().await;
    controls(&paths);
    storage.shutdown.shutdown().await.unwrap();
    let main = paths.core.join("wing.db");
    let db = Connection::open(&main).unwrap();
    db.execute_batch("PRAGMA journal_mode=DELETE;
       CREATE TABLE wake_archive_freezes(operation TEXT, session_id TEXT, through_id INTEGER, released INTEGER);
       CREATE TABLE wake_archive_completed(operation TEXT, session_id TEXT, through_id INTEGER, canceled INTEGER);
       CREATE TABLE wake_archive_cancellation(session_id TEXT, generation TEXT, through_id INTEGER);
       INSERT INTO wake_archive_freezes VALUES ('ec89cf76-8e3e-43dd-9a78-e4361996ed4a','source',0,0);").unwrap();
    drop(db);
    refused(&paths, "freeze still active");
    let db = Connection::open(&main).unwrap();
    db.execute_batch("UPDATE wake_archive_freezes SET released=1;
        INSERT INTO wake_archive_completed VALUES ('4082347b-28c7-4bdd-a988-2eaf5ec81fd4','another',0,1);").unwrap();
    drop(db);
    assert!(check(&paths).is_ok());
    let db = Connection::open(&main).unwrap();
    db.execute_batch("INSERT INTO wake_archive_cancellation VALUES ('source','key',0)")
        .unwrap();
    drop(db);
    refused(&paths, "cancellation is pending");
    let db = Connection::open(&main).unwrap();
    db.execute_batch(
        "DELETE FROM wake_archive_cancellation; UPDATE wake_archive_completed SET operation='bad'",
    )
    .unwrap();
    drop(db);
    refused(&paths, "invalid Wake archive proof");
    let db = Connection::open(&main).unwrap();
    db.execute_batch("DELETE FROM wake_archive_completed; PRAGMA user_version=9")
        .unwrap();
    drop(db);
    refused(&paths, "Unsupported wing.db schema version");
    let wal = main.with_file_name("wing.db-wal");
    fs::write(&wal, b"incomplete").unwrap();
    refused(&paths, "SQLite sidecar");
    assert_eq!(fs::read(&wal).unwrap(), b"incomplete");
}

#[tokio::test]
async fn cutback_validates_full_base_database_layouts() {
    let (_root, paths, storage, _) = fixture().await;
    controls(&paths);
    storage.shutdown.shutdown().await.unwrap();
    let dir = paths.core.join("memory");
    fs::create_dir(&dir).unwrap();
    let memory = dir.join("memory.db");
    let db = Connection::open(&memory).unwrap();
    for &(_, _, sql) in memory_schema::SCHEMA {
        db.execute(sql, []).unwrap();
    }
    db.execute("INSERT INTO memory_metadata VALUES(1,1)", [])
        .unwrap();
    db.pragma_update(None, "user_version", memory_schema::INDEX_VERSION)
        .unwrap();
    drop(db);
    assert!(check(&paths).is_ok());
    let db = Connection::open(&memory).unwrap();
    db.execute_batch(
        "CREATE TRIGGER sees_memory AFTER INSERT ON memory_documents BEGIN SELECT 1; END",
    )
    .unwrap();
    drop(db);
    refused(&paths, "incompatible trigger");
    let db = Connection::open(&memory).unwrap();
    db.execute_batch("DROP TRIGGER sees_memory; UPDATE memory_metadata SET trace_projection=2")
        .unwrap();
    drop(db);
    refused(&paths, "unsupported BASE Trace projection");
    let db = Connection::open(paths.core.join("wing.db")).unwrap();
    db.execute_batch("DROP TABLE audit_tool_call").unwrap();
    drop(db);
    refused(&paths, "missing BASE SQLite table audit_tool_call");
}

#[tokio::test]
async fn cutback_inspects_deep_history_without_weakening_bad_line_checks() {
    let (_root, paths, storage, _) = fixture().await;
    controls(&paths);
    storage.shutdown.shutdown().await.unwrap();
    let session = paths.sessions.join("deep-cut");
    fs::create_dir(&session).unwrap();
    let history = session.join("history.jsonl");
    let row = |depth| {
        format!(
            r#"{{"role":"user","uuid":"deep","vendor":{}true{}}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        )
    };
    fs::write(&history, row(9986)).unwrap();
    let metadata = session.join("metadata.json");
    let pending = session.join("pending_compact.json");
    fs::write(&metadata, row(1500)).unwrap();
    fs::write(&pending, row(130)).unwrap();
    let opaque = session.join("opaque.json");
    fs::write(&opaque, row(1500)).unwrap();
    assert!(check(&paths).is_ok());
    fs::write(&pending, br#"{"usage":[0,]}"#).unwrap();
    refused(&paths, "invalid session document \"pending_compact.json\"");
    fs::remove_file(&pending).unwrap();
    fs::write(&history, row(40_000)).unwrap();
    refused(&paths, "invalid history line 1");
}
