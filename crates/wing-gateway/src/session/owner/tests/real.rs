use std::{collections::VecDeque, os::unix::fs::PermissionsExt};

use crate::{
    agent,
    boundary::{
        agent::AgentDependencies,
        config::{AgentOverrides, Paths},
        model::{ContentBlock, ToolCall},
        provider::{
            ModelCall, ModelFrame, ModelProgress, ModelProvider, ModelRequest, ToolDelta, Usage,
        },
        storage::StoredSession,
    },
    storage, tools,
};

use super::*;

#[derive(Default)]
struct Provider(Mutex<VecDeque<Script>>);

enum Script {
    Fail,
    Text(&'static str),
    Ask,
    Hold,
}

struct Progress(Vec<ContentBlock>);
impl ModelProgress for Progress {
    fn snapshot(&self) -> StreamSnapshot {
        StreamSnapshot {
            attempt: Some(1),
            blocks: self.0.clone(),
            ..StreamSnapshot::default()
        }
    }
}

#[async_trait]
impl ModelProvider for Provider {
    async fn generate(&self, _: ModelRequest, cancel: CancellationToken) -> Result<ModelCall> {
        let script = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call");
        let (text, blocks, stop, hold) = match script {
            Script::Fail => {
                return Err(error(ErrorKind::Unavailable, "controlled Provider failure"));
            }
            Script::Text(text) => (text, vec![ContentBlock::Text(text.into())], "stop", false),
            Script::Hold => (
                "partial",
                vec![ContentBlock::Text("partial".into())],
                "stop",
                true,
            ),
            Script::Ask => (
                "tool prelude",
                vec![
                    ContentBlock::Text("tool prelude".into()),
                    ContentBlock::ToolUse(ToolCall {
                        id: "ask-real".into(),
                        name: "AskUserQuestion".into(),
                        arguments: object(
                            json!({"questions":[{"id":"q1","question":"Continue?"}]}),
                        ),
                        arguments_error: None,
                    }),
                ],
                "tool_calls",
                false,
            ),
        };
        let progress = Arc::new(Progress(blocks.clone()));
        let frames = Box::pin(async_stream::try_stream! {
            yield ModelFrame::AttemptStarted(1);
            yield ModelFrame::Text(text.into());
            if stop == "tool_calls" {
                yield ModelFrame::ToolDelta(ToolDelta {
                    id: "ask-real".into(), name: "AskUserQuestion".into(),
                    args_fragment: String::new(), is_final: true,
                });
            }
            if hold {
                cancel.cancelled().await;
                Err(error(ErrorKind::Cancelled, "model stream cancelled"))?;
            }
            yield ModelFrame::Completed { blocks, usage: Usage { prompt_tokens:20, completion_tokens:3, cached_tokens:4, stop_reason:Some(stop.into()), ..Default::default() },
                tool_attempted:stop == "tool_calls", cache_parts:vec![] };
        });
        Ok(ModelCall { frames, progress })
    }
}

struct FailCreation {
    agent: Arc<dyn AgentFactory>,
    dir: PathBuf,
    fail: AtomicBool,
}

#[async_trait]
impl AgentFactory for FailCreation {
    async fn open(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>> {
        let inner = self.agent.open(session, cancel).await?;
        if self.fail.swap(false, Ordering::Relaxed) {
            tokio::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o500))
                .await
                .map_err(io)?;
        }
        Ok(inner)
    }
    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        self.agent.aside(request, cancel).await
    }
}

struct Real {
    root: tempfile::TempDir,
    storage: storage::Storage,
    provider: Arc<Provider>,
    config: Arc<Config>,
    tools: Arc<tools::Tools>,
    agents: Arc<dyn AgentFactory>,
    cancel: CancellationToken,
}

