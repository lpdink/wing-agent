use super::*;

fn mutate_ok(result: ToolResult<Mutation>) -> Mutation {
    match result {
        Ok(value) => value,
        Err(super::super::Failure::Tool(detail)) => panic!("{detail}"),
        Err(super::super::Failure::Infrastructure(error)) => panic!("{error}"),
    }
}

#[test]
fn file_revision_conflicts_preserve_external_atomic_save_and_pending_create() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let cancel = CancellationToken::new();
    fs::write(&file, "original").unwrap();
    let meta = fs::metadata(&file).unwrap();
    let mut snapshot = Snapshot::open(&file, &file, &meta, Tool::Edit)
        .ok()
        .unwrap();
    assert_eq!(snapshot.edit_text(&file, &cancel).ok().unwrap(), "original");
    let staged = StagedWrite::prepare(&file, &file, Some(&snapshot), "pending", &cancel)
        .ok()
        .unwrap();
    let save = dir.path().join("editor-save");
    std::thread::spawn({
        let file = file.clone();
        move || {
            fs::write(&save, "external").unwrap();
            fs::rename(save, file).unwrap();
        }
    })
    .join()
    .unwrap();
    assert!(
        matches!(staged.commit(&file, &file, Some(&snapshot), &cancel),
        Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict)
    );
    assert_eq!(fs::read(&file).unwrap(), b"external");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    let new = dir.path().join("new");
    let staged = StagedWrite::prepare(&new, &new, None, "pending", &cancel)
        .ok()
        .unwrap();
    fs::write(&new, b"someone created it").unwrap();
    assert!(matches!(staged.commit(&new, &new, None, &cancel),
        Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict));
    assert_eq!(fs::read(&new).unwrap(), b"someone created it");
}

#[cfg(unix)]
#[test]
fn file_revision_compares_mode_and_same_length_in_place_changes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let cancel = CancellationToken::new();
    fs::write(&file, "original").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    for mode_only in [true, false] {
        let meta = fs::metadata(&file).unwrap();
        let snapshot = Snapshot::open(&file, &file, &meta, Tool::Write)
            .ok()
            .unwrap();
        let staged = StagedWrite::prepare(&file, &file, Some(&snapshot), "pending", &cancel)
            .ok()
            .unwrap();
        if mode_only {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        } else {
            fs::write(&file, "external").unwrap();
            snapshot
                .file
                .set_times(std::fs::FileTimes::new().set_modified(meta.modified().unwrap()))
                .unwrap();
        }
        assert!(
            matches!(staged.commit(&file, &file, Some(&snapshot), &cancel),
            Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict)
        );
    }
    assert_eq!(fs::read(&file).unwrap(), b"external");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn file_capacity_overwrites_large_old_text_with_exact_lines_and_full_diff() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let block = "€\r\n".repeat(16_384);
    let mut old = File::create(&file).unwrap();
    for _ in 0..256 {
        old.write_all(block.as_bytes()).unwrap();
    }
    drop(old);
    assert_eq!(fs::metadata(&file).unwrap().len(), 20 * 1024 * 1024);
    let args = Arguments(
        serde_json::from_value::<crate::boundary::Document>(json!({"content":"replacement"}))
            .unwrap()
            .into(),
    );
    let result = mutate_ok(mutate(
        &file,
        &file,
        Tool::Write,
        &args,
        "w",
        &CancellationToken::new(),
    ));
    let preview = result.facts[0]["old_text"].as_str().unwrap();
    assert!(result.success && result.content.contains("4194304 → 1 lines, 11 bytes"));
    assert_eq!(preview, "€\n".repeat(4_194_304));
    assert_eq!(result.facts[0]["new_text"], "replacement");
    assert_eq!(fs::read(&file).unwrap(), b"replacement");
    eprintln!(
        "file_capacity: old=20971520 bytes; lines=4194304; diff={}; new=11 bytes",
        preview.len()
    );
}

