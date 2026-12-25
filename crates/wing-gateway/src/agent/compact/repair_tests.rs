use tokio::sync::Notify;

use crate::boundary::{
    ResultStream,
    config::Paths,
    event::{Audience, Event, EventSink},
};

use super::*;

struct IgnoreEvents;

impl EventSink for IgnoreEvents {
    fn publish(&self, _: Audience, _: Event) -> Result<()> {
        Ok(())
    }
}

struct HeldGuard {
    log: Arc<dyn HistoryLog>,
    installed: Notify,
    release: Notify,
}

#[async_trait]
impl HistoryLog for HeldGuard {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        self.log.records(cancel).await
    }

    async fn append_records(
        &self,
        rows: Vec<crate::boundary::storage::HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.log.append_records(rows, cancel).await
    }

    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        self.log.read_aux(key, cancel).await
    }

    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.log.write_aux_owned(key, data, cancel).await?;
        if key == AUX_WRITE_GUARD {
            self.installed.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.log.delete_aux(key, cancel).await
    }

    async fn seal(&self) -> Result<()> {
        self.log.seal().await
    }
}

fn journal(log: Arc<dyn HistoryLog>) -> Journal {
    Journal::new(log, Arc::new(IgnoreEvents), &Hydrated::default())
}

#[tokio::test]
async fn replacement_cannot_observe_a_guard_from_an_inflight_compaction_on_the_same_log() {
    let tmp = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let paths = Paths {
        core: tmp.path().join("core"),
        sessions: tmp.path().join("sessions"),
    };
    let storage = crate::storage::open(paths, stop.clone()).await.unwrap();
    let session = storage.file.claim("same-aux", &stop).await.unwrap();
    storage
        .file
        .save_metadata(&session, object(json!({"session_id":"same-aux"})), &stop)
        .await
        .unwrap();
    let log = Arc::new(HeldGuard {
        log: storage.file.open_log(&session, &stop).await.unwrap(),
        installed: Notify::new(),
        release: Notify::new(),
    });
    let old = Arc::new(journal(log.clone()));
    let replacement = journal(log.clone());
    let row = message_record("user", object(json!({"content": "original"})));
    let marker = row["uuid"].as_str().unwrap().to_owned();
    let records = Window {
        records: vec![Arc::new(row.into())],
        ..Window::default()
    };
    let mut previous = Compaction::default();
    previous
        .load(&old, &records, HashSet::new(), &[], &stop)
        .await
        .unwrap();
    let child = previous.epoch.as_ref().unwrap().child_token();
    let late = child.clone();
    let candidate = Candidate {
        compact_content: "[Compact] original".into(),
        start_uuid: marker.clone(),
        end_uuid: marker,
        usage: None,
        timestamp: "2026-01-01T00:00:00.001".into(),
        cut: None,
    };
    let id = candidate.id();
    let raw = object(serde_json::to_value(&candidate).unwrap());
    let task = tokio::spawn(async move { generation::store_pending(&old, id, raw, &child).await });
    log.installed.notified().await;
    let mut next = Compaction::default();
    let mut load = Box::pin(next.load(&replacement, &records, HashSet::new(), &[], &stop));
    assert!(futures_util::poll!(&mut load).is_pending());
    assert!(
        log.read_aux(AUX_WRITE_GUARD, &stop)
            .await
            .unwrap()
            .is_some()
    );
    assert!(log.read_aux(AUX_KEY, &stop).await.unwrap().is_none());
    log.release.notify_one();
    task.await.unwrap().unwrap();
    load.await.unwrap();
    assert!(previous.retired());
    assert!(late.is_cancelled());
    assert_eq!(next.pending.unwrap().id(), id);
    assert!(
        log.read_aux(AUX_WRITE_GUARD, &stop)
            .await
            .unwrap()
            .is_none()
    );
    let ignored = generation::store_pending(&replacement, Uuid::new_v4(), Document::new(), &late)
        .await
        .unwrap_err();
    assert_eq!(ignored.kind, ErrorKind::Cancelled);
    assert_eq!(
        log.read_aux(AUX_KEY, &stop).await.unwrap().unwrap()["compact_content"],
        "[Compact] original"
    );
    storage.shutdown.shutdown().await.unwrap();
}
