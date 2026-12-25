#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::boundary::config::Paths;

#[tokio::test]
async fn session_large_batches_use_one_confirmed_append_in_both_backends() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let storage = Arc::new(crate::storage::open(paths, cancel.clone()).await.unwrap());
    for (backend, store, id) in [
        (SessionBackend::File, &storage.file, "large-file"),
        (SessionBackend::Memory, &storage.memory, "large-memory"),
    ] {
        let entry = store.claim(id, &cancel).await.unwrap();
        let history = StorageHistory::new(storage.clone(), backend, entry);
        history.capture(&cancel).await.unwrap();
        let mut start = 0;
        for count in [4096, 4097] {
            let records = (start..start + count)
                .map(|value| {
                    object(json!({"uuid":format!("row-{value}"),"role":"user","content":"data"}))
                        .into()
                })
                .collect();
            history.verify_physical(&cancel).await.unwrap();
            let (result, fenced) = history.append(records, &cancel, || {}).await;
            result.unwrap();
            assert!(!fenced);
            history.confirm_physical(true).await.unwrap();
            start += count;
        }
        let log = store.open_log(&history.entry, &cancel).await.unwrap();
        let records = log.records(cancel.child_token()).await.unwrap();
        let rows = records.collect::<Vec<_>>().await;
        assert_eq!(rows.len(), 8193);
        for (index, row) in rows.into_iter().enumerate() {
            assert_eq!(row.unwrap()["uuid"], format!("row-{index}"));
        }
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_physical_history_verification_rejects_inode_swap_and_truncation() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let sessions = paths.sessions.clone();
    let storage = Arc::new(crate::storage::open(paths, cancel.clone()).await.unwrap());
    for (id, replace) in [
        ("finishing-with-truncate", false),
        ("finishing-with-swap", true),
    ] {
        let entry = storage.file.claim(id, &cancel).await.unwrap();
        let history = StorageHistory::new(storage.clone(), SessionBackend::File, entry);
        history.capture(&cancel).await.unwrap();
        let first = object(json!({"uuid":"first","role":"user","content":"hello"}));
        history
            .append(vec![first.into()], &cancel, || {})
            .await
            .0
            .unwrap();
        history.confirm_physical(true).await.unwrap();
        history.verify_physical(&cancel).await.unwrap();
        let file = sessions.join(id).join("history.jsonl");
        #[cfg(unix)]
        {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
            history.verify_physical(&cancel).await.unwrap();
        }
        if replace {
            let old = file.with_extension("original");
            std::fs::rename(&file, &old).unwrap();
            std::fs::copy(old, &file).unwrap();
        } else {
            #[cfg(unix)]
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(0)
                .unwrap();
        }
        assert_eq!(
            history.verify_physical(&cancel).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[test]
fn tracked_agent_tail_only_reuses_consecutive_terminal_events_on_same_branch() {
    let history = History::default();
    let row = |role, kind, id, parent| {
        object(json!({"role":role,"type":kind,"uuid":id,"parent_uuid":parent}))
    };
    history.scan_record(row("user", "", "user", None::<&str>));
    history.scan_record(row("event", "turn_result", "result", Some("user")));
    history.scan_record(row("event", "error", "error", Some("result")));
    history.scan_record(row("event", "done", "done", Some("error")));
    let cancel = CancellationToken::new();
    let confirmed_tail = |rows, tip, current| {
        history
            .confirmed_tail(history.cut(), rows, tip, current, &cancel)
            .unwrap()
    };
    let TailUpdate::Events(events) = confirmed_tail(1, Some("user"), Some("done")) else {
        panic!("terminal tail should advance");
    };
    assert_eq!(
        events
            .iter()
            .map(|row| row["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["result", "error", "done"]
    );
    assert!(
        matches!(confirmed_tail(4,Some("done"),Some("done")),TailUpdate::Events(rows) if rows.is_empty())
    );
    assert!(matches!(
        confirmed_tail(4, Some("done"), Some("user")),
        TailUpdate::Reopen
    ));
    assert!(matches!(
        confirmed_tail(1, Some("missing"), Some("done")),
        TailUpdate::Reopen
    ));
    assert!(matches!(
        confirmed_tail(1, Some("user"), Some("error")),
        TailUpdate::Reopen
    ));
    history.scan_record(row("user", "", "next", Some("done")));
    assert!(matches!(
        confirmed_tail(1, Some("user"), Some("next")),
        TailUpdate::Reopen
    ));
}

#[tokio::test]
async fn owner_indexes_a_complete_history_beyond_the_old_topology_budget() {
    const COUNT: usize = 131_073;
    let rows = (0..COUNT).map(|i| {
        Ok(object(json!({
            "uuid": format!("row-{i}"), "role":"user", "content": format!("message-{i}"),
            "parent_uuid": i.checked_sub(1).map(|previous| format!("row-{previous}"))
        }))
        .into())
    });
    let cancel = CancellationToken::new();
    let (history, tip) = History::load(Box::pin(futures_util::stream::iter(rows)), &cancel)
        .await
        .unwrap();
    let chain = history
        .chain_at(tip.as_deref(), false, history.cut(), &cancel)
        .unwrap();
    assert_eq!(chain.len(), COUNT);
    for (index, row) in chain.iter().enumerate() {
        assert_eq!(row["content"], format!("message-{index}"));
    }
    let cut = history.cut();
    assert_eq!(cut.rows, COUNT);
    assert_eq!(
        history.visibility_at(cut, COUNT, &format!("row-{}", COUNT - 1)),
        Some(true)
    );
}

#[tokio::test]
async fn resident_histories_keep_full_payloads_past_the_previous_byte_budgets() {
    const ROWS: usize = 45;
    let body = std::sync::Arc::new("\0".repeat(1024 * 1024));
    let histories = futures_util::future::try_join_all((0..4).map(|session| {
        let body = body.clone();
        async move {
            let rows = (0..ROWS).map(move |i| {
                Ok(object(json!({
                    "uuid":format!("{session}-{i}"),"role":"user","content":body.as_str(),
                    "parent_uuid":i.checked_sub(1).map(|previous|format!("{session}-{previous}"))
                }))
                .into())
            });
            History::load(
                Box::pin(futures_util::stream::iter(rows)),
                &CancellationToken::new(),
            )
            .await
        }
    }))
    .await
    .unwrap();
    for (session, (history, tip)) in histories.into_iter().enumerate() {
        let messages = history
            .chain_at(
                tip.as_deref(),
                false,
                history.cut(),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(messages.len(), ROWS);
        for (index, row) in messages.iter().enumerate() {
            assert_eq!(row["uuid"], format!("{session}-{index}"));
            assert_eq!(row["content"].as_str(), Some(body.as_str()));
        }
    }
}

#[test]
fn captured_history_cut_preserves_old_visibility_and_excludes_later_rows() {
    let history = History::default();
    history.scan_record(object(
        json!({"uuid":"root","role":"user","content":"at capture"}),
    ));
    let cut = history.cut();
    history.scan_record(object(
        json!({"uuid":"late","role":"user","parent_uuid":"root","content":"after capture"}),
    ));
    history.reject_roots(&["root".into()]);
    assert!(history.get("root").is_none());
    assert!(history.get_at("late", cut).is_none());
    assert_eq!(
        history
            .chain_at(Some("root"), false, cut, &CancellationToken::new())
            .unwrap()[0]["content"],
        "at capture"
    );
    assert!(
        history
            .chain_at(
                Some("root"),
                false,
                history.cut(),
                &CancellationToken::new()
            )
            .unwrap()
            .is_empty()
    );
}
