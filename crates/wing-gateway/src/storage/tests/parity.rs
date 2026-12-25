use std::{
    collections::HashSet,
    sync::{Condvar, Mutex},
};

use super::*;
use crate::storage::{MoveDirection, SessionBackend};

#[derive(Default)]
struct DiskGate(Mutex<bool>, Condvar);

impl DiskGate {
    fn wait(&self) {
        drop(
            self.1
                .wait_while(self.0.lock().unwrap(), |open| !*open)
                .unwrap(),
        );
    }

    fn release(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
}

struct Release(Arc<DiskGate>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[test]
fn independent_history_writes_enter_and_complete_past_old_file_admission() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_root, paths, storage, cancel) = fixture().await;
        let gate = Release(Arc::new(DiskGate::default()));
        let mut logs = Vec::new();
        for id in 0..70 {
            let name = format!("blocked-{id}");
            let entry = storage.file.claim(&name, &cancel).await.unwrap();
            let history = storage.file.open_log(&entry, &cancel).await.unwrap();
            history.append(vec![row("before")], &cancel).await.unwrap();
            logs.push(history);
        }
        let (send, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        for id in 0..70 {
            let name = format!("blocked-{id}");
            let path = paths.sessions.join(&name).join("history.jsonl");
            let owner = storage.file_backend.clone();
            let cancel = cancel.clone();
            let send = send.clone();
            let gate = gate.0.clone();
            tasks.spawn(async move {
                owner
                    .at(&name, &cancel, move |state| {
                        let mut file = disk::regular(&path, true)?.unwrap();
                        send.send(id).unwrap();
                        gate.wait();
                        disk::append(
                            &mut file,
                            b"{\"role\":\"user\",\"content\":\"after\"}\n",
                            &mut state.confirmed,
                        )
                    })
                    .await
            });
        }
        drop(send);
        let mut observed = HashSet::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..70 {
                assert!(observed.insert(entered.recv().await.unwrap()));
            }
            let shared = Release(Arc::new(DiskGate::default()));
            let (inside, entered) = tokio::sync::oneshot::channel();
            let shared_gate = shared.0.clone();
            let blocker = tokio::task::spawn_blocking(move || {
                inside.send(()).unwrap();
                shared_gate.wait();
            });
            entered.await.unwrap();
            let fast = storage.file.claim("fast-side", &cancel).await.unwrap();
            let log = storage.file.open_log(&fast, &cancel).await.unwrap();
            log.append(vec![row("finished independently")], &cancel)
                .await
                .unwrap();
            assert_eq!(
                records(&*log, &cancel).await,
                [row("finished independently")]
            );
            shared.0.release();
            blocker.await.unwrap();
        })
        .await
        .unwrap();
        gate.0.release();
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
        for log in logs {
            let actual = records(&*log, &cancel).await;
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[0], row("before"));
            assert_eq!(actual[1]["content"], "after");
        }
        storage.shutdown.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn same_session_writes_drain_in_order_before_archive() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("ordered", &cancel).await.unwrap();
    let log = storage.file.open_log(&entry, &cancel).await.unwrap();
    log.append(vec![row("original")], &cancel).await.unwrap();
    let owner = storage.file_backend.clone();
    let token = cancel.clone();
    let release = Release(Arc::new(DiskGate::default()));
    let gate = release.0.clone();
    let (inside, entered) = tokio::sync::oneshot::channel();
    let blocked = tokio::spawn(async move {
        owner
            .at("ordered", &token, move |_| {
                inside.send(()).unwrap();
                gate.wait();
                Ok(())
            })
            .await
    });
    entered.await.unwrap();
    let mut queued = Vec::new();
    let expected: Vec<_> = (0..12).map(|id| row(&format!("queued-{id}"))).collect();
    for value in &expected {
        let mut append = Box::pin(log.append(vec![value.clone()], &cancel));
        assert!(futures_util::poll!(&mut append).is_pending());
        queued.push(append);
    }
    let mut archive = Box::pin(storage.file.archive("ordered", &cancel));
    assert!(futures_util::poll!(&mut archive).is_pending());
    release.0.release();
    blocked.await.unwrap().unwrap();
    for append in queued {
        append.await.unwrap();
    }
    archive.await.unwrap();
    assert_eq!(
        log.append(vec![row("late")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::SessionArchived
    );
    let archived = storage
        .file
        .resolve("ordered", &cancel)
        .await
        .unwrap()
        .unwrap();
    let log = storage.file.open_log(&archived, &cancel).await.unwrap();
    assert_eq!(
        records(&*log, &cancel).await,
        [vec![row("original")], expected].concat()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_spills_complete_past_the_old_writer_count() {
    let (_root, paths, storage, cancel) = fixture().await;
    let mut writers = Vec::new();
    for id in 0..34 {
        let mut writer = storage.spills.open(&cancel).await.unwrap();
        writer.write(&format!("spill-{id}"), &cancel).await.unwrap();
        writers.push(writer);
    }
    let aborted = CancellationToken::new();
    aborted.cancel();
    assert_eq!(
        writers[0]
            .write("cancelled", &aborted)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    writers.pop().unwrap().discard().await.unwrap();
    let abandoned = writers.pop().unwrap();
    for (id, writer) in writers.into_iter().enumerate() {
        let result = writer.finish().await.unwrap();
        assert!(!result.capped);
        assert_eq!(
            fs::read_to_string(result.path).unwrap(),
            format!("spill-{id}")
        );
    }
    storage.shutdown.shutdown().await.unwrap();
    drop(abandoned);
    assert_eq!(fs::read_dir(paths.core.join("tmp")).unwrap().count(), 32);
    assert!(storage.spills.open(&cancel).await.is_err());
}

#[tokio::test]
async fn archive_move_settles_and_acknowledges_a_large_receipt() {
    let (_root, paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("large-move", &cancel).await.unwrap();
    let name = "m".repeat(1024 * 1024);
    storage
        .file
        .save_metadata(&entry, metadata(&name), &cancel)
        .await
        .unwrap();
    let receipt = storage
        .begin_move(&entry, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let journal = paths.sessions.join(".wing-moves/large-move");
    assert!(fs::metadata(&journal).unwrap().len() > 1024 * 1024);
    assert!(
        storage
            .settle_move(&receipt, &cancel)
            .await
            .unwrap()
            .index_updated
    );
    assert!(storage.acknowledge_move(&receipt, &cancel).await.unwrap());
    assert!(!journal.exists());
    let actual = storage.archive_entries(&cancel).await.unwrap();
    assert_eq!(actual[0].name.as_deref(), Some(name.as_str()));
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn large_memory_and_file_appends_preserve_all_records_past_byte_ledgers() {
    let (_root, paths, storage, cancel) = fixture().await;
    let entry = storage.memory.claim("memory-long", &cancel).await.unwrap();
    let log = storage.memory.open_log(&entry, &cancel).await.unwrap();
    let rows = (0..9)
        .map(|id| {
            let mut record = row(&"x".repeat(29 * 1024 * 1024));
            record.insert("number".into(), id.into());
            record
        })
        .collect();
    log.append(rows, &cancel).await.unwrap();
    let mut history = log.records(cancel.clone()).await.unwrap();
    for id in 0..9 {
        let record = history.try_next().await.unwrap().unwrap();
        assert_eq!(record["number"], id);
        assert_eq!(record["content"].as_str().unwrap().len(), 29 * 1024 * 1024);
    }
    assert!(history.try_next().await.unwrap().is_none());
    drop(history);

    let entry = storage.file.claim("file-long", &cancel).await.unwrap();
    let tracked = storage
        .tracked_history(SessionBackend::File, &entry, &cancel)
        .await
        .unwrap();
    let mut escaped = row(&"\0".repeat(43 * 1024 * 1024));
    escaped.insert("uuid".into(), "exact-record".into());
    let attempt = tracked.prepare(vec![escaped]).unwrap();
    let ticket = attempt.ticket();
    attempt.commit(&cancel).await.unwrap();
    assert_eq!(
        storage
            .verify_append(SessionBackend::File, &entry, &ticket, &cancel)
            .await
            .unwrap(),
        crate::storage::AppendOutcome::Committed
    );
    assert!(
        fs::metadata(paths.sessions.join("file-long/history.jsonl"))
            .unwrap()
            .len()
            > 256 * 1024 * 1024
    );
    let mut reader = tracked.history.records(cancel.clone()).await.unwrap();
    let row = reader.try_next().await.unwrap().unwrap();
    assert_eq!(row["uuid"], "exact-record");
    let text = row["content"].as_str().unwrap();
    assert_eq!(text.len(), 43 * 1024 * 1024);
    assert!(text.bytes().all(|byte| byte == 0));
    assert!(reader.try_next().await.unwrap().is_none());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_trace_records_cross_the_old_aggregate_read_budget() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("trace-long", &cancel).await.unwrap();
    let log = storage.file.open_log(&entry, &cancel).await.unwrap();
    let bytes = 29 * 1024 * 1024;
    log.append(vec![row(&"x".repeat(bytes))], &cancel)
        .await
        .unwrap();
    let mut cursors = Vec::new();
    for _ in 0..10 {
        let mut cursor = storage
            .history
            .open_reader("trace-long", &cancel)
            .await
            .unwrap()
            .unwrap();
        let prefix = cursor.read(bytes - 1024, 1, &cancel).await.unwrap();
        assert!(!prefix.eof);
        assert!(prefix.lines.is_empty());
        cursors.push(cursor);
    }
    for mut cursor in cursors {
        let batch = cursor.read(8192, 1, &cancel).await.unwrap();
        assert!(batch.eof);
        assert_eq!(batch.lines.len(), 1);
        let row = batch.lines[0].record.as_ref().unwrap();
        assert_eq!(row["content"].as_str().unwrap().len(), bytes);
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn memory_history_preserves_deep_values_in_plain_tracked_and_fork_writes() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let entry = storage.memory.claim("deep-parent", &cancel).await.unwrap();
    let history = storage
        .tracked_history(SessionBackend::Memory, &entry, &cancel)
        .await
        .unwrap();
    let make_row = |uuid: &str| {
        let mut value = json!("leaf");
        for _ in 0..40_000 {
            value = serde_json::Value::Array(vec![value]);
        }
        let mut row = row("deep");
        row.insert("uuid".into(), uuid.into());
        row.insert("deep".into(), value);
        row
    };
    history
        .history
        .append(vec![make_row("plain")], &cancel)
        .await
        .unwrap();
    history
        .prepare(vec![make_row("tracked")])
        .unwrap()
        .commit(&cancel)
        .await
        .unwrap();
    let prefix = history
        .history
        .records(cancel.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let child = storage
        .begin_fork(SessionBackend::Memory, "deep-child", &cancel)
        .await
        .unwrap();
    child
        .save_metadata(metadata("fork"), &cancel)
        .await
        .unwrap();
    child.history.append_records(prefix, &cancel).await.unwrap();
    let child = child.publish(&cancel).await.unwrap();
    let forked = storage.memory.open_log(&child, &cancel).await.unwrap();
    let rows = forked
        .records(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    for (record, uuid) in rows.iter().zip(["plain", "tracked"]) {
        assert_eq!(record["uuid"], uuid);
        let mut value = &record["deep"];
        for _ in 0..40_000 {
            let children = value.as_array().unwrap();
            assert_eq!(children.len(), 1);
            value = &children[0];
        }
        assert_eq!(value, "leaf");
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn auxiliary_keys_reach_the_filesystem_without_an_extra_length_limit() {
    let (_root, paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("aux-length", &cancel).await.unwrap();
    let log = storage.file.open_log(&entry, &cancel).await.unwrap();
    let key = "k".repeat(200);
    let value = row("long auxiliary key");
    log.write_aux(&key, value.clone(), &cancel).await.unwrap();
    assert!(
        paths
            .sessions
            .join("aux-length")
            .join(format!("{key}.json"))
            .is_file()
    );
    assert_eq!(
        log.read_aux(&key, &cancel).await.unwrap(),
        Some(value.clone().into())
    );
    log.delete_aux(&key, &cancel).await.unwrap();
    assert!(log.read_aux(&key, &cancel).await.unwrap().is_none());
    #[cfg(unix)]
    {
        let error = log
            .write_aux(&"k".repeat(256), value, &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert_eq!(
            error
                .source
                .unwrap()
                .downcast_ref::<io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::ENAMETOOLONG)
        );
    }
    storage.shutdown.shutdown().await.unwrap();
}
