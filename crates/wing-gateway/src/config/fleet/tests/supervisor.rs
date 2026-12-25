use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use tokio::time::timeout;

use super::*;

#[tokio::test]
async fn unexpected_worker_exit_settles_pending_refresh_and_restarts() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config");
    std::fs::write(&path, "Host working\nHostName synthetic.test\n").unwrap();
    let config = json!({"fleet":{"probe_interval_seconds":0.1}});
    let settings = Settings::parse(config.as_object().unwrap()).unwrap();
    let mut specs = discovery::hosts(Some(&path), &settings).unwrap();
    let stop = CancellationToken::new();
    let host = Host::new(specs.remove(0), settings.interval(), stop.clone());
    let pending = host.probe();
    let runs = AtomicUsize::new(0);
    let (second, seen) = oneshot::channel();
    let mut second = Some(second);
    let guard = async {
        supervise_worker(&host, || {
            let run = runs.fetch_add(1, Ordering::SeqCst);
            let signal = if run != 0 { second.take() } else { None };
            let stop = stop.clone();
            async move {
                if run == 0 {
                    panic!("fixture worker failed after refresh admission");
                }
                if let Some(signal) = signal {
                    let _ = signal.send(());
                }
                stop.cancelled().await;
            }
        })
        .await;
    };
    let assertions = async {
        timeout(Duration::from_secs(2), pending.wait())
            .await
            .unwrap();
        let snapshot = host.snapshot();
        assert_eq!(snapshot.status, HostStatus::Offline);
        assert_eq!(
            snapshot.error.as_deref(),
            Some("Fleet host worker stopped unexpectedly")
        );
        timeout(Duration::from_secs(2), seen)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        stop.cancel();
    };
    tokio::join!(guard, assertions);
}

#[tokio::test]
async fn configuration_and_refresh_commands_serialize_without_a_queue_limit() {
    let root = tempfile::tempdir().unwrap();
    let ssh_config = root.path().join("config");
    std::fs::write(&ssh_config, "Host managed\n HostName 127.0.0.1\n Port 1\n").unwrap();
    let fleet = Fleet::with_ssh(
        Some(ssh_config.clone()),
        CancellationToken::new(),
        "/bin/false".into(),
    );
    let valid = json!({"fleet":{"connect_timeout_seconds":0.2}});
    fleet.reconcile(valid.as_object()).await.unwrap();
    let mut refreshes = Vec::new();
    for _ in 0..20 {
        let mut refresh = Box::pin(fleet.refresh());
        assert!(futures_util::poll!(&mut refresh).is_pending());
        refreshes.push(refresh);
    }
    let (first, next) = (
        json!({"fleet":{"include":["absent"],"connect_timeout_seconds":0.2}}),
        json!({"fleet":{"include":["managed"],"connect_timeout_seconds":0.2}}),
    );
    let mut remove = Box::pin(fleet.reconcile(first.as_object()));
    let mut restore = Box::pin(fleet.reconcile(next.as_object()));
    assert!(futures_util::poll!(&mut remove).is_pending());
    assert!(futures_util::poll!(&mut restore).is_pending());
    for refresh in refreshes {
        refresh.await.unwrap();
    }
    remove.await.unwrap();
    restore.await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "managed");
    std::fs::remove_file(&ssh_config).unwrap();
    std::fs::create_dir(&ssh_config).unwrap();
    assert!(fleet.reconcile(next.as_object()).await.is_err());
    assert_eq!(fleet.hosts()[0].alias, "managed");
    std::fs::remove_dir(&ssh_config).unwrap();
    std::fs::write(&ssh_config, "Host newer\n HostName 127.0.0.1\n Port 1\n").unwrap();
    fleet.reconcile(valid.as_object()).await.unwrap();
    fleet.refresh().await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "newer");
    fleet.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_joins_pending_discovery() {
    let stop = CancellationToken::new();
    let (begun, started) = oneshot::channel();
    let (retired, mut finished) = oneshot::channel();
    let job = tokio::spawn({
        let stop = stop.clone();
        let runtime = tokio::runtime::Handle::current();
        async move {
            run_discovery(&stop, move |worker_cancel| {
                begun.send(()).unwrap();
                runtime.block_on(async {
                    timeout(Duration::from_secs(2), worker_cancel.cancelled())
                        .await
                        .unwrap();
                });
                retired.send(()).unwrap();
                Ok(Vec::new())
            })
            .await
        }
    });
    started.await.unwrap();
    stop.cancel();
    let error = job.await.unwrap().err().unwrap();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    finished.try_recv().unwrap();
}

#[tokio::test]
async fn refresh_uses_published_settings_and_skips_cancelled_waiters() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config");
    std::fs::write(&path, "Host old new\n HostName synthetic.test\n").unwrap();
    let snapshot = Arc::new(Mutex::new((1, json!({"fleet":{"include":["old"]}}))));
    let reads = Arc::new(AtomicUsize::new(0));
    let fleet = Fleet::assemble(
        Some(path),
        CancellationToken::new(),
        "/bin/false".into(),
        Some(Box::new({
            let snapshot = snapshot.clone();
            let reads = reads.clone();
            move || {
                reads.fetch_add(1, Ordering::SeqCst);
                let current = snapshot.lock().unwrap();
                Ok(Publication {
                    generation: Some(current.0),
                    settings: settings_from(current.1.as_object())?,
                })
            }
        })),
    );
    fleet.reconcile_generation(Some(1)).await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "old");
    let mut cancelled = Box::pin(fleet.refresh());
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    let mut refresh = Box::pin(fleet.refresh());
    assert!(futures_util::poll!(&mut refresh).is_pending());
    *snapshot.lock().unwrap() = (2, json!({"fleet":{"include":["new"]}}));
    refresh.await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "new");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    fleet.reconcile_generation(Some(1)).await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "new");
    fleet.shutdown().await.unwrap();
}
