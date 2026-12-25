use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Arc, mpsc},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use serde_json::json;

use crate::boundary::storage::{
    ArchiveBudget, HistoryCheckpoint, HistoryLog, INBOX_CHECKPOINT, SessionStore, StorageArea,
};
use crate::boundary::{CancellationToken, Document, ErrorKind, config::Paths};

use super::{
    Storage,
    disk::{self, HISTORY, HistoryFile},
    open,
    session::Store,
};

fn row(content: &str) -> Document {
    json!({"role":"user", "content":content})
        .as_object()
        .unwrap()
        .clone()
}

fn metadata(title: &str) -> Document {
    json!({"session_name":title, "thinking":false})
        .as_object()
        .unwrap()
        .clone()
}

pub(super) async fn fixture() -> (tempfile::TempDir, Paths, Storage, CancellationToken) {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let token = CancellationToken::new();
    let storage = open(paths.clone(), token.clone()).await.unwrap();
    (root, paths, storage, token)
}

async fn records(log: &dyn HistoryLog, cancel: &CancellationToken) -> Vec<Document> {
    log.records(cancel.clone())
        .await
        .unwrap()
        .map_ok(crate::boundary::storage::HistoryRecord::into_document)
        .try_collect()
        .await
        .unwrap()
}

#[tokio::test]
async fn empty_claim_commit_cold_resolve_and_snapshot() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = &storage.file;
    assert!(store.claim("../forbidden", &cancel).await.is_err());
    let first = store.claim("Empty", &cancel).await.unwrap();
    assert!(store.resolve("Empty", &cancel).await.unwrap().is_none());
    assert_eq!(
        store.claim("Empty", &cancel).await.unwrap().generation,
        first.generation
    );
    store
        .save_metadata(&first, Document::new(), &cancel)
        .await
        .unwrap();
    assert!(!paths.sessions.join("Empty/metadata.json").exists());
    let initial = json!({"model_id":"synthetic", "thinking":false, "session_name":null});
    store
        .save_metadata(&first, initial.as_object().unwrap().clone(), &cancel)
        .await
        .unwrap();
    assert!(!paths.sessions.join("Empty/history.jsonl").exists());
    assert!(
        store
            .summaries(StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .next()
            .await
            .is_none()
    );
    let log = store.open_log(&first, &cancel).await.unwrap();
    log.append(vec![row(" \t hello  world\nsecond line")], &cancel)
        .await
        .unwrap();
    let prefix_stream = log.records(cancel.clone()).await.unwrap();
    log.append(vec![row("second")], &cancel).await.unwrap();
    let prefix: Vec<_> = prefix_stream.try_collect().await.unwrap();
    assert_eq!(prefix, [row(" \t hello  world\nsecond line")]);
    let summary: Vec<_> = store
        .summaries(StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        summary[0].first_user_message.as_deref(),
        Some("hello world")
    );
    assert_eq!(summary[0].metadata["thinking"], false);
    assert!(!summary[0].metadata.contains_key("session_name"));
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    let resolved = cold.file.resolve("Empty", &cancel).await.unwrap().unwrap();
    assert_eq!(
        records(
            &*cold.file.open_log(&resolved, &cancel).await.unwrap(),
            &cancel
        )
        .await[1],
        row("second")
    );
    assert!(
        cold.memory
            .resolve("Empty", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn memory_log_aux_media_and_file_collisions_are_session_local() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = &storage.memory;
    let first = store.claim("mem", &cancel).await.unwrap();
    let other = store.claim("other", &cancel).await.unwrap();
    for session in [&first, &other] {
        store
            .save_metadata(session, metadata("memory"), &cancel)
            .await
            .unwrap();
    }
    let log = store.open_log(&first, &cancel).await.unwrap();
    let replacement = store.open_log(&first, &cancel).await.unwrap();
    log.append(vec![row("one"), row("two")], &cancel)
        .await
        .unwrap();
    assert_eq!(records(&*log, &cancel).await, [row("one"), row("two")]);
    log.write_aux("pending_compact", row("candidate"), &cancel)
        .await
        .unwrap();
    assert_eq!(
        replacement
            .read_aux("pending_compact", &cancel)
            .await
            .unwrap(),
        Some(row("candidate").into())
    );
    assert_eq!(
        log.write_aux("metadata", row("wrong"), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    log.seal().await.unwrap();
    assert_eq!(
        log.append(vec![row("rejected")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    replacement
        .delete_aux("pending_compact", &cancel)
        .await
        .unwrap();
    assert!(
        log.read_aux("pending_compact", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let attached = store.files(&first, &cancel).await.unwrap();
    let unrelated = store.files(&other, &cancel).await.unwrap();
    const MEDIA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(
        attached
            .write_media(MEDIA, Bytes::from_static(b"xyz"), &cancel)
            .await
            .is_err()
    );
    attached
        .write_media(MEDIA, Bytes::from_static(b"abc"), &cancel)
        .await
        .unwrap();
    assert!(attached.media_exists(MEDIA, &cancel).await.unwrap());
    assert!(unrelated.read(MEDIA, &cancel).await.unwrap().is_none());
    assert!(attached.path(MEDIA, &cancel).await.unwrap().is_none());
    let one = attached
        .write_file("资料.txt", Bytes::from_static(b"one"), &cancel)
        .await
        .unwrap();
    let two = attached
        .write_file("资料.txt", Bytes::from_static(b"two"), &cancel)
        .await
        .unwrap();
    let again = attached
        .write_file("资料.txt", Bytes::from_static(b"two"), &cancel)
        .await
        .unwrap();
    assert_eq!(
        (one.name.as_str(), two.name.as_str(), again.name.as_str()),
        ("资料.txt", "资料-2.txt", "资料-2.txt")
    );
    assert!(one.path.is_none());
    assert!(store.archive("mem", &cancel).await.is_err());
    assert!(!paths.sessions.join("mem").exists());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_compress_restore_and_stale_capabilities() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = &storage.file;
    let before = store.claim("archive", &cancel).await.unwrap();
    let log = store.open_log(&before, &cancel).await.unwrap();
    let files = store.files(&before, &cancel).await.unwrap();
    store
        .save_metadata(&before, metadata("archive"), &cancel)
        .await
        .unwrap();
    let sample = row(&"甲".repeat(8000));
    log.append(vec![sample.clone()], &cancel).await.unwrap();
    let original = fs::read(paths.sessions.join("archive/history.jsonl")).unwrap();
    const MEDIA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    files
        .write_media(MEDIA, Bytes::from_static(b"abc"), &cancel)
        .await
        .unwrap();
    let attachment = files
        .write_file("a.txt", Bytes::from_static(b"one"), &cancel)
        .await
        .unwrap();
    assert!(attachment.path.unwrap().is_file());
    store.archive("archive", &cancel).await.unwrap();
    let archived = store.resolve("archive", &cancel).await.unwrap().unwrap();
    assert_eq!(archived.area, StorageArea::Archived);
    assert!(archived.generation != before.generation);
    assert_eq!(
        files
            .write_media(MEDIA, Bytes::from_static(b"abc"), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::SessionArchived
    );
    assert_eq!(
        store
            .compress_archived(
                ArchiveBudget {
                    max_files: 0,
                    source_bytes: 1
                },
                &cancel
            )
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .compress_archived(
                ArchiveBudget {
                    max_files: 1,
                    source_bytes: 1
                },
                &cancel
            )
            .await
            .unwrap(),
        1
    );
    let cold = store.open_log(&archived, &cancel).await.unwrap();
    assert_eq!(
        records(&*cold, &cancel).await,
        std::slice::from_ref(&sample)
    );
    let mut reader = storage
        .history
        .open_reader("archive", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(reader.version().compressed);
    let mut found = Vec::new();
    for _ in 0..250 {
        let batch = reader.read(257, 2, &cancel).await.unwrap();
        found.extend(batch.lines.into_iter().filter_map(|line| line.record));
        if batch.eof {
            break;
        }
    }
    assert_eq!(found, [sample]);
    store.restore("archive", &cancel).await.unwrap();
    let live = store.resolve("archive", &cancel).await.unwrap().unwrap();
    assert!(live.generation != archived.generation && live.generation != before.generation);
    assert_eq!(
        fs::read(paths.sessions.join("archive/history.jsonl")).unwrap(),
        original
    );
    assert_eq!(
        log.append(vec![row("not from this generation")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        store
            .files(&live, &cancel)
            .await
            .unwrap()
            .read(MEDIA, &cancel)
            .await
            .unwrap()
            .unwrap(),
        "abc"
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn corrupt_archive_is_not_restored_and_plain_wins_over_gzip() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = &storage.file;
    let created = store.claim("test", &cancel).await.unwrap();
    let log = store.open_log(&created, &cancel).await.unwrap();
    log.append(vec![row("valid")], &cancel).await.unwrap();
    store.archive("test", &cancel).await.unwrap();
    let path = paths.sessions.join(".archive/test");
    let gzip = path.join("history.jsonl.gz");
    fs::write(&gzip, b"bad gzip").unwrap();
    assert_eq!(
        store
            .compress_archived(ArchiveBudget::default(), &cancel)
            .await
            .unwrap(),
        0
    );
    assert!(path.join(HISTORY).exists());
    fs::remove_file(path.join(HISTORY)).unwrap();
    assert!(store.restore("test", &cancel).await.is_err());
    assert_eq!(fs::read(gzip).unwrap(), b"bad gzip");
    assert!(!paths.sessions.join("test").exists());
    assert!(!path.join(HISTORY).exists());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_scan_resumes_in_steps_preserves_lineage_and_reports_changes() {
    let (_root, paths, storage, cancel) = fixture().await;
    let created = storage.file.claim("long", &cancel).await.unwrap();
    let log = storage.file.open_log(&created, &cancel).await.unwrap();
    let content = "x".repeat(1024);
    for _ in 0..16 {
        log.append((0..256).map(|_| row(&content)).collect(), &cancel)
            .await
            .unwrap();
    }
    let mut scan = storage
        .history
        .open_reader("long", &cancel)
        .await
        .unwrap()
        .unwrap();
    let version = scan.version().key.clone();
    let lineage = scan.version().lineage.clone();
    let mut count = 0;
    let last = loop {
        let batch = scan.read(77 * 1024, 16, &cancel).await.unwrap();
        count += batch.lines.len();
        if batch.eof {
            break batch.lines.into_iter().last().unwrap();
        }
    };
    assert_eq!(count, 4096);
    let mut tail = row("tail");
    tail.insert("uuid".into(), "tail-record".into());
    storage
        .tracked_history(super::SessionBackend::File, &created, &cancel)
        .await
        .unwrap()
        .prepare(vec![tail.clone()])
        .unwrap()
        .commit(&cancel)
        .await
        .unwrap();
    let mut next = storage
        .history
        .open_reader("long", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.version().lineage, lineage);
    assert_ne!(next.version().key, version);
    next.resume(HistoryCheckpoint {
        offset: last.end,
        prefix: Some(last.prefix.clone()),
        version: Some(version.clone()),
        lineage,
    });
    assert!(!next.at_offset(last.end));
    assert!(
        next.read(70 * 1024, 0, &cancel)
            .await
            .unwrap()
            .lines
            .is_empty()
    );
    assert!(next.at_offset(last.end));
    assert_eq!(
        next.read(1024, 4, &cancel).await.unwrap().lines[0].record,
        Some(tail.into())
    );
    let path = paths.sessions.join("long/history.jsonl");
    let writable = || OpenOptions::new().write(true).open(&path).unwrap();
    writable().write_all(b"!").unwrap();
    let mut broken = storage
        .history
        .open_reader("long", &cancel)
        .await
        .unwrap()
        .unwrap();
    broken.resume(HistoryCheckpoint {
        offset: last.end,
        prefix: Some(last.prefix),
        version: Some(version),
        lineage: None,
    });
    let error = loop {
        match broken.read(64 * 1024, 0, &cancel).await {
            Ok(_) => continue,
            Err(error) => break error,
        }
    };
    assert_eq!(error.kind, ErrorKind::HistoryChanged);
    writable().set_len(1).unwrap();
    let mut short = storage
        .history
        .open_reader("long", &cancel)
        .await
        .unwrap()
        .unwrap();
    short.resume(HistoryCheckpoint {
        offset: last.end,
        prefix: None,
        version: None,
        lineage: None,
    });
    assert_eq!(
        short.read(1024, 0, &cancel).await.err().unwrap().kind,
        ErrorKind::HistoryShrank
    );
    storage.shutdown.shutdown().await.unwrap();
}

pub(super) struct SyncFile {
    file: File,
    actions: Vec<SyncAction>,
    writes: Vec<(usize, Option<u8>)>,
    pub(super) fail_truncate: bool,
}

pub(super) enum SyncAction {
    Failure,
    Wait(tokio::sync::oneshot::Sender<()>, mpsc::Receiver<()>),
}

impl Read for SyncFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}
impl Write for SyncFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes.push((buf.len(), buf.first().copied()));
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Seek for SyncFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}
impl HistoryFile for SyncFile {
    fn version_metadata(&self) -> io::Result<fs::Metadata> {
        self.file.metadata()
    }

    fn length(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
    fn truncate(&self, at: u64) -> io::Result<()> {
        if self.fail_truncate {
            return Err(io::Error::other("injected history truncate failure"));
        }
        self.file.set_len(at)
    }
    fn sync(&mut self) -> io::Result<()> {
        match self.actions.pop() {
            Some(SyncAction::Failure) => return Err(io::Error::from_raw_os_error(libc::ENOSPC)),
            Some(SyncAction::Wait(reached, released)) => {
                reached.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            None => {}
        }
        self.file.sync_all()
    }
}

impl SyncFile {
    pub(super) fn open(path: PathBuf, actions: Vec<SyncAction>) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .unwrap();
        Self {
            file,
            actions,
            writes: Vec::new(),
            fail_truncate: false,
        }
    }
}

#[test]
fn missing_history_separator_is_written_with_the_batch() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(HISTORY);
    let original = br#"{"role":"user","uuid":"old"}"#;
    fs::write(&path, original).unwrap();
    let payload = b"{\"role\":\"user\",\"uuid\":\"new\"}\n";
    let mut file = SyncFile::open(path.clone(), vec![SyncAction::Failure]);
    let mut confirmed = None;
    assert!(disk::append(&mut file, payload, &mut confirmed).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    disk::append(&mut file, payload, &mut confirmed).unwrap();
    assert_eq!(file.writes, [(payload.len() + 1, Some(b'\n')); 2]);
    assert!(confirmed.is_none());
    assert_eq!(
        fs::read(&path).unwrap(),
        [original.as_slice(), b"\n", payload].concat()
    );
}

#[tokio::test]
async fn rollback_and_uncertain_prefix_are_shared_by_separate_handles() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = Store::new(
        Some(paths.sessions.clone()),
        Arc::new(super::executor::Jobs::new(cancel.clone())),
    );
    let session = store.claim("fault", &cancel).await.unwrap();
    let log = store.open_log(&session, &cancel).await.unwrap();
    log.append(vec![row("good")], &cancel).await.unwrap();
    let path = paths.sessions.join("fault/history.jsonl");
    let baseline = fs::read(&path).unwrap();
    for (actions, kind) in [
        (vec![SyncAction::Failure], ErrorKind::Unavailable),
        (
            vec![SyncAction::Failure, SyncAction::Failure],
            ErrorKind::WriteUncertain,
        ),
    ] {
        let failing_path = path.clone();
        let result = store
            .at("fault", &cancel, move |state| {
                let mut file = SyncFile::open(failing_path, actions);
                disk::append(
                    &mut file,
                    &disk::encode_history(&[row("failed")])?,
                    &mut state.confirmed,
                )
            })
            .await;
        assert_eq!(result.unwrap_err().kind, kind);
        let separately_opened = store.open_log(&session, &cancel).await.unwrap();
        assert_eq!(records(&*separately_opened, &cancel).await, [row("good")]);
        assert_eq!(fs::read(&path).unwrap(), baseline);
    }
    let recovery_path = path.clone();
    store
        .at("fault", &cancel, move |state| {
            let mut file = disk::regular(&recovery_path, true)?.unwrap();
            disk::append(
                &mut file,
                &disk::encode_history(&[row("after sync recovery")])?,
                &mut state.confirmed,
            )
        })
        .await
        .unwrap();
    let clean_size = fs::metadata(&path).unwrap().len();
    let pending_path = path.clone();
    let failed = store
        .at("fault", &cancel, move |state| {
            let mut file = SyncFile::open(pending_path, vec![SyncAction::Failure]);
            file.fail_truncate = true;
            disk::append(
                &mut file,
                &disk::encode_history(&[row("physical but unconfirmed")])?,
                &mut state.confirmed,
            )
        })
        .await;
    assert_eq!(failed.unwrap_err().kind, ErrorKind::WriteUncertain);
    assert!(fs::metadata(&path).unwrap().len() > clean_size);
    assert_eq!(
        records(&*log, &cancel).await,
        [row("good"), row("after sync recovery")]
    );
    assert_eq!(
        store.archive("fault", &cancel).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        log.append(vec![row("fixed")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    store
        .at("fault", &cancel, move |state| {
            let mut file = disk::regular(&path, true)?.unwrap();
            disk::append(
                &mut file,
                &disk::encode_history(&[row("fixed")])?,
                &mut state.confirmed,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        records(&*log, &cancel).await,
        [row("good"), row("after sync recovery"), row("fixed")]
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn hung_fsync_does_not_hold_another_session_or_tokio_and_shutdown_drains() {
    let (_root, paths, _storage, cancel) = fixture().await;
    let jobs = Arc::new(super::executor::Jobs::new(cancel.clone()));
    let store = Store::new(Some(paths.sessions.clone()), jobs.clone());
    let slow = store.claim("slow", &cancel).await.unwrap();
    let fast = store.claim("fast", &cancel).await.unwrap();
    let slow_log = store.open_log(&slow, &cancel).await.unwrap();
    let fast_log = store.open_log(&fast, &cancel).await.unwrap();
    slow_log
        .append(vec![row("baseline")], &cancel)
        .await
        .unwrap();
    let (entered, begun) = tokio::sync::oneshot::channel();
    let (release, paused) = mpsc::channel();
    let slow_store = store.clone();
    let request_cancel = CancellationToken::new();
    let request = request_cancel.clone();
    let blocker = tokio::spawn(async move {
        slow_store
            .at("slow", &request, move |state| {
                let mut file = SyncFile::open(
                    paths.sessions.join("slow/history.jsonl"),
                    vec![SyncAction::Wait(entered, paused)],
                );
                disk::append(
                    &mut file,
                    &disk::encode_history(&[row("persist despite cancelled waiter")])?,
                    &mut state.confirmed,
                )
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), begun)
        .await
        .unwrap()
        .unwrap();
    request_cancel.cancel();
    assert!(!blocker.is_finished());
    let stopped = CancellationToken::new();
    let mut pending = Vec::new();
    for _ in 0..12 {
        let token = stopped.clone();
        let log = slow_log.clone();
        let mut future = Box::pin(async move {
            log.append(vec![row("never admitted to disk")], &token)
                .await
        });
        assert!(futures_util::poll!(future.as_mut()).is_pending());
        pending.push(future);
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        fast_log.append(vec![row("fast")], &cancel).await.unwrap();
        assert_eq!(records(&*fast_log, &cancel).await, [row("fast")]);
    })
    .await
    .unwrap();
    let mut shutdown = Box::pin(crate::boundary::Shutdown::shutdown(&*jobs));
    assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
    release.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(2), shutdown)
        .await
        .unwrap()
        .unwrap();
    for future in pending {
        assert_eq!(future.await.unwrap_err().kind, ErrorKind::Cancelled);
    }
    assert_eq!(
        fast_log
            .append(vec![row("closed")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    let contents =
        fs::read_to_string(store.root.as_ref().unwrap().join("slow/history.jsonl")).unwrap();
    assert_eq!(contents.lines().count(), 2);
    assert!(contents.contains("persist despite cancelled waiter"));
}

#[tokio::test]
async fn spill_lifecycle_and_private_mode() {
    let (_root, paths, storage, cancel) = fixture().await;
    let mut writer = storage.spills.open(&cancel).await.unwrap();
    writer.write("真实 spill", &cancel).await.unwrap();
    let report = writer.finish().await.unwrap();
    assert_eq!(fs::read_to_string(&report.path).unwrap(), "真实 spill");
    assert!(!report.capped);
    assert!(
        report
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("wing_truncated_")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&report.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    storage
        .spills
        .open(&cancel)
        .await
        .unwrap()
        .discard()
        .await
        .unwrap();
    let mut abandoned = storage.spills.open(&cancel).await.unwrap();
    abandoned
        .write("discarded on shutdown", &cancel)
        .await
        .unwrap();
    storage.shutdown.shutdown().await.unwrap();
    drop(abandoned);
    assert_eq!(fs::read_dir(paths.core.join("tmp")).unwrap().count(), 1);
    assert!(storage.spills.open(&cancel).await.is_err());
}

#[tokio::test]
async fn legacy_lines_and_live_partial_vs_frozen_final_line() {
    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("partial", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    let path = paths.sessions.join("partial/history.jsonl");
    fs::write(
        &path,
        b"\n[6]\n{bad}\n{\"role\":\"user\",\"content\":\"last\"}",
    )
    .unwrap();
    assert_eq!(records(&*log, &cancel).await, [row("last")]);
    let mut reader = storage
        .history
        .open_reader("partial", &cancel)
        .await
        .unwrap()
        .unwrap();
    let batch = reader.read(1024, 100, &cancel).await.unwrap();
    assert!(batch.partial && batch.eof && !batch.damaged_tail);
    assert_eq!(batch.lines.len(), 3);
    assert!(batch.lines[0].blank);
    assert!(batch.lines[1].record.is_none() && !batch.lines[1].blank);
    storage.file.archive("partial", &cancel).await.unwrap();
    let mut reader = storage
        .history
        .open_reader("partial", &cancel)
        .await
        .unwrap()
        .unwrap();
    let batch = reader.read(1024, 100, &cancel).await.unwrap();
    assert!(batch.eof && !batch.partial && !batch.damaged_tail);
    assert_eq!(batch.lines.last().unwrap().record, Some(row("last").into()));
    storage.file.restore("partial", &cancel).await.unwrap();
    let session = storage
        .file
        .resolve("partial", &cancel)
        .await
        .unwrap()
        .unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    log.append(vec![row("extra")], &cancel).await.unwrap();
    assert_eq!(records(&*log, &cancel).await, [row("last"), row("extra")]);
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn storage_rejects_path_aliases_to_external_entries() {
    use std::os::unix::fs::symlink;
    let (root, paths, storage, cancel) = fixture().await;
    let outside = root.path().join("unrelated");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("history.jsonl"), b"unrelated").unwrap();
    symlink(&outside, paths.sessions.join("alias")).unwrap();
    assert_eq!(
        storage
            .file
            .claim("alias", &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    let created = storage.file.claim("new", &cancel).await.unwrap();
    let log = storage.file.open_log(&created, &cancel).await.unwrap();
    symlink(
        outside.join("history.jsonl"),
        paths.sessions.join("new/history.jsonl"),
    )
    .unwrap();
    assert!(log.append(vec![row("no write")], &cancel).await.is_err());
    assert_eq!(
        fs::read(outside.join("history.jsonl")).unwrap(),
        b"unrelated"
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn corrupt_input_checkpoint_survives_recovery_and_blocks_writes() {
    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("pending-input", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    log.write_aux(INBOX_CHECKPOINT, row("candidate"), &cancel)
        .await
        .unwrap();
    let marker = paths.sessions.join("pending-input/owner_inbox.json");
    assert!(marker.is_file());
    assert!(
        log.read_aux(INBOX_CHECKPOINT, &cancel)
            .await
            .unwrap()
            .is_some()
    );
    fs::write(&marker, b"corrupted").unwrap();
    assert_eq!(
        log.read_aux(INBOX_CHECKPOINT, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(fs::read(&marker).unwrap(), b"corrupted");
    log.delete_aux(INBOX_CHECKPOINT, &cancel).await.unwrap();
    assert!(!marker.exists());
    storage.shutdown.shutdown().await.unwrap();
}

#[test]
fn cold_aux_preserves_deep_documents_and_fails_closed_on_broken_guards() {
    use crate::boundary::json::{document_text, history_literal};
    use serde_json::ser::CompactFormatter;

    std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(|| {
            let directory = tempfile::tempdir().unwrap();
            for (file, strict, depth) in [("aux.json", false, 1500), ("guard.json", true, 12_000)] {
                let path = directory.path().join(file);
                let source = format!(
                    r#"{{"extension":{}18446744073709551617{},"confirmed_tip":"tip"}}"#,
                    "[".repeat(depth),
                    "]".repeat(depth)
                );
                fs::write(&path, &source).unwrap();
                let document = disk::read_aux(&path, true, strict).unwrap().unwrap();
                let cloned = document.clone();
                let mut leaf = &cloned["extension"];
                for _ in 0..depth {
                    leaf = &leaf[0];
                }
                assert_eq!(history_literal(leaf), Some("18446744073709551617"));
                assert_eq!(document_text(&document, CompactFormatter), source);
                disk::write_aux(&path, &cloned, strict).unwrap();
                assert_eq!(fs::read_to_string(&path).unwrap(), source);
                drop((document, cloned));

                let broken = b"{\"extension\":[0,]}";
                fs::write(&path, broken).unwrap();
                if strict {
                    assert_eq!(
                        disk::read_aux(&path, true, strict).unwrap_err().kind,
                        ErrorKind::WriteUncertain
                    );
                    assert_eq!(fs::read(&path).unwrap(), broken);
                } else {
                    assert!(disk::read_aux(&path, true, strict).unwrap().is_none());
                    assert!(!path.exists());
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[tokio::test]
async fn ordinary_aux_round_trips_across_file_and_memory_owners() {
    use crate::boundary::json::copy_document;
    use serde_json::Value;

    let (_root, paths, storage, cancel) = fixture().await;
    let mut input = Document::new();
    input.insert(
        "tree".into(),
        (0..1500).fold(json!(42), |value, _| Value::Array(vec![value])),
    );
    let input = crate::boundary::json::OwnedDocument::from(input);
    for (store, id) in [
        (&storage.file, "aux-owner"),
        (&storage.memory, "aux-memory"),
    ] {
        let session = store.claim(id, &cancel).await.unwrap();
        let log = store.open_log(&session, &cancel).await.unwrap();
        let (cold_log, cold_cancel) = (log.clone(), cancel.clone());
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let deep = (0..12_000).fold(Value::Null, |value, _| Value::Array(vec![value]));
                let data = Document::from_iter([("tree".into(), deep)]);
                drop(cold_log.write_aux("unpolled", data, &cold_cancel));
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(log.read_aux("unpolled", &cancel).await.unwrap().is_none());
        log.write_aux("opaque", copy_document(&input), &cancel)
            .await
            .unwrap();
        assert_eq!(
            log.read_aux("opaque", &cancel).await.unwrap().as_ref(),
            Some(&input)
        );
        log.seal().await.unwrap();
        assert_eq!(
            log.write_aux("opaque", copy_document(&input), &cancel)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict
        );
        let next = store.open_log(&session, &cancel).await.unwrap();
        assert_eq!(
            next.read_aux("opaque", &cancel).await.unwrap().as_ref(),
            Some(&input)
        );
        next.delete_aux("opaque", &cancel).await.unwrap();
        assert!(next.read_aux("opaque", &cancel).await.unwrap().is_none());
    }
    assert!(!paths.sessions.join("aux-owner/opaque.json").exists());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_aux_write_preserves_deep_extensions_and_cold_recovery_counts() {
    use crate::provider::token_count::TokenCount;
    use serde_json::Value;

    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("deep-pending", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    let first =
        serde_json::from_value(json!({"role": "user", "uuid": "start", "content": "anchor"}))
            .unwrap();
    log.append(vec![first], &cancel).await.unwrap();
    let count = TokenCount::integer("18446744073709551617").unwrap();
    let mut candidate = serde_json::from_value::<Document>(json!({
        "compact_content": "ready", "start_uuid": "start", "end_uuid": "start",
        "usage": {"prompt_tokens": count.clone().into_value()},
    }))
    .unwrap();
    let depth = 1500;
    let tree = (0..depth).fold(json!(42), |tree, _| Value::Array(vec![tree]));
    candidate.insert("extra".into(), tree);
    log.write_aux("pending_compact", candidate, &cancel)
        .await
        .unwrap();
    let path = paths.sessions.join("deep-pending/pending_compact.json");
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(bytes.contains(&format!(
        r#""extra":{}42{}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    )));
    assert!(bytes.contains(r#""prompt_tokens":18446744073709551617"#));
    drop(log);
    storage.shutdown.shutdown().await.unwrap();

    let cold = open(paths, cancel.clone()).await.unwrap();
    let session = cold
        .file
        .resolve("deep-pending", &cancel)
        .await
        .unwrap()
        .unwrap();
    let log = cold.file.open_log(&session, &cancel).await.unwrap();
    let data = log
        .read_aux("pending_compact", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data["compact_content"], "ready");
    assert_eq!(
        TokenCount::from_value(&data["usage"]["prompt_tokens"]),
        Some(count)
    );
    assert_eq!(fs::read_to_string(path).unwrap(), bytes);
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn disk_aux_metadata_media_and_title_recovery() {
    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("assets", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    let files = storage.file.files(&session, &cancel).await.unwrap();
    assert!(
        log.read_aux("pending_compact", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    log.write_aux("pending_compact", row("pending"), &cancel)
        .await
        .unwrap();
    assert_eq!(
        log.read_aux("pending_compact", &cancel).await.unwrap(),
        Some(row("pending").into())
    );
    let aux = paths.sessions.join("assets/pending_compact.json");
    fs::write(&aux, b"corrupted").unwrap();
    assert!(
        log.read_aux("pending_compact", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!aux.exists());
    log.write_aux("pending_compact", row("pending"), &cancel)
        .await
        .unwrap();
    log.delete_aux("pending_compact", &cancel).await.unwrap();
    assert!(!aux.exists());
    let data = paths.sessions.join("assets/metadata.json");
    fs::write(&data, b"corrupted").unwrap();
    assert_eq!(
        storage.file.metadata(&session, &cancel).await.unwrap(),
        Some(Document::new())
    );
    storage
        .file
        .save_metadata(&session, metadata("recovered"), &cancel)
        .await
        .unwrap();
    storage
        .file
        .save_metadata(&session, Document::new(), &cancel)
        .await
        .unwrap();
    let picture = json!({"role":"user", "media":[{"id":"synthetic"}]})
        .as_object()
        .unwrap()
        .clone();
    let wake = json!({"role":"user", "sender":"wake", "content":"skip"})
        .as_object()
        .unwrap()
        .clone();
    log.append(vec![wake, picture], &cancel).await.unwrap();
    let listed: Vec<_> = storage
        .file
        .summaries(StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        listed[0].first_user_message.as_deref(),
        Some("[image message]")
    );
    assert!(files.media_exists("../bad", &cancel).await.is_err());
    const MEDIA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(!files.media_exists(MEDIA, &cancel).await.unwrap());
    files
        .write_media(MEDIA, Bytes::from_static(b"abc"), &cancel)
        .await
        .unwrap();
    files
        .write_media(MEDIA, Bytes::from_static(b"abc"), &cancel)
        .await
        .unwrap();
    assert!(
        files
            .path(MEDIA, &cancel)
            .await
            .unwrap()
            .unwrap()
            .is_absolute()
    );
    let file = files
        .write_file("readme", Bytes::from_static(b"read"), &cancel)
        .await
        .unwrap();
    let duplicate = files
        .write_file("readme", Bytes::from_static(b"read"), &cancel)
        .await
        .unwrap();
    assert_eq!(file.path, duplicate.path);
    assert_eq!(
        files
            .write_file("readme", Bytes::from_static(b"new"), &cancel)
            .await
            .unwrap()
            .name,
        "readme-2"
    );
    assert!(
        files
            .write_file("../escape", Bytes::new(), &cancel)
            .await
            .is_err()
    );
    assert_eq!(storage.sweep_spills(&cancel).await.unwrap().kept_bytes, 0);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_and_memory_listing_and_archive_idempotence() {
    let (_root, paths, storage, cancel) = fixture().await;
    assert!(
        storage
            .history
            .directory_version(StorageArea::Archived, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        storage
            .history
            .sessions(StorageArea::Archived, cancel.clone())
            .await
            .unwrap()
            .next()
            .await
            .is_none()
    );
    assert!(
        storage
            .file
            .resolve("../invalid", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(storage.file.archive("missing", &cancel).await.is_err());
    assert_eq!(
        storage
            .memory
            .compress_archived(ArchiveBudget::default(), &cancel)
            .await
            .unwrap(),
        0
    );
    let cold = storage.memory.claim("cold", &cancel).await.unwrap();
    assert!(
        storage
            .memory
            .resolve("cold", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let ready = storage.memory.claim("ready", &cancel).await.unwrap();
    let log = storage.memory.open_log(&ready, &cancel).await.unwrap();
    log.append(vec![row("memory title")], &cancel)
        .await
        .unwrap();
    let summary: Vec<_> = storage
        .memory
        .summaries(StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(
        summary[0].first_user_message.as_deref(),
        Some("memory title")
    );
    assert_eq!(
        storage
            .memory
            .resolve("ready", &cancel)
            .await
            .unwrap()
            .unwrap()
            .generation,
        ready.generation
    );
    assert!(
        storage
            .memory
            .metadata(&cold, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let start = storage.file.claim("unlisted", &cancel).await.unwrap();
    let log = storage.file.open_log(&start, &cancel).await.unwrap();
    log.append(Vec::new(), &cancel).await.unwrap();
    storage.file.archive("unlisted", &cancel).await.unwrap();
    assert!(paths.sessions.join("unlisted").is_dir());
    log.append(vec![row("finally archivable")], &cancel)
        .await
        .unwrap();
    storage.file.archive("unlisted", &cancel).await.unwrap();
    storage.file.archive("unlisted", &cancel).await.unwrap();
    assert!(storage.file.claim("unlisted", &cancel).await.is_err());
    assert!(
        storage
            .history
            .directory_version(StorageArea::Archived, &cancel)
            .await
            .unwrap()
            .is_some()
    );
    let names: Vec<_> = storage
        .history
        .sessions(StorageArea::Archived, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(names, ["unlisted"]);
    fs::create_dir(paths.sessions.join("unlisted")).unwrap();
    assert_eq!(
        storage
            .file
            .restore("unlisted", &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    fs::remove_dir(paths.sessions.join("unlisted")).unwrap();
    fs::write(
        paths
            .sessions
            .join(".archive/unlisted/history.jsonl.tmp.legacy"),
        b"old staging",
    )
    .unwrap();
    storage.file.restore("unlisted", &cancel).await.unwrap();
    storage.file.restore("unlisted", &cancel).await.unwrap();
    assert!(
        !paths
            .sessions
            .join("unlisted/history.jsonl.tmp.legacy")
            .exists()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_heals_identical_copy_and_preserves_different_plain() {
    use flate2::{Compression, write::GzEncoder};
    let (_root, paths, storage, cancel) = fixture().await;
    let mut data = Vec::new();
    for id in ["identical", "different", "small", "zipped-only"] {
        let session = storage.file.claim(id, &cancel).await.unwrap();
        let log = storage.file.open_log(&session, &cancel).await.unwrap();
        log.append(vec![row("old")], &cancel).await.unwrap();
        let content = fs::read(paths.sessions.join(id).join(HISTORY)).unwrap();
        storage.file.archive(id, &cancel).await.unwrap();
        if id != "small" {
            let path = paths.sessions.join(".archive").join(id);
            let mut compressed = GzEncoder::new(
                File::create(path.join("history.jsonl.gz")).unwrap(),
                Compression::default(),
            );
            compressed
                .write_all(if id == "different" {
                    b"not equal"
                } else {
                    &content
                })
                .unwrap();
            compressed.finish().unwrap();
            if id == "zipped-only" {
                fs::remove_file(path.join(HISTORY)).unwrap();
            }
        }
        data.push(content);
    }
    assert_eq!(
        storage
            .file
            .compress_archived(ArchiveBudget::default(), &cancel)
            .await
            .unwrap(),
        0
    );
    assert!(
        !paths
            .sessions
            .join(".archive/identical/history.jsonl")
            .exists()
    );
    assert!(
        paths
            .sessions
            .join(".archive/different/history.jsonl")
            .exists()
    );
    let mut index = storage
        .history
        .open_reader("identical", &cancel)
        .await
        .unwrap()
        .unwrap();
    let prefix = loop {
        let batch = index.read(64, 1, &cancel).await.unwrap();
        if let Some(line) = batch.lines.into_iter().next() {
            break line;
        }
    };
    index.resume(HistoryCheckpoint {
        offset: prefix.end,
        prefix: Some(prefix.prefix),
        version: None,
        lineage: None,
    });
    while !index.at_offset(prefix.end) {
        index.read(64, 0, &cancel).await.unwrap();
    }
    assert!(index.read(64, 1, &cancel).await.unwrap().eof);
    for (id, original) in ["identical", "different", "small", "zipped-only"]
        .into_iter()
        .zip(data)
    {
        storage.file.restore(id, &cancel).await.unwrap();
        assert_eq!(
            fs::read(paths.sessions.join(id).join(HISTORY)).unwrap(),
            original
        );
    }
    let mut cancelled = storage.spills.open(&cancel).await.unwrap();
    let abort = CancellationToken::new();
    abort.cancel();
    assert_eq!(
        cancelled.write("skip", &abort).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    cancelled.discard().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

fn integration_paths(root: &std::path::Path) -> Paths {
    Paths {
        core: root.join("core"),
        sessions: root.join("sessions"),
    }
}

#[tokio::test]
async fn unified_open_degrades_only_the_unavailable_database() {
    let root = tempfile::tempdir().unwrap();
    let paths = integration_paths(root.path());
    fs::create_dir_all(paths.core.join("wing.db")).unwrap();
    let stop = CancellationToken::new();
    let storage = open(paths.clone(), stop.clone()).await.unwrap();
    let failure = storage
        .db
        .execute(
            Box::new(|_| panic!("unavailable SQL owner executed a job")),
            &stop,
        )
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    storage.memory_db.execute(Box::new(|sql| {
        sql.execute_batch("CREATE TABLE memory_probe (value INTEGER); INSERT INTO memory_probe VALUES (7)")
            .map_err(super::database::sqlite_error)
    }), &stop).await.unwrap();
    let session = storage.file.claim("available", &stop).await.unwrap();
    storage
        .file
        .save_metadata(&session, metadata("available"), &stop)
        .await
        .unwrap();
    let log = storage.file.open_log(&session, &stop).await.unwrap();
    log.append(vec![row("databases are independent")], &stop)
        .await
        .unwrap();
    assert_eq!(
        records(&*log, &stop).await,
        [row("databases are independent")]
    );
    let (first, second) = tokio::join!(storage.shutdown.shutdown(), storage.shutdown.shutdown());
    first.unwrap();
    second.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert!(!stop.is_cancelled());
    assert!(
        storage
            .memory_db
            .execute(Box::new(|_| Ok(())), &stop)
            .await
            .is_err()
    );
    assert!(log.append(vec![row("closed")], &stop).await.is_err());
    assert!(paths.core.join("memory/memory.db").is_file());
}

#[tokio::test]
async fn unified_open_cancel_and_path_failure_allow_clean_retry() {
    let root = tempfile::tempdir().unwrap();
    let paths = integration_paths(root.path());
    let stop = CancellationToken::new();
    stop.cancel();
    assert_eq!(
        open(paths.clone(), stop).await.err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert!(!paths.core.exists());
    assert!(!paths.sessions.exists());
    fs::write(&paths.sessions, "unrelated").unwrap();
    assert_eq!(
        open(paths.clone(), CancellationToken::new())
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
    assert!(!paths.core.exists());
    assert_eq!(fs::read_to_string(&paths.sessions).unwrap(), "unrelated");
    fs::remove_file(&paths.sessions).unwrap();
    let parent = CancellationToken::new();
    let storage = open(paths.clone(), parent.clone()).await.unwrap();
    storage
        .db
        .execute(
            Box::new(|sql| {
                let version: i64 = sql
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .map_err(super::database::sqlite_error)?;
                assert_eq!(version, 8);
                Ok(())
            }),
            &parent,
        )
        .await
        .unwrap();
    parent.cancel();
    let probe = CancellationToken::new();
    assert_eq!(
        storage
            .file
            .claim("cancelled", &probe)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(
        storage
            .db
            .execute(Box::new(|_| Ok(())), &probe)
            .await
            .is_err()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn unified_shutdown_waits_for_started_sql_commit_and_closes_file_admission() {
    let (_root, paths, storage, request) = fixture().await;
    let (begun, paused) = tokio::sync::oneshot::channel();
    let (release, held) = mpsc::channel();
    let worker = storage.db.clone();
    let operation = tokio::spawn(async move {
        worker
            .execute(
                Box::new(move |conn| {
                    super::database::transaction(conn, |txn| {
                        txn.execute("CREATE TABLE shutdown_probe (value INTEGER)", [])?;
                        begun.send(()).unwrap();
                        held.recv_timeout(Duration::from_secs(5)).unwrap();
                        txn.execute("INSERT INTO shutdown_probe VALUES (17)", [])?;
                        Ok(())
                    })
                }),
                &request,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), paused)
        .await
        .unwrap()
        .unwrap();
    let mut shutdown = Box::pin(storage.shutdown.shutdown());
    assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
    assert!(
        storage
            .file
            .claim("no_new_writer", &CancellationToken::new())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    operation.await.unwrap().unwrap();
    shutdown.await.unwrap();
    let conn = rusqlite::Connection::open(paths.core.join("wing.db")).unwrap();
    assert_eq!(
        conn.query_row("SELECT value FROM shutdown_probe", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        17
    );
}

#[tokio::test]
async fn rejected_sid_capabilities_do_not_accumulate_lanes() {
    use crate::boundary::storage::StoredSession;
    let (_root, paths, storage, cancel) = fixture().await;
    let store = Store::new(
        Some(paths.sessions),
        Arc::new(super::executor::Jobs::new(cancel.clone())),
    );
    let active = store.claim("active", &cancel).await.unwrap();
    store
        .save_metadata(&active, metadata("active"), &cancel)
        .await
        .unwrap();
    for count in 0..128 {
        let id = format!("missing-{count}");
        assert!(store.resolve(&id, &cancel).await.unwrap().is_none());
        for area in [StorageArea::Live, StorageArea::Archived] {
            let fabricated = StoredSession {
                id: id.clone(),
                area,
                generation: active.generation,
            };
            assert!(store.metadata(&fabricated, &cancel).await.is_err());
        }
    }
    let attempts = (0..32).map(|_| store.metadata(&active, &cancel));
    for result in futures_util::future::join_all(attempts).await {
        assert_eq!(result.unwrap(), Some(metadata("active")));
    }
    assert_eq!(store.lane_count(), 1);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn confirmed_large_record_reopens_and_only_indexing_enforces_line_limit() {
    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("large", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    let large = "x".repeat(disk::MAX_LINE);
    log.append(vec![row("first"), row(&large), row("last")], &cancel)
        .await
        .unwrap();
    drop(large);
    storage.shutdown.shutdown().await.unwrap();
    let reopened = open(paths, CancellationToken::new()).await.unwrap();
    let session = reopened
        .file
        .resolve("large", &cancel)
        .await
        .unwrap()
        .unwrap();
    let log = reopened.file.open_log(&session, &cancel).await.unwrap();
    let mut replay = log.records(cancel.clone()).await.unwrap();
    assert_eq!(replay.try_next().await.unwrap().unwrap(), row("first"));
    assert_eq!(
        replay.try_next().await.unwrap().unwrap()["content"]
            .as_str()
            .unwrap()
            .len(),
        disk::MAX_LINE
    );
    assert_eq!(replay.try_next().await.unwrap().unwrap(), row("last"));
    assert!(replay.try_next().await.unwrap().is_none());
    let mut cursor = reopened
        .history
        .open_reader("large", &cancel)
        .await
        .unwrap()
        .unwrap();
    let first = cursor.read(128 * 1024, 1, &cancel).await.unwrap();
    assert_eq!(first.lines[0].record, Some(row("first").into()));
    loop {
        match cursor.read(128 * 1024, 1, &cancel).await {
            Ok(batch) => assert!(batch.lines.is_empty() && !batch.eof),
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::HistoryTooLarge);
                break;
            }
        }
    }
    reopened.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn file_history_replays_deep_rows_and_rejects_unencodable_batches_atomically() {
    use crate::{boundary::storage::HistoryRecord, storage::SessionBackend};
    use serde_json::Value;

    fn nested(depth: usize, id: &str) -> HistoryRecord {
        let mut leaf = json!({"string":"nested: \" 🦊", "integer":3, "bool":true, "none":null});
        for index in 0..depth {
            leaf = if index % 2 == 0 {
                Value::Array(vec![leaf])
            } else {
                Value::Object(Document::from_iter([("child".into(), leaf)]))
            };
        }
        let mut record = HistoryRecord::from(row(id));
        record.insert("uuid".into(), id.into());
        record.insert("extended".into(), leaf);
        record
    }

    let (_root, paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("nested", &cancel).await.unwrap();
    let log = storage.file.open_log(&session, &cancel).await.unwrap();
    let expected = [
        nested(1100, "deep"),
        nested(9985, "deepest"),
        row("following").into(),
    ];
    log.append_records(expected.to_vec(), &cancel)
        .await
        .unwrap();
    let replayed = log
        .records(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(replayed, expected);
    let mut cursor = storage
        .history
        .open_reader("nested", &cancel)
        .await
        .unwrap()
        .unwrap();
    for record in &expected {
        let first = cursor.read(128 * 1024, 1, &cancel).await.unwrap();
        assert_eq!(first.lines[0].record.as_ref(), Some(record));
    }

    let history = paths.sessions.join("nested/history.jsonl");
    let before = fs::read(&history).unwrap();
    let tracked = storage
        .tracked_history(SessionBackend::File, &session, &cancel)
        .await
        .unwrap();
    let cut = storage
        .history_boundary(SessionBackend::File, &session, &cancel)
        .await
        .unwrap();
    let make_batch = || vec![nested(0, "batch-prefix"), nested(40_000, "rejected")];
    assert_eq!(
        log.append_records(make_batch(), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::HistoryTooLarge
    );
    assert_eq!(fs::read(&history).unwrap(), before);
    let attempt = tracked.prepare_records(make_batch()).unwrap();
    assert_eq!(
        attempt.commit(&cancel).await.unwrap_err().kind,
        ErrorKind::HistoryTooLarge
    );
    assert_eq!(fs::read(&history).unwrap(), before);
    assert_eq!(
        storage
            .compare_and_append(
                SessionBackend::File,
                &session,
                &cut,
                make_batch()
                    .into_iter()
                    .map(HistoryRecord::into_document)
                    .collect(),
                &cancel
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::HistoryTooLarge
    );
    assert_eq!(fs::read(&history).unwrap(), before);

    let bad = format!(
        "{{\"uuid\":\"skip\",\"deep\":{}0{}}}\n",
        "[".repeat(40_000),
        "]".repeat(40_000)
    );
    let malformed = b"{\"bad\":[}}\n";
    let good = disk::encode_history(&[nested(1500, "confirmed")]).unwrap();
    fs::write(&history, [bad.as_bytes(), malformed, &good].concat()).unwrap();
    let mut trace = storage
        .history
        .open_reader("nested", &cancel)
        .await
        .unwrap()
        .unwrap();
    let batch = trace.read(128 * 1024, 3, &cancel).await.unwrap();
    assert_eq!(batch.lines.len(), 3);
    assert_eq!(batch.lines[0].end, bad.len() as u64);
    assert_eq!(batch.lines[1].end, (bad.len() + malformed.len()) as u64);
    assert!(
        batch.lines[..2]
            .iter()
            .all(|line| !line.blank && line.record.is_none())
    );
    assert_eq!(batch.lines[2].record, Some(nested(1500, "confirmed")));
    let rows = log
        .records(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(rows, [nested(1500, "confirmed")]);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn broken_archive_titles_do_not_hide_healthy_sessions() {
    let (_root, paths, storage, cancel) = fixture().await;
    for sid in ["a", "b", "c", "d"] {
        let session = storage.file.claim(sid, &cancel).await.unwrap();
        let log = storage.file.open_log(&session, &cancel).await.unwrap();
        log.append(vec![row("recoverable title")], &cancel)
            .await
            .unwrap();
        storage.file.archive(sid, &cancel).await.unwrap();
    }
    let enumerated: Vec<String> = storage
        .history
        .sessions(StorageArea::Archived, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    for (at, contents) in [(0, b"broken gzip".as_slice()), (3, b"".as_slice())] {
        let path = paths.sessions.join(".archive").join(&enumerated[at]);
        fs::remove_file(path.join(HISTORY)).unwrap();
        fs::write(path.join(disk::GZIP), contents).unwrap();
    }
    let indexed: Vec<_> = storage
        .file
        .summaries(StorageArea::Archived, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(indexed.len(), 4);
    assert!(
        indexed
            .iter()
            .all(|summary| summary.first_user_message.as_deref() == Some("recoverable title"))
    );
    fs::remove_file(paths.sessions.join(".archive/index.json")).unwrap();
    let results: Vec<_> = storage
        .file
        .summaries(StorageArea::Archived, cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(results.len(), 4);
    let names = results
        .iter()
        .map(|summary| {
            (
                summary.session.id.as_str(),
                summary.first_user_message.as_deref(),
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(names[enumerated[0].as_str()], None);
    assert_eq!(names[enumerated[1].as_str()], Some("recoverable title"));
    assert_eq!(names[enumerated[2].as_str()], Some("recoverable title"));
    assert_eq!(names[enumerated[3].as_str()], None);
    assert!(storage.file.restore(&enumerated[0], &cancel).await.is_err());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolve_and_history_open_are_stable_during_archive_moves() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let session = storage.file.claim("moving", &cancel).await.unwrap();
    storage
        .file
        .open_log(&session, &cancel)
        .await
        .unwrap()
        .append(vec![row("committed")], &cancel)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        let move_sessions = async {
            let started = std::time::Instant::now();
            for _ in 0..300 {
                storage.file.archive("moving", &cancel).await.unwrap();
                storage.file.restore("moving", &cancel).await.unwrap();
            }
            eprintln!("300 archive/restore pairs: {:?}", started.elapsed());
        };
        let resolve = async {
            let started = std::time::Instant::now();
            for _ in 0..600 {
                assert_eq!(
                    storage
                        .file
                        .resolve("moving", &cancel)
                        .await
                        .unwrap()
                        .unwrap()
                        .id,
                    "moving"
                );
                assert!(
                    storage
                        .history
                        .open_reader("moving", &cancel)
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            eprintln!("600 resolve/open_reader pairs: {:?}", started.elapsed());
        };
        tokio::join!(move_sessions, resolve);
    })
    .await
    .unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn timed_out_startup_cancels_and_waits_before_releasing_the_gate() {
    let root = tempfile::tempdir().unwrap();
    let paths = integration_paths(root.path());
    fs::create_dir_all(&paths.core).unwrap();
    let gate = rusqlite::Connection::open(paths.core.join("wing.db")).unwrap();
    gate.execute_batch("CREATE TABLE startup_gate (value INTEGER); BEGIN IMMEDIATE")
        .unwrap();
    let stop = CancellationToken::new();
    let mut startup = Box::pin(open(paths.clone(), stop.clone()));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut startup)
            .await
            .is_err()
    );
    assert!(paths.sessions.exists());
    stop.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(3), &mut startup)
        .await
        .unwrap();
    assert_eq!(outcome.err().unwrap().kind, ErrorKind::Cancelled);
    assert_eq!(
        gate.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    gate.execute_batch("ROLLBACK").unwrap();
    let storage = open(paths, CancellationToken::new()).await.unwrap();
    storage
        .db
        .execute(
            Box::new(|conn| {
                let version = conn
                    .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                    .map_err(super::database::sqlite_error)?;
                assert_eq!(version, 8);
                Ok(())
            }),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

mod remaining;

mod group;

#[path = "tests/parity.rs"]
mod parity;
