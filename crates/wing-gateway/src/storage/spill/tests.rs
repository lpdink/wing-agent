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

#[test]
fn blocked_expired_spill_stays_in_budget_while_fresh_files_are_evicted() {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("wing_truncated_expired.txt");
    let fresh = root.path().join("wing_truncated_fresh.txt");
    let now = SystemTime::now();
    for (path, size, modified) in [
        (&old, 200 << 20, now - RETENTION - Duration::from_secs(1)),
        (&fresh, 100 << 20, now),
    ] {
        let file = fs::File::create(path).unwrap();
        file.set_len(size).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }
    let token = CancellationToken::new();
    let failure = sweep_with(root.path(), now, MAX_RETAINED, &token, &token, |path| {
        if path == old {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            fs::remove_file(path)
        }
    })
    .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert_eq!(fs::metadata(&old).unwrap().len(), 200 << 20);
    assert!(!fresh.exists());
    fs::File::create(&fresh).unwrap().set_len(56 << 20).unwrap();
    let failure = sweep_with(root.path(), now, MAX_RETAINED, &token, &token, |path| {
        if path == old {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            fs::remove_file(path)
        }
    })
    .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert!(fresh.is_file());
    token.cancel();
    assert_eq!(
        sweep(root.path(), now, 0, &token, &token).unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert!(fresh.is_file());
}

#[test]
fn finished_spill_retries_a_destination_collision_without_touching_other_files() {
    let root = tempfile::tempdir().unwrap();
    let file = tempfile::Builder::new()
        .prefix("wing_truncated_")
        .suffix(".pending")
        .tempfile_in(root.path())
        .unwrap();
    let pending = file.path().to_owned();
    let occupied = pending.with_extension("txt");
    let neighbor = root.path().join("wing_truncated_other.pending");
    fs::write(&occupied, "older spill").unwrap();
    fs::write(&neighbor, "other writer").unwrap();
    let mut state = State {
        file: Some(file),
        length: 0,
        capped: false,
    };
    state.write("current result", CAP).unwrap();
    let result = state.finish().unwrap();
    assert_ne!(result.path, occupied);
    assert_eq!(fs::read_to_string(result.path).unwrap(), "current result");
    assert_eq!(fs::read_to_string(occupied).unwrap(), "older spill");
    assert_eq!(fs::read_to_string(neighbor).unwrap(), "other writer");
    assert!(!pending.exists());
}

#[tokio::test]
async fn unreceived_spill_is_removed_during_shutdown() {
    use crate::boundary::Shutdown;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wing_truncated_unreceived.txt");
    fs::write(&path, "complete").unwrap();
    let cancel = CancellationToken::new();
    let jobs = Arc::new(Jobs::new(cancel.clone()));
    let owner = jobs.clone();
    let sent = path.clone();
    let (reply, receipt) = oneshot::channel();
    jobs.register(&cancel, |actors| {
        actors.spawn(async move {
            deliver(
                &owner,
                reply,
                SpillReport {
                    path: sent,
                    capped: false,
                },
            )
            .await;
        })
    })
    .unwrap();
    let delivery = receipt.await.unwrap().unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "complete");
    jobs.shutdown().await.unwrap();
    assert!(!path.exists());
    assert_eq!(
        delivery.receive().err().unwrap().kind,
        ErrorKind::Unavailable
    );
}