impl Real {
    async fn open() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let storage = storage::open(
            Paths {
                core: root.path().join("core"),
                sessions: root.path().join("sessions"),
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        let config = Arc::new(Config(Document::new()));
        let provider = Arc::new(Provider::default());
        let tools = tools::new(config.clone(), storage.spills.clone()).unwrap();
        let agents = agent::new(AgentDependencies {
            config: config.clone(),
            provider: provider.clone(),
            tools: tools.clone(),
            cache: Arc::new(Cache),
            spills: storage.spills.clone(),
        })
        .unwrap();
        Self {
            root,
            storage,
            provider,
            config,
            tools,
            agents,
            cancel,
        }
    }

    fn owner(&self, agents: Arc<dyn AgentFactory>) -> Arc<Sessions> {
        self.bridged(agents, crate::session::SessionBridges::default())
    }

    fn bridged(
        &self,
        agents: Arc<dyn AgentFactory>,
        bridges: crate::session::SessionBridges,
    ) -> Arc<Sessions> {
        crate::session::new_with_bridges(
            SessionDependencies {
                file_store: self.storage.file.clone(),
                memory_store: self.storage.memory.clone(),
                config: self.config.clone(),
                agents,
                memory: None,
                cache: Arc::new(Cache),
                wake: Arc::new(Wake::default()),
            },
            bridges,
        )
        .unwrap()
    }

    async fn close(&self) {
        self.tools.shutdown().await.unwrap();
        self.storage.shutdown.shutdown().await.unwrap();
    }

    async fn sub(&self, sessions: &Sessions, id: &str) -> EventSubscription {
        sessions
            .subscribe(
                SessionSubscription {
                    session_id: id.into(),
                    client_id: "real".into(),
                    replay: true,
                    kinds: None,
                },
                self.cancel.child_token(),
            )
            .await
            .unwrap()
    }

    async fn rows(&self, id: &str) -> Vec<Document> {
        let stored: StoredSession = self
            .storage
            .file
            .resolve(id, &self.cancel)
            .await
            .unwrap()
            .unwrap();
        let log = self
            .storage
            .file
            .open_log(&stored, &self.cancel)
            .await
            .unwrap();
        let mut records = log.records(self.cancel.child_token()).await.unwrap();
        let mut rows = Vec::new();
        while let Some(record) = records.next().await {
            rows.push(record.unwrap());
        }
        rows
    }
}

fn create(sid: &str) -> CreateSession {
    CreateSession {
        session_id: Some(sid.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn native_terminal_chain_error_interrupt_and_cold_retry() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let id = "real-turns";
    owner.create(create(id), &f.cancel).await.unwrap();
    let mut watch = f.sub(&owner, id).await;
    f.provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Fail, Script::Hold, Script::Text("resumed")]);
    owner
        .post(input(id, "failed", "first"), &f.cancel)
        .await
        .unwrap();
    let result = take(&mut watch, "turn_result").await;
    let report = watch.events.next().await.unwrap().unwrap();
    let done = watch.events.next().await.unwrap().unwrap();
    assert_eq!(result.fields["subtype"], "error_during_execution");
    assert!(!result.fields.contains_key("error_event"));
    assert!(!result.fields.contains_key("created_at"));
    assert_eq!(report.kind, "error");
    assert_eq!(report.fields["status_code"], 500);
    assert_eq!(done.kind, "done");
    let rows = f.rows(id).await;
    let suffix = &rows[rows.len() - 3..];
    for (row, event) in suffix.iter().zip([result, report, done]) {
        assert_eq!(row["type"], event.kind);
        assert_eq!(row["uuid"], json!(event.uuid));
        assert_eq!(
            row["created_at"]
                .as_str()
                .unwrap()
                .parse::<chrono::NaiveDateTime>()
                .unwrap(),
            event.created_at
        );
    }
    assert_eq!(suffix[1]["parent_uuid"], suffix[0]["uuid"]);
    assert_eq!(suffix[2]["parent_uuid"], suffix[1]["uuid"]);
    owner
        .post(input(id, "interrupted", "second"), &f.cancel)
        .await
        .unwrap();
    assert_eq!(take(&mut watch, "text").await.fields["content"], "partial");
    owner.interrupt(id, &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut watch, "interrupted").await.request_id,
        "interrupted"
    );
    assert_eq!(
        owner
            .status(id, &f.cancel)
            .await
            .unwrap()
            .last_turn_subtype
            .as_deref(),
        Some("error_during_execution")
    );
    owner.shutdown().await.unwrap();
    let dir = f.root.path().join("sessions").join(id);
    assert!(!dir.join("owner_inbox.json").exists());
    assert!(!dir.join("owner_history_uncertain.json").exists());
    let resumed = f.owner(f.agents.clone());
    let mut watch = f.sub(&resumed, id).await;
    let sync = take(&mut watch, "sync_session").await;
    assert!(
        sync.fields["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["content"] == "partial")
    );
    resumed
        .post(input(id, "failed", "same ID after cold load"), &f.cancel)
        .await
        .unwrap();
    let result = take(&mut watch, "turn_result").await;
    assert_eq!(result.fields["result"], "resumed");
    assert_eq!(take(&mut watch, "done").await.request_id, "failed");
    resumed.shutdown().await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn native_ask_limit_and_permission_change_clear_committed_draft() {
    let f = Real::open().await;
    use crate::boundary::BackgroundService;
    let reads = storage::database::open(f.root.path().join("core"), f.cancel.child_token())
        .await
        .unwrap();
    let ops =
        crate::services::ops::Ops::new(f.config.clone(), f.storage.db.clone(), reads.main.clone())
            .unwrap();
    let audit_stop = f.cancel.child_token();
    let worker = tokio::spawn({
        let audit = ops.audit.clone();
        let stop = audit_stop.clone();
        async move { audit.run(stop).await }
    });
    ops.audit.wait_ready(&f.cancel).await.unwrap();
    let owner = f.bridged(
        f.agents.clone(),
        crate::session::SessionBridges {
            ops: Some(ops.clone()),
            ..Default::default()
        },
    );
    let id = "real-ask";
    let mut request = create(id);
    request.agent = Some(AgentOverrides {
        tools: Some(vec!["AskUserQuestion".into()]),
        max_turns: Some(1),
        ..Default::default()
    });
    owner.create(request, &f.cancel).await.unwrap();
    f.provider.0.lock().unwrap().push_back(Script::Ask);
    let mut watch = f.sub(&owner, id).await;
    owner
        .post(input(id, "ask-turn", "ask"), &f.cancel)
        .await
        .unwrap();
    let assistant = take(&mut watch, "assistant_turn").await;
    assert_eq!(assistant.request_id, "ask-turn");
    assert_eq!(
        assistant.fields["content_blocks"][0]["text"],
        "tool prelude"
    );
    let ask = take(&mut watch, "ask").await;
    assert_eq!(ask.fields["tool_call_id"], "ask-real");
    let mut midturn = f.sub(&owner, id).await;
    let sync = take(&mut midturn, "sync_session").await;
    assert_eq!(sync.fields["status"], "waiting");
    assert_eq!(sync.fields["uncommitted"]["content"], "tool prelude");
    assert_eq!(
        sync.fields["uncommitted"]["tool_calls"][0]["id"],
        "ask-real"
    );
    let err =
        crate::tools::SessionYolo::enable(owner.as_ref(), &context(id, "wrong-turn"), &f.cancel)
            .await
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    crate::tools::SessionYolo::enable(owner.as_ref(), &context(id, "ask-turn"), &f.cancel)
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "session_state_changed").await.fields["yolo"],
        true
    );
    let mut reply = input(id, "answer", "");
    reply.tool_call_id = Some("ask-real".into());
    owner.post(reply, &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut watch, "ask_settled").await.fields["state"],
        "answered"
    );
    let result = take(&mut watch, "turn_result").await;
    assert_eq!(result.fields["subtype"], "error_max_turns");
    assert_eq!(watch.events.next().await.unwrap().unwrap().kind, "done");
    let mut after = f.sub(&owner, id).await;
    let sync = take(&mut after, "sync_session").await;
    assert!(!sync.fields.contains_key("uncommitted"));
    assert_eq!(sync.fields["uncommitted_tools"], json!([]));
    assert_eq!(
        f.rows(id)
            .await
            .iter()
            .filter(|row| row["role"] == "tool")
            .count(),
        1
    );
    let mut stale = input(id, "stale", "answer");
    stale.tool_call_id = Some("ask-real".into());
    let err = owner.post(stale, &f.cancel).await.unwrap_err();
    assert!(
        err.source
            .as_ref()
            .unwrap()
            .downcast_ref::<crate::platform::ws::RequestErrorCode>()
            .is_some()
    );
    ops.audit.flush(&f.cancel).await.unwrap();
    f.storage.db.execute(Box::new(|db| {
        let count: i64 = db.query_row("SELECT count(*) FROM session_catalog WHERE session_id='real-ask'", [], |row|row.get(0)).unwrap();
        assert_eq!(count,1);
        let count: i64 = db.query_row("SELECT count(*) FROM audit_user_message WHERE session_id='real-ask' AND tool_call_id='ask-real'", [], |row|row.get(0)).unwrap();
        assert_eq!(count,1);
        Ok(())
    }),&f.cancel).await.unwrap();
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    reads.shutdown.shutdown().await.unwrap();
    owner.shutdown().await.unwrap();
    let cold = f.owner(f.agents.clone());
    let _watch = f.sub(&cold, id).await;
    assert!(
        !cold
            .core
            .live(id)
            .unwrap()
            .state
            .lock()
            .unwrap()
            .settings
            .yolo
    );
    cold.shutdown().await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn native_metadata_permission_fault_allows_reclaim() {
    let f = Real::open().await;
    let id = "real-create-fault";
    let dir = f.root.path().join("sessions").join(id);
    let owner = f.owner(Arc::new(FailCreation {
        agent: f.agents.clone(),
        dir: dir.clone(),
        fail: AtomicBool::new(true),
    }));
    let result = owner.create(create(id), &f.cancel).await;
    tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(!dir.join("metadata.json").exists());
    assert!(
        f.storage
            .file
            .resolve(id, &f.cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(owner.core.live(id).is_none());
    assert_eq!(
        owner
            .create(create(id), &f.cancel)
            .await
            .unwrap()
            .session_id,
        id
    );
    assert!(dir.join("metadata.json").exists());
    owner.shutdown().await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn native_ask_replay_and_stale_feedback_use_the_real_registry() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    use super::composed::wire::{ADMIN, Gateway, frame};

    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let gateway = Gateway::start(&owner).await;
    let id = "wire-native-ask";
    let (status, _) = gateway
        .post(
            "create",
            json!({"session_id":id,"agent":{"tools":["AskUserQuestion"]}}),
            "early",
        )
        .await;
    assert_eq!(status.as_u16(), 200);
    let mut early = gateway.connect("early", ADMIN).await.unwrap();
    frame(&mut early, "connected").await;
    gateway
        .bind(
            "early",
            id,
            false,
            json!([
                "tool_call_stream",
                "tool_call",
                "ask",
                "ask_settled",
                "done"
            ]),
        )
        .await;
    frame(&mut early, "session_init").await;
    frame(&mut early, "context_stats").await;
    f.provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Ask, Script::Text("after feedback")]);
    let send = gateway
        .post(
            "send",
            json!({"session_id":id,"content":"ask me","request_id":"turn"}),
            "early",
        )
        .await;
    assert!(send.0.is_success());
    let delta = frame(&mut early, "tool_call_stream").await;
    assert_eq!(delta["is_final"], true);
    assert_eq!(delta["args_fragment"], "");
    let call = frame(&mut early, "tool_call").await;
    assert_eq!(call["tool_args"]["questions"][0]["question"], "Continue?");
    let ask = frame(&mut early, "ask").await;
    assert_eq!(ask["tool_call_id"], "ask-real");

    let mut late = gateway.connect("late", ADMIN).await.unwrap();
    frame(&mut late, "connected").await;
    gateway.bind("late", id, true, json!([])).await;
    let cut = frame(&mut late, "sync_session").await;
    assert_eq!(
        cut["uncommitted"]["tool_calls"][0]["arguments"],
        call["tool_args"]
    );
    assert_eq!(cut["uncommitted_tools"], json!([]));
    assert_eq!(cut["status"], "waiting");
    frame(&mut late, "session_init").await;
    frame(&mut late, "context_stats").await;

    early.send(Message::Text(json!({"session_id":id,"request_id":"answer","tool_call_id":"ask-real","content":"yes"}).to_string().into())).await.unwrap();
    assert_eq!(frame(&mut early, "ask_settled").await["state"], "answered");
    frame(&mut early, "done").await;
    early.send(Message::Text(json!({"session_id":id,"request_id":"late-answer","tool_call_id":"ask-real","content":"again"}).to_string().into())).await.unwrap();
    let failure = frame(&mut early, "error").await;
    assert_eq!(failure["status_code"], 400);
    assert_eq!(failure["error_code"], "feedback_waiter_inactive");
    assert_eq!(failure["request_id"], "late-answer");
    assert_eq!(
        failure["message"],
        "no active feedback waiter for this tool_call_id"
    );
    gateway.bind("late", id, false, json!(["delivered"])).await;
    frame(&mut late, "session_init").await;
    frame(&mut late, "context_stats").await;
    let digest = "b".repeat(64);
    let missing = format!(
        "media reference not found in session '{id}': id='{digest}' (upload the media object before referencing it)"
    );
    for (request_id, media, expected) in [
        (
            "expired",
            json!([]),
            "no active feedback waiter for this tool_call_id",
        ),
        (
            "absent-media",
            json!([{"id":digest,"mime":"image/png","bytes":1,"height":1,"width":1}]),
            missing.as_str(),
        ),
    ] {
        let rejected = json!({"session_id":id,"request_id":request_id,"tool_call_id":"ask-real","content":"again","media":media});
        let (status, body) = gateway.post("send", rejected.clone(), "early").await;
        assert_eq!(status.as_u16(), 400);
        assert_eq!(body["detail"], expected);
        early
            .send(Message::Text(rejected.to_string().into()))
            .await
            .unwrap();
        let failure = frame(&mut early, "error").await;
        assert_eq!(failure["message"], expected);
        assert_eq!(failure["request_id"], request_id);
        assert_eq!(
            failure.get("error_code").and_then(Value::as_str),
            (request_id == "expired").then_some("feedback_waiter_inactive")
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(40), late.next())
            .await
            .is_err()
    );
    gateway.bind("late", id, true, json!([])).await;
    let committed = frame(&mut late, "sync_session").await;
    assert!(committed.get("uncommitted").is_none());
    assert_eq!(
        committed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["role"] == "tool")
            .count(),
        1
    );
    drop(early);
    drop(late);
    gateway.end().await;
    owner.shutdown().await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn in_flight_usage_is_flushed_to_native_storage_before_turn_completion() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let id = "usage-in-flight";
    owner.create(create(id), &f.cancel).await.unwrap();
    f.provider.0.lock().unwrap().push_back(Script::Hold);
    let mut watch = f.sub(&owner, id).await;
    owner
        .post(input(id, "hold", "active usage"), &f.cancel)
        .await
        .unwrap();
    take(&mut watch, "text").await;
    let entry = f
        .storage
        .file
        .resolve(id, &f.cancel)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(13), async {
        let mut retry = tokio::time::interval(Duration::from_millis(100));
        loop {
            retry.tick().await;
            let meta = f
                .storage
                .file
                .metadata(&entry, &f.cancel)
                .await
                .unwrap()
                .unwrap();
            if meta
                .get("usage")
                .is_some_and(|usage| usage["user_messages"] == 1)
            {
                assert!(!meta.contains_key("last_turn_end"));
                break;
            }
        }
    })
    .await
    .expect("in-flight usage was not written");
    assert_eq!(
        owner.status(id, &f.cancel).await.unwrap().status,
        SessionStatus::Working
    );
    owner.interrupt(id, &f.cancel).await.unwrap();
    take(&mut watch, "interrupted").await;
    owner.shutdown().await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn shutdown_discards_unstarted_native_inputs_and_persists_last_usage() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let id = "shutdown-usage";
    owner.create(create(id), &f.cancel).await.unwrap();
    f.provider.0.lock().unwrap().push_back(Script::Hold);
    let mut watch = f.sub(&owner, id).await;
    owner
        .post(input(id, "active", "in flight"), &f.cancel)
        .await
        .unwrap();
    take(&mut watch, "text").await;
    owner
        .post(input(id, "queued", "discard"), &f.cancel)
        .await
        .unwrap();
    let live = owner.core.live(id).unwrap();
    owner.shutdown().await.unwrap();
    {
        let state = live.state.lock().unwrap();
        assert!(state.queue.is_empty() && state.pending.is_empty());
    }
    assert!(
        !f.rows(id)
            .await
            .iter()
            .any(|record| record.get("origin_request_id") == Some(&json!("queued")))
    );
    let meta = f
        .storage
        .file
        .metadata(&live.stored.entry, &f.cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta["usage"]["user_messages"], 1);
    assert!(!meta.contains_key("last_turn_end"));
    assert!(
        live.log
            .write_aux("late-write", Document::new(), &f.cancel)
            .await
            .is_err()
    );
    assert!(f.provider.0.lock().unwrap().is_empty());
    f.close().await;
}

