use super::*;

#[cfg(unix)]
#[test]
fn disk_pages_preserve_mixed_entry_kinds_and_abort_a_cancelled_scan() {
    use nix::{sys::stat::Mode, unistd::mkfifo};

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("first")).unwrap();
    fs::write(dir.path().join("file"), b"file").unwrap();
    std::os::unix::fs::symlink("file", dir.path().join("link")).unwrap();
    mkfifo(&dir.path().join("pipe"), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let cancel = CancellationToken::new();
    let (total, page) = disk_page(dir.path(), 0, IN_MEMORY_PREFIX + 1, &cancel)
        .ok()
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        page.iter()
            .map(|(name, stat)| (name.as_str(), stat.kind))
            .collect::<Vec<_>>(),
        [
            ("first", "dir"),
            ("file", "file"),
            ("link", "symlink"),
            ("pipe", "other")
        ]
    );
    cancel.cancel();
    let failed = disk_page(dir.path(), 0, IN_MEMORY_PREFIX + 1, &cancel)
        .err()
        .unwrap();
    assert_eq!(
        failed.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}
