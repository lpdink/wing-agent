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
fn file_capacity_overwrites_large_old_text_with_exact_lines_and_a_bounded_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let block = "€\r\n".repeat(16_384);
    let mut old = File::create(&file).unwrap();
    for _ in 0..256 {
        old.write_all(block.as_bytes()).unwrap();
    }
    drop(old);
    assert_eq!(fs::metadata(&file).unwrap().len(), 20 * 1024 * 1024);
    let args = Arguments(serde_json::from_value(json!({"content":"replacement"})).unwrap());
    let result = mutate_ok(mutate(
        &file,
        &file,
        Tool::Write,
        &args,
        "w",
        &CancellationToken::new(),
    ));
    let preview = result.facts[0]["old_text"].as_str().unwrap();
    let prefix = &block[..block.floor_char_boundary(WRITE_PREVIEW)];
    assert!(result.success && result.content.contains("4194304 → 1 lines, 11 bytes"));
    assert!(result.content.contains("first 64 KiB"));
    assert_eq!(preview, prefix.replace("\r\n", "\n"));
    assert_eq!(result.facts[0]["new_text"], "replacement");
    assert_eq!(fs::read(&file).unwrap(), b"replacement");
    eprintln!(
        "file_capacity: old=20971520 bytes; lines=4194304; diff={}; new=11 bytes",
        preview.len()
    );
}

#[test]
fn file_capacity_keeps_individual_diff_windows_and_coalesces_dense_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("text");
    let args = Arguments(
        serde_json::from_value(json!({"old_string":"old", "new_string":"new", "replace_all":true}))
            .unwrap(),
    );
    for (count, expected_facts) in [(5000, 5000), (20_000, 1)] {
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
        assert_eq!(result.facts.len(), expected_facts);
        assert_eq!(fs::read_to_string(&file).unwrap(), new);
        if expected_facts == 1 {
            assert_eq!(result.facts[0]["old_text"], old);
            assert_eq!(result.facts[0]["new_text"], new);
        } else {
            assert_eq!(result.facts.last().unwrap()["old_start_line"], 4997);
        }
        eprintln!("file_capacity: Edit replacements={count}; facts={expected_facts}");
    }
}

#[test]
fn file_capacity_reports_a_complete_empty_previous_revision() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("empty");
    File::create(&file).unwrap();
    let args = Arguments(serde_json::from_value(json!({"content":"replacement"})).unwrap());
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
