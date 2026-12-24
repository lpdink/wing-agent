use std::sync::atomic::AtomicUsize;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Notify, Semaphore};

use crate::boundary::{
    services::{WakeEvents, WakeSignal},
    storage::{Database, SqliteJob},
};

use super::super::{
    new_wake,
    tests::{FileDb, NoConfig, Sessions, empty_db, signal},
};
use super::*;

struct HeldSubscriberRead {
    db: Arc<FileDb>,
    reads: AtomicUsize,
    entered: Notify,
    release: Semaphore,
}

#[async_trait]
impl Database for HeldSubscriberRead {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        let read = self.reads.fetch_add(1, Ordering::Relaxed);
        self.db.execute(job, cancel).await?;
        if read == 1 {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

async fn ask(wake: &WakeService, sid: &str, label: &str, stop: &CancellationToken) {
    let WakeSignal::Ask(mut event) = signal("ask", sid) else {
        unreachable!()
    };
    event.fields.insert("tool_call_id".into(), json!(label));
    event
        .fields
        .insert("questions".into(), json!([{"question": label}]));
    wake.accept(WakeSignal::Ask(event), stop).await.unwrap();
}

#[tokio::test]
async fn source_registration_conflict_preserves_queued_ask_order() {
    let (_dir, db) = empty_db().await;
    db.sql("INSERT INTO wake_trigger(kind,target_session_id,source_session_id,on_events,remaining_done,created_at_ms)
            VALUES('session','target','source','ask',1,1)").await;
    let reader = Arc::new(HeldSubscriberRead {
        db: db.clone(),
        reads: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let wake = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    wake.bind_reads(reader.clone()).unwrap();
    let sessions = Sessions::standard();
    wake.attach_sessions(sessions.clone()).unwrap();
    let mut signals = wake.receivers.lock().unwrap().take().unwrap().signals;
    let stop = CancellationToken::new();
    ask(&wake, "source", "H", &stop).await;
    let preparing = wake.prepare_signal(signals.try_recv().unwrap(), &stop);
    tokio::pin!(preparing);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = reader.entered.notified() => {},
            _ = &mut preparing => panic!("H must still be awaiting its subscriber read receipt"),
        }
    })
    .await
    .unwrap();

    let registration = wake
        .try_operation(&[Resource::Session("source"), Resource::Session("other")])
        .unwrap();
    ask(&wake, "source", "A", &stop).await;
    ask(&wake, "source", "B", &stop).await;
    let mut pending = VecDeque::from([
        PendingSignal {
            signal: signals.try_recv().unwrap(),
            deferred: None,
        },
        PendingSignal {
            signal: signals.try_recv().unwrap(),
            deferred: None,
        },
    ]);
    reader.release.add_permits(1);
    let Preparation::Ready(h, h_content, h_subscribers) = preparing.await else {
        panic!("H must prepare while registration holds the source lease");
    };
    let active = HashSet::new();
    let revision = wake.activity.revision.load(Ordering::Acquire);
    let a = wake
        .take_preparation(&mut pending, &active, revision)
        .unwrap();
    let Preparation::Deferred(a, WaitFor::Source) = wake.prepare_signal(a, &stop).await else {
        panic!("A must defer on the conflicting registration");
    };
    defer_signal(&mut pending, a, revision, WaitFor::Source);
    drop(registration);
    let mut tails = HashMap::new();
    let h_jobs = order_targets(&h, h_subscribers, &mut tails);
    let mut deliveries = FuturesUnordered::new();
    deliveries.push(wake.deliver_signal(h, h_content, h_jobs, &stop));
    let released = wake.activity.revision.load(Ordering::Acquire);
    assert_ne!(revision, released, "release must notify the blocked reader");
    for _ in 0..2 {
        let next = wake
            .take_preparation(&mut pending, &active, released)
            .unwrap();
        let Preparation::Ready(signal, content, subscribers) =
            wake.prepare_signal(next, &stop).await
        else {
            panic!("the next Ask must prepare after source release");
        };
        let jobs = order_targets(&signal, subscribers, &mut tails);
        deliveries.push(wake.deliver_signal(signal, content, jobs, &stop));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while deliveries.next().await.is_some() {}
    })
    .await
    .unwrap();
    assert!(pending.is_empty() && wake.local().pending_sequences.is_empty());
    assert_eq!(db.number("SELECT fire_count FROM wake_trigger").await, 3);
    assert_eq!(
        db.number("SELECT remaining_done FROM wake_trigger").await,
        1
    );
    let received = sessions.delivered.lock().unwrap();
    assert_eq!(received.len(), 3);
    assert!(received.iter().all(|entry| entry.session_id == "target"
        && entry.origin_session_id.as_deref() == Some("source")));
    assert_eq!(
        received
            .iter()
            .map(|entry| entry
                .content
                .split_once("tool_call_id=")
                .unwrap()
                .1
                .split_once(')')
                .unwrap()
                .0)
            .collect::<Vec<_>>(),
        ["H", "A", "B"]
    );
    assert!(
        received
            .iter()
            .zip(["H", "A", "B"])
            .all(|(entry, label)| entry.content.contains(&format!("Question:\n- {label}\n")))
    );
}

#[tokio::test]
async fn deferred_source_blocks_younger_asks_but_not_independent_sources() {
    let (_dir, db) = empty_db().await;
    db.sql("INSERT INTO wake_trigger(kind,target_session_id,source_session_id,on_events,remaining_done,created_at_ms)
            VALUES('session','cold','leaf','ask',1,1)").await;
    let wake = new_wake(Arc::new(NoConfig), db.clone()).unwrap();
    let sessions = Sessions::standard();
    wake.attach_sessions(sessions.clone()).unwrap();
    let mut signals = wake.receivers.lock().unwrap().take().unwrap().signals;
    let registration = wake.try_operation(&[Resource::Session("source")]).unwrap();
    let stop = CancellationToken::new();
    for (sid, label) in [("source", "A"), ("source", "B"), ("leaf", "independent")] {
        ask(&wake, sid, label, &stop).await;
    }
    let mut pending = VecDeque::new();
    while let Ok(signal) = signals.try_recv() {
        pending.push_back(PendingSignal {
            signal,
            deferred: None,
        });
    }
    let active = HashSet::new();
    let revision = wake.activity.revision.load(Ordering::Acquire);
    let a = wake
        .take_preparation(&mut pending, &active, revision)
        .unwrap();
    let Preparation::Deferred(a, WaitFor::Source) = wake.prepare_signal(a, &stop).await else {
        panic!("A must defer on the conflicting registration");
    };
    defer_signal(&mut pending, a, revision, WaitFor::Source);
    let independent = wake
        .take_preparation(&mut pending, &active, revision)
        .unwrap();
    assert_eq!(independent.scope.source, "leaf");
    let Preparation::Ready(independent, content, subscribers) =
        wake.prepare_signal(independent, &stop).await
    else {
        panic!("another source must prepare before the registration releases the source");
    };
    let jobs = order_targets(&independent, subscribers, &mut HashMap::new());
    wake.deliver_signal(independent, content, jobs, &stop).await;
    assert_eq!(db.number("SELECT fire_count FROM wake_trigger").await, 1);
    drop(registration);
    assert!(
        wake.take_preparation(&mut pending, &active, revision)
            .is_none(),
        "B must not pass A during a scan with the old revision"
    );
    let revision = wake.activity.revision.load(Ordering::Acquire);
    assert_eq!(
        wake.take_preparation(&mut pending, &active, revision)
            .unwrap()
            .sequence
            .number,
        1
    );
    assert_eq!(
        wake.take_preparation(&mut pending, &active, revision)
            .unwrap()
            .sequence
            .number,
        2
    );
}