#[test]
fn file_capacity_keeps_each_diff_window_in_dense_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let args = Arguments(
        serde_json::from_value::<crate::boundary::Document>(
            json!({"old_string":"old", "new_string":"new", "replace_all":true}),
        )
        .unwrap()
        .into(),
    );
    for count in [5000, 20_000] {
        let old = "old\n".repeat(count);
        let new = "new\n".repeat(count);
        fs::write(&file, &old).unwrap();
        let result = mutate_ok(mutate(
            &file,
            &file,
            Tool::Edit,
            &args,
            "e",
            &CancellationToken::new(),
        ));
        assert!(result.success && result.content.contains(&format!("{count} replacements")));
        assert_eq!(result.facts.len(), count);
        assert_eq!(fs::read_to_string(&file).unwrap(), new);
        for (index, fact) in result.facts.iter().enumerate() {
            let start = index.saturating_sub(3);
            let end = (index + 4).min(count);
            assert_eq!(fact["old_start_line"], start + 1);
            assert_eq!(fact["new_start_line"], start + 1);
            assert_eq!(fact["old_text"], old[start * 4..end * 4 - 1]);
            assert_eq!(fact["new_text"], new[start * 4..end * 4 - 1]);
        }
        eprintln!("file_capacity: Edit replacements={count}; ordered facts={count}");
    }
}

#[test]
fn replacing_in_a_small_revision_can_expand_the_file_past_the_old_result_cap() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let original = "before\n.\n.\n.\n.\n.\n.\n.\n".repeat(4);
    let replacement = "a".repeat(10 << 20);
    fs::write(&file, &original).unwrap();
    let args = Arguments(
        serde_json::from_value::<crate::boundary::Document>(json!({
            "old_string":"before", "new_string":replacement, "replace_all":true,
        }))
        .unwrap()
        .into(),
    );
    let result = mutate_ok(mutate(
        &file,
        &file,
        Tool::Edit,
        &args,
        "edit",
        &CancellationToken::new(),
    ));
    assert!(result.success && result.content.contains("4 replacements"));
    assert_eq!(result.facts.len(), 4);
    for (index, fact) in result.facts.iter().enumerate() {
        assert_eq!(
            fact["old_start_line"],
            (index * 8 + 1).saturating_sub(3).max(1)
        );
        assert_eq!(fact["old_start_line"], fact["new_start_line"]);
        assert!(fact["new_text"].as_str().unwrap().contains(&replacement));
    }
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        original.replace("before", &replacement)
    );
}

#[test]
fn file_capacity_reports_a_complete_empty_previous_revision() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("empty");
    File::create(&file).unwrap();
    let args = Arguments(
        serde_json::from_value::<crate::boundary::Document>(json!({"content":"replacement"}))
            .unwrap()
            .into(),
    );
    let result = mutate_ok(mutate(
        &file,
        &file,
        Tool::Write,
        &args,
        "w",
        &CancellationToken::new(),
    ));
    assert!(result.success && result.content.contains("0 → 1 lines"));
    assert_eq!(result.facts[0]["old_text"], "");
    assert_eq!(result.facts[0]["new_text"], "replacement");
}

#[test]
fn revision_reads_reject_a_truncated_open_file_before_a_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("text");
    fs::write(&target, b"old revision").unwrap();
    let meta = fs::metadata(&target).unwrap();
    let mut edit = Snapshot::open(&target, &target, &meta, Tool::Edit)
        .ok()
        .unwrap();
    let mut write = Snapshot::open(&target, &target, &meta, Tool::Write)
        .ok()
        .unwrap();
    fs::write(&target, b"editor").unwrap();
    let cancel = CancellationToken::new();
    for outcome in [
        edit.edit_text(&target, &cancel).map(|_| ()),
        write.write_previous(&target, &cancel).map(|_| ()),
    ] {
        assert!(
            matches!(outcome, Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict)
        );
    }
    assert!(
        matches!(Snapshot::open(&target, &target, &meta, Tool::Write),
        Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict)
    );
    assert_eq!(fs::read(&target).unwrap(), b"editor");
}

#[test]
fn invalid_utf8_preserves_bytes_and_large_edit_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("text");
    let cancel = CancellationToken::new();
    let edit = Arguments(
        serde_json::from_value::<crate::boundary::Document>(
            json!({"old_string":"x","new_string":"z","replace_all":false}),
        )
        .unwrap()
        .into(),
    );
    let write = Arguments(
        serde_json::from_value::<crate::boundary::Document>(json!({"content":"valid"}))
            .unwrap()
            .into(),
    );
    let invalid = b"x\xe2\x82";
    fs::write(&target, invalid).unwrap();
    assert!(matches!(
        mutate(&target, &target, Tool::Edit, &edit, "e", &cancel),
        Err(super::super::Failure::Tool(_))
    ));
    assert_eq!(fs::read(&target).unwrap(), invalid);
    let written = mutate_ok(mutate(&target, &target, Tool::Write, &write, "w", &cancel));
    assert!(written.success);
    assert!(written.facts[0].get("old_text").is_none());
    assert_eq!(written.facts[0]["new_text"], "valid");
    assert_eq!(fs::read(&target).unwrap(), b"valid");
    let large = format!("x{}", "-".repeat(16 << 20));
    let new = format!("z{}", &large[1..]);
    fs::write(&target, &large).unwrap();
    let edited = mutate_ok(mutate(&target, &target, Tool::Edit, &edit, "e", &cancel));
    assert_eq!(fs::read_to_string(&target).unwrap(), new);
    assert_eq!(edited.facts[0]["old_text"], large);
    assert_eq!(edited.facts[0]["new_text"], new);
}