#[tokio::test]
async fn dream_event_sink_releases_each_file_session_generation() {
    let f = Real::open().await;
    let config = Arc::new(Config(object(json!({"memory":{"dream_idle_seconds": 1}}))));
    let (memory, dream) =
        crate::services::open_memory_with_dream(config.clone(), f.storage.memory_db.clone())
            .await
            .unwrap();
    let dream = crate::services::dream::DreamService::new(
        config.as_ref(),
        dream,
        f.provider.clone(),
        Arc::new(Cache),
    )
    .unwrap();
    let owner = f.owner(f.agents.clone());
    let sid = "released-dream-file";
    owner.create(create(sid), &f.cancel).await.unwrap();
    for _ in 0..2 {
        let live = owner.core.live(sid).unwrap();
        let bus = Arc::downgrade(&live.bus);
        let state = Arc::downgrade(&live.state);
        let control = Arc::new(agent::SessionControl::default());
        let events: Arc<dyn EventSink> = live.bus.clone();
        super::super::native::attach_dream(
            &dream,
            &control,
            sid.into(),
            true,
            live.files.clone(),
            Arc::downgrade(&events),
        );
        drop(events);
        assert!(control.dream.get().is_some());
        control.dream.get().unwrap().begin_rewind().unwrap().fence();
        live.control.lock().unwrap().native = Some(control.clone());
        let weak_control = Arc::downgrade(&control);
        drop(control);
        drop(live);
        assert!(owner.release(sid, &f.cancel).await.unwrap().0);
        assert!(
            bus.upgrade().is_none()
                && state.upgrade().is_none()
                && weak_control.upgrade().is_none()
        );
        owner.resume(sid, None, &f.cancel).await.unwrap();
    }
    owner.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    f.close().await;
}
