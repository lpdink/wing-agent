use super::*;

#[test]
fn cap_keeps_utf8_boundary_and_retention_ignores_active_spill() {
    let root = tempfile::tempdir().unwrap();
    let mut active = State {
        file: Some(
            tempfile::Builder::new()
                .prefix("wing_truncated_")
                .suffix(".pending")
                .tempfile_in(root.path())
                .unwrap(),
        ),
        length: 0,
        capped: false,
    };
    active.write("aλ後", 4).unwrap();
    active.write("ignored", 4).unwrap();
    let oldest = root.path().join("wing_truncated_expired.txt");
    let recent = root.path().join("wing_truncated_recent.txt");
    let unrelated = root.path().join("unrelated.txt");
    let now = SystemTime::now();
    for (path, mtime) in [
        (&oldest, now - RETENTION - Duration::from_secs(1)),
        (&recent, now),
        (&unrelated, now),
    ] {
        fs::write(path, b"value").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
    }
    let cancel = CancellationToken::new();
    let result = sweep(root.path(), now, 0, &cancel, &cancel).unwrap();
    assert_eq!(
        (result.expired, result.evicted, result.kept_bytes),
        (1, 1, 0)
    );
    assert!(unrelated.exists());
    let report = active.finish().unwrap();
    assert!(report.capped);
    assert_eq!(fs::read_to_string(report.path).unwrap(), "aλ");
}
