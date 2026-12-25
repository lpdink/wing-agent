use super::*;
use crate::storage::SessionBackend;

fn store(storage: &Storage, backend: SessionBackend) -> &dyn SessionStore {
    match backend {
        SessionBackend::File => &*storage.file,
        SessionBackend::Memory => &*storage.memory,
    }
}

#[tokio::test]
async fn fork_stage_stays_hidden_through_publish_and_handles_keep_their_generation() {
    let (_root, paths, storage, token) = fixture().await;
    let media = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    for backend in [SessionBackend::File, SessionBackend::Memory] {
        let store = store(&storage, backend);
        let id = "child";
        let id = if backend == SessionBackend::File {
            id
        } else {
            "memory-child"
        };
        let stage = storage.begin_fork(backend, id, &token).await.unwrap();
        assert_eq!(stage.id(), id);
        let generation = stage.generation();
        stage
            .history
            .append(vec![row("fork prefix")], &token)
            .await
            .unwrap();
        stage
            .save_metadata(metadata("fork title"), &token)
            .await
            .unwrap();
        stage
            .files
            .write_media(media, Bytes::from_static(b"abc"), &token)
            .await
            .unwrap();
        let log = stage.history.clone();
        let files = stage.files.clone();
        assert_eq!(records(&*log, &token).await, [row("fork prefix")]);
        assert!(store.resolve(id, &token).await.unwrap().is_none());
        assert!(!paths.sessions.join(id).exists());
        assert!(
            store
                .summaries(StorageArea::Live, token.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(storage.begin_fork(backend, id, &token).await.is_err());
        assert!(store.claim(id, &token).await.is_err());
        assert!(
            storage
                .presence(backend, id, &token)
                .await
                .unwrap()
                .live
                .is_none()
        );
        let entry = stage.publish(&token).await.unwrap();
        assert_eq!(entry.generation, generation);
        assert_eq!(
            store.resolve(id, &token).await.unwrap().unwrap().generation,
            generation
        );
        assert_eq!(
            store.metadata(&entry, &token).await.unwrap(),
            Some(metadata("fork title"))
        );
        assert_eq!(files.read(media, &token).await.unwrap().unwrap(), "abc");
        assert_eq!(records(&*log, &token).await, [row("fork prefix")]);
        log.append(vec![row("continued")], &token).await.unwrap();
        assert_eq!(
            records(&*store.open_log(&entry, &token).await.unwrap(), &token).await,
            [row("fork prefix"), row("continued")]
        );
        if backend == SessionBackend::File {
            let named: Vec<_> = storage
                .history
                .sessions(StorageArea::Live, token.clone())
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            assert_eq!(named, [id]);
            assert!(paths.sessions.join(id).join("media").join(media).is_file());
            store.archive(id, &token).await.unwrap();
            assert_eq!(
                log.append(vec![row("late")], &token)
                    .await
                    .unwrap_err()
                    .kind,
                ErrorKind::SessionArchived
            );
            assert!(storage.begin_fork(backend, id, &token).await.is_err());
            store.restore(id, &token).await.unwrap();
            assert_eq!(
                log.append(vec![row("late")], &token)
                    .await
                    .unwrap_err()
                    .kind,
                ErrorKind::Conflict
            );
            storage.file.archive(id, &token).await.unwrap();
        }
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_cancellation_discard_restart_and_install_collision_leave_no_adoptable_child() {
    let (_root, paths, storage, token) = fixture().await;
    let kind = SessionBackend::File;
    let stage = storage.begin_fork(kind, "failed", &token).await.unwrap();
    let stale = stage.history.clone();
    stage
        .history
        .append(vec![row("hidden")], &token)
        .await
        .unwrap();
    assert_eq!(
        stage.publish(&token).await.err().unwrap().kind,
        ErrorKind::InvalidInput
    );
    assert!(
        storage
            .file
            .resolve("failed", &token)
            .await
            .unwrap()
            .is_none()
    );
    assert!(stale.records(token.clone()).await.is_err());
    assert_eq!(
        fs::read_dir(paths.sessions.join(".fork-staging/names"))
            .unwrap()
            .count(),
        0
    );

    let stage = storage.begin_fork(kind, "collision", &token).await.unwrap();
    stage
        .save_metadata(metadata("staged"), &token)
        .await
        .unwrap();
    let collision = paths.sessions.join("collision");
    fs::create_dir(&collision).unwrap();
    fs::write(
        collision.join("metadata.json"),
        b"{\"session_name\":\"external\"}",
    )
    .unwrap();
    assert_eq!(
        stage.publish(&token).await.err().unwrap().kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        fs::read(collision.join("metadata.json")).unwrap(),
        b"{\"session_name\":\"external\"}"
    );

    let token_cancel = CancellationToken::new();
    let stage = storage
        .begin_fork(kind, "cancelled", &token_cancel)
        .await
        .unwrap();
    stage
        .save_metadata(metadata("never publish"), &token)
        .await
        .unwrap();
    token_cancel.cancel();
    assert!(stage.publish(&token_cancel).await.is_err());
    assert!(
        storage
            .file
            .resolve("cancelled", &token)
            .await
            .unwrap()
            .is_none()
    );
    drop(storage.begin_fork(kind, "abandoned", &token).await.unwrap());
    storage
        .begin_fork(kind, "discarded", &token)
        .await
        .unwrap()
        .discard()
        .await
        .unwrap();
    let stage = storage.begin_fork(kind, "stopping", &token).await.unwrap();
    stage
        .history
        .append(vec![row("unpublished")], &token)
        .await
        .unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert_eq!(
        fs::read_dir(paths.sessions.join(".fork-staging/names"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        fs::read_dir(paths.sessions.join(".fork-staging"))
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == "names")
    );
    assert!(stage.publish(&token).await.is_err());
    let residual = paths.sessions.join(".fork-staging/crash-copy");
    fs::create_dir(&residual).unwrap();
    fs::write(residual.join(HISTORY), "not published").unwrap();
    let compress = paths.sessions.join(".archive/.compress");
    fs::create_dir_all(&compress).unwrap();
    fs::write(compress.join("old-temp"), "not published").unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    assert!(!residual.exists() && !compress.exists());
    assert!(
        cold.file
            .resolve("crash-copy", &token)
            .await
            .unwrap()
            .is_none()
    );
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_index_keeps_known_time_heals_stale_rows_without_fabrication_and_checks_both_areas()
{
    let (_root, paths, storage, token) = fixture().await;
    let kind = SessionBackend::File;
    for id in ["native", "untracked"] {
        let session = storage.file.claim(id, &token).await.unwrap();
        storage
            .file
            .save_metadata(&session, metadata(id), &token)
            .await
            .unwrap();
        assert!(storage.presence(kind, id, &token).await.unwrap().archivable);
        if id == "native" {
            storage.file.archive(id, &token).await.unwrap();
        } else {
            fs::rename(
                paths.sessions.join(id),
                paths.sessions.join(".archive").join(id),
            )
            .unwrap();
        }
    }
    let archive = paths.sessions.join(".archive");
    let index = archive.join("index.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    let rows = saved["sessions"].as_array_mut().unwrap();
    rows.retain(|row| row["id"] == "native");
    let archived_time = rows[0]["archived_at"].as_str().unwrap().to_owned();
    assert!(chrono::NaiveDateTime::parse_from_str(&archived_time, "%Y-%m-%dT%H:%M:%S%.f").is_ok());
    rows.push(json!({"id":"stale","archived_at":"2000-01-01T00:00:00"}));
    rows.push(json!({"id":"../invalid","tags":false}));
    rows.push(rows[0].clone());
    fs::write(&index, serde_json::to_vec(&saved).unwrap()).unwrap();
    let archived = storage
        .file
        .resolve("native", &token)
        .await
        .unwrap()
        .unwrap();
    let point = storage
        .summary(kind, &archived, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(point.archived_at.as_deref(), Some(archived_time.as_str()));
    assert!(!point.stored.metadata.contains_key("archived_at"));
    let healed = storage.archive_entries(&token).await.unwrap();
    assert_eq!(healed.len(), 2);
    assert_eq!(
        healed
            .iter()
            .find(|entry| entry.id == "native")
            .unwrap()
            .archived_at,
        Some(archived_time)
    );
    assert!(
        healed
            .iter()
            .find(|entry| entry.id == "untracked")
            .unwrap()
            .archived_at
            .is_none()
    );
    let repaired = serde_json::from_slice::<serde_json::Value>(&fs::read(&index).unwrap()).unwrap();
    assert_eq!(repaired["sessions"].as_array().unwrap().len(), 2);
    fs::create_dir(paths.sessions.join("native")).unwrap();
    let double = storage.presence(kind, "native", &token).await.unwrap();
    assert!(double.live.is_some() && double.archived.is_some());
    assert_eq!(
        storage
            .file
            .restore("native", &token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    fs::remove_dir(paths.sessions.join("native")).unwrap();
    fs::write(&index, b"malformed").unwrap();
    assert!(
        storage
            .archive_entries(&token)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.archived_at.is_none())
    );
    storage.file.restore("native", &token).await.unwrap();
    assert_eq!(
        storage
            .archive_entries(&token)
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["untracked"]
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_index_io_error_preserves_move_and_can_be_rebuilt() {
    let (_root, paths, storage, token) = fixture().await;
    assert!(storage.archive_entries(&token).await.unwrap().is_empty());
    let session = storage.file.claim("index-error", &token).await.unwrap();
    storage
        .file
        .save_metadata(&session, metadata("recover"), &token)
        .await
        .unwrap();
    let index = paths.sessions.join(".archive/index.json");
    fs::create_dir_all(&index).unwrap();
    storage.file.archive("index-error", &token).await.unwrap();
    assert_eq!(
        storage
            .file
            .resolve("index-error", &token)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Archived
    );
    let recovered = storage.archive_entries(&token).await.unwrap();
    assert_eq!(recovered[0].id, "index-error");
    assert!(recovered[0].archived_at.is_none());
    let unrelated = storage.file.claim("unrelated", &token).await.unwrap();
    storage
        .file
        .save_metadata(&unrelated, metadata("unrelated"), &token)
        .await
        .unwrap();
    assert_eq!(
        storage
            .file
            .summaries(StorageArea::Archived, token.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len(),
        1
    );
    storage.file.archive(&unrelated.id, &token).await.unwrap();
    assert!(index.is_dir());
    fs::remove_dir(&index).unwrap();
    let rows = storage.archive_entries(&token).await.unwrap();
    assert_eq!(rows.len(), 2);
    let recovered = rows.iter().find(|row| row.id == "index-error").unwrap();
    assert_eq!(recovered.name.as_deref(), Some("recover"));
    assert!(recovered.archived_at.is_none());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn simultaneous_fork_reservations_and_stale_point_summaries() {
    let (_root, _paths, storage, token) = fixture().await;
    let memory = SessionBackend::Memory;
    let invalid = storage
        .begin_fork(memory, "../inadmissible", &token)
        .await
        .err()
        .unwrap();
    assert_eq!(invalid.kind, ErrorKind::InvalidInput);
    let mut stages = Vec::new();
    for index in 0..18 {
        stages.push(
            storage
                .begin_fork(SessionBackend::File, &format!("prepared-{index}"), &token)
                .await
                .unwrap(),
        );
    }
    let missing = stages.pop().unwrap();
    assert_eq!(
        missing.publish(&token).await.err().unwrap().kind,
        ErrorKind::InvalidInput
    );
    for (index, stage) in stages.into_iter().enumerate() {
        let title = format!("prepared-{index}");
        stage.save_metadata(metadata(&title), &token).await.unwrap();
        stage
            .history
            .append(vec![row(&title)], &token)
            .await
            .unwrap();
        let published = stage.publish(&token).await.unwrap();
        let visible = storage.file.resolve(&title, &token).await.unwrap().unwrap();
        assert_eq!(visible.generation, published.generation);
        let log = storage.file.open_log(&visible, &token).await.unwrap();
        assert_eq!(records(&*log, &token).await, [row(&title)]);
    }

    let memory_child = storage.memory.claim("point", &token).await.unwrap();
    assert!(
        storage
            .summary(memory, &memory_child, &token)
            .await
            .unwrap()
            .is_none()
    );
    storage
        .memory
        .open_log(&memory_child, &token)
        .await
        .unwrap()
        .append(vec![row("fallback title")], &token)
        .await
        .unwrap();
    assert_eq!(
        storage
            .presence(memory, "point", &token)
            .await
            .unwrap()
            .live
            .unwrap()
            .generation,
        memory_child.generation
    );
    let summary = storage
        .summary(memory, &memory_child, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        summary.stored.first_user_message.as_deref(),
        Some("fallback title")
    );
    assert!(
        !storage
            .presence(memory, "point", &token)
            .await
            .unwrap()
            .archivable
    );
    let foreign = crate::boundary::storage::StoredSession {
        generation: memory_child.generation.wrapping_add(1),
        ..memory_child
    };
    assert_eq!(
        storage
            .summary(memory, &foreign, &token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn large_archive_index_is_read_without_losing_its_timestamp() {
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let id = "archived-title";
    let child = storage.file.claim(id, &token).await.unwrap();
    storage
        .file
        .open_log(&child, &token)
        .await
        .unwrap()
        .append(vec![row("from history")], &token)
        .await
        .unwrap();
    storage.file.archive(id, &token).await.unwrap();
    let index = paths.sessions.join(".archive/index.json");
    use std::io::Write;
    let before = storage.archive_entries(&token).await.unwrap();
    assert_eq!(before[0].name.as_deref(), Some("from history"));
    assert!(before[0].archived_at.is_some());
    let mut file = fs::File::options().append(true).open(&index).unwrap();
    let padding = [b' '; 64 * 1024];
    for _ in 0..1024 {
        file.write_all(&padding).unwrap();
    }
    drop(file);
    assert!(fs::metadata(&index).unwrap().len() > 64 * 1024 * 1024);
    assert_eq!(storage.archive_entries(&token).await.unwrap(), before);
    fs::remove_file(&index).unwrap();
    let rebuilt = storage.archive_entries(&token).await.unwrap();
    assert_eq!(rebuilt[0].name.as_deref(), Some("from history"));
    assert!(rebuilt[0].archived_at.is_none());
    let archived = storage.file.resolve(id, &token).await.unwrap().unwrap();
    assert_eq!(
        storage
            .summary(backend, &archived, &token)
            .await
            .unwrap()
            .unwrap()
            .stored
            .first_user_message
            .as_deref(),
        Some("from history")
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        storage
            .archive_entries(&cancelled)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_reservation_rejects_other_backend_and_native_folded_alias() {
    let (_root, paths, storage, token) = fixture().await;
    let file = SessionBackend::File;
    let memory = SessionBackend::Memory;
    let stage = storage.begin_fork(file, "Team", &token).await.unwrap();
    assert!(storage.memory.claim("Team", &token).await.is_err());
    assert!(storage.begin_fork(memory, "Team", &token).await.is_err());
    if paths.sessions.join(".fork-staging/names/team").exists() {
        assert!(storage.file.claim("team", &token).await.is_err());
        assert!(storage.begin_fork(file, "team", &token).await.is_err());
    }
    stage.discard().await.unwrap();
    let child = storage.memory.claim("Team", &token).await.unwrap();
    assert!(storage.begin_fork(file, "Team", &token).await.is_err());
    assert!(
        storage
            .memory
            .metadata(&child, &token)
            .await
            .unwrap()
            .is_none()
    );
    let stage = storage
        .begin_fork(memory, "memory-first", &token)
        .await
        .unwrap();
    assert!(storage.file.claim("memory-first", &token).await.is_err());
    stage.discard().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_archive_blocker_preserves_live_reads_new_claims_and_database() {
    let (_root, paths, storage, token) = fixture().await;
    let existing = storage.file.claim("live", &token).await.unwrap();
    storage
        .file
        .save_metadata(&existing, metadata("live"), &token)
        .await
        .unwrap();
    fs::write(paths.sessions.join(".archive"), b"archive path blocked").unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    assert!(cold.database_ready());
    assert!(cold.file.resolve("live", &token).await.unwrap().is_some());
    assert!(cold.file.claim("other", &token).await.is_ok());
    assert!(cold.memory.claim("ephemeral", &token).await.is_ok());
    assert!(cold.archive_entries(&token).await.is_err());
    assert_eq!(
        cold.file.archive("live", &token).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    assert!(cold.file.resolve("live", &token).await.unwrap().is_some());
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn index_move_failure_and_cold_reopen_cannot_reuse_a_stale_archive_snapshot() {
    let (_root, paths, storage, token) = fixture().await;
    let archive = paths.sessions.join(".archive");
    let index = archive.join("index.json");
    let sid = "archive-again";
    let child = storage.file.claim(sid, &token).await.unwrap();
    storage
        .file
        .save_metadata(&child, metadata("old snapshot"), &token)
        .await
        .unwrap();
    storage.file.archive(sid, &token).await.unwrap();
    let stale = fs::read(&index).unwrap();
    let stale_time = storage
        .archive_entries(&token)
        .await
        .unwrap()
        .remove(0)
        .archived_at;
    fs::remove_file(&index).unwrap();
    fs::create_dir(&index).unwrap();
    storage.file.restore(sid, &token).await.unwrap();
    let child = storage.file.resolve(sid, &token).await.unwrap().unwrap();
    storage
        .file
        .save_metadata(&child, metadata("new snapshot"), &token)
        .await
        .unwrap();
    storage.file.archive(sid, &token).await.unwrap();
    fs::remove_dir(&index).unwrap();
    fs::write(&index, stale).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    let archived = cold.file.resolve(sid, &token).await.unwrap().unwrap();
    let point = cold
        .summary(SessionBackend::File, &archived, &token)
        .await
        .unwrap()
        .unwrap();
    let row = cold.archive_entries(&token).await.unwrap().remove(0);
    assert_eq!(point.archived_at, row.archived_at);
    assert_ne!(row.archived_at, stale_time);
    assert_eq!(row.name.as_deref(), Some("new snapshot"));
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archived_summaries_heal_the_shared_index_and_project_only_indexed_times() {
    let (_root, paths, storage, token) = fixture().await;
    let child = storage.file.claim("titled-empty", &token).await.unwrap();
    storage
        .file
        .save_metadata(&child, metadata("named before writing"), &token)
        .await
        .unwrap();
    storage.file.archive(&child.id, &token).await.unwrap();
    let archive = paths.sessions.join(".archive");
    let index = archive.join("index.json");
    let row = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert!(row.metadata["archived_at"].as_str().is_some());
    assert!(
        !storage
            .file
            .metadata(&row.session, &token)
            .await
            .unwrap()
            .unwrap()
            .contains_key("archived_at")
    );
    assert!(!archive.join(&child.id).join(HISTORY).exists());
    fs::remove_file(&index).unwrap();
    let row = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert!(!row.metadata.contains_key("archived_at"));
    assert_eq!(
        row.first_user_message.as_deref(),
        Some("named before writing")
    );
    let rebuilt: serde_json::Value = serde_json::from_slice(&fs::read(index).unwrap()).unwrap();
    assert_eq!(rebuilt["sessions"][0]["id"], "titled-empty");
    assert!(rebuilt["sessions"][0].get("archived_at").is_none());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_blocker_is_absent_from_preflight_but_reports_base_move_conflict() {
    let (_root, paths, storage, token) = fixture().await;
    let child = storage.file.claim("blocked-move", &token).await.unwrap();
    storage
        .file
        .save_metadata(&child, metadata("still live"), &token)
        .await
        .unwrap();
    let blocker = paths.sessions.join(".archive");
    fs::write(&blocker, b"blocking file").unwrap();
    assert!(
        storage
            .file
            .summaries(StorageArea::Archived, token.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_none()
    );
    let error = storage.file.archive(&child.id, &token).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert!(
        error
            .detail
            .starts_with("session 'blocked-move' could not be moved to the archive")
    );
    assert_eq!(fs::read(blocker).unwrap(), b"blocking file");
    assert!(
        storage
            .file
            .resolve(&child.id, &token)
            .await
            .unwrap()
            .is_some()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_snapshot_and_capability_stay_together_across_restore_and_rearchive() {
    let (_root, paths, storage, token) = fixture().await;
    let child = storage.file.claim("snapshot", &token).await.unwrap();
    let log = storage.file.open_log(&child, &token).await.unwrap();
    log.append(
        vec![row("original title"), row(&"c".repeat(32 * 1024))],
        &token,
    )
    .await
    .unwrap();
    let original = fs::read(paths.sessions.join("snapshot/history.jsonl")).unwrap();
    storage.file.archive(&child.id, &token).await.unwrap();
    let old = storage
        .file
        .resolve(&child.id, &token)
        .await
        .unwrap()
        .unwrap();
    let old_time = storage
        .summary(SessionBackend::File, &old, &token)
        .await
        .unwrap()
        .unwrap()
        .archived_at
        .unwrap();
    let mut after_compression = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap();
    assert_eq!(
        storage
            .file
            .compress_archived(Default::default(), &token)
            .await
            .unwrap(),
        1
    );
    let listing = after_compression.try_next().await.unwrap().unwrap();
    assert_eq!(listing.session.generation, old.generation);
    assert_eq!(
        listing.first_user_message.as_deref(),
        Some("original title")
    );
    assert_eq!(listing.metadata["archived_at"], old_time);
    let mut earlier = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap();
    storage.file.restore(&child.id, &token).await.unwrap();
    assert_eq!(
        fs::read(paths.sessions.join("snapshot/history.jsonl")).unwrap(),
        original
    );
    let live = storage
        .file
        .resolve(&child.id, &token)
        .await
        .unwrap()
        .unwrap();
    storage
        .file
        .save_metadata(&live, metadata("new snapshot"), &token)
        .await
        .unwrap();
    storage.file.archive(&child.id, &token).await.unwrap();
    let old_listing = earlier.try_next().await.unwrap().unwrap();
    assert_eq!(old_listing.metadata["archived_at"], old_time);
    assert_eq!(
        old_listing.first_user_message.as_deref(),
        Some("original title")
    );
    assert_eq!(old_listing.session.generation, old.generation);
    assert_eq!(
        storage
            .summary(SessionBackend::File, &old_listing.session, &token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    let fresh = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert_ne!(fresh.metadata["archived_at"], old_time);
    assert_eq!(fresh.first_user_message.as_deref(), Some("new snapshot"));
    assert_ne!(fresh.session.generation, old.generation);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_index_snapshot_survives_duplicate_rows_and_unreadable_metadata() {
    let (_root, paths, storage, token) = fixture().await;
    let child = storage.file.claim("snapshot", &token).await.unwrap();
    storage
        .file
        .save_metadata(&child, metadata("indexed snapshot"), &token)
        .await
        .unwrap();
    storage.file.archive(&child.id, &token).await.unwrap();
    let archive = paths.sessions.join(".archive");
    let index = archive.join("index.json");
    let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    let original_time = raw["sessions"][0]["archived_at"].clone();
    raw["sessions"].as_array_mut().unwrap().push(json!({"id":"snapshot", "name":"stale duplicate", "archived_at":"2099-01-01T00:00:00.000000"}));
    fs::write(&index, serde_json::to_vec(&raw).unwrap()).unwrap();
    let archived = storage
        .file
        .resolve(&child.id, &token)
        .await
        .unwrap()
        .unwrap();
    let point = storage
        .summary(SessionBackend::File, &archived, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(point.archived_at.as_deref(), original_time.as_str());
    let metadata_path = archive.join("snapshot/metadata.json");
    fs::remove_file(&metadata_path).unwrap();
    fs::create_dir(&metadata_path).unwrap();
    let summary = storage
        .file
        .summaries(StorageArea::Archived, token.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        summary.first_user_message.as_deref(),
        Some("indexed snapshot")
    );
    assert_eq!(summary.metadata["archived_at"], original_time);
    let repaired: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    assert_eq!(repaired["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(repaired["sessions"][0]["archived_at"], original_time);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_sided_presence_uses_real_directories_and_restore_preserves_corrupt_bytes() {
    let (_root, paths, storage, token) = fixture().await;
    let child = storage.file.claim("dual", &token).await.unwrap();
    storage
        .file
        .save_metadata(&child, metadata("name"), &token)
        .await
        .unwrap();
    let archive = paths.sessions.join(".archive");
    fs::write(&archive, b"parent blocker").unwrap();
    let seen = storage
        .presence(SessionBackend::File, &child.id, &token)
        .await
        .unwrap();
    assert!(seen.live.is_some() && seen.archived.is_none());
    fs::remove_file(&archive).unwrap();
    fs::create_dir(&archive).unwrap();
    let target = archive.join(&child.id);
    fs::create_dir(&target).unwrap();
    let seen = storage
        .presence(SessionBackend::File, &child.id, &token)
        .await
        .unwrap();
    assert!(seen.live.is_some() && seen.archived.is_some());
    for error in [
        storage.file.archive(&child.id, &token).await.unwrap_err(),
        storage.file.restore(&child.id, &token).await.unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert!(
            error
                .detail
                .contains("exists in both live and archive dirs")
        );
    }
    fs::remove_dir(&target).unwrap();
    fs::write(&target, b"child blocker").unwrap();
    let error = storage.file.archive(&child.id, &token).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert!(
        error
            .detail
            .contains("exists in both live and archive dirs")
    );
    assert_eq!(fs::read(&target).unwrap(), b"child blocker");
    fs::remove_file(&target).unwrap();
    storage.file.archive(&child.id, &token).await.unwrap();
    let live = paths.sessions.join(&child.id);
    fs::write(&live, b"reverse blocker").unwrap();
    assert_eq!(
        storage
            .file
            .resolve(&child.id, &token)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Archived
    );
    assert!(
        storage
            .file
            .restore(&child.id, &token)
            .await
            .unwrap_err()
            .detail
            .contains("exists in both live and archive dirs")
    );
    assert_eq!(fs::read(&live).unwrap(), b"reverse blocker");
    fs::remove_file(&live).unwrap();
    let gzip = target.join("history.jsonl.gz");
    fs::write(&gzip, b"not gzip").unwrap();
    let error = storage.file.restore(&child.id, &token).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert!(
        error
            .detail
            .contains("could not be moved back from the archive")
    );
    assert!(error.detail.contains("repair or remove the damaged .gz"));
    assert_eq!(fs::read(&gzip).unwrap(), b"not gzip");
    assert!(!live.exists());
    fs::remove_file(gzip).unwrap();
    storage.file.restore(&child.id, &token).await.unwrap();
    assert!(live.is_dir());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_name_aliases_share_the_file_generation_and_reservation() {
    let (root, mut paths, storage, _token) = fixture().await;
    storage.shutdown.shutdown().await.unwrap();
    let alias_root = std::env::var_os("WING_STORAGE_TEST_NATIVE_ALIAS_ROOT");
    paths.sessions = alias_root
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.path().join("alias-sessions"));
    let storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
    let token = CancellationToken::new();
    let actual = "NativeCase";
    let alias = "nativecase";
    let staged = storage
        .begin_fork(SessionBackend::File, actual, &token)
        .await
        .unwrap();
    let has_alias = paths
        .sessions
        .join(".fork-staging/names")
        .join(alias)
        .is_dir();
    if alias_root.is_some() {
        assert!(has_alias, "the alias fixture must resolve both spellings");
    }
    if has_alias {
        assert!(
            storage
                .begin_fork(SessionBackend::Memory, alias, &token)
                .await
                .is_err()
        );
        assert!(storage.file.claim(alias, &token).await.is_err());
    }
    staged
        .save_metadata(metadata("native"), &token)
        .await
        .unwrap();
    staged
        .history
        .append(vec![row("native value")], &token)
        .await
        .unwrap();
    let entry = staged.publish(&token).await.unwrap();
    if has_alias {
        let resolved = storage.file.resolve(alias, &token).await.unwrap().unwrap();
        assert_eq!(resolved.id, actual);
        assert_eq!(resolved.generation, entry.generation);
        let claim = storage.file.claim(alias, &token).await.unwrap();
        assert_eq!(
            (claim.id.as_str(), claim.generation),
            (actual, entry.generation)
        );
        assert!(storage.memory.claim(alias, &token).await.is_err());
        let mut snapshot = storage
            .history
            .open_reader(alias, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot.read(256, 4, &token).await.unwrap().lines[0].record,
            Some(row("native value").into())
        );
        storage.file.archive(alias, &token).await.unwrap();
        let archive = storage.file.resolve(alias, &token).await.unwrap().unwrap();
        assert_eq!(archive.id, actual);
        assert_eq!(archive.area, StorageArea::Archived);
        storage.file.restore(alias, &token).await.unwrap();
        let recovered = storage.file.resolve(alias, &token).await.unwrap().unwrap();
        assert_eq!(recovered.id, actual);
        assert_ne!(recovered.generation, entry.generation);
    } else {
        assert!(storage.file.resolve(alias, &token).await.unwrap().is_none());
        let sibling = storage.file.claim(alias, &token).await.unwrap();
        assert_ne!(sibling.generation, entry.generation);
    }
    storage.shutdown.shutdown().await.unwrap();
}
