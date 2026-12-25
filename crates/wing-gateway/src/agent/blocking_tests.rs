use std::fs;

use futures_util::{StreamExt, TryStreamExt};

use crate::{
    boundary::{
        Shutdown,
        config::Paths,
        services::{WakeEvents, WakeSignal},
        session::{SessionDependencies, SessionPort, SessionSubscription},
    },
    session::api::{CreateSession, SessionHttp, SessionUpdate},
};

use super::*;

struct NoWake;

#[async_trait]
impl WakeEvents for NoWake {
    async fn accept(&self, _: WakeSignal, _: &CancellationToken) -> Result<()> {
        Ok(())
    }
    async fn cancel_for_session(&self, _: &str, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
}

struct NoCache;

#[async_trait]
impl CacheLedger for NoCache {
    async fn record(&self, _: CacheObservation, _: &CancellationToken) -> Result<Option<Document>> {
        Ok(None)
    }
    async fn report(&self, _: &str, _: usize, _: &CancellationToken) -> Result<Document> {
        Ok(Document::new())
    }
    async fn clear(&self, _: &str, _: &CancellationToken) -> Result<()> {
        Ok(())
    }
}

fn ask(id: &str) -> Vec<Step> {
    call_script(vec![ContentBlock::ToolUse(ToolCall {
        id: id.into(),
        name: "AskUserQuestion".into(),
        arguments_error: None,
        arguments: object(
            json!({"questions": [{"id": "q", "header": "Answer", "question": "Ready?"}]}),
        ),
    })])
}

fn input(sid: &str, rid: &str, text: &str) -> InboundMessage {
    let mut input = message(rid);
    input.context.session_id = sid.into();
    input.content = text.into();
    input
}

async fn next(events: &mut ResultStream<Event>, name: &str) -> Event {
    loop {
        let event = events.next().await.unwrap().unwrap();
        if event.kind == name {
            return event;
        }
    }
}

#[test]
fn real_asks_and_history_settle_while_blocking_work_is_parked() {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.max_blocking_threads(1);
    run(&mut runtime, 1);
}

#[test]
#[ignore = "occupies all 512 real Tokio blocking workers; run explicitly"]
fn real_asks_and_history_settle_while_the_default_blocking_pool_is_full() {
    run(&mut tokio::runtime::Builder::new_multi_thread(), 512);
}

fn run(runtime: &mut tokio::runtime::Builder, workers: usize) {
    runtime
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(90), exercise(workers))
                .await
                .unwrap();
        });
}

