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
async fn configuration_reaches_fleet_with_a_full_refresh_queue() {
    let root = tempfile::tempdir().unwrap();
    let ssh_config = root.path().join("config");
    std::fs::write(&ssh_config, "Host managed\n HostName 127.0.0.1\n Port 1\n").unwrap();
    let fleet = Fleet::with_ssh(
        Some(ssh_config.clone()),
        CancellationToken::new(),
        "/bin/false".into(),
    );
    let valid = json!({"fleet":{"connect_timeout_seconds":0.2}});
    let mut refreshes = Vec::new();
    for _ in 0..COMMANDS {
        let (reply, result) = oneshot::channel();
        fleet.refreshes.try_send(reply).unwrap();
        refreshes.push(result);
    }
    assert_eq!(fleet.refreshes.capacity(), 0);
    fleet.reconcile(valid.as_object()).await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "managed");
    for refresh in refreshes {
        assert_eq!(refresh.await.unwrap().unwrap().len(), 1);
    }
    std::fs::write(&ssh_config, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let changed = json!({"fleet":{"include":["newer"],"connect_timeout_seconds":0.2}});
    assert!(fleet.reconcile(changed.as_object()).await.is_err());
    assert_eq!(fleet.hosts()[0].alias, "managed");
    std::fs::write(&ssh_config, "Host newer\n HostName 127.0.0.1\n Port 1\n").unwrap();
    fleet.refresh().await.unwrap();
    assert_eq!(fleet.hosts()[0].alias, "newer");
    fleet.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_joins_pending_discovery_before_dequeueing_new_config() {
    for stopping in [false, true] {
        let (sender, mut commands) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let cancel = stop.child_token();
        let worker_cancel = cancel.clone();
        let (begun, started) = oneshot::channel();
        let (retired, mut finished) = oneshot::channel();
        let job = tokio::task::spawn_blocking(move || {
            begun.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !worker_cancel.is_cancelled() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "discovery was left running"
                );
                std::thread::park_timeout(Duration::from_millis(5));
            }
            retired.send(()).unwrap();
            Ok(Vec::new())
        });
        started.await.unwrap();
        if stopping {
            stop.cancel();
        } else {
            let (reply, _) = oneshot::channel();
            sender
                .send(Reconcile {
                    settings: None,
                    reply,
                })
                .await
                .ok()
                .unwrap();
        }
        let mut next = None;
        let error = finish_discovery(job, &stop, &cancel, &mut commands, &mut next)
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.kind,
            if stopping {
                ErrorKind::Unavailable
            } else {
                ErrorKind::Conflict
            }
        );
        assert_eq!(next.is_none(), stopping);
        finished.try_recv().unwrap();
    }
}
