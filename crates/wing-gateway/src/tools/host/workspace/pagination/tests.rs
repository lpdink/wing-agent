use super::*;

#[cfg(unix)]
#[tokio::test]
async fn pages_preserve_mixed_entry_kinds_and_abort_a_cancelled_scan() {
    use nix::{sys::stat::Mode, unistd::mkfifo};

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("first")).unwrap();
    fs::write(dir.path().join("file"), b"file").unwrap();
    std::os::unix::fs::symlink("file", dir.path().join("link")).unwrap();
    mkfifo(&dir.path().join("pipe"), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let cancel = CancellationToken::new();
    let response = list(dir.path(), 0, 10, &cancel).ok().unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["total"], 4);
    assert_eq!(
        data["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (
                entry["name"].as_str().unwrap(),
                entry["type"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            ("first", "dir"),
            ("file", "file"),
            ("link", "symlink"),
            ("pipe", "other")
        ]
    );
    cancel.cancel();
    let failed = list(dir.path(), 0, 10, &cancel).err().unwrap();
    assert_eq!(
        failed.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}