#[cfg(unix)]
#[test]
fn staged_symlink_write_cannot_follow_a_new_link_target_on_commit() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("first");
    let other = dir.path().join("second");
    let link = dir.path().join("link");
    fs::write(&old, b"first revision").unwrap();
    fs::write(&other, b"new target").unwrap();
    std::os::unix::fs::symlink(&old, &link).unwrap();
    let target = target_path(&link).unwrap();
    let snapshot = Snapshot::open(&link, &target, &fs::metadata(&old).unwrap(), Tool::Write)
        .ok()
        .unwrap();
    let cancel = CancellationToken::new();
    let staged = StagedWrite::prepare(&link, &target, Some(&snapshot), "pending", &cancel)
        .ok()
        .unwrap();
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&other, &link).unwrap();
    assert!(
        matches!(staged.commit(&link, &target, Some(&snapshot), &cancel),
        Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Conflict)
    );
    assert_eq!(fs::read(&old).unwrap(), b"first revision");
    assert_eq!(fs::read(&link).unwrap(), b"new target");
}

#[test]
fn abandoned_write_preserves_an_external_file_in_a_staged_directory() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("created");
    let target = parent.join("child/target");
    let cancel = CancellationToken::new();
    let staged = StagedWrite::prepare(&target, &target, None, "uncommitted", &cancel)
        .ok()
        .unwrap();
    fs::write(parent.join("external"), b"external revision").unwrap();
    cancel.cancel();
    assert!(matches!(staged.commit(&target, &target, None, &cancel),
        Err(super::super::Failure::Infrastructure(error)) if error.kind == ErrorKind::Cancelled));
    assert!(!target.exists());
    assert!(!parent.join("child").exists());
    assert_eq!(
        fs::read(parent.join("external")).unwrap(),
        b"external revision"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn unrelated_fork_cannot_inherit_a_private_fifo_writer() {
    use nix::{sys::stat::Mode, unistd::mkfifo};
    use std::{
        os::{
            fd::AsRawFd,
            unix::{
                fs::{MetadataExt, OpenOptionsExt},
                process::CommandExt,
            },
        },
        process::Command,
        sync::mpsc,
    };

    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("fifo");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    std::thread::scope(|scope| {
        let (ready, writer) = mpsc::channel();
        let (release, finish) = mpsc::channel::<()>();
        let fifo = &fifo;
        let thread = scope.spawn(move || {
            isolate_fifo_descriptors().unwrap();
            let mut file = OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(fifo)
                .unwrap();
            file.write_all(b"marker").unwrap();
            ready.send(file.as_raw_fd()).unwrap();
            let _ = finish.recv();
        });
        let descriptor = writer.recv().unwrap();
        let expected = reader.metadata().unwrap();
        let (device, inode) = (expected.dev(), expected.ino());
        let mut command = Command::new("/bin/true");
        unsafe {
            command.pre_exec(move || {
                let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                if libc::fstat(descriptor, stat.as_mut_ptr()) == 0 {
                    let stat = stat.assume_init();
                    let flags = libc::fcntl(descriptor, libc::F_GETFL);
                    if (stat.st_dev, stat.st_ino) == (device, inode)
                        && flags >= 0
                        && flags & libc::O_ACCMODE == libc::O_WRONLY
                    {
                        return Err(io::Error::from_raw_os_error(libc::EBUSY));
                    }
                }
                Ok(())
            });
        }
        let status = command.status();
        drop(release);
        thread.join().unwrap();
        assert!(status.unwrap().success());
    });
    let mut contents = Vec::new();
    reader.read_to_end(&mut contents).unwrap();
    assert_eq!(contents, b"marker");
}
