use super::*;
use std::time::Duration;

#[tokio::test]
async fn independent_blocking_history_jobs_start_before_earlier_jobs_release() {
    let (entered, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let mut releases = Vec::new();
    let mut tasks = Vec::new();
    for index in 0..5 {
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let entered = entered.clone();
        let stop = CancellationToken::new();
        tasks.push(tokio::spawn(async move {
            compute(&stop, move || {
                entered.send(index).unwrap();
                let _ = hold.recv();
                if index == 1 {
                    return Err(GatewayError::new(ErrorKind::Internal, "test EIO"));
                }
                Ok(index)
            })
            .await
        }));
        releases.push(release);
    }
    let mut entered = HashSet::new();
    for _ in 0..5 {
        entered.insert(
            tokio::time::timeout(Duration::from_secs(4), starts.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(entered, HashSet::from([0, 1, 2, 3, 4]));
    drop(releases);
    for (index, task) in tasks.into_iter().enumerate() {
        match task.await.unwrap() {
            Err(error) if index == 1 => assert_eq!(error.detail, "test EIO"),
            result => assert_eq!(result.unwrap(), index),
        }
    }
    let stop = CancellationToken::new();
    stop.cancel();
    let result = compute::<()>(&stop, || panic!("cancelled work started")).await;
    assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn history_worker_preserves_os_errors_and_reports_panics() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    let stop = CancellationToken::new();
    let failure = compute(&stop, move || {
        std::fs::File::open(missing).map_err(|source| GatewayError {
            kind: ErrorKind::NotFound,
            detail: source.to_string(),
            source: Some(source.into()),
        })
    })
    .await
    .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::NotFound);
    assert_eq!(
        failure
            .source
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let failure = compute::<()>(&stop, || panic!("failed history projection"))
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Internal);
    assert!(failure.detail.contains("failed history projection"));
    assert_eq!(compute(&stop, || Ok(42)).await.unwrap(), 42);
}

#[test]
fn media_names_stay_explicit_on_live_events_and_optional_on_disk() {
    let item = MediaRef {
        id: "fixture".into(),
        mime: "image/png".into(),
        bytes: 42,
        width: 2,
        height: 3,
        name: None,
    };
    let live = media_value(std::slice::from_ref(&item), false);
    let disk = media_value(std::slice::from_ref(&item), true);
    assert_eq!(live[0].get("name"), Some(&Value::Null));
    assert_eq!(disk[0].get("name"), None);
    assert_eq!(
        serde_json::from_value::<Vec<MediaRef>>(disk).unwrap()[0].id,
        item.id
    );
}
