use std::{collections::VecDeque, os::unix::fs::PermissionsExt};

use crate::{
    agent,
    boundary::{
        agent::AgentDependencies,
        config::{AgentOverrides, Paths},
        model::{ContentBlock, ModelContent, ToolCall},
        provider::{
            ModelCall, ModelFrame, ModelProgress, ModelProvider, ModelRequest, ToolDelta, Usage,
        },
        storage::StoredSession,
    },
    storage, tools,
};

use super::*;
use futures_util::TryStreamExt;

#[derive(Default)]
struct Provider(Mutex<VecDeque<Script>>);

enum Script {
    Fail,
    Text(&'static str),
    WaitText {
        text: &'static str,
        started: Arc<Notify>,
        resume: Arc<Notify>,
    },
    CheckText(&'static str, Vec<String>),
    WithoutTools(&'static str),
    WithBashRemovalReminder,
    HeldBash {
        command: &'static str,
        reached: Arc<Notify>,
        release: Arc<Notify>,
    },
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
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let script = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call");
        if let Script::WaitText {
            started, resume, ..
        } = &script
        {
            started.notify_one();
            tokio::select! {
                () = resume.notified() => {}
                () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "model stream cancelled")),
            }
        }
        let tool_gate = match &script {
            Script::HeldBash {
                reached, release, ..
            } => Some((reached.clone(), release.clone())),
            _ => None,
        };
        let (text, blocks, stop, hold) = match script {
            Script::Fail => {
                return Err(error(ErrorKind::Unavailable, "controlled Provider failure"));
            }
            Script::Text(text) | Script::WaitText { text, .. } => {
                (text, vec![ContentBlock::Text(text.into())], "stop", false)
            }
            Script::WithBashRemovalReminder => {
                assert!(request.snapshot.messages.iter().any(|message| {
                    matches!(&message.content, ModelContent::User { text, .. }
                        if text.contains("Removed: Bash (namespace: default)"))
                }));
                (
                    "settings reconciled",
                    vec![ContentBlock::Text("settings reconciled".into())],
                    "stop",
                    false,
                )
            }
            Script::WithoutTools(text) => {
                assert!(request.snapshot.tools.is_empty());
                (text, vec![ContentBlock::Text(text.into())], "stop", false)
            }
            Script::Hold => (
                "partial",
                vec![ContentBlock::Text("partial".into())],
                "stop",
                true,
            ),
            Script::CheckText(text, expected) => {
                let actual: Vec<_> = request
                    .snapshot
                    .messages
                    .iter()
                    .chain(request.tail.iter())
                    .filter_map(|message| match &message.content {
                        ModelContent::User { text, .. } => Some(text),
                        _ => None,
                    })
                    .collect();
                assert_eq!(actual, expected.iter().collect::<Vec<_>>());
                (text, vec![ContentBlock::Text(text.into())], "stop", false)
            }
            Script::HeldBash { command, .. } => (
                "about to use Bash",
                vec![ContentBlock::ToolUse(ToolCall {
                    id: "bash-revoke".into(),
                    name: "Bash".into(),
                    arguments: object(json!({"command":command})),
                    arguments_error: None,
                })],
                "tool_calls",
                false,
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
            if let Some((reached, release)) = tool_gate {
                reached.notify_one();
                let cancelled = tokio::select! {
                    () = release.notified() => false,
                    () = cancel.cancelled() => true,
                };
                if cancelled { Err(error(ErrorKind::Cancelled,"model stream cancelled"))?; }
            }
            for block in &blocks {
                if let ContentBlock::ToolUse(call) = block {
                    yield ModelFrame::ToolDelta(ToolDelta {
                        id: call.id.clone(), name: call.name.clone(),
                        args_fragment: String::new(), is_final: true,
                    });
                }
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
            rows.push(record.unwrap().into_document());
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
    let interrupted = take(&mut watch, "interrupted").await;
    assert_ne!(interrupted.request_id, "interrupted");
    let rows = f.rows(id).await;
    let persisted = rows.last().unwrap();
    assert_eq!(persisted["type"], "interrupted");
    assert_eq!(persisted["request_id"], interrupted.request_id);
    assert_eq!(persisted["uuid"], json!(interrupted.uuid));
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
    let ops = crate::services::ops::Ops::new(
        f.config.clone(),
        f.storage.db.clone(),
        reads.usage_reads.clone(),
        f.storage.audit_writer.clone(),
        f.storage.audit_witness.clone(),
    )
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
    let active = owner.core.live(id).unwrap();
    let current = context(id, "ask-turn");
    assert!(owner.turn_permission(&current).is_err());
    let capability = crate::session::owner::native::with_owner(&active, async {
        assert!(!owner.turn_yolo(&current).unwrap());
        owner.turn_permission(&current).unwrap()
    })
    .await;
    assert_eq!(
        capability
            .enable(&context("foreign", "ask-turn"), &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    capability.enable(&current, &f.cancel).await.unwrap();
    crate::session::owner::native::with_owner(&active, async {
        assert!(owner.turn_yolo(&current).unwrap());
    })
    .await;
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
    assert_eq!(
        capability
            .enable(&current, &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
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
        let ordinary: i64 = db.query_row("SELECT count(*) FROM audit_user_message WHERE session_id='real-ask' AND tool_call_id IS NULL", [], |row|row.get(0)).unwrap();
        assert_eq!(ordinary,1);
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
    let (memory, dream) = crate::services::open_memory_with_dream(
        config.clone(),
        f.storage.memory_db.clone(),
        f.storage.memory_reads.clone(),
    )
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

#[tokio::test]
async fn request_ids_share_http_and_ws_admission_across_prepare_and_agent_replacement() {
    use super::composed::wire::{ADMIN, Gateway, frame};
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let f = Fixture::new();
    let owner = f.sessions();
    let id = "request-ledger";
    f.create(&owner, id).await;
    f.create(&owner, "peer-ledger").await;
    let gateway = Gateway::start(&owner).await;
    let mut observer = gateway.connect("observer", ADMIN).await.unwrap();
    frame(&mut observer, "connected").await;
    gateway
        .bind(
            "observer",
            id,
            false,
            json!(["delivered", "user_message_queued", "done"]),
        )
        .await;
    frame(&mut observer, "session_init").await;
    frame(&mut observer, "context_stats").await;
    let mut peer = gateway.connect("sender", ADMIN).await.unwrap();
    frame(&mut peer, "connected").await;
    let send = |request: &str| json!({"session_id":id,"request_id":request,"content":request});
    let first = "p".repeat(64);
    *f.store.faults.slow_append.lock().unwrap() = Some("user".into());
    assert!(
        gateway
            .post("send", send(&first), "sender")
            .await
            .0
            .is_success()
    );
    tokio::time::timeout(Duration::from_secs(3), f.store.faults.entered.notified())
        .await
        .unwrap();
    assert_eq!(frame(&mut observer, "delivered").await["request_id"], first);
    assert_eq!(
        frame(&mut observer, "user_message_queued").await["origin_request_id"],
        first
    );
    peer.send(Message::text(send("queued").to_string()))
        .await
        .unwrap();
    assert_eq!(
        frame(&mut observer, "delivered").await["request_id"],
        "queued"
    );
    assert_eq!(
        frame(&mut observer, "user_message_queued").await["origin_request_id"],
        "queued"
    );
    let assert_duplicate_http = |request: &str| {
        let call = gateway.post("send", send(request), "sender");
        async move {
            let (status, body) = call.await;
            assert_eq!(status.as_u16(), 400);
            assert_eq!(body["detail"], "request_id already used in this session");
        }
    };
    for request in [&first[..], "queued"] {
        assert_duplicate_http(request).await;
        peer.send(Message::text(send(request).to_string()))
            .await
            .unwrap();
        let rejected = frame(&mut peer, "error").await;
        assert_eq!(rejected["request_id"], request);
        assert_eq!(
            rejected["message"],
            "request_id already used in this session"
        );
    }
    f.store.faults.release.notify_one();
    assert_eq!(frame(&mut observer, "done").await["request_id"], first);
    assert_eq!(frame(&mut observer, "done").await["request_id"], "queued");
    assert!(
        gateway
            .post(
                "update",
                json!({"session_id":id,"agent":"default","model_id":"probe/s2-storage"}),
                "sender"
            )
            .await
            .0
            .is_success()
    );
    for request in [first.as_str(), "queued"] {
        assert_duplicate_http(request).await;
        peer.send(Message::text(send(request).to_string()))
            .await
            .unwrap();
        assert_eq!(frame(&mut peer, "error").await["request_id"], request);
    }
    gateway
        .bind("observer", "peer-ledger", false, json!(["done"]))
        .await;
    frame(&mut observer, "session_init").await;
    frame(&mut observer, "context_stats").await;
    peer.send(Message::text(
        json!({"session_id":"peer-ledger","request_id":first,"content":"peer"}).to_string(),
    ))
    .await
    .unwrap();
    assert_eq!(
        frame(&mut observer, "done").await["session_id"],
        "peer-ledger"
    );
    drop(peer);
    drop(observer);
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn native_request_ids_share_http_and_ws_admission_during_fsync(
    owner: &Arc<Sessions>,
    provider: &Provider,
    sessions: &Path,
    cancel: &CancellationToken,
) {
    use super::composed::wire::{ADMIN, Gateway, frame};
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let id = "request-ledger";
    owner.create(create(id), cancel).await.unwrap();
    owner.create(create("peer-ledger"), cancel).await.unwrap();
    let mut seed_events = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "native-seed".into(),
                replay: false,
                kinds: None,
            },
            cancel.child_token(),
        )
        .await
        .unwrap();
    provider.0.lock().unwrap().push_back(Script::Text("seeded"));
    owner.post(input(id, "seed", "seed"), cancel).await.unwrap();
    take(&mut seed_events, "done").await;
    drop(seed_events);
    let first = "p".repeat(64);
    let complete_first = Arc::new(Notify::new());
    provider.0.lock().unwrap().extend([
        Script::WaitText {
            text: "first",
            started: Arc::new(Notify::new()),
            resume: complete_first.clone(),
        },
        Script::CheckText(
            "second",
            vec!["seed".into(), first.clone(), "queued".into()],
        ),
        Script::Text("other session"),
    ]);
    let gateway = Gateway::start(owner).await;
    let mut observer = gateway.connect("observer", ADMIN).await.unwrap();
    frame(&mut observer, "connected").await;
    gateway
        .bind(
            "observer",
            id,
            false,
            json!([
                "delivered",
                "user_message_queued",
                "turn_result",
                "done",
                "error"
            ]),
        )
        .await;
    frame(&mut observer, "session_init").await;
    frame(&mut observer, "context_stats").await;
    let mut peer = gateway.connect("sender", ADMIN).await.unwrap();
    frame(&mut peer, "connected").await;
    let send = |request: &str| json!({"session_id":id,"request_id":request,"content":request});
    for id in [
        "",
        "non/ascii",
        "带空格",
        "with space",
        &"too_long_".repeat(8),
    ] {
        assert_eq!(
            gateway.post("send", send(id), "sender").await.0.as_u16(),
            400
        );
        peer.send(Message::text(send(id).to_string()))
            .await
            .unwrap();
        let error = frame(&mut peer, "error").await;
        assert_ne!(error["request_id"], id);
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("request_id must be")
        );
    }
    let live = owner.core.live(id).unwrap();
    let writer = live.log.writer.lock().await;
    let history = sessions.join(id).join("history.jsonl");
    std::fs::hard_link(&history, "append-hold-target").unwrap();
    std::fs::write("append-sync-hold", []).unwrap();
    assert!(
        gateway
            .post("send", send(&first), "sender")
            .await
            .0
            .is_success()
    );
    assert_eq!(frame(&mut observer, "delivered").await["request_id"], first);
    assert_eq!(
        frame(&mut observer, "user_message_queued").await["origin_request_id"],
        first
    );
    let assert_duplicate_http = |request: &str| {
        let call = gateway.post("send", send(request), "sender");
        async move {
            let (status, body) = call.await;
            assert_eq!(status.as_u16(), 400);
            assert_eq!(body["detail"], "request_id already used in this session");
        }
    };
    let assert_duplicate_ws = async |peer: &mut super::composed::wire::Peer, request: &str| {
        peer.send(Message::text(send(request).to_string()))
            .await
            .unwrap();
        let rejected = frame(peer, "error").await;
        assert_eq!(rejected["request_id"], request);
        assert_eq!(
            rejected["message"],
            "request_id already used in this session"
        );
    };
    assert_duplicate_http(&first).await;
    assert_duplicate_ws(&mut peer, &first).await;
    assert_eq!(live.state.lock().unwrap().preparing, [first.as_str()]);
    peer.send(Message::text(send("queued").to_string()))
        .await
        .unwrap();
    assert_eq!(
        frame(&mut observer, "delivered").await["request_id"],
        "queued"
    );
    assert_eq!(
        frame(&mut observer, "user_message_queued").await["origin_request_id"],
        "queued"
    );
    assert_duplicate_http("queued").await;
    assert_duplicate_ws(&mut peer, "queued").await;
    {
        let state = live.state.lock().unwrap();
        assert_eq!(state.preparing, [first.as_str()]);
        assert_eq!(state.queue[0].context.request_id, "queued");
    }
    drop(writer);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !Path::new("append-sync-entered").is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("tracked history append did not reach fsync");
    let probe = cancel.child_token();
    let mut fork = Box::pin(owner.core.fork(id, "current", &probe));
    assert!(futures_util::poll!(&mut fork).is_pending());
    probe.cancel();
    assert_eq!(fork.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(live.state.lock().unwrap().preparing, [first.as_str()]);
    assert_duplicate_http(&first).await;
    assert_duplicate_ws(&mut peer, "queued").await;
    std::fs::remove_file("append-sync-hold").unwrap();
    complete_first.notify_one();
    assert_eq!(frame(&mut observer, "turn_result").await["result"], "first");
    assert_eq!(frame(&mut observer, "done").await["request_id"], first);
    assert_eq!(
        frame(&mut observer, "turn_result").await["result"],
        "second"
    );
    assert_eq!(frame(&mut observer, "done").await["request_id"], "queued");
    let rows: Vec<Value> = std::fs::read_to_string(history)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        rows.iter()
            .filter(|row| row["role"] == "user")
            .map(|row| row["content"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["seed", first.as_str(), "queued"]
    );
    assert!(
        gateway
            .post(
                "update",
                json!({"session_id":id,"agent":"default","model_id":"probe/s2-storage"}),
                "sender"
            )
            .await
            .0
            .is_success()
    );
    for request in [first.as_str(), "queued"] {
        assert_duplicate_http(request).await;
        assert_duplicate_ws(&mut peer, request).await;
    }
    gateway
        .bind(
            "observer",
            "peer-ledger",
            false,
            json!(["done", "turn_result"]),
        )
        .await;
    frame(&mut observer, "session_init").await;
    frame(&mut observer, "context_stats").await;
    peer.send(Message::text(
        json!({"session_id":"peer-ledger","request_id":first,"content":"peer"}).to_string(),
    ))
    .await
    .unwrap();
    assert_eq!(
        frame(&mut observer, "turn_result").await["result"],
        "other session"
    );
    assert_eq!(
        frame(&mut observer, "done").await["session_id"],
        "peer-ledger"
    );
    drop(peer);
    drop(observer);
    gateway.end().await;
    std::fs::remove_file("append-hold-target").unwrap();
    std::fs::remove_file("append-sync-entered").unwrap();
}

type InterruptBlock = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[derive(Default)]
struct DreamObserver {
    calls: Arc<Mutex<Vec<&'static str>>>,
    idle: Arc<Notify>,
    interrupt_block: Arc<Mutex<Option<InterruptBlock>>>,
    interrupt_entered: Arc<Notify>,
    snapshot: Mutex<Option<crate::session::DreamSnapshotSource>>,
    drain: Arc<Mutex<Option<Arc<Notify>>>>,
    draining: Arc<Notify>,
    release_block: Arc<Mutex<Option<InterruptBlock>>>,
}

impl crate::session::DreamBridge for DreamObserver {
    fn attach(
        &self,
        _sid: String,
        _events: Arc<dyn EventSink>,
        snapshot: crate::session::DreamSnapshotSource,
    ) -> Option<Arc<dyn crate::session::SessionDream>> {
        self.calls.lock().unwrap().push("attach");
        *self.snapshot.lock().unwrap() = Some(snapshot);
        Some(Arc::new(DreamWatch {
            calls: self.calls.clone(),
            idle: self.idle.clone(),
            interrupt_block: self.interrupt_block.clone(),
            interrupt_entered: self.interrupt_entered.clone(),
            drain: self.drain.clone(),
            draining: self.draining.clone(),
            release_block: self.release_block.clone(),
            closed: AtomicBool::new(false),
        }))
    }
}

struct DreamWatch {
    calls: Arc<Mutex<Vec<&'static str>>>,
    idle: Arc<Notify>,
    interrupt_block: Arc<Mutex<Option<InterruptBlock>>>,
    interrupt_entered: Arc<Notify>,
    drain: Arc<Mutex<Option<Arc<Notify>>>>,
    draining: Arc<Notify>,
    release_block: Arc<Mutex<Option<InterruptBlock>>>,
    closed: AtomicBool,
}

struct ObservedDreamTransition<'a> {
    owner: &'a DreamWatch,
    rollback: &'static str,
    completion: &'static str,
    wait: Option<Arc<Notify>>,
    finished: bool,
}

#[async_trait]
impl crate::session::DreamGuard for ObservedDreamTransition<'_> {
    async fn drain_writes(&self) {
        self.owner.calls.lock().unwrap().push("rewind-drain");
        if let Some(wait) = &self.wait {
            self.owner.draining.notify_one();
            wait.notified().await;
        }
    }

    fn commit(mut self: Box<Self>) {
        self.owner.calls.lock().unwrap().push(self.completion);
        self.finished = true;
    }

    fn fence(mut self: Box<Self>) {
        self.owner.closed.store(true, Ordering::Release);
        self.owner.calls.lock().unwrap().push("fenced");
        self.finished = true;
    }
}

impl Drop for ObservedDreamTransition<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.owner.calls.lock().unwrap().push(self.rollback);
        }
    }
}

struct DreamInterrupt {
    calls: Arc<Mutex<Vec<&'static str>>>,
    block: Option<InterruptBlock>,
}

impl Drop for DreamInterrupt {
    fn drop(&mut self) {
        if let Some((entered, released)) = self.block.take() {
            entered.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.calls.lock().unwrap().push("interrupt-settled");
    }
}

#[async_trait]
impl crate::session::SessionDream for DreamWatch {
    fn leave_idle(&self) {
        self.calls.lock().unwrap().push("admitted");
    }
    fn start_turn(&self) {
        self.calls.lock().unwrap().push("started");
    }
    fn main_call_committed(&self, _: &CancellationToken) {
        self.calls.lock().unwrap().push("committed");
    }
    fn enter_idle(&self) {
        self.calls.lock().unwrap().push("idle");
        self.idle.notify_one();
    }
    fn interrupting(&self) -> Box<dyn Send + '_> {
        self.calls.lock().unwrap().push("interrupting");
        self.interrupt_entered.notify_one();
        Box::new(DreamInterrupt {
            calls: self.calls.clone(),
            block: self.interrupt_block.lock().unwrap().take(),
        })
    }
    fn pause_idle_for_compaction(&self) {
        self.calls.lock().unwrap().push("compact-pause");
    }
    fn resume_idle_after_compaction(&self) {
        self.calls.lock().unwrap().push("compact-resume");
    }
    fn reset(&self) {
        unreachable!()
    }
    fn try_release(&self) -> Result<Box<dyn crate::session::DreamGuard + '_>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(error(ErrorKind::Conflict, "Dream attachment is closed"));
        }
        if let Some((entered, resume)) = self.release_block.lock().unwrap().take() {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.calls.lock().unwrap().push("release-reserve");
        Ok(Box::new(ObservedDreamTransition {
            owner: self,
            rollback: "release-rollback",
            completion: "release-commit",
            wait: None,
            finished: false,
        }))
    }
    fn begin_rewind(&self) -> Result<Box<dyn crate::session::DreamGuard + '_>> {
        self.calls.lock().unwrap().push("rewind-reserve");
        Ok(Box::new(ObservedDreamTransition {
            owner: self,
            rollback: "rewind-rollback",
            completion: "rewind-commit",
            wait: self.drain.lock().unwrap().take(),
            finished: false,
        }))
    }
    fn has_active(&self) -> bool {
        false
    }
    async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.calls.lock().unwrap().push("closed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_dream_uses_real_confirmed_tool_prefix_and_interrupt_lifetime() {
    let f = Real::open().await;
    let file = Fixture::new();
    let owner = new(SessionDependencies {
        file_store: file.store.clone(),
        memory_store: f.storage.memory.clone(),
        config: f.config.clone(),
        agents: f.agents.clone(),
        memory: None,
        cache: Arc::new(Cache),
        wake: Arc::new(Wake::default()),
    })
    .unwrap();
    let hook = Arc::new(DreamObserver::default());
    let precheck = context("unloaded", "turn");
    assert_eq!(
        owner
            .dream_main_call_committed(&precheck, "absent", true, true)
            .unwrap_err()
            .kind,
        ErrorKind::HistoryChanged
    );
    let (started, entered) = oneshot::channel();
    let (release, waiting) = oneshot::channel();
    let request = tokio::spawn({
        let owner = owner.clone();
        let cancel = f.cancel.clone();
        async move {
            owner
                .job(&cancel, |_, _| async move {
                    started.send(()).unwrap();
                    waiting.await.unwrap();
                    Ok(())
                })
                .await
        }
    });
    entered.await.unwrap();
    assert_eq!(
        owner.install_dream(hook.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    release.send(()).unwrap();
    request.await.unwrap().unwrap();
    owner.install_dream(hook.clone()).unwrap();
    assert!(owner.install_dream(hook.clone()).is_err());
    let id = "dream-prefix";
    let mut request = create(id);
    request.agent = Some(AgentOverrides {
        tools: Some(vec!["AskUserQuestion".into()]),
        ..Default::default()
    });
    owner.create(request, &f.cancel).await.unwrap();
    assert!(
        matches!(hook.snapshot.lock().unwrap().as_ref().unwrap()(),Err(err) if err.kind==ErrorKind::Unavailable)
    );
    let mut memory = create("dream-memory");
    memory.backend = Some("memory".into());
    owner.create(memory, &f.cancel).await.unwrap();
    assert_eq!(
        owner.install_dream(hook.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    f.provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Ask, Script::Hold]);
    let mut watch = f.sub(&owner, id).await;
    owner
        .post(input(id, "turn", "ask"), &f.cancel)
        .await
        .unwrap();
    take(&mut watch, "ask").await;
    let mut answer = input(id, "answer", "continue");
    answer.tool_call_id = Some("ask-real".into());
    owner.post(answer, &f.cancel).await.unwrap();
    take(&mut watch, "tool_result_turn").await;
    assert_eq!(take(&mut watch, "text").await.fields["content"], "partial");
    let entry = file.store.resolve(id, &f.cancel).await.unwrap().unwrap();
    let log = file.store.open_log(&entry, &f.cancel).await.unwrap();
    let rows = log
        .records(f.cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let assistant = rows.iter().find(|row| row["role"] == "assistant").unwrap()["uuid"]
        .as_str()
        .unwrap();
    let tool = rows.iter().find(|row| row["role"] == "tool").unwrap()["uuid"]
        .as_str()
        .unwrap();
    let ctx = context(id, "turn");
    assert_eq!(
        owner
            .dream_main_call_committed(&ctx, assistant, true, true)
            .unwrap_err()
            .kind,
        ErrorKind::HistoryChanged
    );
    let live = owner.core.live(id).unwrap();
    crate::session::owner::native::with_owner(&live, async {
        assert!(
            owner
                .dream_main_call_committed(&context(id, "not-running"), assistant, true, true)
                .is_err()
        );
        assert!(
            owner
                .dream_main_call_committed(&ctx, "wrong", true, true)
                .is_err()
        );
        owner
            .dream_main_call_committed(&ctx, assistant, true, true)
            .unwrap();
        owner
            .dream_main_call_committed(&ctx, assistant, true, true)
            .unwrap();
    })
    .await;
    let captured = hook.snapshot.lock().unwrap().as_ref().unwrap()().unwrap();
    assert_eq!(captured.message_uuid.as_deref(), Some(tool));
    assert_eq!(captured.request.model.model_name, "probe/s2-storage");
    assert_eq!(
        captured.request.prefix.tools[0].effective_llm_name(),
        "AskUserQuestion"
    );
    assert!(captured.stream && captured.cache_probe);
    let (blocking, entered) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    *hook.interrupt_block.lock().unwrap() = Some((blocking, released));
    let interrupt = tokio::spawn({
        let owner = owner.clone();
        let cancel = f.cancel.clone();
        async move { owner.interrupt(id, &cancel).await }
    });
    bounded(entered).await.unwrap();
    take(&mut watch, "interrupted").await;
    f.provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::Text("idle success"));
    owner
        .post(input(id, "complete", "ordinary"), &f.cancel)
        .await
        .unwrap();
    {
        let state = live.state.lock().unwrap();
        assert!(state.active.is_none());
        assert!(!state.queue.is_empty());
        assert_eq!(state.idle_interrupts, 1);
    }
    release.send(()).unwrap();
    bounded(interrupt).await.unwrap().unwrap();
    take(&mut watch, "done").await;
    bounded(hook.idle.notified()).await;
    let old_snapshot = hook.snapshot.lock().unwrap().as_ref().unwrap().clone();
    let mut settings = live.state.lock().unwrap().settings.clone();
    settings.reasoning_effort = Some("high".into());
    let workspace = f.root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    settings.workspace = Some(workspace);
    let mut meta = (*live.state.lock().unwrap().meta).clone();
    meta.insert("reasoning_effort".into(), json!("high"));
    meta.insert("workspace".into(), json!(settings.workspace));
    *file.store.faults.slow_save.lock().unwrap() = Some(id.into());
    *file.store.faults.fail_save.lock().unwrap() = Some(id.into());
    let mut update = tokio::spawn({
        let owner = owner.clone();
        let live = live.clone();
        let cancel = f.cancel.clone();
        async move {
            let gate = live.gate.serial.clone().lock_owned().await;
            let before = live.state.lock().unwrap().meta.clone();
            let change = super::super::operations::SettingsChange {
                context: context(live.id(), "dream-update"),
                before,
                meta,
                settings,
                replacing: false,
                restriction_only: false,
                yolo_changed: false,
                changed_fields: None,
            };
            owner
                .core
                .apply_settings(&live, gate, change, &cancel)
                .await
        }
    });
    bounded(async {
        tokio::select! {
            () = file.store.faults.entered.notified() => {},
            early = &mut update => panic!("metadata did not reach the commit boundary: {early:?}"),
        }
    })
    .await;
    assert_eq!(
        live.control
            .lock()
            .unwrap()
            .port
            .request_snapshot()
            .unwrap()
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    let during = old_snapshot().unwrap();
    assert_eq!(
        during.request.reasoning_effort,
        captured.request.reasoning_effort
    );
    assert_eq!(during.workspace, captured.workspace);
    assert!(Arc::ptr_eq(
        &during.request.prefix.messages,
        &captured.request.prefix.messages
    ));
    file.store.faults.release.notify_one();
    assert_eq!(
        bounded(update).await.unwrap().unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(old_snapshot().unwrap().workspace, captured.workspace);
    assert!(old_snapshot().unwrap().stream);

    let mut replace = create(id);
    replace.agent = Some(AgentOverrides {
        tools: Some(vec!["TodoWrite".into()]),
        ..Default::default()
    });
    owner.create(replace, &f.cancel).await.unwrap();
    assert!(matches!(old_snapshot(),Err(err) if err.kind==ErrorKind::HistoryChanged));
    assert!(
        matches!(hook.snapshot.lock().unwrap().as_ref().unwrap()(),Err(err) if err.kind==ErrorKind::Unavailable)
    );
    owner.shutdown().await.unwrap();
    assert_eq!(
        *hook.calls.lock().unwrap(),
        [
            "attach",
            "admitted",
            "started",
            "committed",
            "interrupting",
            "admitted",
            "interrupt-settled",
            "started",
            "idle",
            "closed",
            "attach",
            "closed",
        ]
    );
    f.close().await;
}

#[test]
fn integrated_owner_uses_tracked_storage_and_native_feedback() {
    run_integrated_owner_test(false);
}

#[test]
fn integrated_owner_revokes_tools_while_provider_is_held() {
    run_integrated_owner_test(true);
}

fn run_integrated_owner_test(revocation: bool) {
    const CHILD: &str = "WING_TEST_INTEGRATED_OWNER";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(integrated_owner_case(revocation));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("wing/core")).unwrap();
    let mut config = r#"
providers:
- name: probe
  protocol: openai
  base_url: http://127.0.0.1:1/v1
  api_key: offline-test
  max_retries: 0
  models:
  - name: s2-storage
    id: probe/s2-storage
agents:
- name: default
  model: probe/s2-storage
  tools: [AskUserQuestion, TodoWrite]
"#
    .to_owned();
    if revocation {
        config.push_str("memory:\n  dream_idle_seconds: 3600\n");
    }
    std::fs::write(root.join("wing/core/config.yaml"), config).unwrap();
    #[cfg(target_os = "linux")]
    let fault_library = {
        let source = root.join("append_fault.c");
        let library = root.join("append_fault.so");
        std::fs::write(&source, include_str!("real/append_fault.c")).unwrap();
        assert!(
            std::process::Command::new("cc")
                .args(["-shared", "-fPIC", "-o"])
                .arg(&library)
                .arg(&source)
                .arg("-ldl")
                .status()
                .unwrap()
                .success()
        );
        library
    };
    let test = if revocation {
        "session::owner::tests::real::integrated_owner_revokes_tools_while_provider_is_held"
    } else {
        "session::owner::tests::real::integrated_owner_uses_tracked_storage_and_native_feedback"
    };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", test, "--nocapture"])
        .current_dir(root)
        .env(CHILD, "1")
        .env("HOME", root.join("home"))
        .env("WING_HOME", root.join("wing"))
        .env("WING_SESSIONS_PATH", root.join("sessions"))
        .env_remove("WING_SESSION_ID")
        .env_remove("WING_MODEL_NAME")
        .env_remove("WING_WORKSPACE");
    #[cfg(target_os = "linux")]
    child.env("LD_PRELOAD", fault_library);
    assert!(child.status().unwrap().success());
}

async fn integrated_owner_case(revocation: bool) {
    use crate::boundary::BackgroundService;
    let boot = crate::config::boot().await.unwrap();
    assert!(
        matches!(boot.mode, crate::config::BootMode::Normal),
        "{:?}",
        boot.mode
    );
    let token = CancellationToken::new();
    let storage = Arc::new(
        storage::open(boot.paths.clone(), token.clone())
            .await
            .unwrap(),
    );
    let provider = Arc::new(Provider::default());
    let ops = crate::services::ops::Ops::new(
        boot.source.clone(),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let audit = tokio::spawn({
        let audit = ops.audit.clone();
        let token = token.clone();
        async move { audit.run(token).await }
    });
    ops.audit.wait_ready(&token).await.unwrap();
    let tools = tools::new(boot.source.clone(), storage.spills.clone()).unwrap();
    let agent = AgentDependencies {
        config: boot.source,
        provider: provider.clone(),
        tools: tools.clone(),
        cache: Arc::new(Cache),
        spills: storage.spills.clone(),
    };
    let wake = Arc::new(Wake::default());
    let (services, memory) = crate::session::owner::tests::integrated_services(
        &storage,
        &agent,
        wake.clone(),
        ops.clone(),
        tools.clone(),
    )
    .await;
    let source = crate::config::RuntimeConfigSource::published_for_test(&boot.service);
    let owner = crate::session::new_integrated(storage.clone(), source, agent, services).unwrap();
    if revocation {
        native_active_tool_restriction(&owner, &provider, &boot.paths.sessions, &token).await;
        native_revoke_running_bash(&owner, &provider, &token).await;
    } else {
        integrated_tracked_owner_case(
            owner.clone(),
            provider,
            storage.clone(),
            ops.clone(),
            &boot.paths,
            wake,
            token,
        )
        .await;
    }
    owner.shutdown().await.unwrap();
    ops.audit.shutdown().await.unwrap();
    audit.await.unwrap().unwrap();
    tools.shutdown().await.unwrap();
    memory.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

async fn integrated_tracked_owner_case(
    owner: Arc<Sessions>,
    provider: Arc<Provider>,
    storage: Arc<storage::Storage>,
    ops: Arc<crate::services::ops::Ops>,
    paths: &Paths,
    wake: Arc<Wake>,
    token: CancellationToken,
) {
    let dream = Arc::new(DreamObserver::default());
    owner.install_dream(dream.clone()).unwrap();
    let id = "tracked-owner";
    owner.create(create(id), &token).await.unwrap();
    assert_eq!(owner.live_counts(), ([1, 0, 0], 0));
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "native".into(),
                replay: true,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Ask, Script::Text("settled"), Script::Text("cold")]);
    let mut from_peer = input(id, "turn", "please ask");
    from_peer.origin_session_id = Some("peer-origin".into());
    owner.post(from_peer, &token).await.unwrap();
    take(&mut watch, "ask").await;
    assert_eq!(owner.live_counts(), ([0, 0, 1], 1));
    let mut reply = input(id, "answer", "yes");
    reply.tool_call_id = Some("ask-real".into());
    owner.post(reply, &token).await.unwrap();
    let delivered = take(&mut watch, "delivered").await;
    assert_eq!(delivered.request_id, "answer");
    assert_eq!(
        take(&mut watch, "ask_settled").await.fields["state"],
        "answered"
    );
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "settled"
    );
    take(&mut watch, "done").await;
    let counters = scrape_owner_metrics(ops.clone()).await;
    assert!(
        counters
            .lines()
            .any(|line| line == r#"wing_asks_settled_total{state="answered"} 1"#)
    );
    assert!(
        counters
            .lines()
            .any(|line| line == r#"wing_event_bus_events_total{type="ask_settled"} 1"#)
    );

    assert_eq!(
        owner
            .post(input(id, "turn", "duplicate"), &token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    drop(watch);
    let entry = storage.file.resolve(id, &token).await.unwrap().unwrap();
    let log = storage.file.open_log(&entry, &token).await.unwrap();
    let mut meta = storage
        .file
        .metadata(&entry, &token)
        .await
        .unwrap()
        .unwrap();
    assert!(owner.release(id, &token).await.unwrap().0);
    meta.insert("tools".into(), json!(["NoSuchTool"]));
    storage
        .file
        .save_metadata(&entry, meta, &token)
        .await
        .unwrap();
    let resumed = owner
        .resume(
            id,
            Some(AgentOverrides {
                system_prompt: Some("ignored at resume".into()),
                effort: Some("low".into()),
                ..Default::default()
            }),
            &token,
        )
        .await
        .unwrap();
    assert_eq!(resumed.session_id, id);
    let resumed_meta = storage
        .file
        .metadata(&entry, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed_meta["reasoning_effort"], "low");
    assert_ne!(
        resumed_meta.get("system_prompt"),
        Some(&json!("ignored at resume"))
    );
    let mut cold = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "cold".into(),
                replay: true,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    take(&mut cold, "sync_session").await;
    assert_eq!(
        take(&mut cold, "session_init").await.fields["tools"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    owner
        .post(input(id, "turn", "same id after cold open"), &token)
        .await
        .unwrap();
    assert_eq!(
        take(&mut cold, "turn_result").await.fields["result"],
        "cold"
    );
    take(&mut cold, "done").await;
    drop(cold);
    for (stored, names) in [
        (
            json!(["AskUserQuestion", "default.AskUserQuestion"]),
            vec!["AskUserQuestion", "TodoWrite"],
        ),
        (json!(["NoSuchTool", "TodoWrite"]), vec!["TodoWrite"]),
        (json!([]), vec![]),
    ] {
        assert!(owner.release(id, &token).await.unwrap().0);
        let mut recorded = storage
            .file
            .metadata(&entry, &token)
            .await
            .unwrap()
            .unwrap();
        recorded.insert("tools".into(), stored.clone());
        storage
            .file
            .save_metadata(&entry, recorded, &token)
            .await
            .unwrap();
        let mut reload = owner
            .subscribe(
                SessionSubscription {
                    session_id: id.into(),
                    client_id: "tools".into(),
                    replay: true,
                    kinds: None,
                },
                token.child_token(),
            )
            .await
            .unwrap();
        let event = take(&mut reload, "session_init").await;
        assert_eq!(event.fields["tools"], json!(names));
        assert_eq!(
            storage
                .file
                .metadata(&entry, &token)
                .await
                .unwrap()
                .unwrap()["tools"],
            stored
        );
    }
    let (child, draft) = owner.fork(id, "current", &token).await.unwrap();
    assert_eq!(draft.as_deref(), Some(""));
    let child_entry = storage.file.resolve(&child, &token).await.unwrap().unwrap();
    let child_meta = storage
        .file
        .metadata(&child_entry, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_meta["forked_from"], id);
    assert_eq!(owner.live_counts(), ([2, 0, 0], 0));
    owner
        .create(
            CreateSession {
                backend: Some("memory".into()),
                session_id: Some("tracked-memory".into()),
                ..Default::default()
            },
            &token,
        )
        .await
        .unwrap();
    assert!(
        storage
            .memory
            .resolve("tracked-memory", &token)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        log.read_aux("owner_history_uncertain", &token)
            .await
            .unwrap()
            .is_none()
    );
    #[cfg(target_os = "linux")]
    history_walk_preserves_confirmed_cut_after_fsync_eio(
        &owner,
        &provider,
        &paths.sessions,
        &token,
    )
    .await;
    #[cfg(target_os = "linux")]
    integrated_append_faults(&owner, &provider, &paths.sessions, id, &token).await;
    #[cfg(target_os = "linux")]
    integrated_uncertain_rewind_retires_dream(&owner, &dream, id, &token).await;
    ops.audit.flush(&token).await.unwrap();
    storage.db.execute(Box::new(|db| {
        let count: i64=db.query_row("SELECT count(*) FROM audit_user_message WHERE session_id='tracked-owner' AND origin_session_id='peer-origin' AND sender_kind='agent' AND tool_call_id IS NULL",[],|row|row.get(0)).unwrap();
        assert_eq!(count,1);
        let count: i64=db.query_row("SELECT count(*) FROM audit_user_message WHERE session_id='tracked-owner' AND tool_call_id='ask-real'",[],|row|row.get(0)).unwrap();
        assert_eq!(count,1);
        Ok(())
    }),&token).await.unwrap();
    #[cfg(target_os = "linux")]
    native_request_ids_share_http_and_ws_admission_during_fsync(
        &owner,
        &provider,
        &paths.sessions,
        &token,
    )
    .await;
    #[cfg(target_os = "linux")]
    native_release_waits_for_terminal_append(&owner, &provider, &paths.sessions, &token).await;
    native_compaction_visibility(&owner, &storage, &provider, &token).await;
    #[cfg(target_os = "linux")]
    native_steer_requeues_a_definitely_rolled_back_batch(
        &owner,
        &provider,
        &paths.sessions,
        &token,
    )
    .await;
    #[cfg(target_os = "linux")]
    native_done_sync_failure_never_enters_wake(&owner, &provider, &paths.sessions, &wake, &token)
        .await;
    native_closed_wake_queue_reports_only_durable_loss(&owner, &provider, &token).await;
}

async fn native_active_tool_restriction(
    owner: &Arc<Sessions>,
    provider: &Provider,
    sessions: &Path,
    token: &CancellationToken,
) {
    let workspace = tempfile::tempdir().unwrap();
    let id = "tracked-tool-revocation";
    let mut input_session = create(id);
    input_session.workspace = Some(workspace.path().display().to_string());
    input_session.agent = Some(AgentOverrides {
        tools: Some(vec!["Bash".into()]),
        yolo: Some(true),
        ..Default::default()
    });
    owner.create(input_session, token).await.unwrap();
    let live = owner.core.live(id).unwrap();
    assert!(live.native_dream().is_some());
    {
        let _gate = live.gate.lock(token).await.unwrap();
        let cancelled = token.child_token();
        cancelled.cancel();
        let context = context(id, "idle");
        assert_eq!(
            live.commit_active_restriction(&context, Some(Vec::new()), Some(false), &cancelled)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
        assert_eq!(
            live.commit_active_restriction(&context, Some(Vec::new()), Some(false), token)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict
        );
    }
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "revoke".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    provider.0.lock().unwrap().extend([
        Script::HeldBash {
            command: "printf executed > revoke-effect",
            reached: reached.clone(),
            release: release.clone(),
        },
        Script::Text("after revoked proposal"),
    ]);
    owner
        .post(input(id, "held-bash", "propose the tool"), token)
        .await
        .unwrap();
    bounded(reached.notified()).await;
    {
        let gate = live.gate.lock(token).await.unwrap();
        let control = live.control.lock().unwrap().native.clone().unwrap();
        let _occupied = control
            .queue_configuration(
                context(id, "resource-queued"),
                crate::agent::ConfigurationUpdate::Resources,
                token.child_token(),
            )
            .unwrap();
        let escalation = live
            .commit_active_restriction(
                &context(id, "escalation"),
                Some(vec!["Bash".into(), "Write".into()]),
                Some(true),
                token,
            )
            .await
            .unwrap_err();
        assert_eq!(escalation.kind, ErrorKind::InvalidInput);
        let metadata = sessions.join(id).join("metadata.json");
        let backup = metadata.with_extension("prior");
        let prior = std::fs::read(&metadata).unwrap();
        std::fs::rename(&metadata, &backup).unwrap();
        std::fs::create_dir(&metadata).unwrap();
        let rejected = live
            .commit_active_restriction(
                &context(id, "unwritten"),
                Some(Vec::new()),
                Some(false),
                token,
            )
            .await
            .unwrap_err();
        assert_eq!(rejected.kind, ErrorKind::Conflict);
        assert!(rejected.detail.contains("not a regular file"));
        std::fs::remove_dir(&metadata).unwrap();
        std::fs::rename(&backup, &metadata).unwrap();
        assert_eq!(std::fs::read(&metadata).unwrap(), prior);
        {
            let state = live.state.lock().unwrap();
            assert!(state.tool_restriction.is_none());
            assert_eq!(state.settings.tool_refs, ["Bash"]);
            assert!(state.settings.yolo);
        }
        let old_turn = context(id, "held-bash");
        let stale_permission = super::super::native::with_owner(&live, async {
            owner.turn_permission(&old_turn).unwrap()
        })
        .await;
        drop(gate);
        tokio::time::timeout(
            Duration::from_secs(3),
            owner.update(
                context(id, "revoke"),
                crate::session::api::SessionUpdate {
                    tools: Some(Vec::new()),
                    yolo: Some(false),
                    ..Default::default()
                },
                token,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let snapshot = owner.get(id, token).await.unwrap();
        assert_eq!(snapshot["agent"]["tools"], json!([]));
        assert_eq!(owner.info(id, token).await.unwrap()["yolo"], false);
        assert_eq!(
            stale_permission
                .enable(&old_turn, token)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
        assert_eq!(
            live.state.lock().unwrap().active.as_ref().unwrap().request,
            "held-bash"
        );
        let meta = live
            .stored
            .store
            .metadata(&live.stored.entry, token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta["tools"], json!([]));
        assert_eq!(meta["yolo"], false);
        assert!(!workspace.path().join("revoke-effect").exists());
    }
    release.notify_one();
    let result = take(&mut watch, "tool_call_result").await;
    assert_eq!(result.fields["tool_success"], false);
    assert!(
        result.fields["tool_result"]
            .as_str()
            .unwrap()
            .contains("revoked")
    );
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "after revoked proposal"
    );
    take(&mut watch, "done").await;
    assert!(!workspace.path().join("revoke-effect").exists());
    let interrupted = Arc::new(Notify::new());
    provider.0.lock().unwrap().push_back(Script::WaitText {
        text: "cancelled held successor",
        started: interrupted.clone(),
        resume: Arc::new(Notify::new()),
    });
    owner
        .post(
            input(id, "cancel-successor", "check native Dream interruption"),
            token,
        )
        .await
        .unwrap();
    bounded(interrupted.notified()).await;
    owner.interrupt(id, token).await.unwrap();
    assert_ne!(
        take(&mut watch, "interrupted").await.request_id,
        "cancel-successor"
    );
    provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::WithBashRemovalReminder);
    owner
        .post(input(id, "reconciled", "use only effective tools"), token)
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "settings reconciled"
    );
    take(&mut watch, "done").await;
    assert!(
        live.control
            .lock()
            .unwrap()
            .native
            .as_ref()
            .unwrap()
            .installed_configuration()
            .unwrap()
            .executable_tools
            .is_empty()
    );
    drop(watch);
    assert!(owner.release(id, token).await.unwrap().0);
    owner.resume(id, None, token).await.unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "cold-revoke".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::WithoutTools("cold policy"));
    owner
        .post(input(id, "cold-policy", "use persisted settings"), token)
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "cold policy"
    );
    take(&mut watch, "done").await;
    drop(watch);
    assert!(owner.release(id, token).await.unwrap().0);
}

async fn native_revoke_running_bash(
    owner: &Arc<Sessions>,
    provider: &Provider,
    token: &CancellationToken,
) {
    let workspace = tempfile::tempdir().unwrap();
    let id = "tracked-running-tool-revocation";
    let mut create = create(id);
    create.workspace = Some(workspace.path().display().to_string());
    create.agent = Some(AgentOverrides {
        tools: Some(vec!["Bash".into()]),
        yolo: Some(true),
        ..Default::default()
    });
    owner.create(create, token).await.unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "running-revoke".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    let release = Arc::new(Notify::new());
    release.notify_one();
    provider.0.lock().unwrap().extend([
        Script::HeldBash {
            command: concat!(
                "printf ready > bash-ready; ",
                "while [ ! -f bash-release ]; do sleep 0.02; done; ",
                "printf executed > bash-effect"
            ),
            reached: Arc::new(Notify::new()),
            release,
        },
        Script::Text("after running Bash was revoked"),
    ]);
    owner
        .post(
            input(id, "running-bash", "start Bash before revocation"),
            token,
        )
        .await
        .unwrap();
    let witness = workspace.path().join("bash-ready");
    bounded(async {
        while std::fs::read_to_string(&witness).as_deref().ok() != Some("ready") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    bounded(owner.update(
        context(id, "revoke-running"),
        crate::session::api::SessionUpdate {
            tools: Some(Vec::new()),
            yolo: Some(false),
            ..Default::default()
        },
        token,
    ))
    .await
    .unwrap();
    let result = take(&mut watch, "tool_call_result").await;
    assert_eq!(result.fields["tool_success"], false);
    assert!(
        result.fields["tool_result"]
            .as_str()
            .unwrap()
            .contains("revoked")
    );
    std::fs::write(workspace.path().join("bash-release"), []).unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "after running Bash was revoked"
    );
    take(&mut watch, "done").await;
    drop(watch);
    assert!(owner.release(id, token).await.unwrap().0);
    assert!(!workspace.path().join("bash-effect").exists());
}

#[cfg(target_os = "linux")]
async fn native_done_sync_failure_never_enters_wake(
    owner: &Arc<Sessions>,
    provider: &Provider,
    sessions: &Path,
    wake: &Wake,
    token: &CancellationToken,
) {
    let id = "tracked-done-failure";
    owner.create(create(id), token).await.unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "done-fault".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider.0.lock().unwrap().extend([
        Script::Text("confirmed result without done"),
        Script::Text("fully confirmed result"),
    ]);
    owner
        .post(input(id, "warm", "prime disk"), token)
        .await
        .unwrap();
    take(&mut watch, "done").await;
    let history = sessions.join(id).join("history.jsonl");
    if Path::new("append-target").exists() {
        std::fs::remove_file("append-target").unwrap();
    }
    std::fs::hard_link(&history, "append-target").unwrap();
    std::fs::write("append-done-error", []).unwrap();
    provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::Text("confirmed successor"));
    let mut second = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "second-done-fault".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    owner
        .post(input(id, "partial", "done sync will fail"), token)
        .await
        .unwrap();
    for subscriber in [&mut watch, &mut second] {
        let result = take(subscriber, "turn_result").await;
        assert!(result.uuid.is_none());
        assert_eq!(result.fields["subtype"], "error_during_execution");
        assert_eq!(result.fields["is_error"], true);
        assert_eq!(
            result.fields["result"],
            take(subscriber, "error").await.fields["message"]
        );
        assert!(take(subscriber, "done").await.uuid.is_none());
    }
    let status = owner.status(id, token).await.unwrap();
    assert_eq!(
        status.last_turn_subtype.as_deref(),
        Some("error_during_execution")
    );
    let hot = owner.get(id, token).await.unwrap();
    assert_eq!(
        hot["messages"].as_array().unwrap().last().unwrap()["content"],
        "fully confirmed result"
    );
    assert!(Path::new("append-done-hit").is_file());
    let rows = std::fs::read_to_string(&history).unwrap();
    let event_kinds = rows
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| {
            row["request_id"] == "partial"
                && matches!(row["type"].as_str(), Some("turn_result" | "done"))
        })
        .map(|row| row["type"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(event_kinds, ["turn_result"]);
    drop(second);
    drop(watch);
    assert!(owner.release(id, token).await.unwrap().0);
    owner.resume(id, None, token).await.unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "cold-done-fault".into(),
                replay: true,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "sync_session").await.fields["messages"],
        hot["messages"]
    );
    let cold = owner.status(id, token).await.unwrap();
    assert_eq!(cold.last_turn_subtype, status.last_turn_subtype);
    assert_eq!(cold.last_turn_end, status.last_turn_end);
    owner
        .post(input(id, "successor", "resume normally"), token)
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "confirmed successor"
    );
    assert!(take(&mut watch, "done").await.uuid.is_some());
    bounded(async {
        loop {
            if wake
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(_, fields)| fields["result"] == "confirmed successor")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let wake = wake.0.lock().unwrap();
    assert_eq!(
        wake.iter()
            .filter(|(_, fields)| fields["result"] == "confirmed successor")
            .count(),
        1
    );
    assert!(
        !wake
            .iter()
            .any(|(_, fields)| fields["result"] == "fully confirmed result")
    );
}

async fn native_closed_wake_queue_reports_only_durable_loss(
    owner: &Arc<Sessions>,
    provider: &Provider,
    token: &CancellationToken,
) {
    let id = "tracked-wake-close";
    owner.create(create(id), token).await.unwrap();
    let live = owner.core.live(id).unwrap();
    live.wake_stop.cancel();
    let closed = live.wake_worker.lock().unwrap().take().unwrap();
    bounded(closed).await.unwrap().unwrap();
    let facts = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::new(Notify::new());
    owner
        .install_done_loss_reporter({
            let facts = facts.clone();
            let reported = reported.clone();
            let live = Arc::downgrade(&live);
            move |event| {
                assert_eq!(
                    live.upgrade().unwrap().wake_state(),
                    WakeSessionState::Live {
                        will_run_again: true
                    }
                );
                facts
                    .lock()
                    .unwrap()
                    .push((event.request_id.clone(), event.uuid.clone()));
                reported.notify_one();
                Ok(())
            }
        })
        .unwrap();
    assert_eq!(
        owner
            .install_done_loss_reporter(|_| Ok(()))
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "wake-loss".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::Text("confirmed before local Wake closed"));
    owner
        .post(input(id, "handoff", "settle both terminal rows"), token)
        .await
        .unwrap();
    let result = take(&mut watch, "turn_result").await;
    let done = take(&mut watch, "done").await;
    assert!(result.uuid.is_some() && done.uuid.is_some());
    bounded(reported.notified()).await;
    assert_eq!(
        *facts.lock().unwrap(),
        [("handoff".into(), result.uuid.clone())]
    );
    assert!(
        take(&mut watch, "notice").await.fields["message"]
            .as_str()
            .unwrap()
            .contains("closed before admission")
    );
    let log = live
        .log
        .records(token.child_token())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        log.iter()
            .filter(|row| str_field(row, "uuid") == done.uuid.as_deref())
            .count(),
        1
    );
    assert_eq!(
        live.wake_state(),
        WakeSessionState::Live {
            will_run_again: false
        }
    );
}

async fn native_compaction_visibility(
    owner: &Arc<Sessions>,
    storage: &storage::Storage,
    provider: &Provider,
    token: &CancellationToken,
) {
    for tail in 0..3 {
        let sid = format!("confirmed-branch-{tail}");
        let candidate = "ea5bd707-2f0c-5a2d-9bab-409a94b9081a";
        let entry = storage.file.claim(&sid, token).await.unwrap();
        let metadata = if tail == 0 {
            object(json!({"creation":{"created_at":"2026-12-24T00:00:00"}}))
        } else {
            object(json!({"template_name":"removed-template"}))
        };
        storage
            .file
            .save_metadata(&entry, metadata.clone(), token)
            .await
            .unwrap();
        let raw = storage.file.open_log(&entry, token).await.unwrap();
        let mut rows = vec![
            object(json!({"uuid":"good","role":"user","content":"confirmed"})),
            object(
                json!({"uuid":"answer","role":"assistant","parent_uuid":"good","content_blocks":[{"type":"text","text":"healthy reply"}]}),
            ),
            object(
                json!({"uuid":"legacy-bad","role":"assistant","parent_uuid":"answer","content":"invalid flat assistant"}),
            ),
            object(
                json!({"uuid":"event-bad","role":"event","parent_uuid":"answer","type":"not_an_event"}),
            ),
            object(
                json!({"uuid":"edge-bad","role":"user","parent_uuid":42,"content":"malformed edge"}),
            ),
            object(
                json!({"uuid":candidate,"role":"user","sender":"compaction","unzip_last_uuid":"answer","content":"rejected summary"}),
            ),
        ];
        if tail > 0 {
            rows.push(object(json!({"uuid":"rejected-child","role":"assistant","parent_uuid":candidate,"content":"invalid torn assistant"})));
        }
        if tail > 1 {
            rows.push(object(json!({"uuid":"rejected-tip","role":"user","parent_uuid":"rejected-child","content":"torn input"})));
        }
        raw.append(rows, token).await.unwrap();
        raw.write_aux(
            "pending_compact_apply",
            object(json!({"candidate_uuid":candidate,"final_uuid":"unwritten-tail"})),
            token,
        )
        .await
        .unwrap();
        let resume = owner.resume(&sid, None, token).await.unwrap();
        assert_eq!(resume.template_name.as_deref(), Some("default"));
        assert_eq!(
            storage.file.metadata(&entry, token).await.unwrap().unwrap(),
            metadata
        );
        let live = owner.core.live(&sid).unwrap();
        assert_eq!(live.state.lock().unwrap().tip.as_deref(), Some("answer"));
        assert!(live.state.lock().unwrap().history.get(candidate).is_none());
        let fork = live.log.read_fork_history("current", token).await.unwrap();
        assert_eq!(
            fork.records
                .iter()
                .map(|row| row["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["good", "answer"]
        );
        assert_eq!(
            live.log
                .read_fork_history("answer", token)
                .await
                .unwrap()
                .draft,
            "healthy reply"
        );
        assert_eq!(
            live.log
                .read_fork_history(candidate, token)
                .await
                .err()
                .unwrap()
                .kind,
            ErrorKind::NotFound
        );
        let history = live.state.lock().unwrap().history.clone();
        assert!(history.get(candidate).is_none());
        assert_eq!(history.get("good").unwrap()["content"], "confirmed");
        let snapshot = owner.get(&sid, token).await.unwrap();
        assert_eq!(snapshot["template_name"], "default");
        assert_eq!(snapshot["messages"].as_array().unwrap().len(), 2);
        assert_eq!(
            owner.info(&sid, token).await.unwrap()["template_name"],
            "default"
        );
        let mut watch = owner
            .subscribe(
                SessionSubscription {
                    session_id: sid.clone(),
                    client_id: "confirmed-cut".into(),
                    replay: true,
                    kinds: None,
                },
                token.child_token(),
            )
            .await
            .unwrap();
        assert_eq!(
            take(&mut watch, "sync_session").await.fields["messages"],
            snapshot["messages"]
        );
        provider.0.lock().unwrap().push_back(Script::CheckText(
            "after recovery",
            vec!["confirmed".into(), "continue".into()],
        ));
        owner
            .post(input(&sid, "after-recovery", "continue"), token)
            .await
            .unwrap();
        assert_eq!(
            take(&mut watch, "turn_result").await.fields["result"],
            "after recovery"
        );
        take(&mut watch, "done").await;
        drop(watch);
        assert!(owner.release(&sid, token).await.unwrap().0);
        owner.resume(&sid, None, token).await.unwrap();
        assert_eq!(
            owner.get(&sid, token).await.unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }
}

#[cfg(target_os = "linux")]
async fn native_steer_requeues_a_definitely_rolled_back_batch(
    owner: &Sessions,
    provider: &Provider,
    sessions: &Path,
    token: &CancellationToken,
) {
    let id = "tracked-steer-budget";
    owner.create(create(id), token).await.unwrap();
    let live = owner.core.live(id).unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "steer-budget".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider.0.lock().unwrap().push_back(Script::Ask);
    owner
        .post(input(id, "asking", "ask a question"), token)
        .await
        .unwrap();
    take(&mut watch, "ask").await;
    let heavy = "x".repeat(48 * 1024);
    owner.post(input(id, "heavy", &heavy), token).await.unwrap();
    provider.0.lock().unwrap().push_back(Script::CheckText(
        "recovered without release",
        vec!["ask a question".into(), heavy.clone()],
    ));
    if Path::new("append-target").exists() {
        std::fs::remove_file("append-target").unwrap();
    }
    std::fs::hard_link(sessions.join(id).join("history.jsonl"), "append-target").unwrap();
    std::fs::write("append-steer-error", []).unwrap();
    let mut answer = input(id, "reply", "yes");
    answer.tool_call_id = Some("ask-real".into());
    owner.post(answer, token).await.unwrap();
    let failed = take(&mut watch, "turn_result").await;
    assert_eq!(failed.request_id, "asking");
    assert_eq!(failed.fields["is_error"], true);
    assert!(
        failed.fields["errors"]
            .to_string()
            .contains("Input/output error")
    );
    assert_eq!(take(&mut watch, "error").await.request_id, "asking");
    assert_eq!(take(&mut watch, "done").await.request_id, "asking");
    assert!(Path::new("append-steer-hit").is_file());
    assert!(!Path::new("append-steer-error").exists());
    std::fs::remove_file("append-steer-hit").unwrap();
    std::fs::remove_file("append-target").unwrap();
    let retried = take(&mut watch, "turn_result").await;
    assert_eq!(retried.request_id, "heavy");
    assert_eq!(retried.fields["result"], "recovered without release");
    assert_eq!(take(&mut watch, "done").await.request_id, "heavy");
    assert!(live.state.lock().unwrap().require_open().is_ok());
    assert!(
        live.log
            .read_aux("owner_history_uncertain", token)
            .await
            .unwrap()
            .is_none()
    );
    let records = std::fs::read_to_string(sessions.join(id).join("history.jsonl")).unwrap();
    let rows: Vec<Value> = records
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let accepted = rows
        .iter()
        .filter(|row| row["type"] == "user_message_accepted" && row["origin_request_id"] == "heavy")
        .collect::<Vec<_>>();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["request_id"], "heavy");
    assert_eq!(
        rows.iter()
            .filter(|row| row["role"] == "user" && row["content"] == heavy)
            .count(),
        1
    );
    drop(watch);
    assert!(owner.release(id, token).await.unwrap().0);
    owner.resume(id, None, token).await.unwrap();
    let mut replay = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "steer-replay".into(),
                replay: true,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    let sync = take(&mut replay, "sync_session").await;
    let messages = sync.fields["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|row| row["role"] == "user" && row["content"] == heavy)
            .count(),
        1
    );
    assert_eq!(
        messages.last().unwrap()["content"],
        "recovered without release"
    );
}

#[cfg(target_os = "linux")]
async fn history_walk_preserves_confirmed_cut_after_fsync_eio(
    owner: &Arc<Sessions>,
    provider: &Provider,
    sessions: &Path,
    token: &CancellationToken,
) {
    use super::BlockingGate;
    let id = "history-cut-eio";
    owner.create(create(id), token).await.unwrap();
    let live = owner.core.live(id).unwrap();
    let row = |uuid: &str, parent: Option<&str>| {
        object(json!({"uuid":uuid,"parent_uuid":parent,"role":"user","content":uuid}))
    };
    live.log
        .append(vec![row("seed", None)], token)
        .await
        .unwrap();
    let history = live.state.lock().unwrap().history.clone();
    let (gate, entered, release) = BlockingGate::new();
    *history.chain_gate.lock().unwrap() = Some(gate);
    let old = tokio::spawn({
        let owner = owner.clone();
        let token = token.clone();
        async move { owner.branches(id, &token).await }
    });
    bounded(entered).await.unwrap();
    let path = sessions.join(id).join("history.jsonl");
    std::fs::hard_link(&path, "append-target").unwrap();
    std::fs::write("append-sync-error", []).unwrap();
    let err = bounded(
        live.log
            .append(vec![row("lost-at-eio", Some("seed"))], token),
    )
    .await
    .unwrap_err();
    assert_ne!(err.kind, ErrorKind::WriteUncertain);
    assert!(err.detail.contains("Input/output error"), "{err:?}");
    assert!(Path::new("append-sync-hit").is_file());
    std::fs::remove_file("append-sync-hit").unwrap();
    std::fs::remove_file("append-target").unwrap();
    assert_eq!(
        bounded(owner.branches(id, token)).await.unwrap()["targets"][1]["uuid"],
        "current"
    );
    bounded(live.log.append(vec![row("confirmed", Some("seed"))], token))
        .await
        .unwrap();
    let published = bounded(owner.branches(id, token)).await.unwrap();
    assert_eq!(published["targets"].as_array().unwrap().len(), 3);
    assert_eq!(published["targets"][1]["uuid"], "confirmed");
    let peer = "history-cut-peer-tool";
    owner.create(create(peer), token).await.unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: peer.into(),
                client_id: "s1-peer-tool".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Ask, Script::Text("peer tool completed")]);
    owner
        .post(
            input(peer, "peer-tool", "show that the ask tool can complete"),
            token,
        )
        .await
        .unwrap();
    let ask = take(&mut watch, "ask").await;
    assert_eq!(ask.fields["tool_call_id"], "ask-real");
    let mut answer = input(peer, "peer-answer", "yes");
    answer.tool_call_id = Some("ask-real".into());
    owner.post(answer, token).await.unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["result"],
        "peer tool completed"
    );
    assert_eq!(take(&mut watch, "done").await.request_id, "peer-tool");
    assert!(!old.is_finished());
    release.send(()).unwrap();
    let frozen = bounded(old).await.unwrap().unwrap();
    assert_eq!(frozen["targets"].as_array().unwrap().len(), 2);
    assert_eq!(frozen["targets"][0]["uuid"], "seed");
    assert_eq!(frozen["targets"][1]["uuid"], "current");
    let persisted = std::fs::read_to_string(path).unwrap();
    assert!(persisted.contains("confirmed"));
    assert!(!persisted.contains("lost-at-eio"));
}

#[cfg(target_os = "linux")]
async fn integrated_append_faults(
    owner: &Sessions,
    provider: &Provider,
    sessions: &Path,
    id: &str,
    token: &CancellationToken,
) {
    std::fs::hard_link(sessions.join(id).join("history.jsonl"), "append-target").unwrap();
    let mut watch = owner
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "rollback".into(),
                replay: false,
                kinds: None,
            },
            token.child_token(),
        )
        .await
        .unwrap();
    for (request, uncertain) in [("rolled-back", false), ("unknown", true)] {
        std::fs::write("append-sync-error", []).unwrap();
        if uncertain {
            std::fs::write("append-truncate-error", []).unwrap();
        }
        owner
            .post(input(id, request, "must not reappear"), token)
            .await
            .unwrap();
        assert_eq!(
            take(&mut watch, "turn_result").await.fields["is_error"],
            true
        );
        take(&mut watch, "done").await;
        assert!(Path::new("append-sync-hit").is_file());
        std::fs::remove_file("append-sync-hit").unwrap();
        if uncertain {
            assert!(Path::new("append-truncate-hit").is_file());
            let refresh = take(&mut watch, "session_history_refreshed").await;
            assert_eq!(refresh.fields["pending_user_messages"], json!([]));
            assert!(
                !refresh.fields["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["content"] == "must not reappear")
            );
            std::fs::remove_file("append-truncate-error").unwrap();
        }
        provider
            .0
            .lock()
            .unwrap()
            .push_back(Script::Text("retry completed"));
        owner
            .post(input(id, request, "retry once"), token)
            .await
            .unwrap();
        assert_eq!(
            take(&mut watch, "turn_result").await.fields["result"],
            "retry completed"
        );
        take(&mut watch, "done").await;
    }
    let messages = owner.get(id, token).await.unwrap();
    assert_eq!(
        messages["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["content"] == "retry once")
            .count(),
        2
    );
    assert!(
        !messages["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["content"] == "must not reappear")
    );
}

#[tokio::test]
async fn dream_transitions_follow_committed_session_lifecycle() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let hook = Arc::new(DreamObserver::default());
    owner.install_dream(hook.clone()).unwrap();
    let id = "dream-transitions";
    owner.create(create(id), &f.cancel).await.unwrap();
    let mut watch = f.sub(&owner, id).await;
    f.provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::Text("reply"));
    owner
        .post(input(id, "turn", "seed"), &f.cancel)
        .await
        .unwrap();
    take(&mut watch, "done").await;
    let assistant = f
        .rows(id)
        .await
        .into_iter()
        .find(|row| row["role"] == "assistant")
        .unwrap();
    let target = assistant["uuid"].as_str().unwrap().to_owned();
    let turns = f.rows(id).await;
    let before = hook.snapshot.lock().unwrap().as_ref().unwrap().clone();

    *hook.drain.lock().unwrap() = Some(Arc::new(Notify::new()));
    let cancelled = f.cancel.child_token();
    let rewind = tokio::spawn({
        let owner = owner.clone();
        let target = target.clone();
        let cancel = cancelled.clone();
        async move {
            owner
                .rewind(context(id, "cancel-rewind"), &target, &cancel)
                .await
        }
    });
    bounded(hook.draining.notified()).await;
    assert_eq!(f.rows(id).await, turns);
    cancelled.cancel();
    assert_eq!(
        bounded(rewind).await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(f.rows(id).await, turns);
    assert_eq!(before().err().unwrap().kind, ErrorKind::Unavailable);

    owner
        .rewind(context(id, "rewind"), &target, &f.cancel)
        .await
        .unwrap();
    assert_eq!(before().err().unwrap().kind, ErrorKind::HistoryChanged);
    f.provider
        .0
        .lock()
        .unwrap()
        .push_back(Script::Text("<summary>digest</summary>"));
    owner
        .compact(context(id, "compact"), None, &f.cancel)
        .await
        .unwrap();
    take(&mut watch, "compact_done").await;
    drop(watch);

    let live = owner.core.live(id).unwrap();
    live.state.lock().unwrap().dirty = true;
    let metadata = f
        .root
        .path()
        .join("sessions")
        .join(id)
        .join("metadata.json");
    let saved = metadata.with_extension("saved");
    let before_update = hook.snapshot.lock().unwrap().as_ref().unwrap().clone();
    let calls_before_update = hook.calls.lock().unwrap().len();
    let settings = || crate::session::api::SessionUpdate {
        thinking: Some(true),
        ..Default::default()
    };
    std::fs::rename(&metadata, &saved).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    owner
        .update(context(id, "failed-configure"), settings(), &f.cancel)
        .await
        .unwrap_err();
    assert_eq!(hook.calls.lock().unwrap().len(), calls_before_update);
    assert_eq!(before_update().err().unwrap().kind, ErrorKind::Unavailable);
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(&saved, &metadata).unwrap();

    owner
        .update(context(id, "configure"), settings(), &f.cancel)
        .await
        .unwrap();
    assert_eq!(hook.calls.lock().unwrap().last(), Some(&"admitted"));
    owner
        .update(
            context(id, "replace"),
            crate::session::api::SessionUpdate {
                agent: Some("default".into()),
                ..Default::default()
            },
            &f.cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        before_update().err().unwrap().kind,
        ErrorKind::HistoryChanged
    );
    assert!(hook.calls.lock().unwrap().ends_with(&["closed", "attach"]));

    std::fs::rename(&metadata, &saved).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    owner.release(id, &f.cancel).await.unwrap_err();
    assert!(owner.core.live(id).is_some());
    assert!(!live.state.lock().unwrap().closing);
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(&saved, metadata).unwrap();
    assert!(owner.release(id, &f.cancel).await.unwrap().0);
    let calls = hook.calls.lock().unwrap().clone();
    let ordered = [
        "rewind-reserve",
        "rewind-drain",
        "rewind-rollback",
        "rewind-reserve",
        "rewind-drain",
        "rewind-commit",
        "closed",
        "attach",
        "compact-pause",
        "compact-resume",
        "release-reserve",
        "release-rollback",
        "release-reserve",
        "release-commit",
        "closed",
    ];
    let mut calls = calls.into_iter();
    for expected in ordered {
        assert!(calls.any(|call| call == expected), "missing {expected}");
    }
    owner.shutdown().await.unwrap();
    f.close().await;
}

async fn scrape_owner_metrics(ops: Arc<crate::services::ops::Ops>) -> String {
    use crate::services::ops::{MetricsSource, RuntimeMetrics, routes};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    struct Runtime;
    impl MetricsSource for Runtime {
        fn snapshot(&self) -> RuntimeMetrics {
            RuntimeMetrics::default()
        }
        fn in_setup_mode(&self) -> bool {
            false
        }
        fn database_ready(&self) -> Option<bool> {
            None
        }
    }

    let response = routes(ops, Arc::new(Runtime))
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[cfg(target_os = "linux")]
async fn integrated_uncertain_rewind_retires_dream(
    owner: &Arc<Sessions>,
    hook: &DreamObserver,
    id: &str,
    cancel: &CancellationToken,
) {
    let live = owner.core.live(id).unwrap();
    let before = owner.get(id, cancel).await.unwrap();
    let target = before["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap()["uuid"]
        .as_str()
        .unwrap();
    assert!(live.dream_session().is_some());
    let first = hook.calls.lock().unwrap().len();
    std::fs::write("append-sync-error", []).unwrap();
    std::fs::write("append-truncate-error", []).unwrap();
    std::fs::remove_file("append-truncate-hit").unwrap();
    let failed = owner
        .rewind(context(id, "unknown-rewind"), target, cancel)
        .await
        .unwrap_err();
    assert_eq!(failed.kind, ErrorKind::WriteUncertain);
    assert!(Path::new("append-sync-hit").is_file());
    assert!(Path::new("append-truncate-hit").is_file());
    assert!(live.state.lock().unwrap().fenced);
    assert!(live.dream_session().is_none());
    assert_eq!(
        &hook.calls.lock().unwrap()[first..],
        ["rewind-reserve", "rewind-drain", "fenced", "closed"]
    );
    assert_eq!(
        owner.get(id, cancel).await.unwrap()["messages"],
        before["messages"]
    );
    assert!(owner.release(id, cancel).await.unwrap().0);
    assert!(owner.core.live(id).is_none());
    std::fs::remove_file("append-truncate-error").unwrap();
    owner.resume(id, None, cancel).await.unwrap();
    let recovered = owner.core.live(id).unwrap();
    assert!(!Arc::ptr_eq(&recovered, &live));
    assert!(recovered.dream_session().is_some());
    assert_eq!(
        owner.get(id, cancel).await.unwrap()["messages"],
        before["messages"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dream_release_rechecks_a_concurrent_interrupt_before_closing() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let hook = Arc::new(DreamObserver::default());
    owner.install_dream(hook.clone()).unwrap();
    let id = "dream-release-race";
    owner.create(create(id), &f.cancel).await.unwrap();
    let live = owner.core.live(id).unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, resume_call) = std::sync::mpsc::channel();
    *hook.release_block.lock().unwrap() = Some((entered, resume_call));
    let release = tokio::spawn({
        let owner = owner.clone();
        let cancel = f.cancel.clone();
        async move { owner.release(id, &cancel).await }
    });
    bounded(ready).await.unwrap();
    let interrupt = tokio::spawn({
        let owner = owner.clone();
        let cancel = f.cancel.clone();
        async move { owner.interrupt(id, &cancel).await }
    });
    bounded(async {
        while live.state.lock().unwrap().idle_interrupts == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    resume.send(()).unwrap();
    assert_eq!(
        bounded(release).await.unwrap().unwrap_err().kind,
        ErrorKind::Conflict
    );
    bounded(interrupt).await.unwrap().unwrap();
    assert!(!live.state.lock().unwrap().closing);
    assert!(hook.calls.lock().unwrap().contains(&"release-rollback"));
    assert!(owner.release(id, &f.cancel).await.unwrap().0);
    owner.shutdown().await.unwrap();
    f.close().await;
}

#[cfg(target_os = "linux")]
async fn native_release_waits_for_terminal_append(
    owner: &Arc<Sessions>,
    provider: &Provider,
    sessions: &Path,
    cancel: &CancellationToken,
) {
    let id = "wake-cold-target";
    owner.create(create(id), cancel).await.unwrap();
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    provider.0.lock().unwrap().push_back(Script::WaitText {
        text: "terminal",
        started: started.clone(),
        resume: resume.clone(),
    });
    owner
        .post(input(id, "final", "cold target"), cancel)
        .await
        .unwrap();
    bounded(started.notified()).await;
    assert_eq!(
        owner.release(id, cancel).await.unwrap_err().kind,
        ErrorKind::Conflict
    );

    let history = sessions.join(id).join("history.jsonl");
    std::fs::hard_link(&history, "append-hold-target").unwrap();
    std::fs::write("append-sync-hold", []).unwrap();
    resume.notify_one();
    bounded(async {
        while !Path::new("append-sync-entered").is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        std::fs::read_to_string(history)
            .unwrap()
            .contains("terminal")
    );
    assert!(
        owner
            .core
            .live(id)
            .unwrap()
            .state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .finishing
    );
    let mut release = Box::pin(owner.release(id, cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut release)
            .await
            .is_err()
    );
    std::fs::remove_file("append-sync-hold").unwrap();
    assert!(bounded(release).await.unwrap().0);
    assert!(owner.core.live(id).is_none());
    std::fs::remove_file("append-hold-target").unwrap();
    std::fs::remove_file("append-sync-entered").unwrap();
}

#[tokio::test]
async fn independent_interrupt_jobs_enter_past_old_control_quota() {
    let f = Fixture::new();
    let owner = f.sessions();
    let observer = Arc::new(DreamObserver::default());
    owner.install_dream(observer.clone()).unwrap();
    f.create(&owner, "controls").await;
    let mut watch = f.sub(&owner, "controls", false).await;
    let live = owner.core.live("controls").unwrap();
    let held = live.gate.lock(&f.cancel).await.unwrap();
    let mut inflight = tokio::task::JoinSet::new();
    for _ in 0..65 {
        let session = owner.clone();
        let cancel = f.cancel.clone();
        inflight.spawn(async move { session.interrupt("controls", &cancel).await });
        bounded(async {
            tokio::select! {
                () = observer.interrupt_entered.notified() => {},
                early = inflight.join_next() => panic!("interrupt completed before release: {early:?}"),
            }
        }).await;
    }
    assert_eq!(live.state.lock().unwrap().idle_interrupts, 65);
    drop(held);
    while let Some(result) = inflight.join_next().await {
        result.unwrap().unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    for _ in 0..65 {
        let interrupted = take(&mut watch, "interrupted").await;
        assert_eq!(interrupted.fields["dropped_request_ids"], json!([]));
        assert!(interrupted.uuid.is_some());
        assert!(seen.insert(interrupted.request_id.clone()));
    }
    assert_eq!(live.state.lock().unwrap().idle_interrupts, 0);
    owner.shutdown().await.unwrap();
}

mod steer_batch;

#[test]
fn subscription_copy_does_not_hold_up_owner_append_or_peer_tool() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(subscription_copy_progress());
}

async fn subscription_copy_progress() {
    let f = Real::open().await;
    let owner = f.owner(f.agents.clone());
    let id = "slow-copy";
    owner.create(create(id), &f.cancel).await.unwrap();
    let peer_id = "copy-peer-tool";
    let mut request = create(peer_id);
    request.agent = Some(AgentOverrides {
        tools: Some(vec!["AskUserQuestion".into()]),
        ..Default::default()
    });
    owner.create(request, &f.cancel).await.unwrap();
    let mut peer = f.sub(&owner, peer_id).await;
    let live = owner.core.live(id).unwrap();
    let mut slow = f.sub(&owner, id).await;
    let mut quick = f.sub(&owner, id).await;
    take(&mut slow, "context_stats").await;
    take(&mut quick, "context_stats").await;
    let (blocking, blocking_entered, blocking_release) = BlockingGate::new();
    let blocking = tokio::task::spawn_blocking(move || blocking.wait());
    bounded(blocking_entered).await.unwrap();
    let (gate, entered, release) = BlockingGate::new();
    *live.bus.subscribers.copy_gate.lock().unwrap() = Some(gate);
    let text = "s".repeat(1024 * 1024);
    let allocation = text.as_ptr();
    let stats = [
        ("message_count".into(), 41.into()),
        (
            "system_prompt_parts".into(),
            Value::Array(vec![Value::String(text)]),
        ),
    ]
    .into_iter()
    .collect();
    live.bus
        .publish(
            Audience::Session,
            event(id, "big-stats", "context_stats", stats, false),
        )
        .unwrap();
    assert_eq!(
        live.state.lock().unwrap().stats["system_prompt_parts"][0]
            .as_str()
            .unwrap()
            .as_ptr(),
        allocation
    );
    let mut first = Box::pin(slow.events.next());
    assert!(futures_util::poll!(&mut first).is_pending());
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("copy must start while the Tokio blocking worker is held")
        .unwrap();
    println!("subscriber copy entered with the default Tokio blocking worker still held");
    let row =
        object(json!({"uuid":"published-during-copy","role":"user","content":"same SID append"}));
    bounded(live.log.append(vec![row], &f.cancel))
        .await
        .unwrap();
    let mut cut = f.sub(&owner, id).await;
    assert_eq!(
        take(&mut cut, "sync_session").await.fields["messages"][0]["content"],
        "same SID append"
    );
    assert!(futures_util::poll!(&mut first).is_pending());
    println!("same SID confirmed append and new replay completed while both gates were held");
    blocking_release.send(()).unwrap();
    blocking.await.unwrap();
    f.provider
        .0
        .lock()
        .unwrap()
        .extend([Script::Ask, Script::Text("peer reply")]);
    owner
        .post(input(peer_id, "peer", "peer ask"), &f.cancel)
        .await
        .unwrap();
    let ask = take(&mut peer, "ask").await;
    assert_eq!(ask.fields["tool_call_id"], "ask-real");
    let mut answer = input(peer_id, "answer", "yes");
    answer.tool_call_id = Some("ask-real".into());
    owner.post(answer, &f.cancel).await.unwrap();
    assert_eq!(take(&mut peer, "done").await.request_id, "peer");
    println!("peer Ask, answer and done completed before releasing the slow subscription copy");
    assert!(futures_util::poll!(&mut first).is_pending());
    live.bus
        .publish(
            Audience::Session,
            event(
                id,
                "after",
                "text",
                object(json!({"content":"tail"})),
                false,
            ),
        )
        .unwrap();
    assert_eq!(
        take(&mut quick, "context_stats").await.request_id,
        "big-stats"
    );
    assert_eq!(take(&mut quick, "text").await.fields["content"], "tail");
    release.send(()).unwrap();
    assert_eq!(
        bounded(first).await.unwrap().unwrap().request_id,
        "big-stats"
    );
    assert_eq!(take(&mut slow, "text").await.fields["content"], "tail");
    let (gate, entered, release) = BlockingGate::new();
    *live.bus.subscribers.copy_gate.lock().unwrap() = Some(gate);
    live.bus
        .publish(
            Audience::Session,
            event(
                id,
                "lost",
                "text",
                object(json!({"content":"x".repeat(1024*1024)})),
                false,
            ),
        )
        .unwrap();
    let mut interrupted = Box::pin(slow.events.next());
    assert!(futures_util::poll!(&mut interrupted).is_pending());
    bounded(entered).await.unwrap();
    live.bus
        .subscribers
        .fail(ErrorKind::HistoryChanged, "test cut retired");
    let failure = bounded(interrupted).await.unwrap().unwrap_err();
    assert_eq!(failure.kind, ErrorKind::HistoryChanged);
    assert_eq!(failure.detail, "test cut retired");
    assert!(slow.events.next().await.is_none());
    release.send(()).unwrap();
    owner.shutdown().await.unwrap();
    f.close().await;
}
