use std::{io, sync::mpsc, time::Duration};

use super::*;
use crate::storage::{SessionBackend, tests::fixture};

#[tokio::test]
async fn unobserved_publish_stops_before_rename_and_sync_failure_remains_settleable() {
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let stage = storage
        .begin_fork(backend, "dropped-before", &token)
        .await
        .unwrap();
    stage
        .save_metadata(
            serde_json::from_value(serde_json::json!({"session_name": "fork"})).unwrap(),
            &token,
        )
        .await
        .unwrap();
    let ticket = stage.publish_ticket();
    assert_eq!(
        ticket.settle(&token).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    let (started, entered) = oneshot::channel();
    let (release, paused) = mpsc::channel();
    let request = token.clone();
    let caller = tokio::spawn(async move {
        stage
            .publish_with(
                &request,
                move || {
                    started.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                },
                sync_publication,
            )
            .await
    });
    entered.await.unwrap();
    caller.abort();
    let _ = caller.await;
    release.send(()).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert!(!paths.sessions.join("dropped-before").exists());
    assert_eq!(
        fs::read_dir(paths.sessions.join(".fork-staging/names"))
            .unwrap()
            .count(),
        0
    );

    let (_root, paths, storage, token) = fixture().await;
    let stage = storage
        .begin_fork(backend, "installed", &token)
        .await
        .unwrap();
    stage
        .save_metadata(
            serde_json::from_value(serde_json::json!({"session_name": "fork"})).unwrap(),
            &token,
        )
        .await
        .unwrap();
    let ticket = stage.publish_ticket();
    let history = stage.history.clone();
    let error = stage
        .publish_with(
            &token,
            || Ok(()),
            |_, _| {
                Err(super::super::write_uncertain(disk::io(io::Error::other(
                    "parent fsync failed",
                ))))
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    assert!(paths.sessions.join("installed/metadata.json").is_file());
    assert!(
        storage
            .file
            .resolve("installed", &token)
            .await
            .unwrap()
            .is_none()
    );
    let pending = storage
        .pending_publication("installed", &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        history
            .append(vec![Document::new()], &token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        ticket.settle(&token).await.unwrap().unwrap().generation,
        pending.generation()
    );
    assert_eq!(
        ticket.settle(&token).await.unwrap().unwrap().generation,
        pending.generation()
    );
    history.append(vec![Document::new()], &token).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn installed_fork_stays_hidden_from_storage_consumers_until_cold_settlement() {
    use futures_util::TryStreamExt;
    let (_tmp, paths, storage, cancel) = fixture().await;
    let stage = storage
        .begin_fork(SessionBackend::File, "cold-fork", &cancel)
        .await
        .unwrap();
    let generation = stage.generation();
    stage.save_metadata(serde_json::from_value(serde_json::json!({"forked_from":"parent", "creation":{"created_at":"2020-01-01T00:00:00","workspace":"initial"}})).unwrap(), &cancel).await.unwrap();
    let error = stage
        .publish_with(
            &cancel,
            || Ok(()),
            |_, _| {
                Err(super::super::write_uncertain(disk::io(io::Error::other(
                    "injected parent sync fault",
                ))))
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    let check = async |store: &crate::storage::Storage| {
        assert!(
            store
                .file
                .resolve("cold-fork", &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .history
                .sessions(StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .history
                .open_reader("cold-fork", &cancel)
                .await
                .unwrap()
                .is_none()
        );
    };
    check(&storage).await;
    storage.shutdown.shutdown().await.unwrap();
    let cold = crate::storage::open(paths, CancellationToken::new())
        .await
        .unwrap();
    check(&cold).await;
    let receipt = cold
        .pending_publication("cold-fork", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.generation(), generation);
    assert_eq!(receipt.kind(), publication::PublicationKind::Fork);
    let committed = cold
        .settle_publication(&receipt, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(committed.generation, generation);
    assert!(
        cold.pending_publication("cold-fork", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let row = cold
        .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.metadata["creation"]["workspace"], "initial");
    assert!(
        cold.file
            .summaries(StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_none()
    );
    cold.shutdown.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn fork_discard_is_settled_when_the_os_refuses_new_workers() {
    const CHILD: &str = "WING_STORAGE_FORK_EAGAIN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let uid_map = std::fs::read_to_string("/proc/self/uid_map").unwrap();
        let initial_root =
            unsafe { libc::getuid() == 0 } && uid_map.split_whitespace().take(2).eq(["0", "0"]);
        if initial_root {
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("storage::session::fork::tests::fork_discard_is_settled_when_the_os_refuses_new_workers")
            .env(CHILD, "1").status().unwrap();
        assert!(status.success());
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_root, paths, storage, cancel) = fixture().await;
        let stage = storage
            .begin_fork(SessionBackend::File, "reserved", &cancel)
            .await
            .unwrap();
        let owner = &storage.file_backend;
        let jobs = &owner.jobs;
        let mut occupied = Vec::new();
        while occupied.len() < jobs.blocking_workers() {
            let (inside, entered) = oneshot::channel();
            let (release, hold) = mpsc::channel();
            let jobs = jobs.clone();
            let cancel = cancel.clone();
            let worker = tokio::spawn(async move {
                jobs.run(&cancel, move || {
                    inside.send(()).unwrap();
                    hold.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .await
            });
            tokio::time::timeout(Duration::from_secs(3), entered)
                .await
                .unwrap()
                .unwrap();
            occupied.push((release, worker));
        }
        assert!(!occupied.is_empty());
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
        let ordinary = jobs.run(&cancel, || Ok(())).await.unwrap_err();
        assert_eq!(
            ordinary
                .source
                .unwrap()
                .downcast_ref::<io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::EAGAIN)
        );
        let mut discard = Box::pin(stage.discard());
        assert!(futures_util::poll!(&mut discard).is_pending());
        let queued = tokio::time::timeout(Duration::from_secs(3), jobs.cleanup_queued()).await;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &previous) }, 0);
        queued.unwrap();
        let different = storage.file.claim("other", &cancel).await.unwrap();
        let log = storage.file.open_log(&different, &cancel).await.unwrap();
        log.append(
            vec![
                serde_json::from_value(serde_json::json!({"role":"user","content":"independent"}))
                    .unwrap(),
            ],
            &cancel,
        )
        .await
        .unwrap();
        for (release, worker) in occupied {
            release.send(()).unwrap();
            worker.await.unwrap().unwrap();
        }
        discard.await.unwrap();
        assert!(!paths.sessions.join(".fork-staging/names/reserved").exists());
        assert!(
            storage
                .file
                .resolve("reserved", &cancel)
                .await
                .unwrap()
                .is_none()
        );
        storage
            .begin_fork(SessionBackend::File, "reserved", &cancel)
            .await
            .unwrap()
            .discard()
            .await
            .unwrap();
        storage.shutdown.shutdown().await.unwrap();
    });
}
