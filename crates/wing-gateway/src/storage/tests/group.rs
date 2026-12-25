use super::*;
use crate::boundary::storage::StorageArea;
use crate::storage::{MoveDirection, SessionBackend};

#[tokio::test]
async fn prepared_move_blocks_authoritative_reads_until_revoked_or_confirmed() {
    let (_temp, _paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("rightful", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&entry, metadata("rightful"), &cancel)
        .await
        .unwrap();
    let log = storage.file.open_log(&entry, &cancel).await.unwrap();
    log.append(vec![row("first")], &cancel).await.unwrap();
    let receipt = storage
        .begin_move(&entry, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(
        storage
            .presence(SessionBackend::File, "rightful", &cancel)
            .await
            .unwrap()
            .live
            .is_some()
    );
    assert_eq!(
        log.records(cancel.clone()).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        storage
            .file
            .metadata(&entry, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert!(
        storage
            .history
            .open_reader("rightful", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    storage.cancel_move(&receipt, &cancel).await.unwrap();
    storage.cancel_move(&receipt, &cancel).await.unwrap();
    assert!(
        storage
            .pending_move("rightful", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(storage.settle_move(&receipt, &cancel).await.is_err());
    assert_eq!(
        log.records(cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        [row("first")]
    );
    let receipt = storage
        .begin_move(&entry, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let version = storage
        .history
        .directory_version(StorageArea::Live, &cancel)
        .await
        .unwrap();
    let result = storage.settle_move(&receipt, &cancel).await.unwrap();
    assert_ne!(
        storage
            .history
            .directory_version(StorageArea::Live, &cancel)
            .await
            .unwrap(),
        version
    );
    assert!(storage.cancel_move(&receipt, &cancel).await.is_err());
    let archived = storage
        .file
        .open_log(&result.session, &cancel)
        .await
        .unwrap();
    assert_eq!(
        archived
            .records(cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        [row("first")]
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_file_placeholder_can_be_claimed_by_memory_but_not_materialized_by_its_old_handle() {
    let (_temp, paths, storage, cancel) = fixture().await;
    let file = storage.file.claim("shared", &cancel).await.unwrap();
    let memory = storage.memory.claim("shared", &cancel).await.unwrap();
    storage
        .memory
        .save_metadata(&memory, metadata("owned"), &cancel)
        .await
        .unwrap();
    assert_eq!(
        storage
            .file
            .save_metadata(&file, metadata("stale"), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert!(!paths.sessions.join("shared/metadata.json").exists());
    let materialized = storage.file.claim("other", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&materialized, metadata("durable"), &cancel)
        .await
        .unwrap();
    assert_eq!(
        storage
            .memory
            .claim("other", &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_catalog_fallback_survives_unrelated_move_and_rejects_new_directory() {
    let (_temp, paths, storage, cancel) = fixture().await;
    let archive = paths.sessions.join(".archive");
    for id in ["old", "late", "replace", ".replacement"] {
        fs::create_dir_all(archive.join(id)).unwrap();
    }
    fs::write(archive.join("index.json"), br#"{"sessions":[{"id":"old","workspace":"original"},{"id":"late","workspace":"late"},{"id":"replace","model_id":"stale"}]}"#).unwrap();
    let removed_metadata = archive.join("old/metadata.json");
    fs::write(&removed_metadata, b"{}").unwrap();
    fs::remove_file(removed_metadata).unwrap();
    let mut stream = storage
        .creations(SessionBackend::File, StorageArea::Archived, cancel.clone())
        .await
        .unwrap();
    let first = stream.try_next().await.unwrap().unwrap();
    let moving = storage.file.claim("different", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&moving, metadata("moving"), &cancel)
        .await
        .unwrap();
    storage.file.archive("different", &cancel).await.unwrap();
    let mut completed = stream.try_collect::<Vec<_>>().await.unwrap();
    completed.push(first);
    assert!(completed.iter().any(|item| item.session.id == "old"));
    assert!(completed.iter().any(|item| item.session.id == "late"));
    let stream = storage
        .creations(SessionBackend::File, StorageArea::Archived, cancel.clone())
        .await
        .unwrap();
    fs::rename(archive.join("replace"), archive.join(".old-replace")).unwrap();
    fs::rename(archive.join(".replacement"), archive.join("replace")).unwrap();
    let rows = stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(rows.iter().all(|item| item.session.id != "replace"));
    assert!(
        rows.iter()
            .any(|item| item.session.id == "old" && item.metadata["workspace"] == "original")
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn damaged_recovery_guards_are_preserved_and_unicode_titles_follow_base() {
    let (_temp, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("guards", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    log.append(vec![row("\u{2028}  first\u{1f}word\u{85}second")], &cancel)
        .await
        .unwrap();
    for key in [
        "owner_history_uncertain",
        "owner_metadata_uncertain",
        "pending_compact_write",
        "pending_compact_apply",
    ] {
        let file = paths.sessions.join("guards").join(format!("{key}.json"));
        fs::write(&file, b"{damaged").unwrap();
        assert_eq!(
            log.read_aux(key, &cancel).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(fs::read(&file).unwrap(), b"{damaged");
    }
    let point = storage
        .summary(SessionBackend::File, &session, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        point.stored.first_user_message.as_deref(),
        Some("first word")
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn startup_never_enters_linked_archive_and_reaps_spill_orphans_through_configured_root() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: temp.path().join("core"),
        sessions: temp.path().join("sessions"),
    };
    let outside = temp.path().join("external-archive");
    let spill = temp.path().join("external-spill");
    fs::create_dir_all(outside.join(".compress")).unwrap();
    fs::create_dir_all(&spill).unwrap();
    fs::create_dir_all(&paths.core).unwrap();
    fs::create_dir_all(&paths.sessions).unwrap();
    fs::write(outside.join(".compress/keep"), b"external").unwrap();
    fs::write(outside.join("index.json"), b"external index").unwrap();
    fs::write(spill.join("wing_truncated_old.pending"), b"orphan").unwrap();
    std::os::unix::fs::symlink(&outside, paths.sessions.join(".archive")).unwrap();
    std::os::unix::fs::symlink(&spill, paths.core.join("tmp")).unwrap();
    let cancel = CancellationToken::new();
    let storage = open(paths, cancel.clone()).await.unwrap();
    assert_eq!(
        fs::read(outside.join(".compress/keep")).unwrap(),
        b"external"
    );
    assert!(storage.archive_entries(&cancel).await.is_err());
    assert_eq!(
        fs::read(outside.join("index.json")).unwrap(),
        b"external index"
    );
    assert!(!spill.join("wing_truncated_old.pending").exists());
    let mut writer = storage.spills.open(&cancel).await.unwrap();
    writer.write("new", &cancel).await.unwrap();
    storage.sweep_spills(&cancel).await.unwrap();
    let report = writer.finish().await.unwrap();
    assert_eq!(fs::read_to_string(report.path).unwrap(), "new");
    storage.file.claim("healthy", &cancel).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_readers_do_not_reject_other_readers() {
    let (_temp, _paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("many", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    log.append(vec![row("first")], &cancel).await.unwrap();
    let mut paused = Vec::new();
    for _ in 0..65 {
        paused.push(
            storage
                .history
                .open_reader("many", &cancel)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let stream = log.records(cancel.clone()).await.unwrap();
    assert_eq!(
        stream.try_collect::<Vec<_>>().await.unwrap(),
        [row("first")]
    );
    for cursor in &mut paused {
        let batch = cursor.read(128, 1, &cancel).await.unwrap();
        assert!(batch.eof);
        assert_eq!(batch.lines[0].record, Some(row("first").into()));
    }
    drop(paused);
    assert!(
        storage
            .history
            .open_reader("many", &cancel)
            .await
            .unwrap()
            .is_some()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn media_presence_checks_the_entry_without_opening_its_contents() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (_root, paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("media-presence", &cancel).await.unwrap();
    let files = storage.file.files(&entry, &cancel).await.unwrap();
    let media = paths.sessions.join("media-presence/media");
    fs::create_dir(&media).unwrap();
    let id = "a".repeat(64);
    let path = media.join(&id);
    assert!(!files.media_exists(&id, &cancel).await.unwrap());
    fs::write(&path, b"opaque").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(files.media_exists(&id, &cancel).await.unwrap());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(
        files.media_exists(&id, &cancel).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    fs::remove_dir(&path).unwrap();
    let target = media.join("other");
    fs::write(&target, b"other owner").unwrap();
    symlink(&target, &path).unwrap();
    assert_eq!(
        files.media_exists(&id, &cancel).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    assert_eq!(fs::read(&target).unwrap(), b"other owner");
    let outside = media.with_extension("outside");
    fs::rename(&media, &outside).unwrap();
    symlink(&outside, &media).unwrap();
    assert_eq!(
        files.media_exists(&id, &cancel).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    storage.shutdown.shutdown().await.unwrap();
}