async fn exercise(worker_count: usize) {
    let root = TempDir::new().unwrap();
    let stop = CancellationToken::new();
    let storage = crate::storage::open(
        Paths {
            core: root.path().join("core"),
            sessions: root.path().join("sessions"),
        },
        stop.clone(),
    )
    .await
    .unwrap();
    for (writer, reader) in [
        (&storage.db, &storage.usage_reads),
        (&storage.memory_db, &storage.memory_reads),
    ] {
        writer.execute(Box::new(|conn| {
            conn.execute_batch("CREATE TABLE pool_probe(value INTEGER); INSERT INTO pool_probe VALUES (42)")
                .map_err(crate::storage::database::sqlite_error)
        }), &stop).await.unwrap();
        reader
            .execute(
                Box::new(|conn| {
                    let value = conn
                        .query_row("SELECT value FROM pool_probe", [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .map_err(crate::storage::database::sqlite_error)?;
                    assert_eq!(value, 42);
                    Ok(())
                }),
                &stop,
            )
            .await
            .unwrap();
    }
    let canonical_workspace = root.path().join("peer-workspace");
    fs::create_dir(&canonical_workspace).unwrap();
    let canonical_workspace = canonical_workspace.canonicalize().unwrap();
    let workspace_alias = root.path().join("peer-workspace-link");
    std::os::unix::fs::symlink(&canonical_workspace, &workspace_alias).unwrap();
    let not_a_directory = root.path().join("workspace-file");
    fs::write(&not_a_directory, b"regular file").unwrap();
    let config = Arc::new(Config(object(json!({"steer":true,"retries":0}))));
    let cache = Arc::new(NoCache);
    let provider = Arc::new(FakeProvider {
        scripts: Mutex::new([ask("parked-ask"), ask("peer-ask"), text("peer completed")].into()),
        ..Default::default()
    });
    let tools = crate::tools::new(config.clone(), storage.spills.clone()).unwrap();
    let agents = new(AgentDependencies {
        config: config.clone(),
        provider: provider.clone(),
        tools: tools.clone(),
        cache: cache.clone(),
        spills: storage.spills.clone(),
    })
    .unwrap();
    let sessions = crate::session::new(SessionDependencies {
        file_store: storage.file.clone(),
        memory_store: storage.memory.clone(),
        config,
        agents,
        memory: None,
        cache,
        wake: Arc::new(NoWake),
    })
    .unwrap();
    let parked = "pool-parked";
    let peer = "pool-peer";
    for id in [parked, peer] {
        sessions
            .create(
                CreateSession {
                    template_name: Some("agent-pool".into()),
                    workspace: Some(root.path().display().to_string()),
                    backend: Some("file".into()),
                    session_id: Some(id.into()),
                    ..Default::default()
                },
                &stop,
            )
            .await
            .unwrap();
    }
    let subscribe = |sid: &str| {
        sessions.subscribe(
            SessionSubscription {
                session_id: sid.into(),
                client_id: format!("test-{sid}"),
                replay: false,
                kinds: None,
            },
            stop.child_token(),
        )
    };
    let mut parked_events = subscribe(parked).await.unwrap().events;
    let mut peer_events = subscribe(peer).await.unwrap().events;
    sessions
        .post(
            input(parked, "parked-turn", "Hold an independent Ask"),
            &stop,
        )
        .await
        .unwrap();
    assert_eq!(
        next(&mut parked_events, "ask").await.fields["tool_call_id"],
        "parked-ask"
    );

    // Each worker acknowledges entry and remains gated until its sender is dropped.
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let mut release = Vec::new();
    let mut workers = Vec::new();
    for index in 0..worker_count {
        let (permit, hold) = std::sync::mpsc::channel::<()>();
        let entered = entered.clone();
        workers.push(tokio::task::spawn_blocking(move || {
            entered.send(index).unwrap();
            let _ = hold.recv();
        }));
        release.push(permit);
    }
    let mut ids = HashSet::new();
    for _ in 0..worker_count {
        ids.insert(arrivals.recv().await.unwrap());
    }
    assert_eq!(ids, (0..worker_count).collect());
    let mut queued = tokio::task::spawn_blocking(|| ());
    assert!(futures_util::poll!(&mut queued).is_pending());
    eprintln!("All {worker_count} blocking workers entered and the next blocking task is pending");

    let business =
        async {
            assert_eq!(
                next(&mut peer_events, "ask").await.fields["tool_call_id"],
                "peer-ask"
            );
            let mut answer = input(peer, "peer-answer", "Answer: actual answer");
            answer.tool_call_id = Some("peer-ask".into());
            sessions.post(answer, &stop).await.unwrap();
            assert_eq!(
                next(&mut peer_events, "ask_settled").await.fields["state"],
                "answered"
            );
            assert_eq!(
                next(&mut peer_events, "tool_call_result").await.fields["tool_result"],
                "actual answer"
            );
            let result = next(&mut peer_events, "turn_result").await;
            assert_eq!(result.request_id, "peer-turn");
            assert_eq!(result.fields["result"], "peer completed");
            let done = next(&mut peer_events, "done").await;
            assert_eq!(done.request_id, "peer-turn");
            eprintln!("Peer Ask executed, answered and reached Owner done");

            sessions.interrupt(parked, &stop).await.unwrap();
            assert_eq!(
                next(&mut parked_events, "ask_settled").await.fields["state"],
                "interrupted"
            );
            assert_eq!(
                next(&mut parked_events, "interrupted")
                    .await
                    .session_id
                    .as_deref(),
                Some(parked)
            );

            for (sid, tool, content) in [
                (peer, "peer-ask", "actual answer"),
                (parked, "parked-ask", "Tool call interrupted by user."),
            ] {
                let stored = storage.file.resolve(sid, &stop).await.unwrap().unwrap();
                let log = storage.file.open_log(&stored, &stop).await.unwrap();
                let rows: Vec<Document> = log
                    .records(stop.clone())
                    .await
                    .unwrap()
                    .map_ok(crate::boundary::storage::HistoryRecord::into_document)
                    .try_collect()
                    .await
                    .unwrap();
                assert_chain(&rows);
                let pair = rows.iter().find(|row| row["role"] == "tool").unwrap();
                assert_eq!(pair["tool_call_id"], tool);
                assert_eq!(pair["content"], content);
                assert_eq!(
                    rows.last().unwrap()["type"],
                    if sid == peer { "done" } else { "interrupted" }
                );
            }
            let update_workspace = |path: &Path, cancel| {
                sessions.update(
                    input(peer, "workspace", "").context,
                    SessionUpdate {
                        workspace: Some(path.display().to_string()),
                        ..Default::default()
                    },
                    cancel,
                )
            };
            update_workspace(&workspace_alias, &stop).await.unwrap();
            for (path, detail) in [
                (not_a_directory, "workspace path is not a directory"),
                (
                    root.path().join("missing-workspace"),
                    "invalid workspace path",
                ),
            ] {
                let error = update_workspace(&path, &stop).await.unwrap_err();
                assert_eq!(error.kind, ErrorKind::InvalidInput);
                assert!(error.detail.contains(detail), "{}", error.detail);
            }
            let cancelled = stop.child_token();
            cancelled.cancel();
            assert_eq!(
                update_workspace(root.path(), &cancelled)
                    .await
                    .unwrap_err()
                    .kind,
                ErrorKind::Cancelled
            );
            let stored = storage.file.resolve(peer, &stop).await.unwrap().unwrap();
            let metadata = storage
                .file
                .metadata(&stored, &stop)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(metadata["workspace"], json!(canonical_workspace));
            assert_eq!(
                sessions.get(peer, &stop).await.unwrap()["workspace"],
                json!(canonical_workspace)
            );
            eprintln!(
                "Workspace alias persisted and actual filesystem errors and cancellation settled"
            );

            drop(peer_events);
            drop(parked_events);
            assert!(sessions.release(peer, &stop).await.unwrap().0);
            sessions.resume(peer, None, &stop).await.unwrap();
            let replay = sessions.get(peer, &stop).await.unwrap();
            assert_eq!(replay["workspace"], json!(canonical_workspace));
            assert!(replay["messages"].as_array().unwrap().iter().any(|row| {
                row.get("content").and_then(Value::as_str) == Some("actual answer")
            }));
            sessions.shutdown().await.unwrap();
            tools.shutdown().await.unwrap();
            eprintln!(
                "Both physical chains checked, peer cold reopen and Agent/Owner shutdown confirmed"
            );
            let (first, second) =
                tokio::join!(storage.shutdown.shutdown(), storage.shutdown.shutdown());
            first.unwrap();
            second.unwrap();
            assert!(!storage.database_ready());
            for database in [
                &storage.db,
                &storage.usage_reads,
                &storage.memory_db,
                &storage.memory_reads,
            ] {
                let error = database
                    .execute(
                        Box::new(|_| panic!("closed SQLite port executed work")),
                        &stop,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error.kind, ErrorKind::Unavailable);
            }
            eprintln!("All SQLite owners joined and Storage shutdown settled");
        };
    sessions
        .post(
            input(peer, "peer-turn", "Run a real independent tool"),
            &stop,
        )
        .await
        .unwrap();
    let mut business = std::pin::pin!(business);
    let before_release = tokio::time::timeout(Duration::from_secs(5), &mut business)
        .await
        .is_ok();
    eprintln!("Completed all peer and shutdown checks before release: {before_release}");
    if !before_release {
        eprintln!(
            "Provider requests before release: {}",
            provider.requests.lock().unwrap().len()
        );
    }
    assert!(!queued.is_finished());
    assert!(workers.iter().all(|worker| !worker.is_finished()));
    drop(release);
    for worker in workers {
        worker.await.unwrap();
    }
    queued.await.unwrap();
    if !before_release {
        business.await;
    }
    assert!(
        before_release,
        "independent SID completed only after the shared blocking workers were released"
    );
}
