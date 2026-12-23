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
