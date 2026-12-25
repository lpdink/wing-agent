mod storage_adapter;

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;

use super::*;
use crate::{
    agent,
    boundary::{
        Shutdown,
        agent::{AgentControl, AgentDependencies, AgentFactory, TurnInput, TurnOutcome},
        config::{AgentTemplate, ConfigSource, ModelBinding, Paths, ProviderProtocol},
        event::{Event, EventSubscription},
        message::InboundMessage,
        model::{ContentBlock, ModelContent},
        provider::{
            ModelCall, ModelFrame, ModelProgress, ModelProvider, ModelRequest, StreamSnapshot,
            Usage,
        },
        services::{WakeEvents, WakeSignal},
        session::{SessionDependencies, SessionPort, SessionSubscription},
        storage::{SessionStore, StoredSession},
    },
    provider, storage, tools,
};

struct Config(Document);

impl ConfigSource for Config {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

impl ConfigSnapshot for Config {
    fn model(&self, id: &str) -> Result<ModelBinding> {
        if !matches!(id, "one" | "two") {
            return Err(invalid("unknown model"));
        }
        Ok(ModelBinding {
            model_id: Some(id.into()),
            model_name: if id == "one" {
                str_field(&self.0, "renamed_model")
                    .map_or_else(|| "model-one".into(), str::to_owned)
            } else {
                "model-two".into()
            },
            provider_name: "probe".into(),
            display_name: Some(format!("Display {id}")),
            vision: true,
            context_window_tokens: 80_000,
            keep_recent_tokens: 20_000,
        })
    }

    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        if name != "probe" {
            return Err(missing());
        }
        Ok(Arc::new(ProviderConfig {
            extensions_from_catalog: false,
            name: name.into(),
            protocol: ProviderProtocol::OpenAi,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            options: object(json!({
                "models":[{"id":"one","name":"model-one"},{"id":"two","name":"model-two"}],
                "reasoning_effort":"medium", "extra_body":{"enable_thinking":false}
            })),
        }))
    }

    fn template(&self, name: Option<&str>) -> Result<AgentTemplate> {
        let name = name.unwrap_or("default");
        let model = match name {
            "default" => "one",
            "alternate" => "two",
            _ => return Err(missing()),
        };
        Ok(AgentTemplate {
            name: name.into(),
            model: self.model(model)?,
            system_prompt: format!("prompt {name}"),
            tool_refs: Vec::new(),
            skill_patterns: Vec::new(),
            rule_patterns: Vec::new(),
            max_turns: Some(4),
            yolo: Some(name == "alternate"),
        })
    }

    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    fn effective(&self) -> &Document {
        &self.0
    }
}

#[derive(Default)]
struct Capture(
    Mutex<Vec<ModelRequest>>,
    AtomicBool,
    tokio::sync::Notify,
    Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
);

impl ModelProgress for Capture {
    fn snapshot(&self) -> StreamSnapshot {
        StreamSnapshot::default()
    }
}

#[async_trait]
impl ModelProvider for Capture {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let model = request.model.model_name.clone();
        self.0.lock().unwrap().push(request);
        let text = if self.1.load(Ordering::Acquire) {
            let released = self.3.lock().unwrap().take();
            self.2.notify_one();
            let resumed = match released {
                Some(released) => tokio::select! {
                    result = released => result.is_ok(),
                    _ = cancel.cancelled() => false,
                },
                None => {
                    cancel.cancelled().await;
                    false
                }
            };
            if !resumed {
                return Err(error(
                    ErrorKind::Cancelled,
                    "blocked provider was cancelled",
                ));
            }
            "<summary>prepared summary</summary>"
        } else {
            "response"
        };
        Ok(ModelCall {
            frames: Box::pin(futures_util::stream::iter([
                Ok(ModelFrame::AttemptStarted(1)),
                Ok(ModelFrame::Text(text.into())),
                Ok(ModelFrame::Completed {
                    blocks: vec![ContentBlock::Text(text.into())],
                    usage: Usage {
                        prompt_tokens: 33,
                        completion_tokens: 2,
                        model,
                        ..Usage::default()
                    },
                    tool_attempted: false,
                    cache_parts: Vec::new(),
                }),
            ])),
            progress: Arc::new(Capture::default()),
        })
    }
}

#[derive(Default)]
struct Wake(Mutex<Vec<String>>, AtomicBool);

#[async_trait]
impl WakeEvents for Wake {
    async fn accept(&self, _: WakeSignal, _: &CancellationToken) -> Result<()> {
        Ok(())
    }

    async fn cancel_for_session(&self, id: &str, cancel: &CancellationToken) -> Result<usize> {
        assert!(!cancel.is_cancelled());
        if self.1.swap(false, Ordering::AcqRel) {
            return Err(error(
                ErrorKind::Unavailable,
                "controlled Wake settlement failure",
            ));
        }
        self.0.lock().unwrap().push(id.into());
        Ok(1)
    }
}

struct Fixture {
    root: tempfile::TempDir,
    storage: storage::Storage,
    config: Arc<Config>,
    agents: Arc<dyn AgentFactory>,
    provider: Arc<Capture>,
    wake: Arc<Wake>,
    archive_fault: Arc<std::sync::atomic::AtomicU8>,
    stop: CancellationToken,
}

impl Fixture {
    async fn open(policy: Value) -> Self {
        let root = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let storage = storage::open(
            Paths {
                core: root.path().join("core"),
                sessions: root.path().join("sessions"),
            },
            stop.child_token(),
        )
        .await
        .unwrap();
        let config = Arc::new(Config(object(policy)));
        let provider = Arc::new(Capture::default());
        let agents = agent::new(AgentDependencies {
            config: config.clone(),
            provider: provider.clone(),
            tools: tools::new(config.clone(), storage.spills.clone()).unwrap(),
            cache: provider::cache_ledger(storage.db.clone()),
            spills: storage.spills.clone(),
        })
        .unwrap();
        Self {
            root,
            storage,
            config,
            agents,
            provider,
            wake: Arc::default(),
            archive_fault: Arc::default(),
            stop,
        }
    }

    fn sessions_with_agents(&self, agents: Arc<dyn AgentFactory>) -> Arc<Sessions> {
        self.sessions_with_store(agents, self.storage.file.clone())
    }

    fn sessions_with_store(
        &self,
        agents: Arc<dyn AgentFactory>,
        file_store: Arc<dyn SessionStore>,
    ) -> Arc<Sessions> {
        super::super::new(SessionDependencies {
            file_store,
            memory_store: self.storage.memory.clone(),
            config: self.config.clone(),
            agents,
            memory: None,
            cache: provider::cache_ledger(self.storage.db.clone()),
            wake: self.wake.clone(),
        })
        .unwrap()
    }

    fn sessions(&self) -> Arc<Sessions> {
        self.sessions_with_agents(self.agents.clone())
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.root.path().join("sessions").join(id)
    }

    async fn claim(&self, id: &str, metadata: Value) -> StoredSession {
        let entry = self.storage.file.claim(id, &self.stop).await.unwrap();
        self.storage
            .file
            .save_metadata(&entry, object(metadata), &self.stop)
            .await
            .unwrap();
        entry
    }

    async fn create(
        &self,
        sessions: &Sessions,
        id: &str,
        title: Option<&str>,
        backend: Option<&str>,
    ) {
        sessions
            .create(
                CreateSession {
                    session_id: Some(id.into()),
                    title: title.map(str::to_owned),
                    backend: backend.map(str::to_owned),
                    ..CreateSession::default()
                },
                &self.stop,
            )
            .await
            .unwrap();
    }

    async fn sub(&self, sessions: &Sessions, id: &str) -> EventSubscription {
        sessions
            .subscribe(
                SessionSubscription {
                    session_id: id.into(),
                    client_id: "lifecycle".into(),
                    replay: false,
                    kinds: None,
                },
                self.stop.child_token(),
            )
            .await
            .unwrap()
    }

    async fn records(&self, store: &dyn SessionStore, id: &str) -> Vec<Document> {
        let entry = store.resolve(id, &self.stop).await.unwrap().unwrap();
        let log = store.open_log(&entry, &self.stop).await.unwrap();
        log.records(self.stop.child_token())
            .await
            .unwrap()
            .map(|record| record.unwrap().into_document())
            .collect()
            .await
    }

    async fn finish(self, sessions: Arc<Sessions>) {
        sessions.shutdown().await.unwrap();
        self.storage.shutdown.shutdown().await.unwrap();
    }
}

fn context(id: &str, request_id: &str) -> RequestContext {
    RequestContext {
        session_id: id.into(),
        request_id: request_id.into(),
        client_id: None,
    }
}

async fn event_of(sub: &mut EventSubscription, kind: &str) -> Event {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = sub.events.next().await.unwrap().unwrap();
            if event.kind == kind {
                return event;
            }
        }
    })
    .await
    .expect("session event was not delivered")
}

async fn turn(f: &Fixture, sessions: &Sessions, sub: &mut EventSubscription, id: &str, text: &str) {
    sessions
        .post(
            InboundMessage {
                context: context(id, id_of(text)),
                content: text.into(),
                media: Vec::new(),
                origin_session_id: None,
                sender: None,
                tool_call_id: None,
            },
            &f.stop,
        )
        .await
        .unwrap();
    let result = event_of(sub, "turn_result").await;
    assert_eq!(result.fields["subtype"], "success", "{result:?}");
    event_of(sub, "done").await;
}

fn id_of(text: &str) -> &str {
    text.split_ascii_whitespace().next().unwrap()
}

#[tokio::test]
async fn rewind_reopens_the_real_agent_from_the_committed_tip() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    f.create(&sessions, "source", None, None).await;
    let mut sub = f.sub(&sessions, "source").await;
    turn(&f, &sessions, &mut sub, "source", "first retained").await;
    turn(&f, &sessions, &mut sub, "source", "second discarded").await;
    let branches = sessions.branches("source", &f.stop).await.unwrap();
    let target = branches["targets"][1]["uuid"].as_str().unwrap();
    assert_eq!(
        sessions
            .rewind(context("source", "rewind"), target, &f.stop)
            .await
            .unwrap()
            .as_deref(),
        Some("second discarded")
    );
    assert_eq!(
        event_of(&mut sub, "context_stats").await.request_id,
        "rewind"
    );
    assert_eq!(
        event_of(&mut sub, "sync_session").await.fields["draft"],
        "second discarded"
    );
    event_of(&mut sub, "branch_targets").await;
    let rows = f.records(&*f.storage.file, "source").await;
    let tip = rows.last().unwrap();
    assert_eq!(tip["uuid"], tip["usage_boundary_uuid"]);
    assert!(!tip.contains_key("usage"));
    assert_eq!(tip["model_name"], "model-one");
    turn(&f, &sessions, &mut sub, "source", "third replacement").await;
    {
        let requests = f.provider.0.lock().unwrap();
        let input: Vec<_> = requests[2]
            .snapshot
            .messages
            .iter()
            .filter_map(|m| {
                if let ModelContent::User { text, .. } = &m.content {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(input, ["first retained", "third replacement"]);
    }
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn file_store_cold_titles_filters_tags_and_archive_use_real_storage() {
    let f = Fixture::open(
        json!({"sessions":{"eviction":{"idle_ttl_seconds":0},"archive":{"idle_days":1}}}),
    )
    .await;
    let sessions = f.sessions();
    let entry = f.claim("a-child", json!({"creation":{"created_at":"2001-01-01T00:00:00"},"tags":["x","x","broken tag"],"parent_session_id":"weak-parent"})).await;
    let raw = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let media = json!([{"id":"ignored"}]);
    raw.append(vec![
        object(json!({"uuid":"mixed","role":"user","sender":"mixed","content":"skip".repeat(2000)})),
        object(json!({"uuid":"image","role":"user","media":media,"content":"","parent_uuid":"mixed"})),
        object(json!({"uuid":"text","role":"user","content":"\n  text   follows image", "parent_uuid":"image"})),
    ], &f.stop).await.unwrap();
    let mut watch = sessions.watch_list(f.stop.child_token()).await.unwrap();
    assert_eq!(watch.rows[0].id, "a-child");
    assert_eq!(watch.rows[0].fields["name"], "text follows image");
    let empty = sessions
        .list(
            SessionListFilter {
                statuses: Some(vec![]),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(
        sessions.get("a-child", &f.stop).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    let tags = sessions
        .tag(
            "a-child",
            vec!["pin".into(), "y".into()],
            vec!["x".into()],
            &f.stop,
        )
        .await
        .unwrap();
    assert_eq!(tags["tags"], json!(["pin", "y"]));
    assert!(
        matches!(watch.changes.next().await.unwrap().unwrap(), SessionListChange::Changed(id) if id == "a-child")
    );
    assert_eq!(
        sessions.release("a-child", &f.stop).await.unwrap(),
        (false, "not loaded".into())
    );
    assert!(sessions.archive_stale(&f.stop).await.unwrap().is_empty());
    let rows = sessions
        .list(
            SessionListFilter {
                statuses: Some(vec![SessionStatus::Inactive]),
                tags: vec!["y".into()],
                parent: Some("weak-parent".into()),
            },
            &f.stop,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let bytes = std::fs::read(f.dir("a-child").join("history.jsonl")).unwrap();
    assert_eq!(
        sessions
            .set_archived("a-child", true, &f.stop)
            .await
            .unwrap()["detail"],
        "archived"
    );
    assert_eq!(f.wake.0.lock().unwrap().as_slice(), ["a-child"]);
    assert!(
        matches!(watch.changes.next().await.unwrap().unwrap(), SessionListChange::Changed(id) if id == "a-child")
    );
    assert!(matches!(
        watch.changes.next().await.unwrap().unwrap(),
        SessionListChange::ArchiveChanged
    ));
    assert_eq!(
        sessions
            .set_archived("a-child", true, &f.stop)
            .await
            .unwrap()["changed"],
        false
    );
    assert_eq!(
        sessions
            .tag("a-child", vec![], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::SessionArchived
    );
    assert_eq!(
        sessions.list_archived(&f.stop).await.unwrap()[0]["name"],
        "text follows image"
    );
    assert_eq!(sessions.compress_archived(&f.stop).await.unwrap(), 1);
    assert_eq!(
        sessions
            .set_archived("a-child", false, &f.stop)
            .await
            .unwrap()["detail"],
        "restored"
    );
    assert_eq!(
        std::fs::read(f.dir("a-child").join("history.jsonl")).unwrap(),
        bytes
    );
    assert_eq!(
        raw.append(vec![Document::new()], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert!(sessions.archive_stale(&f.stop).await.unwrap().is_empty());
    f.finish(sessions).await;
}

#[tokio::test]
async fn fork_keeps_physical_prefix_and_media_without_mutating_source() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let entry = f
        .claim(
            "fork-parent",
            json!({"session_name":"Source", "parent_session_id":"other", "tags":["source"]}),
        )
        .await;
    let blob = Bytes::from_static(b"fixture image bytes");
    let media = "75b08260bd2aefc193805b0b7c484632ae04aa29cc61d75802b21ea2ac1df2e0";
    f.storage
        .file
        .files(&entry, &f.stop)
        .await
        .unwrap()
        .write_media(media, blob.clone(), &f.stop)
        .await
        .unwrap();
    f.storage.file.open_log(&entry, &f.stop).await.unwrap().append(vec![
        object(json!({"uuid":"one","role":"user","content":"first","media":[{"id":media,"mime":"image/png","bytes":blob.len(),"width":1,"height":1}]})),
        object(json!({"uuid":"compact","role":"user","sender":"compaction","content":"summary","unzip_last_uuid":"one","usage_boundary_uuid":"two"})),
        object(json!({"uuid":"two","role":"assistant","parent_uuid":"compact","content_blocks":[{"type":"text","text":"answer draft"}]})),
        object(json!({"uuid":"terminal","role":"event","type":"done","parent_uuid":"two"})),
    ], &f.stop).await.unwrap();
    let original = std::fs::read(f.dir("fork-parent").join("history.jsonl")).unwrap();
    sessions.resume("fork-parent", None, &f.stop).await.unwrap();
    assert_eq!(
        sessions
            .fork("fork-parent", "terminal", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        sessions
            .fork("fork-parent", "absent", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    let (child, draft) = sessions.fork("fork-parent", "two", &f.stop).await.unwrap();
    assert_eq!(draft.as_deref(), Some("answer draft"));
    let rows = f.records(&*f.storage.file, &child).await;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["uuid"], "one");
    assert_eq!(rows[1]["unzip_last_uuid"], rows[0]["uuid"]);
    assert_eq!(rows[1]["usage_boundary_uuid"], rows[1]["uuid"]);
    let child_entry = f
        .storage
        .file
        .resolve(&child, &f.stop)
        .await
        .unwrap()
        .unwrap();
    let copied = f
        .storage
        .file
        .files(&child_entry, &f.stop)
        .await
        .unwrap()
        .read(media, &f.stop)
        .await
        .unwrap();
    assert_eq!(copied, Some(blob));
    let metadata = f
        .storage
        .file
        .metadata(&child_entry, &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(metadata["forked_from"], "fork-parent");
    assert!(!metadata.contains_key("parent_session_id") && !metadata.contains_key("tags"));
    let (current, draft) = sessions
        .fork("fork-parent", "current", &f.stop)
        .await
        .unwrap();
    assert_eq!(draft.as_deref(), Some(""));
    let all = f.records(&*f.storage.file, &current).await;
    assert_eq!(all.len(), 4);
    assert!(!all[2].contains_key("content") && !all[2].contains_key("reasoning_content"));
    assert_eq!(all[2]["parent_uuid"], all[1]["uuid"]);
    assert_eq!(all[3]["parent_uuid"], all[2]["uuid"]);
    assert_eq!(
        std::fs::read(f.dir("fork-parent").join("history.jsonl")).unwrap(),
        original
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn template_replacement_keeps_explicit_append_prompt_and_updates_effective_fields() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    sessions
        .create(
            CreateSession {
                session_id: Some("change".into()),
                agent: Some(crate::boundary::config::AgentOverrides {
                    append_system_prompt: Some("append preserved".into()),
                    ..Default::default()
                }),
                thinking: Some(true),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    let mut sub = f.sub(&sessions, "change").await;
    let invalid = SessionUpdate {
        agent: Some("alternate".into()),
        tools: Some(vec!["missing-tool".into()]),
        ..Default::default()
    };
    assert!(
        sessions
            .update(context("change", "invalid"), invalid, &f.stop)
            .await
            .is_err()
    );
    assert_eq!(
        sessions.info("change", &f.stop).await.unwrap()["template_name"],
        "default"
    );
    sessions
        .update(
            context("change", "replace"),
            SessionUpdate {
                agent: Some("alternate".into()),
                workspace: Some(f.root.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    let state = event_of(&mut sub, "session_state_changed").await;
    assert_eq!(state.fields["thinking"], false);
    assert_eq!(state.fields["reasoning_effort"], "medium");
    assert_eq!(state.fields["yolo"], true);
    assert_eq!(state.fields["model_id"], "two");
    turn(&f, &sessions, &mut sub, "change", "changed turn").await;
    {
        let requests = f.provider.0.lock().unwrap();
        let request = &requests[0];
        assert!(matches!(&request.snapshot.messages[0].content,
            ModelContent::System(prompt) if prompt.contains("prompt alternate") && prompt.contains("append preserved")));
        assert_eq!(request.model.model_id.as_deref(), Some("two"));
    }
    drop(sub);
    assert!(sessions.release("change", &f.stop).await.unwrap().0);
    assert_eq!(
        sessions
            .resume("change", None, &f.stop)
            .await
            .unwrap()
            .template_name
            .as_deref(),
        Some("alternate")
    );
    assert_eq!(
        sessions.info("change", &f.stop).await.unwrap()["workdir"],
        f.root.path().to_string_lossy().as_ref()
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn base_python_session_loads_and_round_trips_with_real_file_store() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let id = "python-import";
    f.storage.file.claim(id, &f.stop).await.unwrap();
    std::fs::write(
        f.dir(id).join("metadata.json"),
        include_bytes!("tests/fixtures/python-metadata.json"),
    )
    .unwrap();
    std::fs::write(
        f.dir(id).join("history.jsonl"),
        include_bytes!("tests/fixtures/python-history.jsonl"),
    )
    .unwrap();
    let original = std::fs::read(f.dir(id).join("history.jsonl")).unwrap();
    assert_eq!(
        sessions
            .list_row(id, &f.stop)
            .await
            .unwrap()
            .unwrap()
            .fields["model_name"],
        "probe/s2-storage"
    );
    sessions.resume(id, None, &f.stop).await.unwrap();
    let got = sessions.get(id, &f.stop).await.unwrap();
    assert!(
        got["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["role"] == "tool")
    );
    assert_eq!(
        sessions
            .status(id, &f.stop)
            .await
            .unwrap()
            .last_turn_subtype
            .as_deref(),
        Some("success")
    );
    let mut sub = f.sub(&sessions, id).await;
    turn(&f, &sessions, &mut sub, id, "continued after import").await;
    assert!(
        std::fs::read(f.dir(id).join("history.jsonl"))
            .unwrap()
            .starts_with(&original)
    );
    assert!(matches!(
        &f.provider.0.lock().unwrap()[0].snapshot.messages[3].content,
        ModelContent::Tool { .. }
    ));
    if let Some(destination) = std::env::var_os("S3_LIFECYCLE_BASE_EXPORT") {
        let destination = Path::new(&destination);
        std::fs::create_dir_all(destination).unwrap();
        for file in ["metadata.json", "history.jsonl"] {
            std::fs::copy(f.dir(id).join(file), destination.join(file)).unwrap();
        }
    }
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn lifecycle_guards_do_not_materialize_cold_sessions_or_move_conflicting_files() {
    let f = Fixture::open(
        json!({"sessions":{"eviction":{"idle_ttl_seconds":1000}, "archive":{"idle_days":0}}}),
    )
    .await;
    let sessions = f.sessions();
    f.claim(
        "cold",
        json!({"session_name":"cold", "last_interaction":"2000-01-01T00:00:00"}),
    )
    .await;
    let missing = sessions
        .aside(
            context("cold", "aside"),
            "cold aside".into(),
            f.stop.child_token(),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::NotFound);
    assert!(sessions.core.live("cold").is_none());
    assert!(sessions.archive_stale(&f.stop).await.unwrap().is_empty());
    assert_eq!(
        sessions.set_archived("cold", false, &f.stop).await.unwrap()["detail"],
        "not archived"
    );
    assert_eq!(
        sessions
            .set_archived("missing", false, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        sessions.cache("missing", 10, &f.stop).await.unwrap()["summary"]["calls"],
        0
    );
    f.create(&sessions, "untitled", None, None).await;
    assert_eq!(
        sessions
            .set_archived("untitled", true, &f.stop)
            .await
            .unwrap()["detail"],
        "nothing to archive"
    );
    assert!(sessions.evict_idle(&f.stop).await.unwrap().is_empty());
    f.create(&sessions, "ram", Some("Memory"), Some("memory"))
        .await;
    assert_eq!(
        sessions
            .set_archived("ram", true, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        sessions.release("ram", &f.stop).await.unwrap_err().kind,
        ErrorKind::Conflict
    );

    f.create(&sessions, "dupe", Some("Live copy"), None).await;
    let archive_dir = f.dir(".archive").join("dupe");
    std::fs::create_dir_all(&archive_dir).unwrap();
    std::fs::write(
        archive_dir.join("metadata.json"),
        br#"{"session_name":"Archived copy"}"#,
    )
    .unwrap();
    for desired in [false, true] {
        assert_eq!(
            sessions
                .set_archived("dupe", desired, &f.stop)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict
        );
        assert_eq!(
            sessions.info("dupe", &f.stop).await.unwrap()["session_name"],
            "Live copy"
        );
    }
    assert!(f.wake.0.lock().unwrap().is_empty());
    assert!(archive_dir.join("metadata.json").is_file());
    f.finish(sessions).await;
}

#[tokio::test]
async fn maintenance_flushes_dirty_metadata_and_keeps_uncertain_metadata_authoritative() {
    let f = Fixture::open(json!({"sessions":{"eviction":{"enabled":false}}})).await;
    let sessions = f.sessions();
    f.create(&sessions, "live", Some("Persistence"), None).await;
    let old = sessions.core.live("live").unwrap();
    let log = old.log.clone();
    {
        let mut state = old.state.lock().unwrap();
        state.usage.insert("tool_calls".into(), 7.into());
        state.dirty = true;
        state.usage_revision += 1;
    }
    assert!(sessions.evict_idle(&f.stop).await.unwrap().is_empty());
    sessions.flush_usage(&f.stop).await.unwrap();
    assert!(!old.state.lock().unwrap().dirty);
    let entry = f
        .storage
        .file
        .resolve("live", &f.stop)
        .await
        .unwrap()
        .unwrap();
    let mut authoritative = f
        .storage
        .file
        .metadata(&entry, &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(authoritative["usage"]["tool_calls"], 7);
    authoritative.insert("session_name".into(), "On disk".into());
    f.storage
        .file
        .save_metadata(&entry, authoritative, &f.stop)
        .await
        .unwrap();
    {
        let mut state = old.state.lock().unwrap();
        state.fenced = true;
        state.dirty = true;
    }
    assert_eq!(
        sessions.flush_usage(&f.stop).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert!(sessions.release("live", &f.stop).await.unwrap().0);
    assert!(
        log.append(vec![object(json!({"uuid":"late","role":"user"}))], &f.stop)
            .await
            .is_err()
    );
    assert_eq!(
        sessions
            .resume("live", None, &f.stop)
            .await
            .unwrap()
            .title
            .as_deref(),
        Some("On disk")
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn uncertain_or_failed_writes_do_not_publish_uncommitted_lifecycle_changes() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    f.create(&sessions, "failure", Some("before"), None).await;
    let live = sessions.core.live("failure").unwrap();
    let meta = f.dir("failure").join("metadata.json");
    let backup = f.dir("failure").join("metadata-backup");
    std::fs::rename(&meta, &backup).unwrap();
    std::fs::create_dir(&meta).unwrap();
    let template = SessionUpdate {
        agent: Some("alternate".into()),
        ..Default::default()
    };
    assert!(
        sessions
            .update(context("failure", "update"), template, &f.stop)
            .await
            .is_err()
    );
    assert_eq!(
        sessions.info("failure", &f.stop).await.unwrap()["template_name"],
        "default"
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        sessions
            .update(
                context("failure", "cancelled"),
                SessionUpdate {
                    title: Some("ignored".into()),
                    ..Default::default()
                },
                &cancelled
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    {
        let mut state = live.state.lock().unwrap();
        state.dirty = true;
    }
    let gate = live.gate.lock(&f.stop).await.unwrap();
    assert!(sessions.core.evict(live.clone(), "released").await.is_err());
    assert!(!live.state.lock().unwrap().closing);
    drop(gate);
    std::fs::remove_dir(&meta).unwrap();
    std::fs::rename(&backup, &meta).unwrap();
    sessions
        .update(
            context("failure", "title"),
            SessionUpdate {
                title: Some("after".into()),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    assert_eq!(
        sessions.info("failure", &f.stop).await.unwrap()["session_name"],
        "after"
    );
    let invalid = sessions
        .update(
            context("failure", "empty"),
            SessionUpdate::default(),
            &f.stop,
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.kind, ErrorKind::InvalidInput);
    f.finish(sessions).await;
}

#[test]
fn corrupt_fork_rows_skip_unknown_events_and_failed_tool_pairs() {
    let (kept, media) = remap(vec![
        object(
            json!({"uuid":"a","role":"assistant","content":"missing required blocks","tool_calls":[{"id":"bad"}]}),
        ),
        object(json!({"uuid":"b","role":"tool","tool_call_id":"bad"})),
        object(json!({"uuid":"c","role":"event","type":"future-event"})),
        object(json!({"uuid":"d","role":"unsupported"})),
        object(
            json!({"uuid":"e","role":"user","parent_uuid":"d","media":[{"id":"first","mime":"image/png","bytes":1,"width":1,"height":1}]}),
        ),
        object(
            json!({"uuid":"f","role":"assistant","parent_uuid":"e","content_blocks":[{"type":"tool_use", "id":"valid", "name":"name", "input":{"null":null}}]}),
        ),
        object(
            json!({"uuid":"g","role":"tool","parent_uuid":"f","tool_call_id":"valid", "media":[{"id":"first","mime":"image/png","bytes":1,"width":1,"height":1}]}),
        ),
    ]);
    assert!(fork_readable(&object(
        json!({"uuid":"empty","role":"assistant"})
    )));
    assert!(!fork_readable(&object(
        json!({"role":"assistant","content":null,"content_blocks":[]})
    )));
    assert!(!fork_readable(&object(
        json!({"role":"assistant","content_blocks":[{"type":"text","text":true}]})
    )));
    assert!(!fork_readable(&object(
        json!({"role":"event","type":"compact_done","original_tokens":1})
    )));
    assert_eq!(kept.len(), 3);
    assert!(!kept[0].contains_key("parent_uuid"));
    assert_eq!(kept[2]["parent_uuid"], kept[1]["uuid"]);
    assert_eq!(kept[1]["content_blocks"][0]["input"]["null"], Value::Null);
    assert_eq!(media, HashSet::from(["first".to_owned()]));
}

#[tokio::test]
async fn rewind_rejects_missing_or_cyclic_parents_and_event_targets() {
    let f = Fixture::open(json!({})).await;
    let entry = f.claim("broken", json!({"session_name":"broken"})).await;
    let log = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    log.append(vec![
        object(json!({"uuid":"missing-parent","role":"user","content":"missing","parent_uuid":"absent"})),
        object(json!({"uuid":"cycle","role":"event","type":"done","parent_uuid":"cycle"})),
        object(json!({"uuid":"cyclic-target","role":"user","content":"cycle","parent_uuid":"cycle"})),
    ], &f.stop).await.unwrap();
    let (history, _) =
        history::History::load(log.records(f.stop.child_token()).await.unwrap(), &f.stop)
            .await
            .unwrap();
    for target in ["no-target", "missing-parent", "cyclic-target", "cycle"] {
        assert_eq!(
            rewind_node(&history, target).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
    }
    f.storage.shutdown.shutdown().await.unwrap();
}

#[test]
fn metadata_preserves_legacy_model_meaning_and_validates_mutations() {
    let config = Config(Document::new());
    let mut meta = object(
        json!({"model_id":"removed","model_name":"model-two","provider_name":"probe","tools":["Bash"],"yolo":true}),
    );
    let (name, settings) =
        metadata::template_settings(&config, Some("removed-template"), &meta, true).unwrap();
    assert_eq!(name, "default");
    assert_eq!(settings.model.model_id.as_deref(), Some("two"));
    assert_eq!(settings.tool_refs, ["Bash"]);
    assert!(settings.yolo);
    meta.insert("provider_name".into(), "removed".into());
    let (_, settings) = metadata::template_settings(&config, None, &meta, true).unwrap();
    assert_eq!(settings.model.model_id.as_deref(), Some("one"));
    assert_eq!(
        metadata::template_settings(&config, Some("removed-template"), &meta, false)
            .err()
            .unwrap()
            .kind,
        ErrorKind::NotFound
    );
    metadata::overrides(
        &config,
        &mut meta,
        crate::boundary::config::AgentOverrides {
            model_id: Some("two".into()),
            system_prompt: Some("explicit".into()),
            append_system_prompt: Some("append".into()),
            tools: Some(vec!["Read".into()]),
            max_turns: Some(3),
            effort: Some("high".into()),
            yolo: Some(false),
        },
        true,
    )
    .unwrap();
    let (_, configured) = metadata::template_settings(&config, None, &meta, true).unwrap();
    assert_eq!(configured.system_prompt, "explicit");
    assert_eq!(configured.append_system_prompt.as_deref(), Some("append"));
    assert_eq!(configured.tool_refs, ["Read"]);
    assert_eq!(configured.max_turns, Some(3));
    assert_eq!(configured.reasoning_effort.as_deref(), Some("high"));
    assert!(!configured.yolo);
    let before = meta.clone();
    let invalid_override = crate::boundary::config::AgentOverrides {
        model_id: Some("missing".into()),
        ..Default::default()
    };
    assert!(metadata::overrides(&config, &mut meta, invalid_override, true).is_err());
    assert_eq!(meta, before);
    assert_eq!(
        metadata::title_line("\r\n\u{2028}first  words\rignored").as_deref(),
        Some("first words")
    );
    assert_eq!(
        metadata::activity_time("custom", &object(json!({"last_interaction":0}))),
        Some(0.0)
    );
    assert_eq!(
        metadata::activity_time(
            "custom",
            &object(json!({"last_interaction":"1970-01-01T00:00:00Z"}))
        ),
        Some(0.0)
    );
    let mut metadata =
        object(json!({"tags":["stale"],"tag_meta":{"stale":{"added_at":"stamp","extra":1}}}));
    let (unchanged, mutated) =
        metadata::apply_tags("x", &mut metadata, vec!["stale".into()], vec![]).unwrap();
    assert!(!mutated);
    assert_eq!(unchanged["tag_meta"], json!({"stale":{"added_at":"stamp"}}));
    let (cleared, mutated) =
        metadata::apply_tags("x", &mut metadata, vec![], vec!["stale".into()]).unwrap();
    assert!(mutated && !metadata.contains_key("tags") && !metadata.contains_key("tag_meta"));
    assert_eq!(cleared["removed"], json!(["stale"]));
    let many = (0..65).map(|i| format!("tag-{i}")).collect();
    assert!(metadata::apply_tags("x", &mut metadata, many, vec![]).is_err());
}

struct Faults {
    block_rewind_aux: Mutex<Option<PathBuf>>,
    hold_preparing: AtomicBool,
    preparing_started: tokio::sync::Notify,
    resume_preparing: tokio::sync::Notify,
    fail_open: AtomicBool,
    fail_close: AtomicBool,
    fail_restore_settings: AtomicBool,
    compact_mode: std::sync::atomic::AtomicU8,
    compact_started: tokio::sync::Notify,
    aside_started: tokio::sync::Notify,
    hold_aside_settlement: AtomicBool,
    aside_cancelled: tokio::sync::Semaphore,
    finish_aside: tokio::sync::Semaphore,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            block_rewind_aux: Default::default(),
            hold_preparing: Default::default(),
            preparing_started: Default::default(),
            resume_preparing: Default::default(),
            fail_open: Default::default(),
            fail_close: Default::default(),
            fail_restore_settings: Default::default(),
            compact_mode: Default::default(),
            compact_started: Default::default(),
            aside_started: Default::default(),
            hold_aside_settlement: Default::default(),
            aside_cancelled: tokio::sync::Semaphore::new(0),
            finish_aside: tokio::sync::Semaphore::new(0),
        }
    }
}

struct ControlledFactory {
    inner: Arc<dyn AgentFactory>,
    faults: Arc<Faults>,
}

struct ControlledAgent {
    inner: Box<dyn Agent>,
    faults: Arc<Faults>,
}

#[async_trait]
impl AgentFactory for ControlledFactory {
    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        assert_eq!(request.purpose.as_deref(), Some("btw"));
        self.faults.aside_started.notify_one();
        cancel.cancelled().await;
        if self.faults.hold_aside_settlement.load(Ordering::Acquire) {
            self.faults.aside_cancelled.add_permits(1);
            self.faults.finish_aside.acquire().await.unwrap().forget();
        }
        Err(error(
            ErrorKind::Cancelled,
            "aside cancelled after entering agent",
        ))
    }
    async fn open(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>> {
        if self.faults.fail_open.swap(false, Ordering::AcqRel) {
            return Err(error(ErrorKind::Unavailable, "agent could not reopen"));
        }
        let history = session.history.clone();
        let inner = self.inner.open(session, cancel).await?;
        let blocked = self.faults.block_rewind_aux.lock().unwrap().take();
        if let Some(blocked) = blocked {
            history.delete_aux("pending_compact", cancel).await?;
            std::fs::create_dir(blocked).unwrap();
        }
        Ok(Box::new(ControlledAgent {
            inner,
            faults: self.faults.clone(),
        }))
    }
}

#[async_trait]
impl Agent for ControlledAgent {
    fn control(&self) -> Arc<dyn AgentControl> {
        self.inner.control()
    }
    async fn configure(
        &mut self,
        settings: AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if settings.model.model_id.as_deref() == Some("one")
            && self.faults.fail_restore_settings.load(Ordering::Acquire)
        {
            return Err(error(
                ErrorKind::Unavailable,
                "previous settings could not be reinstalled",
            ));
        }
        self.inner.configure(settings, cancel).await
    }
    async fn run_turn(
        &mut self,
        input: TurnInput,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        if self.faults.hold_preparing.swap(false, Ordering::AcqRel) {
            self.faults.preparing_started.notify_one();
            tokio::select! {
                () = self.faults.resume_preparing.notified() => {},
                () = cancel.cancelled() => return Ok(TurnOutcome::Interrupted),
            }
        }
        self.inner.run_turn(input, cancel).await
    }
    async fn compact(
        &mut self,
        _: RequestContext,
        _: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Document> {
        match self.faults.compact_mode.load(Ordering::Acquire) {
            1 => Ok(object(json!({"original_tokens":31}))),
            2 => Ok(object(json!({"original_tokens":31,"compressed_tokens":12}))),
            _ => {
                self.faults.compact_started.notify_one();
                cancel.cancelled().await;
                Err(error(
                    ErrorKind::Cancelled,
                    "compaction cancelled after entering agent",
                ))
            }
        }
    }
    async fn close(self: Box<Self>) -> Result<()> {
        self.inner.close().await?;
        if self.faults.fail_close.swap(false, Ordering::AcqRel) {
            return Err(error(ErrorKind::Unavailable, "agent close failed"));
        }
        Ok(())
    }
}

fn controlled(f: &Fixture) -> (Arc<Sessions>, Arc<Faults>) {
    let faults = Arc::new(Faults::default());
    (
        f.sessions_with_agents(Arc::new(ControlledFactory {
            inner: f.agents.clone(),
            faults: faults.clone(),
        })),
        faults,
    )
}

#[tokio::test]
async fn compact_and_aside_hold_their_slots_until_actual_cancellation_settles() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "control", Some("control"), None).await;
    let aside_token = f.stop.child_token();
    let aside = tokio::spawn({
        let sessions = sessions.clone();
        let token = aside_token.clone();
        async move {
            sessions
                .aside(context("control", "aside"), "question".into(), token)
                .await
        }
    });
    faults.aside_started.notified().await;
    assert_eq!(
        sessions
            .aside(
                context("control", "aside"),
                "second".into(),
                f.stop.child_token()
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(
        sessions.release("control", &f.stop).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    aside_token.cancel();
    assert_eq!(aside.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        sessions
            .aside(context("control", "id"), " ".into(), f.stop.child_token())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(
        sessions
            .aside(
                context("control", "bad id"),
                "question".into(),
                f.stop.child_token()
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );

    let compact_token = f.stop.child_token();
    let compact = tokio::spawn({
        let sessions = sessions.clone();
        let token = compact_token.clone();
        async move {
            sessions
                .compact(context("control", "compact"), None, &token)
                .await
        }
    });
    faults.compact_started.notified().await;
    assert_eq!(
        sessions
            .compact(context("control", "second"), None, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        sessions
            .rewind(context("control", "current"), "current", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        sessions.release("control", &f.stop).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    compact_token.cancel();
    assert_eq!(
        compact.await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    faults.compact_mode.store(1, Ordering::Release);
    assert_eq!(
        sessions
            .compact(context("control", "bad-count"), None, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Internal
    );
    faults.compact_mode.store(2, Ordering::Release);
    let mut sub = f.sub(&sessions, "control").await;
    assert_eq!(
        sessions
            .compact(context("control", "good"), None, &f.stop)
            .await
            .unwrap(),
        object(json!({"original_tokens":31,"compressed_tokens":12}))
    );
    assert!(event_of(&mut sub, "compact_done").await.uuid.is_some());
    assert_eq!(
        event_of(&mut sub, "context_stats").await.fields["context_window_tokens"],
        80_000
    );
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn failed_reopen_preserves_the_durable_tip_and_allows_a_later_rewind() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "rewind", None, None).await;
    let mut sub = f.sub(&sessions, "rewind").await;
    turn(&f, &sessions, &mut sub, "rewind", "first question").await;
    let branches = sessions.branches("rewind", &f.stop).await.unwrap();
    let first = branches["targets"][0]["uuid"].as_str().unwrap();
    let path = f.dir("rewind").join("history.jsonl");
    let before = std::fs::read(&path).unwrap();
    faults.fail_open.store(true, Ordering::Release);
    let failure = sessions
        .rewind(context("rewind", "failed"), first, &f.stop)
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(
        !sessions
            .core
            .live("rewind")
            .unwrap()
            .state
            .lock()
            .unwrap()
            .fenced
    );
    assert_eq!(
        sessions
            .rewind(context("rewind", "retry"), first, &f.stop)
            .await
            .unwrap()
            .as_deref(),
        Some("first question")
    );
    assert_eq!(
        event_of(&mut sub, "sync_session").await.fields["draft"],
        "first question"
    );
    drop(sub);
    assert!(sessions.release("rewind", &f.stop).await.unwrap().0);
    sessions.resume("rewind", None, &f.stop).await.unwrap();
    let view = sessions.get("rewind", &f.stop).await.unwrap();
    assert_eq!(view["messages"][0]["content"], "[rewind_to_root]");
    f.finish(sessions).await;
}

#[tokio::test]
async fn running_turn_blocks_history_change_and_release_while_read_refresh_stays_available() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    f.create(&sessions, "running", None, None).await;
    f.provider.1.store(true, Ordering::Release);
    let mut sub = f.sub(&sessions, "running").await;
    sessions
        .post(
            InboundMessage {
                context: context("running", "run"),
                content: "running".into(),
                media: Vec::new(),
                origin_session_id: None,
                sender: None,
                tool_call_id: None,
            },
            &f.stop,
        )
        .await
        .unwrap();
    f.provider.2.notified().await;
    let working = sessions
        .list(
            SessionListFilter {
                statuses: Some(vec![SessionStatus::Working]),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    assert_eq!(working[0].fields["status"], "working");
    let branches = sessions.branches("running", &f.stop).await.unwrap();
    let first = branches["targets"][0]["uuid"].as_str().unwrap();
    assert_eq!(
        sessions
            .rewind(context("running", "actual"), first, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert!(
        sessions
            .rewind(context("running", "refresh"), "current", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        event_of(&mut sub, "sync_session").await.fields["status"],
        "working"
    );
    let update = SessionUpdate {
        thinking: Some(true),
        ..Default::default()
    };
    assert_eq!(
        sessions
            .update(context("running", "update"), update, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(
        sessions.release("running", &f.stop).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    sessions.interrupt("running", &f.stop).await.unwrap();
    event_of(&mut sub, "interrupted").await;
    f.provider.1.store(false, Ordering::Release);
    turn(&f, &sessions, &mut sub, "running", "replacement prompt").await;
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn rewind_commits_past_two_million_rows_and_cold_open_preserves_the_new_root() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let id = "long-history";
    let entry = f.claim(id, json!({"session_name":"long history"})).await;
    let log = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let detached = object(json!({"role":"system","content":"old detached record"}));
    for _ in 0..39 {
        log.append(vec![detached.clone(); 50_000], &f.stop)
            .await
            .unwrap();
    }
    let mut records = vec![detached; 49_998];
    records.extend([
        object(json!({"role":"user","uuid":"base","content":"retained parent"})),
        object(json!({"role":"user","uuid":"target","parent_uuid":"base","content":"draft text"})),
    ]);
    log.append(records, &f.stop).await.unwrap();
    sessions.resume(id, None, &f.stop).await.unwrap();
    let mut watch = f.sub(&sessions, id).await;
    event_of(&mut watch, "context_stats").await;
    let history = f.dir(id).join("history.jsonl");
    let before = tokio::fs::read(&history).await.unwrap();
    assert_eq!(
        before.iter().filter(|&&byte| byte == b'\n').count(),
        2_000_000
    );
    let draft = sessions
        .rewind(context(id, "large-rewind"), "target", &f.stop)
        .await
        .unwrap();
    assert_eq!(draft.as_deref(), Some("draft text"));
    let after = tokio::fs::read(&history).await.unwrap();
    assert_eq!(&after[..before.len()], before.as_slice());
    let suffix = &after[before.len()..];
    assert_eq!(suffix.iter().filter(|&&byte| byte == b'\n').count(), 1);
    let rewound: Value = serde_json::from_slice(suffix).unwrap();
    let root = rewound["uuid"].as_str().unwrap();
    assert_ne!(root, "base");
    assert_ne!(root, "target");
    assert_eq!(rewound["usage_boundary_uuid"], root);
    assert!(rewound.get("parent_uuid").is_none());
    assert_eq!(rewound["content"], "retained parent");
    for kind in ["context_stats", "sync_session", "branch_targets"] {
        let frame = watch.events.next().await.unwrap().unwrap();
        assert_eq!(frame.kind, kind);
        assert_eq!(frame.request_id, "large-rewind");
        if kind == "sync_session" {
            assert_eq!(frame.fields["draft"], "draft text");
            assert_eq!(frame.fields["messages"][0]["uuid"], root);
        }
    }
    drop(watch);
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    assert!(sessions.core.live(id).is_none());
    sessions.resume(id, None, &f.stop).await.unwrap();
    let restored = sessions.get(id, &f.stop).await.unwrap();
    let messages = restored["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["uuid"], root);
    assert_eq!(messages[0]["content"], "retained parent");
    let mut watch = f.sub(&sessions, id).await;
    turn(&f, &sessions, &mut watch, id, "after rewind").await;
    let data = tokio::fs::read(&history).await.unwrap();
    assert_eq!(&data[..after.len()], after.as_slice());
    let first: Value = serde_json::from_slice(
        data[after.len()..]
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["parent_uuid"], root);
    assert_eq!(first["content"], "after rewind");
    f.finish(sessions).await;
}

#[tokio::test]
async fn committed_archive_notifies_and_revokes_wake_despite_later_read_overload() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions_with_store(
        f.agents.clone(),
        Arc::new(storage_adapter::TestStore(
            f.storage.file.clone(),
            f.archive_fault.clone(),
        )),
    );
    let id = "archived-after-rename";
    f.claim(id, json!({"session_name":"archive this"})).await;
    let mut watch = sessions.watch_list(f.stop.child_token()).await.unwrap();
    assert_eq!(watch.rows[0].id, id);
    f.archive_fault.store(1, Ordering::Release);
    let report = sessions.set_archived(id, true, &f.stop).await.unwrap();
    assert_eq!(report["changed"], true);
    assert_eq!(
        f.storage
            .file
            .resolve(id, &f.stop)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Archived
    );
    assert!(
        matches!(watch.changes.next().await.unwrap().unwrap(), SessionListChange::Changed(changed) if changed == id)
    );
    assert!(matches!(
        watch.changes.next().await.unwrap().unwrap(),
        SessionListChange::ArchiveChanged
    ));
    assert_eq!(f.wake.0.lock().unwrap().as_slice(), [id]);
    let read = sessions.list_row(id, &f.stop).await;
    assert!(matches!(read, Err(err) if err.kind == ErrorKind::Overloaded));
    assert!(sessions.list_row(id, &f.stop).await.unwrap().is_none());
    assert_eq!(
        sessions.set_archived(id, true, &f.stop).await.unwrap()["changed"],
        false
    );
    assert_eq!(f.wake.0.lock().unwrap().as_slice(), [id]);
    f.finish(sessions).await;
}

#[tokio::test]
async fn committed_archive_retries_wake_settlement_before_reporting_success() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let sid = "wake-needs-settlement";
    f.claim(sid, json!({"session_name":"archive me"})).await;
    f.wake.1.store(true, Ordering::Release);
    let failure = sessions.set_archived(sid, true, &f.stop).await.unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert!(failure.detail.contains("archive committed"));
    assert!(f.wake.0.lock().unwrap().is_empty());
    assert_eq!(
        f.storage
            .file
            .resolve(sid, &f.stop)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Archived
    );
    for _ in 0..2 {
        assert_eq!(
            sessions.set_archived(sid, true, &f.stop).await.unwrap()["changed"],
            false
        );
    }
    assert_eq!(f.wake.0.lock().unwrap().as_slice(), [sid]);
    f.finish(sessions).await;
}

#[tokio::test]
async fn template_close_failure_signals_a_fence_and_title_updates_accept_base_values() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "control", Some("before"), None).await;
    let mut sub = f.sub(&sessions, "control").await;
    for title in [String::new(), "x".repeat(101)] {
        sessions
            .update(
                context("control", "title"),
                SessionUpdate {
                    title: Some(title.clone()),
                    ..Default::default()
                },
                &f.stop,
            )
            .await
            .unwrap();
        assert_eq!(
            sessions.info("control", &f.stop).await.unwrap()["session_name"],
            title
        );
        assert_eq!(
            event_of(&mut sub, "session_state_changed").await.fields["title"],
            title
        );
    }
    faults.fail_close.store(true, Ordering::Release);
    sessions
        .update(
            context("control", "change"),
            SessionUpdate {
                agent: Some("alternate".into()),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .unwrap();
    assert!(
        event_of(&mut sub, "notice").await.fields["message"]
            .as_str()
            .unwrap()
            .contains("suspended")
    );
    assert!(
        sessions
            .core
            .live("control")
            .unwrap()
            .state
            .lock()
            .unwrap()
            .fenced
    );
    drop(sub);
    assert!(sessions.release("control", &f.stop).await.unwrap().0);
    assert_eq!(
        sessions
            .resume("control", None, &f.stop)
            .await
            .unwrap()
            .template_name
            .as_deref(),
        Some("alternate")
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn prepared_rewind_history_is_read_only_until_activation_and_tracks_following_writes() {
    let f = Fixture::open(json!({})).await;
    let entry = f
        .claim("prepared", json!({"session_name":"Prepared"}))
        .await;
    let base = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let pending = rewind::PreparedRewind::new(
        base.clone(),
        object(json!({"uuid":"new","role":"system"})).into(),
    );
    assert_eq!(
        pending
            .records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        1
    );
    assert_eq!(
        base.records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        0
    );
    assert!(
        pending
            .read_aux("scratch", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        pending
            .write_aux("scratch", Document::new(), &f.stop)
            .await
            .is_err()
    );
    assert!(pending.delete_aux("scratch", &f.stop).await.is_err());
    assert!(pending.seal().await.is_err());
    assert!(pending.append(vec![], &f.stop).await.is_err());
    base.write_aux(
        "pending_compact",
        object(json!({"end_uuid":"old-tip"})),
        &f.stop,
    )
    .await
    .unwrap();
    pending
        .delete_aux("pending_compact", &f.stop)
        .await
        .unwrap();
    assert!(
        pending
            .read_aux("pending_compact", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        base.read_aux("pending_compact", &f.stop)
            .await
            .unwrap()
            .is_some()
    );
    pending.commit().await.unwrap().finish().await.unwrap();
    assert!(
        base.read_aux("pending_compact", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    pending
        .append(vec![object(json!({"uuid":"next","role":"user"}))], &f.stop)
        .await
        .unwrap();
    pending
        .write_aux("scratch", object(json!({"ok":true})), &f.stop)
        .await
        .unwrap();
    assert!(base.read_aux("scratch", &f.stop).await.unwrap().is_some());
    pending.delete_aux("scratch", &f.stop).await.unwrap();
    assert_eq!(
        pending
            .records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        2
    );
    pending.seal().await.unwrap();
    assert!(base.append(vec![Document::new()], &f.stop).await.is_err());
    f.storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_resume_overrides_and_preview_titles_follow_durable_session_fields() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let entry = f
        .claim("image-only", json!({"tag_meta":{"x":{}},"tags":["x"]}))
        .await;
    let media = json!([{"id":"32", "mime":"image/png", "bytes":1,"width":1,"height":1}]);
    f.storage
        .file
        .open_log(&entry, &f.stop)
        .await
        .unwrap()
        .append(
            vec![object(
                json!({"uuid":"only-image","role":"user","content":"","media":media}),
            )],
            &f.stop,
        )
        .await
        .unwrap();
    let row = sessions
        .list_row("image-only", &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.fields["name"], "[image message]");
    assert_eq!(row.fields["tag_meta"]["x"], json!({"added_at":null}));
    sessions
        .resume(
            "image-only",
            Some(crate::boundary::config::AgentOverrides {
                model_id: Some("two".into()),
                effort: Some("high".into()),
                tools: Some(vec!["Read".into()]),
                ..Default::default()
            }),
            &f.stop,
        )
        .await
        .unwrap();
    let info = sessions.info("image-only", &f.stop).await.unwrap();
    assert_eq!(info["model_id"], "two");
    assert_eq!(info["reasoning_effort"], "high");
    assert_eq!(info["tools"], json!(["Read"]));
    sessions
        .tag("image-only", vec!["new".into()], vec![], &f.stop)
        .await
        .unwrap();
    let meta = f
        .storage
        .file
        .metadata(&entry, &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta["tag_meta"]["x"], json!({}));
    assert!(meta["tag_meta"]["new"]["added_at"].is_string());
    assert_eq!(
        sessions.cache("image-only", 2, &f.stop).await.unwrap()["summary"]["calls"],
        0
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn known_metadata_failure_and_failed_restore_fence_changes_until_resume() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "restore-settings", Some("Before"), None)
        .await;
    let directory = f.dir("restore-settings");
    let metadata = directory.join("metadata.json");
    let backup = directory.join("metadata.before");
    std::fs::rename(&metadata, &backup).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    faults.fail_restore_settings.store(true, Ordering::Release);
    let updated = sessions
        .update(
            context("restore-settings", "new-model"),
            SessionUpdate {
                model_id: Some("two".into()),
                reasoning_effort: Some("low".into()),
                ..Default::default()
            },
            &f.stop,
        )
        .await;
    assert!(updated.is_err());
    assert!(
        sessions
            .core
            .live("restore-settings")
            .unwrap()
            .state
            .lock()
            .unwrap()
            .fenced
    );
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(&backup, &metadata).unwrap();
    assert!(
        sessions
            .release("restore-settings", &f.stop)
            .await
            .unwrap()
            .0
    );
    sessions
        .resume("restore-settings", None, &f.stop)
        .await
        .unwrap();
    assert_eq!(
        sessions.info("restore-settings", &f.stop).await.unwrap()["model_id"],
        "one"
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn compact_report_failure_is_visible_without_claiming_a_durable_event() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "report", Some("Report"), None).await;
    let mut sub = f.sub(&sessions, "report").await;
    std::fs::create_dir(f.dir("report").join("history.jsonl")).unwrap();
    faults.compact_mode.store(2, Ordering::Release);
    assert_eq!(
        sessions
            .compact(context("report", "report"), None, &f.stop)
            .await
            .unwrap(),
        object(json!({"original_tokens":31,"compressed_tokens":12}))
    );
    assert!(
        event_of(&mut sub, "notice").await.fields["message"]
            .as_str()
            .unwrap()
            .contains("could not be saved")
    );
    assert!(event_of(&mut sub, "compact_done").await.uuid.is_none());
    std::fs::remove_dir(f.dir("report").join("history.jsonl")).unwrap();
    assert!(
        sessions
            .core
            .live("report")
            .unwrap()
            .state
            .lock()
            .unwrap()
            .compact
            .is_none()
    );
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn interrupt_waits_for_two_registered_asides_to_settle() {
    interrupt_with_pending_asides(false).await;
    interrupt_with_pending_asides(true).await;
}

async fn interrupt_with_pending_asides(active_turn: bool) {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    f.create(&sessions, "controls", Some("Controls"), None)
        .await;
    let mut watch = f.sub(&sessions, "controls").await;
    if active_turn {
        f.provider.1.store(true, Ordering::Release);
        sessions
            .post(
                InboundMessage {
                    context: context("controls", "active"),
                    content: "working".into(),
                    media: Vec::new(),
                    tool_call_id: None,
                    origin_session_id: None,
                    sender: None,
                },
                &f.stop,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), f.provider.2.notified())
            .await
            .unwrap();
    }
    faults.hold_aside_settlement.store(true, Ordering::Release);
    let mut pending = Vec::new();
    for id in ["first", "second"] {
        let owner = sessions.clone();
        let token = f.stop.child_token();
        pending.push(tokio::spawn(async move {
            owner
                .aside(context("controls", id), "question".into(), token)
                .await
        }));
        tokio::time::timeout(Duration::from_secs(5), faults.aside_started.notified())
            .await
            .unwrap();
    }
    let interrupt = tokio::spawn({
        let owner = sessions.clone();
        let token = f.stop.child_token();
        async move { owner.interrupt("controls", &token).await }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        faults.aside_cancelled.acquire_many(2),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    assert!(!interrupt.is_finished());
    let before = std::fs::read_to_string(f.dir("controls").join("history.jsonl"));
    if active_turn {
        assert!(!before.unwrap().contains("\"type\":\"interrupted\""));
    } else {
        assert_eq!(before.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
    assert_eq!(
        sessions
            .release("controls", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    faults.finish_aside.add_permits(2);
    for task in pending {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
    }
    tokio::time::timeout(Duration::from_secs(5), interrupt)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let interrupted = event_of(&mut watch, "interrupted").await;
    assert!(interrupted.uuid.is_some());
    drop(watch);
    assert!(sessions.release("controls", &f.stop).await.unwrap().0);
    f.finish(sessions).await;
}

#[tokio::test]
async fn cold_writes_keep_the_confirmed_store_boundary_after_acknowledgement_loss() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions_with_store(
        f.agents.clone(),
        Arc::new(storage_adapter::TestStore(
            f.storage.file.clone(),
            f.archive_fault.clone(),
        )),
    );
    let cold = "cold-tag-ack";
    f.claim(cold, json!({"session_name":"Cold tags"})).await;
    f.archive_fault.store(5, Ordering::Release);
    assert_eq!(
        sessions
            .tag(cold, vec!["definite".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    assert!(
        sessions
            .tag(cold, vec!["definite".into()], vec![], &f.stop)
            .await
            .is_ok()
    );
    f.archive_fault.store(4, Ordering::Release);
    assert_eq!(
        sessions
            .tag(cold, vec!["unknown".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let bytes = std::fs::read(f.dir(cold).join("metadata.json")).unwrap();
    assert_eq!(
        sessions
            .tag(cold, vec!["second".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .set_archived(cold, true, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        std::fs::read(f.dir(cold).join("metadata.json")).unwrap(),
        bytes
    );
    assert!(sessions.core.live(cold).is_none());

    let created = "unregistered-ack";
    f.archive_fault.store(4, Ordering::Release);
    let create = || CreateSession {
        session_id: Some(created.into()),
        title: Some("uncertain create".into()),
        ..Default::default()
    };
    assert_eq!(
        sessions.create(create(), &f.stop).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    assert!(sessions.core.live(created).is_none());
    assert_eq!(
        sessions
            .tag(created, vec!["blocked".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.create(create(), &f.stop).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    let mut adopt = create();
    adopt.tags.push("blocked".into());
    assert_eq!(
        sessions.create(adopt, &f.stop).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .fork(created, "current", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .rewind(context(created, "rewind"), "current", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );

    let restored = "restore-ack";
    f.claim(restored, json!({"session_name":"Restore"})).await;
    sessions
        .set_archived(restored, true, &f.stop)
        .await
        .unwrap();
    f.archive_fault.store(6, Ordering::Release);
    assert_eq!(
        sessions
            .set_archived(restored, false, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert!(f.dir(restored).join("metadata.json").is_file());
    assert_eq!(
        sessions
            .set_archived(restored, false, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .tag(restored, vec!["blocked".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .resume(restored, None, &f.stop)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    let refresh = "restore-activity-ack";
    f.claim(refresh, json!({"session_name":"Refresh"})).await;
    sessions.set_archived(refresh, true, &f.stop).await.unwrap();
    f.archive_fault.store(4, Ordering::Release);
    assert_eq!(
        sessions
            .set_archived(refresh, false, &f.stop)
            .await
            .unwrap()["changed"],
        true
    );
    assert!(
        f.dir(refresh)
            .join("owner_metadata_uncertain.json")
            .is_file()
    );
    assert_eq!(
        sessions
            .tag(refresh, vec!["blocked".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.shutdown().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    f.storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_resume_aligns_a_reidentified_model_and_keeps_unidentified_records() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    for (sid, name, expected) in [
        ("reidentified", "model-two", "two"),
        ("unidentified", "old-model", "removed"),
    ] {
        let entry = f.claim(sid, json!({"session_name":"Old model","model_id":"removed","model_name":name,"provider_name":"probe"})).await;
        sessions.resume(sid, None, &f.stop).await.unwrap();
        let meta = f
            .storage
            .file
            .metadata(&entry, &f.stop)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta["model_id"], expected);
        assert_eq!(meta["model_name"], name);
        let live = sessions.info(sid, &f.stop).await.unwrap();
        assert_eq!(live["model"], name);
        assert_eq!(
            live["model_id"],
            if expected == "removed" {
                Value::Null
            } else {
                json!(expected)
            }
        );
    }
    f.finish(sessions).await;
}

#[tokio::test]
async fn native_fork_and_rewind_do_not_replay_batches_with_lost_acknowledgement() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions_with_store(
        f.agents.clone(),
        Arc::new(storage_adapter::TestStore(
            f.storage.file.clone(),
            f.archive_fault.clone(),
        )),
    );
    let id = "source";
    f.create(&sessions, id, Some("Source"), None).await;
    let mut sub = f.sub(&sessions, id).await;
    turn(&f, &sessions, &mut sub, id, "original").await;
    drop(sub);
    let committed = f.records(&*f.storage.file, id).await;
    let user = committed
        .iter()
        .find(|record| record["role"] == "user")
        .unwrap();
    let target = user["uuid"].as_str().unwrap();

    f.archive_fault.store(7, Ordering::Release);
    assert_eq!(
        sessions
            .fork(id, "current", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let child = std::fs::read_dir(f.dir(id).parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.path().join("owner_history_uncertain.json").is_file())
        .unwrap();
    let child_id = child.file_name().into_string().unwrap();
    assert!(child.path().join("history.jsonl").is_file());
    assert!(sessions.core.live(&child_id).is_none());
    sessions.resume(&child_id, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.get(&child_id, &f.stop).await.unwrap()["messages"],
        json!([])
    );
    assert_eq!(
        sessions
            .fork(&child_id, "current", &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions
            .tag(&child_id, vec!["blocked".into()], vec![], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );

    f.archive_fault.store(7, Ordering::Release);
    let before = sessions.get(id, &f.stop).await.unwrap();
    assert_eq!(
        sessions
            .rewind(context(id, "rewind"), target, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.get(id, &f.stop).await.unwrap()["messages"],
        before["messages"]
    );
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.get(id, &f.stop).await.unwrap()["messages"],
        before["messages"]
    );
    assert!(sessions.fork(id, "current", &f.stop).await.is_err());
    f.finish(sessions).await;
}

#[tokio::test]
async fn fork_uses_the_latest_model_binding_without_reconfiguring_the_live_source() {
    struct ConfigGeneration(Mutex<Arc<Config>>);
    impl ConfigSource for ConfigGeneration {
        fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    let f = Fixture::open(json!({})).await;
    let config = Arc::new(ConfigGeneration(Mutex::new(f.config.clone())));
    let sessions = crate::session::new(SessionDependencies {
        file_store: f.storage.file.clone(),
        memory_store: f.storage.memory.clone(),
        config: config.clone(),
        agents: f.agents.clone(),
        memory: None,
        cache: provider::cache_ledger(f.storage.db.clone()),
        wake: f.wake.clone(),
    })
    .unwrap();
    let source = "frozen-source";
    f.create(&sessions, source, Some("Old live source"), None)
        .await;
    let mut sub = f.sub(&sessions, source).await;
    turn(&f, &sessions, &mut sub, source, "old model").await;
    *config.0.lock().unwrap() = Arc::new(Config(object(json!({"renamed_model":"renamed-one"}))));
    let (child, _) = sessions.fork(source, "current", &f.stop).await.unwrap();
    assert_eq!(
        sessions.info(source, &f.stop).await.unwrap()["model"],
        "model-one"
    );
    assert_eq!(
        sessions.info(&child, &f.stop).await.unwrap()["model"],
        "renamed-one"
    );
    let stored = f
        .storage
        .file
        .resolve(&child, &f.stop)
        .await
        .unwrap()
        .unwrap();
    let meta = f
        .storage
        .file
        .metadata(&stored, &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta["model_name"], "renamed-one");
    assert_eq!(meta["model_id"], "one");
    let mut child_sub = f.sub(&sessions, &child).await;
    turn(&f, &sessions, &mut child_sub, &child, "new binding").await;
    {
        let requests = f.provider.0.lock().unwrap();
        assert_eq!(requests[0].model.model_name, "model-one");
        assert_eq!(requests[1].model.model_name, "renamed-one");
    }
    f.finish(sessions).await;
}

#[tokio::test]
async fn restore_notifies_list_with_final_activity_and_keeps_confirmed_move_on_write_failure() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions_with_store(
        f.agents.clone(),
        Arc::new(storage_adapter::TestStore(
            f.storage.file.clone(),
            f.archive_fault.clone(),
        )),
    );
    let mut watch = sessions.watch_list(f.stop.child_token()).await.unwrap();
    for (id, rejected) in [("restored-time", false), ("restored-failed-write", true)] {
        let old = "2000-01-01T00:00:00";
        f.claim(id, json!({"session_name":id,"last_interaction":old}))
            .await;
        sessions.set_archived(id, true, &f.stop).await.unwrap();
        assert!(
            matches!(watch.changes.next().await.unwrap().unwrap(), SessionListChange::Changed(ref changed) if changed == id)
        );
        assert!(matches!(
            watch.changes.next().await.unwrap().unwrap(),
            SessionListChange::ArchiveChanged
        ));
        if rejected {
            f.archive_fault.store(5, Ordering::Release);
        }
        assert_eq!(
            sessions.set_archived(id, false, &f.stop).await.unwrap()["changed"],
            true
        );
        assert!(
            matches!(watch.changes.next().await.unwrap().unwrap(), SessionListChange::Changed(ref changed) if changed == id)
        );
        let row = sessions.list_row(id, &f.stop).await.unwrap().unwrap();
        assert_eq!(row.fields["status"], "inactive");
        assert_eq!(row.fields["last_interaction"] == old, rejected);
        assert!(matches!(
            watch.changes.next().await.unwrap().unwrap(),
            SessionListChange::ArchiveChanged
        ));
    }
    f.finish(sessions).await;
}

#[cfg(unix)]
#[tokio::test]
async fn session_list_reopens_changed_cuts_but_surfaces_persistent_failure() {
    let cancel = CancellationToken::new();
    for kind in [ErrorKind::Conflict, ErrorKind::HistoryChanged] {
        let mut attempts = 0;
        let status = read_list_cut(&cancel, || {
            attempts += 1;
            if attempts == 1 {
                return std::future::ready(Err(error(
                    kind,
                    "the list read crossed a storage update",
                )));
            }
            std::future::ready(Ok(SessionStatus::Working))
        })
        .await
        .unwrap();
        assert_eq!(status, SessionStatus::Working);
        assert_eq!(attempts, 2);
    }

    for (kind, expected_attempts) in [(ErrorKind::Conflict, 2), (ErrorKind::Unavailable, 1)] {
        let mut attempts = 0;
        let failure = read_list_cut(&cancel, || {
            attempts += 1;
            std::future::ready(Err::<(), _>(error(kind, "persistent list read failure")))
        })
        .await
        .unwrap_err();
        assert_eq!(failure.kind, kind);
        assert_eq!(attempts, expected_attempts);
    }

    let mut attempts = 0;
    let interrupted = read_list_cut(&cancel, || {
        attempts += 1;
        cancel.cancel();
        std::future::ready(Err::<(), _>(error(
            ErrorKind::Conflict,
            "metadata changed during cancellation",
        )))
    })
    .await
    .unwrap_err();
    assert_eq!(interrupted.kind, ErrorKind::Cancelled);
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn active_and_full_lists_keep_the_memory_owner_when_disk_is_unavailable() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    f.create(&sessions, "memory-owner", Some("In memory"), Some("memory"))
        .await;
    f.create(&sessions, "file-owner", Some("On disk"), None)
        .await;
    std::fs::create_dir(f.dir("memory-owner")).unwrap();
    std::fs::write(
        f.dir("memory-owner").join("metadata.json"),
        br#"{"session_name":"Shadow"}"#,
    )
    .unwrap();
    let tagged = sessions
        .tag("memory-owner", vec!["memory".into()], vec![], &f.stop)
        .await
        .unwrap();
    assert_eq!(tagged["tags"], json!(["memory"]));
    assert!(
        !std::fs::read_to_string(f.dir("memory-owner").join("metadata.json"))
            .unwrap()
            .contains("tags")
    );

    let root = f.root.path().join("sessions");
    let moved = f.root.path().join("moved");
    std::fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink("sessions", &root).unwrap();
    for statuses in [None, Some(vec![SessionStatus::Idle])] {
        let rows = sessions
            .list(
                SessionListFilter {
                    statuses,
                    ..Default::default()
                },
                &f.stop,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "memory-owner");
        assert_eq!(rows[0].fields["name"], "In memory");
    }
    assert_eq!(
        sessions
            .set_archived("memory-owner", true, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&moved, &root).unwrap();
    f.finish(sessions).await;
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_not_sessions_and_unreadable_metadata_is_a_retryable_list_error() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let link = f.dir("loop");
    std::os::unix::fs::symlink("loop", &link).unwrap();
    let refused = sessions
        .create(
            CreateSession {
                session_id: Some("loop".into()),
                ..Default::default()
            },
            &f.stop,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(refused.kind, ErrorKind::Internal);
    assert_eq!(
        sessions.info("loop", &f.stop).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert!(link.is_symlink());
    f.create(&sessions, "healthy", Some("Healthy"), None).await;
    let metadata = f.dir("healthy").join("metadata.json");
    let saved = f.dir("healthy").join("saved");
    std::fs::rename(&metadata, &saved).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    assert!(
        matches!(sessions.list(SessionListFilter::default(), &f.stop).await, Err(err) if err.kind == ErrorKind::Unavailable)
    );
    assert!(
        matches!(sessions.list_row("healthy", &f.stop).await, Err(err) if err.kind == ErrorKind::Unavailable)
    );
    let working = SessionListFilter {
        statuses: Some(vec![SessionStatus::Working]),
        ..Default::default()
    };
    assert!(
        matches!(sessions.list(working, &f.stop).await, Err(err) if err.kind == ErrorKind::Unavailable)
    );
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(&saved, &metadata).unwrap();
    let mut watch = sessions.watch_list(f.stop.child_token()).await.unwrap();
    assert_eq!(watch.rows[0].id, "healthy");
    sessions.invalidate_session_list();
    assert!(matches!(
        watch.changes.next().await.unwrap().unwrap(),
        SessionListChange::Reset
    ));
    f.finish(sessions).await;
}

#[tokio::test]
async fn recovered_tools_skip_removed_refs_and_keep_explicit_empty_distinct() {
    let f = Fixture::open(json!({})).await;
    let tools = tools::new(f.config.clone(), f.storage.spills.clone()).unwrap();
    let template = ["Read".to_owned(), "Bash".to_owned()];
    let partial = ["Missing".to_owned(), "default.Read".to_owned()];
    assert_eq!(
        metadata::recovered_tool_refs(tools.as_ref(), Some(&partial), &template).unwrap(),
        ["Read"]
    );
    assert_eq!(
        metadata::recovered_tool_refs(tools.as_ref(), Some(&partial[..1]), &template).unwrap(),
        template
    );
    assert!(
        metadata::recovered_tool_refs(tools.as_ref(), Some(&[]), &template)
            .unwrap()
            .is_empty()
    );
    assert!(crate::config::resolve_tools(tools.as_ref(), &partial).is_err());
    tools.shutdown().await.unwrap();
    f.storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_session_lifecycle_uses_storage_presence_summary_and_fork_stage() {
    const CHILD: &str = "WING_S3_LIFECYCLE_NATIVE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let core = root.path().join("wing/core");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        std::fs::write(
            core.join("config.yaml"),
            r#"
providers:
- name: probe
  protocol: openai
  base_url: http://127.0.0.1:1/v1
  api_key: synthetic
  models:
  - id: one
    name: model-one
    display_name: First
  - id: two
    name: model-two
    display_name: Second
agents:
- name: default
  model: one
  tools: []
- name: alternate
  model: one
  system_prompt: alternate
  tools: [Read]
sessions:
  eviction:
    enabled: true
    idle_ttl_seconds: 1
  archive:
    idle_days: 1
"#,
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", root.path().join("home"))
            .env("WING_HOME", root.path().join("wing"))
            .env("WING_SESSIONS_PATH", root.path().join("sessions"))
            .env("TMPDIR", root.path());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env("LLVM_PROFILE_FILE", profile);
        }
        let module = module_path!().split_once("::").unwrap().1;
        child
            .arg("--exact")
            .arg(format!(
                "{module}::native_session_lifecycle_uses_storage_presence_summary_and_fork_stage"
            ))
            .arg("--nocapture");
        let check = |result: &std::process::Output, marker: &str| {
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains(marker));
        };
        check(&child.output().unwrap(), "native lifecycle confirmed");
        let recovery = tempfile::tempdir().unwrap();
        let recovery_core = recovery.path().join("wing/core");
        std::fs::create_dir_all(&recovery_core).unwrap();
        std::fs::create_dir(recovery.path().join("home")).unwrap();
        std::fs::copy(core.join("config.yaml"), recovery_core.join("config.yaml")).unwrap();
        child
            .env(CHILD, "archive-recovery")
            .env("HOME", recovery.path().join("home"))
            .env("WING_HOME", recovery.path().join("wing"))
            .env("WING_SESSIONS_PATH", recovery.path().join("sessions"))
            .env("TMPDIR", recovery.path());
        check(
            &child.output().unwrap(),
            "native archive recovery confirmed",
        );
        child
            .env(CHILD, "1")
            .env("HOME", root.path().join("home"))
            .env("WING_HOME", root.path().join("wing"))
            .env("WING_SESSIONS_PATH", root.path().join("sessions"))
            .env("TMPDIR", root.path());
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let crashed = child.env(CHILD, "stop-after-reminder").output().unwrap();
            assert_eq!(
                crashed.status.signal(),
                Some(9),
                "{}\n{}",
                String::from_utf8_lossy(&crashed.stdout),
                String::from_utf8_lossy(&crashed.stderr)
            );
            let session = root.path().join("sessions/hard-stopped-settings");
            assert!(session.join("owner_tool_settings.json").is_file());
            assert!(
                std::fs::read_to_string(session.join("history.jsonl"))
                    .unwrap()
                    .contains("Your available tools have changed")
            );
            check(
                &child.env(CHILD, "reopen-settings").output().unwrap(),
                "cold adoption settled",
            );
            assert!(!session.join("owner_tool_settings.json").exists());
            check(&child.output().unwrap(), "cold adoption settled");
        }
        return;
    }

    let cancel = CancellationToken::new();
    let boot = crate::config::boot().await.unwrap();
    assert_eq!(boot.mode, crate::config::BootMode::Normal);
    let storage = Arc::new(
        storage::open(boot.paths.clone(), cancel.child_token())
            .await
            .unwrap(),
    );
    let tools = tools::new(boot.source.clone(), storage.spills.clone()).unwrap();
    let wake = Arc::new(Wake::default());
    let ops = crate::services::ops::Ops::new(
        boot.source.clone(),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let provider = Arc::new(Capture::default());
    let agent = AgentDependencies {
        config: boot.source.clone(),
        provider: provider.clone(),
        tools: tools.clone(),
        cache: provider::cache_ledger(storage.db.clone()),
        spills: storage.spills.clone(),
    };
    let (services, memory) = crate::session::owner::tests::integrated_services(
        &storage,
        &agent,
        wake.clone(),
        ops,
        tools.clone(),
    )
    .await;
    let source = crate::config::RuntimeConfigSource::published_for_test(&boot.service);
    let sessions =
        crate::session::new_integrated(storage.clone(), source, agent, services).unwrap();
    if std::env::var(CHILD).as_deref() == Ok("archive-recovery") {
        native_archive_recovery(
            &sessions,
            &storage,
            &boot.paths,
            boot.source.clone(),
            &cancel,
        )
        .await;
        sessions.shutdown().await.unwrap();
        memory.shutdown().await.unwrap();
        storage.shutdown.shutdown().await.unwrap();
        println!("native archive recovery confirmed");
        return;
    }
    #[cfg(unix)]
    match std::env::var(CHILD).as_deref() {
        Ok("stop-after-reminder") => {
            native_tool_intent_recovers_confirmed_reminder(
                &sessions,
                &storage,
                &boot.paths.sessions,
                "hard-stopped-settings",
                true,
                &cancel,
            )
            .await;
            panic!("hard-stop test returned before SIGKILL");
        }
        Ok("reopen-settings") => {
            let id = "hard-stopped-settings";
            let adopt = |tools| CreateSession {
                session_id: Some(id.into()),
                agent: Some(crate::boundary::config::AgentOverrides {
                    tools: Some(tools),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let rejected = sessions
                .create(adopt(vec!["RemovedTool".into()]), &cancel)
                .await
                .err()
                .expect("invalid adopted tools must be rejected");
            assert!(matches!(
                rejected.kind,
                ErrorKind::InvalidInput | ErrorKind::NotFound
            ));
            let info = sessions.info(id, &cancel).await.unwrap();
            assert_eq!(info["template_name"], "alternate");
            assert_eq!(info["tools"], json!([]));
            let entry = storage.file.resolve(id, &cancel).await.unwrap().unwrap();
            let meta = storage
                .file
                .metadata(&entry, &cancel)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(meta["tools"], json!([]));
            let history =
                std::fs::read_to_string(boot.paths.sessions.join(id).join("history.jsonl"))
                    .unwrap();
            assert_eq!(
                history.matches("Your available tools have changed").count(),
                1
            );
            sessions.create(adopt(Vec::new()), &cancel).await.unwrap();
            let mut resumed = native_subscribe(&sessions, id, false, &cancel).await;
            send_native(&sessions, id, "continue with recovered tools", &cancel).await;
            event_of(&mut resumed, "done").await;
            assert!(
                provider
                    .0
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .snapshot
                    .tools
                    .is_empty()
            );

            sessions.shutdown().await.unwrap();
            tools.shutdown().await.unwrap();
            memory.shutdown().await.unwrap();
            storage.shutdown.shutdown().await.unwrap();
            println!("cold adoption settled");
            return;
        }
        _ => {}
    }
    let file = "source";
    for (id, backend) in [(file, "file"), ("memory", "memory")] {
        sessions
            .create(
                CreateSession {
                    session_id: Some(id.into()),
                    backend: Some(backend.into()),
                    title: Some(id.into()),
                    ..Default::default()
                },
                &cancel,
            )
            .await
            .unwrap();
    }
    let active = sessions
        .list(
            SessionListFilter {
                statuses: Some(vec![SessionStatus::Idle]),
                ..Default::default()
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(
        sessions
            .list_row(file, &cancel)
            .await
            .unwrap()
            .unwrap()
            .fields["model_display_name"],
        "First"
    );
    sessions
        .update(
            context(file, "template"),
            SessionUpdate {
                agent: Some("alternate".into()),
                ..Default::default()
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        sessions.info(file, &cancel).await.unwrap()["tools"],
        json!(["Read"])
    );
    let live = sessions.core.live(file).unwrap();
    let declared = Bytes::from_static(b"fixture image bytes");
    let digest = "75b08260bd2aefc193805b0b7c484632ae04aa29cc61d75802b21ea2ac1df2e0";
    live.files
        .write_media(digest, declared.clone(), &cancel)
        .await
        .unwrap();
    let media =
        |id: &str| json!({"id":id,"mime":"image/png","bytes":declared.len(),"width":1,"height":1});
    live.log.append(vec![object(json!({"uuid":"branch-root","role":"user","content":"fork this","media":[media(digest),media(&"0".repeat(64))]}))], &cancel).await.unwrap();
    {
        let _gate = live.gate.lock(&cancel).await.unwrap();
        {
            let mut state = live.state.lock().unwrap();
            state.history_marker = true;
            state.fenced = true;
        }
        sessions.core.recover_history(&live, &cancel).await.unwrap();
        assert!(!live.state.lock().unwrap().history_marker);
    }
    let reply = sessions
        .aside(
            context(file, "question"),
            "A side question".into(),
            cancel.child_token(),
        )
        .await
        .unwrap();
    assert_eq!(reply["content"], "response");
    let (child, draft) = sessions.fork(file, "current", &cancel).await.unwrap();
    assert_eq!(draft.as_deref(), Some(""));
    let entry = storage
        .file
        .resolve(&child, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        storage
            .file
            .metadata(&entry, &cancel)
            .await
            .unwrap()
            .unwrap()["forked_from"],
        file
    );
    let files = storage.file.files(&entry, &cancel).await.unwrap();
    assert_eq!(files.read(digest, &cancel).await.unwrap(), Some(declared));
    assert_eq!(
        sessions
            .rewind(context(file, "rewind"), "branch-root", &cancel)
            .await
            .unwrap()
            .as_deref(),
        Some("fork this")
    );
    sessions.set_archived(file, true, &cancel).await.unwrap();
    assert!(
        matches!(storage.file.resolve(file, &cancel).await.unwrap(), Some(entry) if entry.area == StorageArea::Archived)
    );
    let archives = sessions.list_archived(&cancel).await.unwrap();
    assert_eq!(archives[0]["id"], file);
    assert!(archives[0]["archived_at"].is_string());
    assert_eq!(wake.0.lock().unwrap().as_slice(), [file]);
    assert!(
        !sessions.set_archived(file, true, &cancel).await.unwrap()["changed"]
            .as_bool()
            .unwrap()
    );
    assert!(
        sessions.set_archived(file, false, &cancel).await.unwrap()["changed"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        sessions
            .list_row(file, &cancel)
            .await
            .unwrap()
            .unwrap()
            .fields["status"],
        "inactive"
    );
    std::fs::create_dir(boot.paths.sessions.join(".archive").join(file)).unwrap();
    for desired in [true, false] {
        let issue = sessions
            .set_archived(file, desired, &cancel)
            .await
            .unwrap_err();
        assert_eq!(issue.kind, ErrorKind::Conflict);
    }
    assert_eq!(
        storage
            .file
            .resolve(file, &cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Live
    );
    assert_eq!(
        sessions
            .set_archived("memory", true, &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let id = "compaction-race";
    sessions
        .create(
            CreateSession {
                session_id: Some(id.into()),
                ..Default::default()
            },
            &cancel,
        )
        .await
        .unwrap();
    let mut sub = sessions
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "native".into(),
                replay: false,
                kinds: None,
            },
            cancel.child_token(),
        )
        .await
        .unwrap();
    sessions
        .post(
            InboundMessage {
                context: context(id, "seed"),
                content: "compact this".into(),
                media: vec![],
                tool_call_id: None,
                origin_session_id: None,
                sender: None,
            },
            &cancel,
        )
        .await
        .unwrap();
    event_of(&mut sub, "done").await;
    let (send, released) = tokio::sync::oneshot::channel();
    *provider.3.lock().unwrap() = Some(released);
    provider.1.store(true, Ordering::Release);
    let compaction = tokio::spawn({
        let sessions = sessions.clone();
        let stop = cancel.child_token();
        async move { sessions.compact(context(id, "compact"), None, &stop).await }
    });
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    let update = tokio::spawn({
        let sessions = sessions.clone();
        let stop = cancel.child_token();
        async move {
            sessions
                .update(
                    context(id, "replace-tools"),
                    SessionUpdate {
                        tools: Some(vec!["Read".into()]),
                        ..Default::default()
                    },
                    &stop,
                )
                .await
        }
    });
    let compacting = sessions.core.live(id).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !compacting.state.lock().unwrap().compact_tool_update {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!update.is_finished());
    assert_eq!(
        sessions.release(id, &cancel).await.unwrap_err().kind,
        ErrorKind::Conflict
    );
    provider.1.store(false, Ordering::Release);
    send.send(()).unwrap();
    let rejected = compaction.await.unwrap().unwrap_err();
    assert_eq!(rejected.kind, ErrorKind::Conflict);
    update.await.unwrap().unwrap();
    assert!(!compacting.state.lock().unwrap().compact_tool_update);
    assert_eq!(
        sessions.info(id, &cancel).await.unwrap()["tools"],
        json!(["Read"])
    );
    drop(sub);

    native_active_settings_and_template_switch(&sessions, &provider, &cancel).await;
    native_revocation_supersedes_interrupted_mailbox(&sessions, &provider, &cancel).await;
    native_tool_intent_recovers_confirmed_reminder(
        &sessions,
        &storage,
        &boot.paths.sessions,
        "recover-tool-settings",
        false,
        &cancel,
    )
    .await;
    native_fork_ignores_torn_compaction_branches(&sessions, &storage, &provider, &cancel).await;
    native_fork_preserves_the_confirmed_cut_while_source_advances(&sessions, &storage, &cancel)
        .await;
    native_fork_streams_long_physical_history(&sessions, &storage, &boot.paths.sessions, &cancel)
        .await;

    sessions.shutdown().await.unwrap();
    tools.shutdown().await.unwrap();
    memory.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    println!("native lifecycle confirmed");
}

#[tokio::test]
async fn rewind_aux_changes_follow_only_the_confirmed_history_commit() {
    let f = Fixture::open(json!({})).await;
    let entry = f.claim("rewind-aux", json!({"session_name":"Aux"})).await;
    let base = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let previous = object(json!({"pending":"previous"}));
    base.write_aux("pending_compact", previous.clone(), &f.stop)
        .await
        .unwrap();
    let stage = rewind::PreparedRewind::new(
        base.clone(),
        object(json!({"uuid":"root","role":"system"})).into(),
    );
    stage.delete_aux("pending_compact", &f.stop).await.unwrap();
    let observed = object(json!({"checked":true}));
    stage
        .write_aux("pending_compact_write", observed.clone(), &f.stop)
        .await
        .unwrap();
    assert_eq!(
        stage.read_aux("pending_compact", &f.stop).await.unwrap(),
        None
    );
    assert_eq!(
        stage
            .read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap(),
        Some(observed.clone().into())
    );
    assert_eq!(
        base.read_aux("pending_compact", &f.stop).await.unwrap(),
        Some(previous.into())
    );
    assert_eq!(
        base.read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap(),
        None
    );
    stage.commit().await.unwrap().finish().await.unwrap();
    assert_eq!(
        base.read_aux("pending_compact", &f.stop).await.unwrap(),
        None
    );
    assert_eq!(
        base.read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap(),
        Some(observed.into())
    );
    assert_eq!(
        base.records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        1
    );
    let blocked = f.dir("rewind-aux").join("pending_compact.json");
    std::fs::create_dir(&blocked).unwrap();
    let next = rewind::PreparedRewind::new(
        base.clone(),
        object(json!({"uuid":"new-tip","role":"system"})).into(),
    );
    next.delete_aux("pending_compact", &f.stop).await.unwrap();
    assert!(next.commit().await.unwrap().finish().await.is_err());
    assert_eq!(
        base.records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        2
    );
    assert!(blocked.is_dir());
    std::fs::remove_dir(blocked).unwrap();
    f.storage.shutdown.shutdown().await.unwrap();
}

#[test]
fn lifecycle_validates_base_fork_and_title_shapes_without_rewriting_payloads() {
    let assistant = object(json!({
        "role":"assistant","uuid":"assistant","content_blocks":[
            {"type":"thinking","thinking":"opaque","signature":"signed","redacted":true},
            {"type":"text","text":"response"},
            {"type":"tool_use","id":"tool","name":"Read","input":{"path":"/workspace/a","nullable":null}}
        ]
    }));
    let interrupt = object(
        json!({"role":"event","uuid":"interrupted","type":"interrupted","dropped_request_ids":["a","b"]}),
    );
    for node in [
        assistant.clone(),
        interrupt,
        object(json!({"role":"event","type":"ask","questions":[{"header":"Topic"}]})),
    ] {
        assert!(fork_readable(&node));
    }
    for node in [
        object(json!({"role":"event","uuid":"unknown"})),
        object(json!({"role":"event","type":"done","session_id":42})),
        object(json!({"role":"user","parent_uuid":42,"content":"broken topology"})),
    ] {
        assert!(!fork_readable(&node));
    }
    let large = object(
        json!({"role":"event","type":"compact_done","uuid":"large-count",
        "original_tokens": u64::MAX, "compressed_tokens": 4}),
    );
    assert!(fork_readable(&large));
    assert_eq!(
        remap(vec![large]).0[0]["original_tokens"].as_u64(),
        Some(u64::MAX)
    );
    let kept = remap(vec![assistant]).0;
    assert!(kept[0]["content_blocks"][2]["input"]["nullable"].is_null());
    for (title, expected) in [
        (String::new(), "must not be blank"),
        ("a".repeat(101), "at most"),
        ("line\nline".into(), "single line"),
    ] {
        assert!(
            metadata::validate_title(&title)
                .unwrap_err()
                .detail
                .contains(expected)
        );
    }
}

#[tokio::test]
async fn session_list_rejects_new_generation_until_the_old_owner_is_released() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let id = "replaced";
    f.create(&sessions, id, Some("old owner"), None).await;
    let directory = f.dir(id);
    std::fs::rename(&directory, f.root.path().join("first-generation")).unwrap();
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(
        directory.join("metadata.json"),
        br#"{"session_name":"new owner","model_id":"two"}"#,
    )
    .unwrap();
    for statuses in [None, Some(vec![SessionStatus::Idle])] {
        let failed = sessions
            .list(
                SessionListFilter {
                    statuses,
                    ..Default::default()
                },
                &f.stop,
            )
            .await;
        assert!(matches!(failed, Err(err) if err.kind == ErrorKind::Unavailable));
    }
    assert!(
        matches!(sessions.list_row(id, &f.stop).await, Err(err) if err.kind == ErrorKind::Unavailable)
    );
    assert!(
        matches!(sessions.watch_list(f.stop.child_token()).await, Err(err) if err.kind == ErrorKind::Unavailable)
    );
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    let refreshed = sessions.watch_list(f.stop.child_token()).await.unwrap();
    assert_eq!(refreshed.rows[0].fields["name"], "new owner");
    assert_eq!(refreshed.rows[0].fields["model_id"], "two");
    drop(refreshed);
    f.finish(sessions).await;
}

#[tokio::test]
async fn rewind_diagnoses_preparing_before_running_and_keeps_current_refresh() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    let id = "preparing";
    f.create(&sessions, id, None, None).await;
    let mut sub = f.sub(&sessions, id).await;
    turn(&f, &sessions, &mut sub, id, "seed query").await;
    let branches = sessions.branches(id, &f.stop).await.unwrap();
    let target = branches["targets"][0]["uuid"].as_str().unwrap();
    faults.hold_preparing.store(true, Ordering::Release);
    sessions
        .post(
            InboundMessage {
                context: context(id, "prepared"),
                content: "next input".into(),
                media: vec![],
                tool_call_id: None,
                origin_session_id: None,
                sender: None,
            },
            &f.stop,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), faults.preparing_started.notified())
        .await
        .unwrap();
    let path = f.dir(id).join("history.jsonl");
    let old = std::fs::read(&path).unwrap();
    let err = sessions
        .rewind(context(id, "rejected"), target, &f.stop)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert!(err.detail.contains("preparing user input"));
    assert!(
        sessions
            .rewind(context(id, "refresh-only"), "current", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(old, std::fs::read(&path).unwrap());
    faults.resume_preparing.notify_one();
    event_of(&mut sub, "done").await;
    drop(sub);
    f.finish(sessions).await;
}

#[tokio::test]
async fn rewind_cleanup_failure_reports_the_confirmed_tip_and_fences_further_writes() {
    let f = Fixture::open(json!({})).await;
    let (sessions, faults) = controlled(&f);
    let id = "aux-fence";
    f.create(&sessions, id, None, None).await;
    let mut sub = f.sub(&sessions, id).await;
    turn(&f, &sessions, &mut sub, id, "seed query").await;
    let branches = sessions.branches(id, &f.stop).await.unwrap();
    let target = branches["targets"][0]["uuid"].as_str().unwrap();
    let aux = f.dir(id).join("pending_compact.json");
    let history = f.dir(id).join("history.jsonl");
    let before = std::fs::read(&history).unwrap();
    *faults.block_rewind_aux.lock().unwrap() = Some(aux.clone());
    let err = sessions
        .rewind(context(id, "partially-committed"), target, &f.stop)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unavailable);
    assert!(err.detail.contains("rewind was committed"));
    assert!(
        event_of(&mut sub, "notice").await.fields["message"]
            .as_str()
            .unwrap()
            .contains("rewind was committed")
    );
    assert_eq!(
        event_of(&mut sub, "sync_session").await.fields["draft"],
        "seed query"
    );
    let committed = std::fs::read(&history).unwrap();
    assert!(committed.starts_with(&before));
    let added = &committed[before.len()..];
    assert_eq!(added.iter().filter(|byte| **byte == b'\n').count(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(added).unwrap()["content"],
        "[rewind_to_root]"
    );
    assert_eq!(
        sessions
            .rewind(context(id, "repeat"), target, &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(std::fs::read(&history).unwrap(), committed);
    let entry = f.storage.file.resolve(id, &f.stop).await.unwrap().unwrap();
    let log = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    assert_eq!(
        log.read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap()
            .unwrap()["discarded"],
        "rewind"
    );
    drop(sub);
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    assert!(aux.is_dir());
    assert!(
        log.read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        sessions.release(id, &f.stop).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    std::fs::remove_dir(&aux).unwrap();
    assert!(!sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.get(id, &f.stop).await.unwrap()["messages"][0]["content"],
        "[rewind_to_root]"
    );
    assert!(
        log.read_aux("pending_compact_write", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(&history).unwrap(), committed);
    f.finish(sessions).await;
}

async fn send_native(sessions: &Sessions, id: &str, rid: &str, cancel: &CancellationToken) {
    sessions
        .post(
            InboundMessage {
                context: context(id, &rid.replace(' ', "-")),
                content: rid.into(),
                media: Vec::new(),
                tool_call_id: None,
                origin_session_id: None,
                sender: None,
            },
            cancel,
        )
        .await
        .unwrap();
}

async fn native_subscribe(
    sessions: &Sessions,
    id: &str,
    replay: bool,
    cancel: &CancellationToken,
) -> EventSubscription {
    sessions
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "native-repair".into(),
                replay,
                kinds: None,
            },
            cancel.child_token(),
        )
        .await
        .unwrap()
}

async fn create_native(sessions: &Sessions, id: &str, cancel: &CancellationToken) {
    sessions
        .create(
            CreateSession {
                session_id: Some(id.into()),
                title: Some(id.into()),
                ..Default::default()
            },
            cancel,
        )
        .await
        .unwrap();
}

async fn native_active_settings_and_template_switch(
    sessions: &Arc<Sessions>,
    provider: &Capture,
    cancel: &CancellationToken,
) {
    let id = "active-settings";
    create_native(sessions, id, cancel).await;
    let live = sessions.core.live(id).unwrap();
    let mut sub = native_subscribe(sessions, id, false, cancel).await;
    let (resume, wait) = tokio::sync::oneshot::channel();
    *provider.3.lock().unwrap() = Some(wait);
    provider.1.store(true, Ordering::Release);
    send_native(sessions, id, "frozen first request", cancel).await;
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    let original = provider.0.lock().unwrap().last().unwrap().model.clone();
    let update = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = cancel.child_token();
        async move {
            sessions
                .update(
                    context(id, "active-update"),
                    SessionUpdate {
                        model_id: Some("two".into()),
                        thinking: Some(true),
                        ..Default::default()
                    },
                    &cancel,
                )
                .await
        }
    });
    assert_eq!(original.model_name, "model-one");
    tokio::time::timeout(Duration::from_secs(5), update)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(sessions.info(id, cancel).await.unwrap()["model_id"], "two");
    assert_eq!(
        provider.0.lock().unwrap().last().unwrap().model.model_name,
        "model-one"
    );
    send_native(sessions, id, "queued after update", cancel).await;
    provider.1.store(false, Ordering::Release);
    resume.send(()).unwrap();
    event_of(&mut sub, "done").await;
    event_of(&mut sub, "done").await;
    assert_eq!(
        provider.0.lock().unwrap().last().unwrap().model.model_name,
        "model-two"
    );
    assert_eq!(sessions.info(id, cancel).await.unwrap()["model_id"], "two");

    let (finish, wait) = tokio::sync::oneshot::channel();
    *provider.3.lock().unwrap() = Some(wait);
    provider.1.store(true, Ordering::Release);
    send_native(sessions, id, "resume is active", cancel).await;
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    let resume = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = cancel.child_token();
        async move {
            sessions
                .resume(
                    id,
                    Some(crate::boundary::config::AgentOverrides {
                        model_id: Some("one".into()),
                        ..Default::default()
                    }),
                    &cancel,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), resume)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(sessions.info(id, cancel).await.unwrap()["model_id"], "one");
    assert_eq!(
        provider.0.lock().unwrap().last().unwrap().model.model_name,
        "model-two"
    );
    provider.1.store(false, Ordering::Release);
    finish.send(()).unwrap();
    event_of(&mut sub, "done").await;
    assert_eq!(sessions.info(id, cancel).await.unwrap()["model_id"], "one");

    let (finish_adopt, wait_adopt) = tokio::sync::oneshot::channel();
    *provider.3.lock().unwrap() = Some(wait_adopt);
    provider.1.store(true, Ordering::Release);
    send_native(sessions, id, "adopting during provider call", cancel).await;
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    let adopting = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = cancel.child_token();
        async move {
            sessions
                .create(
                    CreateSession {
                        session_id: Some(id.into()),
                        tags: vec!["from-adopt".into()],
                        agent: Some(crate::boundary::config::AgentOverrides {
                            model_id: Some("two".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    &cancel,
                )
                .await
                .map(|identity| identity.session_id)
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !live.state.lock().unwrap().compact_tool_update {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let held = live.gate.serial.lock().await;
    let tagging = sessions.tag(id, vec!["concurrent-tag".into()], Vec::new(), cancel);
    tokio::pin!(tagging);
    assert!(futures_util::poll!(&mut tagging).is_pending());
    drop(held);
    provider.1.store(false, Ordering::Release);
    finish_adopt.send(()).unwrap();
    let adopted = tokio::time::timeout(Duration::from_secs(5), adopting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(adopted, id);
    tagging.await.unwrap();
    event_of(&mut sub, "done").await;
    let info = sessions.info(id, cancel).await.unwrap();
    assert_eq!(info["model_id"], "two");
    assert_eq!(info["tags"], json!(["from-adopt", "concurrent-tag"]));

    provider.1.store(true, Ordering::Release);
    send_native(sessions, id, "stop the old generation", cancel).await;
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    send_native(sessions, id, "discard this queued input", cancel).await;
    let switch = |rid| {
        sessions.update(
            context(id, rid),
            SessionUpdate {
                agent: Some("alternate".into()),
                ..Default::default()
            },
            cancel,
        )
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(switch("first switch"), switch("second switch"))
    })
    .await
    .unwrap();
    first.unwrap();
    second.unwrap();
    let interrupted = event_of(&mut sub, "interrupted").await;
    assert_eq!(
        interrupted.fields["dropped_request_ids"],
        json!(["discard-this-queued-input"])
    );
    assert_eq!(
        sessions.info(id, cancel).await.unwrap()["tools"],
        json!(["Read"])
    );
    provider.1.store(false, Ordering::Release);
    send_native(sessions, id, "new generation input", cancel).await;
    let result = event_of(&mut sub, "turn_result").await;
    assert_eq!(result.request_id, "new-generation-input");
    assert_eq!(result.fields["is_error"], false);
    event_of(&mut sub, "done").await;
    drop(sub);
    assert!(sessions.release(id, cancel).await.unwrap().0);
    sessions.resume(id, None, cancel).await.unwrap();
    let restored = sessions.get(id, cancel).await.unwrap();
    assert_eq!(restored["template_name"], "alternate");
    assert!(
        !restored["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["content"] == "discard this queued input")
    );
}

async fn native_tool_intent_recovers_confirmed_reminder(
    sessions: &Sessions,
    storage: &storage::Storage,
    root: &Path,
    id: &str,
    stop_after_reminder: bool,
    cancel: &CancellationToken,
) {
    create_native(sessions, id, cancel).await;
    sessions
        .update(
            context(id, "activate alternate"),
            SessionUpdate {
                agent: Some("alternate".into()),
                ..Default::default()
            },
            cancel,
        )
        .await
        .unwrap();
    let mut sub = native_subscribe(sessions, id, false, cancel).await;
    send_native(sessions, id, "keep this prefix", cancel).await;
    event_of(&mut sub, "done").await;
    let entry = storage.file.resolve(id, cancel).await.unwrap().unwrap();
    let log = storage.file.open_log(&entry, cancel).await.unwrap();
    let dir = root.join(id);
    let metadata = dir.join("metadata.json");
    let saved = dir.join("saved-metadata.json");
    std::fs::rename(&metadata, &saved).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    let patch = || SessionUpdate {
        tools: Some(Vec::new()),
        ..Default::default()
    };
    assert!(
        sessions
            .update(context(id, "remove tools"), patch(), cancel)
            .await
            .is_err()
    );
    assert_eq!(
        sessions
            .update(context(id, "retry while fenced"), patch(), cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let pending = log
        .read_aux("owner_tool_settings", cancel)
        .await
        .unwrap()
        .unwrap();
    let reminder = pending["reminder_uuid"].as_str().unwrap();
    assert_eq!(pending["old_tools"], json!(["Read"]));
    assert_eq!(pending["new_tools"], json!([]));
    let bytes = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
    assert_eq!(
        bytes
            .lines()
            .filter(|line| line.contains(reminder)
                && line.contains("Your available tools have changed"))
            .count(),
        1
    );
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(&saved, &metadata).unwrap();
    assert_eq!(
        storage
            .file
            .metadata(&entry, cancel)
            .await
            .unwrap()
            .unwrap()
            .get("tools"),
        None
    );
    #[cfg(unix)]
    if stop_after_reminder {
        nix::sys::signal::kill(nix::unistd::getpid(), nix::sys::signal::Signal::SIGKILL).unwrap();
    }
    #[cfg(not(unix))]
    assert!(!stop_after_reminder);
    drop(sub);
    assert!(sessions.release(id, cancel).await.unwrap().0);
    sessions.resume(id, None, cancel).await.unwrap();
    assert_eq!(sessions.info(id, cancel).await.unwrap()["tools"], json!([]));
    assert!(
        log.read_aux("owner_tool_settings", cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("history.jsonl")).unwrap(),
        bytes
    );
}

async fn native_fork_ignores_torn_compaction_branches(
    sessions: &Sessions,
    storage: &storage::Storage,
    provider: &Capture,
    cancel: &CancellationToken,
) {
    for keep in [1, 2, 5] {
        let sid = format!("torn-{keep}");
        let entry = storage.file.claim(&sid, cancel).await.unwrap();
        storage
            .file
            .save_metadata(
                &entry,
                object(json!({"session_name":sid,"template_name":"template no longer present"})),
                cancel,
            )
            .await
            .unwrap();
        let log = storage.file.open_log(&entry, cancel).await.unwrap();
        let compact = "2cf28319-1736-5dcc-8d30-73548df48c5f";
        let mut rows = vec![object(
            json!({"uuid":"committed","role":"user","content":"authoritative prefix"}),
        )];
        let rejected = [
            json!({"uuid":compact,"role":"user","sender":"compaction","content":"rejected root","usage_boundary_uuid":"committed"}),
            json!({"uuid":"partial-call","role":"assistant","parent_uuid":compact,"content_blocks":[{"type":"tool_use","id":"half-tool","name":"Read","input":{}}]}),
            json!({"uuid":"partial-result","role":"tool","parent_uuid":"partial-call","tool_call_id":"half-tool","content":"rejected result"}),
            json!({"uuid":"partial-assistant","role":"assistant","parent_uuid":"partial-result","content_blocks":[{"type":"text","text":"rejected assistant"}]}),
            json!({"uuid":"partial-input","role":"user","parent_uuid":"partial-assistant","content":"rejected input"}),
        ];
        rows.extend(rejected.into_iter().take(keep).map(object));
        log.append(rows, cancel).await.unwrap();
        log.write_aux(
            "pending_compact_apply",
            object(json!({"candidate_uuid":compact,"final_uuid":"missing final row"})),
            cancel,
        )
        .await
        .unwrap();
        sessions.resume(&sid, None, cancel).await.unwrap();
        assert_eq!(
            sessions.get(&sid, cancel).await.unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            sessions.fork(&sid, compact, cancel).await.unwrap_err().kind,
            ErrorKind::NotFound
        );
        let mut source = native_subscribe(sessions, &sid, false, cancel).await;
        send_native(sessions, &sid, "new confirmed branch", cancel).await;
        event_of(&mut source, "done").await;
        log.delete_aux("pending_compact_apply", cancel)
            .await
            .unwrap();
        assert_eq!(
            sessions.fork(&sid, compact, cancel).await.unwrap_err().kind,
            ErrorKind::NotFound
        );
        let (child, _) = sessions.fork(&sid, "current", cancel).await.unwrap();
        let child_entry = storage.file.resolve(&child, cancel).await.unwrap().unwrap();
        let child_log = storage.file.open_log(&child_entry, cancel).await.unwrap();
        let mut records = child_log.records(cancel.child_token()).await.unwrap();
        while let Some(row) = records.next().await {
            assert!(!row.unwrap().values().any(|value| {
                value
                    .as_str()
                    .is_some_and(|content| content.starts_with("rejected"))
            }));
        }
        let inherited = sessions.get(&child, cancel).await.unwrap();
        assert_eq!(inherited["template_name"], "default");
        let source_view = sessions.get(&sid, cancel).await.unwrap();
        let contents = |view: &Document| {
            view["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (row["role"].clone(), row["content"].clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(contents(&inherited), contents(&source_view));
        for (child, source) in inherited["messages"]
            .as_array()
            .unwrap()
            .iter()
            .zip(source_view["messages"].as_array().unwrap())
        {
            assert_ne!(child["uuid"], source["uuid"]);
        }
        assert!(sessions.release(&child, cancel).await.unwrap().0);
        sessions.resume(&child, None, cancel).await.unwrap();
        let mut sub = native_subscribe(sessions, &child, true, cancel).await;
        assert!(
            event_of(&mut sub, "sync_session").await.fields["messages"]
                .as_array()
                .is_some()
        );
        send_native(sessions, &child, "continue child", cancel).await;
        event_of(&mut sub, "done").await;
        let requests = provider.0.lock().unwrap();
        let last = requests.last().unwrap();
        assert!(last.snapshot.messages.iter().any(|message| matches!(&message.content, ModelContent::User { text, .. } if text == "authoritative prefix")));
        assert!(!last.snapshot.messages.iter().any(|message| matches!(&message.content, ModelContent::User { text, .. } if text.starts_with("rejected"))));
    }
}

#[tokio::test]
async fn owner_lists_return_complete_live_and_archived_snapshots_over_sixteen_mebibytes() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let names = (0..72)
        .map(|i| format!("row-{i}-{}", "x".repeat(256 * 1024)))
        .collect::<Vec<_>>();
    for (i, name) in names.iter().enumerate() {
        f.claim(&format!("large-list-{i:02}"), json!({"session_name": name}))
            .await;
    }
    let rows = sessions.list(Default::default(), &f.stop).await.unwrap();
    assert_eq!(rows.len(), names.len());
    for (i, name) in names.iter().enumerate() {
        let id = format!("large-list-{i:02}");
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.fields["name"].as_str(), Some(name.as_str()));
        assert_eq!(
            sessions.set_archived(&id, true, &f.stop).await.unwrap()["changed"],
            true
        );
    }
    assert!(
        sessions
            .list(Default::default(), &f.stop)
            .await
            .unwrap()
            .is_empty()
    );
    let archived = sessions.list_archived(&f.stop).await.unwrap();
    assert_eq!(archived.len(), names.len());
    for (i, name) in names.iter().enumerate() {
        let id = format!("large-list-{i:02}");
        let row = archived.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["name"].as_str(), Some(name.as_str()));
    }
    f.finish(sessions).await;
}

#[tokio::test]
async fn fork_copies_a_large_physical_prefix_and_preserves_the_active_chain() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    let id = "long-physical-fork";
    let entry = f
        .claim(id, json!({"session_name":"Long physical fork"}))
        .await;
    let log = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    for index in 0..9 {
        log.append(vec![object(json!({"uuid":format!("prior-{index}"),"role":"system","content":"x".repeat(8 * 1024 * 1024)}))], &f.stop).await.unwrap();
    }
    log.append(
        vec![object(
            json!({"uuid":"active","role":"user","content":"short active chain"}),
        )],
        &f.stop,
    )
    .await
    .unwrap();
    sessions.resume(id, None, &f.stop).await.unwrap();
    let physical = std::fs::metadata(f.dir(id).join("history.jsonl"))
        .unwrap()
        .len();
    let source = sessions.get(id, &f.stop).await.unwrap();
    assert_eq!(source["messages"].as_array().unwrap().len(), 1);
    let (child, _) = sessions.fork(id, "current", &f.stop).await.unwrap();
    let child_entry = f
        .storage
        .file
        .resolve(&child, &f.stop)
        .await
        .unwrap()
        .unwrap();
    let log = f
        .storage
        .file
        .open_log(&child_entry, &f.stop)
        .await
        .unwrap();
    let mut copied = log.records(f.stop.child_token()).await.unwrap();
    for _ in 0..9 {
        let row = copied.next().await.unwrap().unwrap();
        let content = str_field(&row, "content").unwrap();
        assert_eq!(content.len(), 8 * 1024 * 1024);
        assert!(content.bytes().all(|byte| byte == b'x'));
    }
    let active = copied.next().await.unwrap().unwrap();
    assert_eq!(active["content"], "short active chain");
    assert_ne!(active["uuid"], "active");
    assert!(copied.next().await.is_none());
    assert!(sessions.release(&child, &f.stop).await.unwrap().0);
    sessions.resume(&child, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.get(&child, &f.stop).await.unwrap()["messages"][0]["uuid"],
        active["uuid"]
    );
    assert_eq!(
        std::fs::metadata(f.dir(id).join("history.jsonl"))
            .unwrap()
            .len(),
        physical
    );
    assert_eq!(
        sessions.get(id, &f.stop).await.unwrap()["messages"],
        source["messages"]
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn tool_intent_recovery_requires_confirmed_bound_history_and_is_idempotent() {
    let f = Fixture::open(json!({})).await;
    let id = "tool-intent-recovery";
    let disk = object(json!({"session_name":"unchanged","tools":[],"tags":["concurrent"]}));
    let entry = f.claim(id, Value::Object(disk.clone())).await;
    let log = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let intent = object(json!({
        "old_tools":[],"new_tools":["Read"],"change":{"tools":["Read"]},
        "previous_tip":"before-change","reminder_uuid":"not-written",
    }));
    log.append(
        vec![object(
            json!({"uuid":"before-change","role":"user","content":"old record"}),
        )],
        &f.stop,
    )
    .await
    .unwrap();
    log.write_aux("owner_tool_settings", intent.clone(), &f.stop)
        .await
        .unwrap();
    let recover = |unsettled| {
        configuration::recover_tool_settings(
            f.storage.file.as_ref(),
            &entry,
            log.as_ref(),
            log.as_ref(),
            disk.clone(),
            unsettled,
            &f.stop,
        )
    };
    assert_eq!(
        recover(true).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        log.read_aux("owner_tool_settings", &f.stop).await.unwrap(),
        Some(intent.clone().into())
    );
    assert_eq!(recover(false).await.unwrap(), disk);
    assert_eq!(recover(false).await.unwrap(), disk);
    assert!(
        log.read_aux("owner_tool_settings", &f.stop)
            .await
            .unwrap()
            .is_none()
    );

    log.append(vec![object(json!({"uuid":"not-written","parent_uuid":"before-change","role":"user","sender":"user","content":"unexpected record"}))], &f.stop).await.unwrap();
    log.write_aux("owner_tool_settings", intent.clone(), &f.stop)
        .await
        .unwrap();
    assert_eq!(
        recover(false).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        f.storage.file.metadata(&entry, &f.stop).await.unwrap(),
        Some(disk.clone())
    );
    assert_eq!(
        log.read_aux("owner_tool_settings", &f.stop).await.unwrap(),
        Some(intent.into())
    );
    f.storage.shutdown.shutdown().await.unwrap();
}

async fn native_fork_preserves_the_confirmed_cut_while_source_advances(
    sessions: &Arc<Sessions>,
    storage: &storage::Storage,
    cancel: &CancellationToken,
) {
    let id = "fork-live-cut";
    sessions
        .create(
            CreateSession {
                session_id: Some(id.into()),
                title: Some("Fork cut".into()),
                ..Default::default()
            },
            cancel,
        )
        .await
        .unwrap();
    let live = sessions.core.live(id).unwrap();
    let row = |id: &str, parent: Option<&str>| {
        object(json!({"uuid":id,"parent_uuid":parent,"role":"user","content":id}))
    };
    live.log
        .append(vec![row("before", None)], cancel)
        .await
        .unwrap();
    let writer = live.log.writer.lock().await;
    let waiting = cancel.child_token();
    let mut blocked = Box::pin(sessions.core.fork(id, "current", &waiting));
    assert!(futures_util::poll!(&mut blocked).is_pending());
    waiting.cancel();
    assert_eq!(blocked.await.unwrap_err().kind, ErrorKind::Cancelled);

    let (captured, reached) = tokio::sync::oneshot::channel();
    let (release, parked) = tokio::sync::oneshot::channel();
    *sessions.core.fork_cut.lock().unwrap() = Some(super::super::ForkCutGate {
        captured,
        release: parked,
    });
    let mut fork = Box::pin(sessions.core.fork(id, "current", cancel));
    assert!(futures_util::poll!(&mut fork).is_pending());
    drop(writer);
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::select! {
            result = &mut fork => panic!("published before copying: {result:?}"),
            captured = reached => captured.unwrap(),
        }
    })
    .await
    .unwrap();
    live.log
        .append(vec![row("after", Some("before"))], cancel)
        .await
        .unwrap();
    release.send(()).unwrap();
    let (child, _) = fork.await.unwrap();
    let source = sessions.get(id, cancel).await.unwrap();
    assert_eq!(source["messages"].as_array().unwrap().len(), 2);
    assert_eq!(source["messages"][1]["content"], "after");
    let child_entry = storage.file.resolve(&child, cancel).await.unwrap().unwrap();
    let history = storage.file.open_log(&child_entry, cancel).await.unwrap();
    let rows = history
        .records(cancel.child_token())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert_eq!(rows.len(), 1);
    let first = rows[0].as_ref().unwrap();
    assert_eq!(first["content"], "before");
    assert_ne!(first["uuid"], "before");

    let large = "d".repeat(17 * 1024 * 1024);
    let patch = |id: &str, parent: &str, content: &str| {
        object(json!({"uuid":id,"parent_uuid":parent,"role":"user","content":content}))
    };
    live.log
        .append(vec![patch("large-draft", "after", &large)], cancel)
        .await
        .unwrap();
    let peer = "fork-cut-peer";
    sessions
        .create(
            CreateSession {
                session_id: Some(peer.into()),
                ..Default::default()
            },
            cancel,
        )
        .await
        .unwrap();
    let history = live.state.lock().unwrap().history.clone();
    let (work, entered, release) = super::super::tests::BlockingGate::new();
    *history.fork_draft_gate.lock().unwrap() = Some(work);
    let during_conversion = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = cancel.clone();
        async move { sessions.fork(id, "large-draft", &cancel).await }
    });
    super::super::tests::bounded(entered).await.unwrap();
    live.log
        .append(
            vec![patch(
                "new-tip",
                "large-draft",
                "confirmed during conversion",
            )],
            cancel,
        )
        .await
        .unwrap();
    let branches = super::super::tests::bounded(sessions.branches(id, cancel))
        .await
        .unwrap();
    assert_eq!(branches["targets"][3]["uuid"], "new-tip");
    assert_eq!(
        sessions.info(peer, cancel).await.unwrap()["template_name"],
        "default"
    );
    assert!(!during_conversion.is_finished());
    release.send(()).unwrap();
    let (child, draft) = super::super::tests::bounded(during_conversion)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.as_deref(), Some(large.as_str()));
    let forked = sessions.get(&child, cancel).await.unwrap();
    let messages = forked["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"], "before");
    assert_eq!(messages[1]["content"], "after");

    let (work, entered, release) = super::super::tests::BlockingGate::new();
    *history.fork_draft_gate.lock().unwrap() = Some(work);
    let cancelled = cancel.child_token();
    let fork = tokio::spawn({
        let sessions = sessions.clone();
        let cancelled = cancelled.clone();
        async move { sessions.fork(id, "large-draft", &cancelled).await }
    });
    super::super::tests::bounded(entered).await.unwrap();
    cancelled.cancel();
    assert_eq!(
        super::super::tests::bounded(fork)
            .await
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    release.send(()).unwrap();
    assert_eq!(
        sessions.branches(id, cancel).await.unwrap()["targets"][3]["uuid"],
        "new-tip"
    );

    let (work, entered, release) = super::super::tests::BlockingGate::new();
    *history.fork_draft_gate.lock().unwrap() = Some(work);
    let fork = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = cancel.clone();
        async move { sessions.fork(id, "large-draft", &cancel).await }
    });
    super::super::tests::bounded(entered).await.unwrap();
    assert!(sessions.release(id, cancel).await.unwrap().0);
    sessions.resume(id, None, cancel).await.unwrap();
    assert!(!Arc::ptr_eq(&live, &sessions.core.live(id).unwrap()));
    release.send(()).unwrap();
    let err = super::super::tests::bounded(fork)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::HistoryChanged);
    assert!(err.detail.contains("source owner changed"));
    assert_eq!(
        sessions.branches(id, cancel).await.unwrap()["targets"][3]["uuid"],
        "new-tip"
    );
}

async fn native_fork_streams_long_physical_history(
    sessions: &Sessions,
    storage: &storage::Storage,
    root: &Path,
    cancel: &CancellationToken,
) {
    let id = "fork-long-native";
    let entry = storage.file.claim(id, cancel).await.unwrap();
    storage
        .file
        .save_metadata(&entry, object(json!({"session_name":id})), cancel)
        .await
        .unwrap();
    let log = storage.file.open_log(&entry, cancel).await.unwrap();
    for index in 0..9 {
        log.append(vec![object(json!({"uuid":format!("old-{index}"),"role":"system","content":"x".repeat(8 * 1024 * 1024)}))], cancel).await.unwrap();
    }
    log.append(
        vec![object(
            json!({"uuid":"short-active","role":"user","content":"confirmed active message"}),
        )],
        cancel,
    )
    .await
    .unwrap();
    sessions.resume(id, None, cancel).await.unwrap();
    let (child, _) = sessions.fork(id, "current", cancel).await.unwrap();
    assert!(
        std::fs::metadata(root.join(&child).join("history.jsonl"))
            .unwrap()
            .len()
            > 70 * 1024 * 1024
    );
    let messages = sessions.get(&child, cancel).await.unwrap();
    assert_eq!(messages["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        messages["messages"][0]["content"],
        "confirmed active message"
    );
    let (old_child, _) = sessions.fork(id, "old-1", cancel).await.unwrap();
    let entry = storage
        .file
        .resolve(&old_child, cancel)
        .await
        .unwrap()
        .unwrap();
    let old = storage.file.open_log(&entry, cancel).await.unwrap();
    assert_eq!(
        old.records(cancel.child_token())
            .await
            .unwrap()
            .count()
            .await,
        1
    );
}

#[tokio::test]
async fn fork_plan_validates_the_compaction_receipt_and_detects_a_changed_copy() {
    fn rows(values: Vec<Document>) -> crate::boundary::ResultStream<HistoryRecord> {
        Box::pin(futures_util::stream::iter(
            values.into_iter().map(|row| Ok(row.into())),
        ))
    }
    let stop = CancellationToken::new();
    let root = "2cf28319-1736-5dcc-8d30-73548df48c5f";
    let source = vec![
        object(json!({"uuid":"previous","role":"user","content":"original"})),
        object(
            json!({"uuid":root,"role":"user","sender":"compaction","content":"summary","usage_boundary_uuid":"final"}),
        ),
        object(json!({"uuid":"final","parent_uuid":root,"role":"user","content":"final"})),
        object(json!({"uuid":"known-event","parent_uuid":"final","role":"event","type":"done"})),
    ];
    let receive = object(json!({"candidate_uuid":root,"final_uuid":"final"})).into();
    for guard in [Some(&receive), None] {
        let indexed = fork::index_source(rows(source.clone()), "current", None, &stop)
            .await
            .unwrap();
        let plan = fork::plan(
            indexed,
            Some("known-event"),
            "current",
            guard,
            &HashSet::new(),
        )
        .unwrap();
        let plan = Arc::new(plan);
        let (copied, _) = fork::copy(rows(source.clone()), plan.clone(), None, &stop)
            .await
            .unwrap();
        assert_eq!(copied.len(), 4);
        assert_eq!(copied[1]["usage_boundary_uuid"], copied[2]["uuid"]);
        assert_eq!(copied[2]["parent_uuid"], copied[1]["uuid"]);
        let issue = fork::copy(rows(source[..2].to_vec()), plan.clone(), None, &stop)
            .await
            .unwrap_err();
        assert_eq!(issue.kind, ErrorKind::HistoryChanged);
        let mut altered = source.clone();
        altered[2]["parent_uuid"] = json!("changed source parent");
        assert_eq!(
            fork::copy(rows(altered), plan.clone(), None, &stop)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::HistoryChanged
        );
    }
    let indexed = fork::index_source(rows(source.clone()), "current", None, &stop)
        .await
        .unwrap();
    let rejected = HashSet::from([root.to_owned()]);
    assert!(
        matches!(fork::plan(indexed, Some("known-event"), "current", None, &rejected), Err(err) if err.kind == ErrorKind::HistoryChanged)
    );
    let broken = object(json!({"candidate_uuid":root,"final_uuid":"previous"})).into();
    let indexed = fork::index_source(rows(source.clone()), "current", None, &stop)
        .await
        .unwrap();
    let plan = fork::plan(
        indexed,
        Some("previous"),
        "current",
        Some(&broken),
        &HashSet::new(),
    )
    .unwrap();
    let plan = Arc::new(plan);
    assert_eq!(
        fork::copy(rows(source.clone()), plan.clone(), None, &stop)
            .await
            .unwrap()
            .0
            .len(),
        1
    );
    assert!(
        matches!(fork::index_source(rows(source), "known-event", None, &stop).await, Err(err) if err.kind == ErrorKind::NotFound)
    );
}

#[tokio::test]
async fn fork_indexes_all_rows_and_preserves_large_drafts() {
    let stop = CancellationToken::new();
    for size in [17, 33] {
        let size = size * 1024 * 1024;
        let target =
            object(json!({"uuid":"large-target","role":"user","content":"L".repeat(size)}));
        let stream = Box::pin(futures_util::stream::iter([Ok(target.into())]));
        let indexed = fork::index_source(stream, "large-target", None, &stop)
            .await
            .unwrap();
        let plan = fork::plan(indexed, None, "large-target", None, &HashSet::new()).unwrap();
        let draft = plan.draft.unwrap();
        assert_eq!(draft.len(), size);
        assert!(draft.bytes().all(|byte| byte == b'L'));
    }
    let topology = (0..257).map(|i| Ok(object(json!({"uuid":format!("{i}-{}", "x".repeat(128 * 1024)), "role":"user", "content":"indexed"})).into()));
    let indexed = fork::index_source(
        Box::pin(futures_util::stream::iter(topology)),
        "current",
        None,
        &stop,
    )
    .await
    .unwrap();
    assert_eq!(indexed.row_count(), 257);
    let rows = (0..262_145).map(|_| Ok(HistoryRecord::default()));
    let indexed = fork::index_source(
        Box::pin(futures_util::stream::iter(rows)),
        "current",
        None,
        &stop,
    )
    .await
    .unwrap();
    assert_eq!(indexed.row_count(), 262_145);
    stop.cancel();
    let source = Box::pin(futures_util::stream::iter([Ok(HistoryRecord::default())]));
    assert!(
        matches!(fork::index_source(source, "current", None, &stop).await, Err(err) if err.kind == ErrorKind::Cancelled)
    );
}

#[tokio::test]
async fn tool_intent_requires_one_valid_binding_before_metadata_can_advance() {
    let f = Fixture::open(json!({})).await;
    let id = "intent-binding";
    let old = object(json!({"session_name":"same","tools":[],"tags":["concurrent"]}));
    let entry = f.claim(id, Value::Object(old.clone())).await;
    let raw = f.storage.file.open_log(&entry, &f.stop).await.unwrap();
    let tracked = track_tool_reminders(raw.clone());
    let record = |uuid| {
        object(json!({"uuid":uuid,"role":"user","sender":"system",
        "content":"[System Reminder] Your available tools have changed.\n\nIf you attempt to call a removed tool, you will receive an error."}))
    };
    let meta = |tip| {
        object(
            json!({"old_tools":[],"new_tools":["Read"],"change":{"tools":["Read"]},"previous_tip":tip,"reminder_uuid":null}),
        )
    };
    let recover = |metadata| {
        configuration::recover_tool_settings(
            f.storage.file.as_ref(),
            &entry,
            raw.as_ref(),
            raw.as_ref(),
            metadata,
            false,
            &f.stop,
        )
    };
    tracked
        .write_aux("owner_tool_settings", object(json!({"bad":true})), &f.stop)
        .await
        .unwrap();
    assert_eq!(
        recover(old.clone()).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    tracked
        .write_aux("owner_tool_settings", meta(Some("missing-prefix")), &f.stop)
        .await
        .unwrap();
    assert_eq!(
        recover(old.clone()).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    tracked
        .write_aux("owner_tool_settings", meta(None), &f.stop)
        .await
        .unwrap();
    raw.append(vec![record("unbound")], &f.stop).await.unwrap();
    assert_eq!(
        recover(old.clone()).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );

    tracked
        .write_aux("owner_tool_settings", meta(Some("unbound")), &f.stop)
        .await
        .unwrap();
    tracked
        .append(vec![record("bound")], &f.stop)
        .await
        .unwrap();
    assert_eq!(
        tracked
            .append(vec![record("duplicate")], &f.stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let saved = tracked
        .read_aux("owner_tool_settings", &f.stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved["reminder_uuid"], "bound");
    let committed = recover(old).await.unwrap();
    assert_eq!(committed["tools"], json!(["Read"]));
    assert_eq!(committed["tags"], json!(["concurrent"]));
    tracked
        .write_aux_owned("owner_tool_settings", saved, &f.stop)
        .await
        .unwrap();
    assert_eq!(recover(committed.clone()).await.unwrap(), committed);
    assert_eq!(
        tracked
            .records(f.stop.child_token())
            .await
            .unwrap()
            .count()
            .await,
        2
    );
    tracked
        .delete_aux("owner_tool_settings", &f.stop)
        .await
        .unwrap();
    tracked.seal().await.unwrap();
    f.storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_intent_settlement_preserves_a_lost_metadata_receipt_and_a_committed_refresh_error() {
    let f = Fixture::open(json!({})).await;
    let store = Arc::new(storage_adapter::TestStore(
        f.storage.file.clone(),
        f.archive_fault.clone(),
    ));
    let sessions = f.sessions_with_store(f.agents.clone(), store);
    let id = "tool-settlement-receipts";
    f.create(&sessions, id, Some("original"), None).await;
    let live = sessions.core.live(id).unwrap();
    let (before, settings) = {
        let state = live.state.lock().unwrap();
        (state.meta.clone(), state.settings.clone())
    };
    let mut updated = (*before).clone();
    updated.insert("session_name".into(), json!("committed settings"));
    let prepare = || {
        configuration::ToolSettingsIntent::prepare(
            &live, &before, &updated, &settings, &settings, &f.stop,
        )
    };

    let intent = prepare().await.unwrap();
    let cancelled = error(
        ErrorKind::Cancelled,
        "settings cancelled before application",
    );
    assert_eq!(
        configuration::settle(
            &live,
            Some(intent),
            Err(cancelled),
            &updated,
            &settings,
            None
        )
        .await
        .unwrap_err()
        .kind,
        ErrorKind::Cancelled
    );
    assert!(
        live.log
            .read_aux("owner_tool_settings", &f.stop)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!live.state.lock().unwrap().fenced);

    let intent = prepare().await.unwrap();
    assert!(matches!(prepare().await, Err(err) if err.kind == ErrorKind::WriteUncertain));
    f.archive_fault.store(4, Ordering::Release);
    assert_eq!(
        configuration::settle(&live, Some(intent), Ok(()), &updated, &settings, None)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert!(live.state.lock().unwrap().metadata_fenced);
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.info(id, &f.stop).await.unwrap()["session_name"],
        "committed settings"
    );

    let live = sessions.core.live(id).unwrap();
    let mut next = updated.clone();
    next.insert(
        "session_name".into(),
        json!("confirmed despite refresh failure"),
    );
    let intent = configuration::ToolSettingsIntent::prepare(
        &live, &updated, &next, &settings, &settings, &f.stop,
    )
    .await
    .unwrap();
    let mut refresh = error(
        ErrorKind::Unavailable,
        "request resources could not be refreshed",
    );
    refresh.source = Some(
        crate::agent::ConfigurationCommitted {
            reminder_uuid: "confirmed-reminder".into(),
            refresh_error: error(ErrorKind::Unavailable, "resource generation changed"),
        }
        .into(),
    );
    assert_eq!(
        configuration::settle(&live, Some(intent), Err(refresh), &next, &settings, None)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        sessions.info(id, &f.stop).await.unwrap()["session_name"],
        "confirmed despite refresh failure"
    );
    assert!(
        live.log
            .read_aux("owner_tool_settings", &f.stop)
            .await
            .unwrap()
            .is_none()
    );

    let intent = configuration::ToolSettingsIntent::prepare(
        &live, &next, &updated, &settings, &settings, &f.stop,
    )
    .await
    .unwrap();
    let path = f.dir(id).join("owner_tool_settings.json");
    let saved = f.dir(id).join("saved-intent.json");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(
        configuration::settle(&live, Some(intent), Ok(()), &updated, &settings, None)
            .await
            .is_err()
    );
    assert!(live.state.lock().unwrap().metadata_fenced);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();
    assert!(sessions.release(id, &f.stop).await.unwrap().0);
    sessions.resume(id, None, &f.stop).await.unwrap();
    assert_eq!(
        sessions.info(id, &f.stop).await.unwrap()["session_name"],
        "committed settings"
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn fork_copy_preserves_all_media_references() {
    use futures_util::stream::iter;
    let row = object(
        json!({"role":"user","uuid":"media-heavy","content":"bounded reference index",
        "media": (0..16_385).map(|i| json!({"id":format!("media-{i}"),"mime":"image/png","bytes":1,"width":1,"height":1})).collect::<Vec<_>>() }),
    );
    let cut = fork::index_source(
        Box::pin(iter([Ok(row.clone().into())])),
        "current",
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let plan = fork::plan(cut, Some("media-heavy"), "current", None, &HashSet::new()).unwrap();
    let copy = fork::copy(
        Box::pin(iter([Ok(row.into())])),
        Arc::new(plan),
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(copy.0.len(), 1);
    assert_eq!(copy.0[0]["media"].as_array().unwrap().len(), 16_385);
    assert_eq!(copy.1.len(), 16_385);
    assert!(copy.1.contains("media-16384"));
}

async fn archive_fixture_session(
    storage: &storage::Storage,
    id: &str,
    cancel: &CancellationToken,
) -> StoredSession {
    let session = storage.file.claim(id, cancel).await.unwrap();
    storage
        .file
        .save_metadata(
            &session,
            object(json!({"session_name": id, "last_interaction": "2020-01-01T00:00:00"})),
            cancel,
        )
        .await
        .unwrap();
    session
}

fn reopen_creation_receipt(paths: &Paths, id: &str) {
    let session = paths.sessions.join(id);
    std::fs::rename(
        session.join(".wing-publication-settled.json"),
        session.join(".wing-publication.json"),
    )
    .unwrap();
}

async fn native_archive_recovery(
    sessions: &Arc<Sessions>,
    storage: &storage::Storage,
    paths: &Paths,
    config: Arc<dyn ConfigSource>,
    cancel: &CancellationToken,
) {
    let wake = crate::services::new_wake(config, storage.db.clone()).unwrap();
    sessions.install_archive_wake(wake.clone()).unwrap();
    assert_eq!(
        sessions
            .install_archive_wake(wake.clone())
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    wake.attach_sessions(sessions.clone()).unwrap();
    wake.prepare_start(cancel).await.unwrap();

    let cold = "r6-cold-publication";
    archive_fixture_session(storage, cold, cancel).await;
    reopen_creation_receipt(paths, cold);
    let legacy = "r6-legacy-complete";
    archive_fixture_session(storage, legacy, cancel).await;
    storage.file.archive(legacy, cancel).await.unwrap();
    let unknown = "r6-unknown-cutoff";
    let session = archive_fixture_session(storage, unknown, cancel).await;
    let unknown_receipt = storage
        .begin_move(&session, MoveDirection::Archive, cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(
        storage
            .settle_move(&unknown_receipt, cancel)
            .await
            .unwrap()
            .index_updated
    );
    sessions.recover_storage(cancel).await.unwrap();
    assert!(
        storage
            .pending_publication(cold, cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        storage
            .pending_move(legacy, cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sessions.set_archived(legacy, false, cancel).await.unwrap()["changed"],
        true
    );
    assert_eq!(
        sessions
            .set_archived(unknown, false, cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        storage.pending_move(unknown, cancel).await.unwrap(),
        Some(unknown_receipt)
    );

    let hot = "r6-hot-publication";
    archive_fixture_session(storage, hot, cancel).await;
    reopen_creation_receipt(paths, hot);
    let archived = sessions.set_archived(hot, true, cancel).await.unwrap();
    assert_eq!(archived["changed"], true);
    assert_eq!(
        sessions.set_archived(hot, true, cancel).await.unwrap()["changed"],
        false
    );
    assert_eq!(
        sessions.set_archived(hot, false, cancel).await.unwrap()["changed"],
        true
    );
    let lookup = "r6-direct-publication";
    archive_fixture_session(storage, lookup, cancel).await;
    reopen_creation_receipt(paths, lookup);
    assert_eq!(
        sessions
            .resume(lookup, None, cancel)
            .await
            .unwrap()
            .session_id,
        lookup
    );
    assert!(sessions.release(lookup, cancel).await.unwrap().0);

    let auto = "r6-automatic-retry";
    let session = archive_fixture_session(storage, auto, cancel).await;
    let auto_receipt = storage
        .begin_move_with_operation(
            &session,
            MoveDirection::Archive,
            uuid::Uuid::new_v4(),
            true,
            cancel,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sessions
            .resume(auto, None, cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    let gate = sessions.core.gate(auto);
    let held = gate.lock(cancel).await.unwrap();
    sessions
        .core
        .recover_pending_moves(storage, false, cancel)
        .await
        .unwrap();
    assert_eq!(
        storage.pending_move(auto, cancel).await.unwrap(),
        Some(auto_receipt)
    );
    drop(held);
    sessions.archive_stale(cancel).await.unwrap();
    assert!(storage.pending_move(auto, cancel).await.unwrap().is_none());
    assert_eq!(
        storage
            .file
            .resolve(auto, cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Archived
    );

    let reversed = "r6-reverse-pending";
    let session = archive_fixture_session(storage, reversed, cancel).await;
    let ticket = storage
        .begin_move(&session, MoveDirection::Archive, cancel)
        .await
        .unwrap()
        .unwrap();
    wake.prepare_archive_move(&ticket, cancel).await.unwrap();
    storage.settle_move(&ticket, cancel).await.unwrap();
    assert_eq!(
        sessions
            .set_archived(reversed, false, cancel)
            .await
            .unwrap()["changed"],
        true
    );
    assert_eq!(
        storage
            .file
            .resolve(reversed, cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Live
    );

    let failed_wake = "r6-failed-wake";
    archive_fixture_session(storage, failed_wake, cancel).await;
    let db = rusqlite::Connection::open(paths.core.join("wing.db")).unwrap();
    db.execute(
        "INSERT INTO wake_trigger (kind,target_session_id,created_at_ms) VALUES ('timer',?1,0)",
        [failed_wake],
    )
    .unwrap();
    db.execute_batch("CREATE TRIGGER r6_abort_wake BEFORE UPDATE OF state ON wake_trigger
         WHEN NEW.state='canceled' BEGIN SELECT RAISE(ROLLBACK, 'controlled archive rollback'); END;").unwrap();
    let failure = sessions
        .set_archived(failed_wake, true, cancel)
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert!(failure.detail.contains("Wake cleanup failed"));
    assert!(
        storage
            .pending_move(failed_wake, cancel)
            .await
            .unwrap()
            .is_some()
    );
    db.execute_batch("DROP TRIGGER r6_abort_wake").unwrap();
    assert_eq!(
        sessions
            .set_archived(failed_wake, true, cancel)
            .await
            .unwrap()["changed"],
        true
    );
    let state: (String, i64) = db
        .query_row(
            "SELECT state,fire_count FROM wake_trigger WHERE target_session_id=?1",
            [failed_wake],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("canceled".into(), 0));
    drop(db);

    let fault = "r6-index-fault";
    archive_fixture_session(storage, fault, cancel).await;
    let index = paths.sessions.join(".archive/index.json");
    let saved = index.with_extension("backup");
    std::fs::rename(&index, &saved).unwrap();
    std::fs::create_dir(&index).unwrap();
    assert_eq!(
        sessions
            .set_archived(fault, true, cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    let receipt = storage.pending_move(fault, cancel).await.unwrap().unwrap();
    assert_eq!(receipt.direction(), MoveDirection::Archive);
    std::fs::remove_dir(&index).unwrap();
    std::fs::rename(saved, index).unwrap();
    assert_eq!(
        sessions.set_archived(fault, true, cancel).await.unwrap()["changed"],
        true
    );
    assert!(storage.pending_move(fault, cancel).await.unwrap().is_none());
}

async fn native_revocation_supersedes_interrupted_mailbox(
    sessions: &Sessions,
    provider: &Capture,
    cancel: &CancellationToken,
) {
    let id = "two-revocations";
    create_native(sessions, id, cancel).await;
    let tools = |names: &[&str]| SessionUpdate {
        tools: Some(names.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    sessions
        .update(context(id, "grant-two"), tools(&["Read", "Bash"]), cancel)
        .await
        .unwrap();
    let mut sub = native_subscribe(sessions, id, false, cancel).await;
    provider.1.store(true, Ordering::Release);
    send_native(sessions, id, "old-stream", cancel).await;
    tokio::time::timeout(Duration::from_secs(5), provider.2.notified())
        .await
        .unwrap();
    sessions
        .update(context(id, "remove-bash"), tools(&["Read"]), cancel)
        .await
        .unwrap();
    assert_eq!(
        sessions.info(id, cancel).await.unwrap()["tools"],
        json!(["Read"])
    );
    sessions
        .update(context(id, "remove-read"), tools(&[]), cancel)
        .await
        .unwrap();
    assert_eq!(sessions.info(id, cancel).await.unwrap()["tools"], json!([]));
    sessions.interrupt(id, cancel).await.unwrap();
    event_of(&mut sub, "interrupted").await;
    provider.1.store(false, Ordering::Release);
    send_native(sessions, id, "next-stream", cancel).await;
    event_of(&mut sub, "done").await;
    let live = sessions.core.live(id).unwrap();
    let installed = live
        .control
        .lock()
        .unwrap()
        .native
        .as_ref()
        .unwrap()
        .installed_configuration()
        .unwrap();
    assert!(installed.executable_tools.is_empty());
    let log = live.log.records(cancel.child_token()).await.unwrap();
    let reminders: Vec<_> = log
        .filter_map(|row| async {
            let row = row.unwrap();
            str_field(&row, "content")
                .filter(|text| {
                    text.starts_with("[System Reminder] Your available tools have changed.")
                })
                .map(str::to_owned)
        })
        .collect()
        .await;
    assert_eq!(reminders.len(), 1);
    assert!(reminders[0].contains("Bash") && reminders[0].contains("Read"));
    assert!(reminders[0].contains("<tools>\n</tools>"));
    drop(sub);
    assert!(sessions.release(id, cancel).await.unwrap().0);
    sessions.resume(id, None, cancel).await.unwrap();
    assert_eq!(sessions.info(id, cancel).await.unwrap()["tools"], json!([]));
}

#[tokio::test]
async fn session_reads_wait_for_their_sid_without_blocking_other_reads() {
    let f = Fixture::open(json!({})).await;
    let sessions = f.sessions();
    f.create(&sessions, "slow-read-owner", Some("Slow A"), None)
        .await;
    f.create(&sessions, "healthy-read-owner", Some("Healthy B"), None)
        .await;
    let live = sessions.core.live("slow-read-owner").unwrap();
    let gate = live.gate.lock(&f.stop).await.unwrap();
    let cancel = f.stop.child_token();
    let mut history = Box::pin(sessions.get("slow-read-owner", &cancel));
    let mut info = Box::pin(sessions.info("slow-read-owner", &cancel));
    assert!(futures_util::poll!(&mut history).is_pending());
    assert!(futures_util::poll!(&mut info).is_pending());
    assert_eq!(
        sessions.get("healthy-read-owner", &f.stop).await.unwrap()["name"],
        "Healthy B"
    );
    assert_eq!(
        sessions.info("healthy-read-owner", &f.stop).await.unwrap()["session_name"],
        "Healthy B"
    );
    assert_eq!(
        sessions
            .list(Default::default(), &f.stop)
            .await
            .unwrap()
            .len(),
        2
    );
    cancel.cancel();
    assert_eq!(history.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(info.await.unwrap_err().kind, ErrorKind::Cancelled);
    drop(gate);
    assert_eq!(
        sessions.info("slow-read-owner", &f.stop).await.unwrap()["session_name"],
        "Slow A"
    );
    f.finish(sessions).await;
}

#[tokio::test]
async fn settings_waiters_release_the_gate_through_cancel_and_generation_change() {
    let f = super::super::tests::Fixture::new();
    let owner = f.sessions();
    f.create(&owner, "settings-waiters").await;
    let live = owner.core.live("settings-waiters").unwrap();
    live.state.lock().unwrap().compact_tool_update = true;
    let cancel = CancellationToken::new();
    let mut waiters = Vec::new();
    for _ in 0..20 {
        let gate = live.gate.lock(&cancel).await.unwrap();
        let mut waiter = Box::pin(owner.core.wait_for_settings_slot(&live, gate, &cancel));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        waiters.push(waiter);
    }
    assert_eq!(live.settings_changed.receiver_count(), 20);
    let abandoned = cancel.child_token();
    let gate = live.gate.lock(&abandoned).await.unwrap();
    let abandoned_wait = owner.core.wait_for_settings_slot(&live, gate, &abandoned);
    tokio::pin!(abandoned_wait);
    assert!(futures_util::poll!(&mut abandoned_wait).is_pending());
    abandoned.cancel();
    assert_eq!(abandoned_wait.await.unwrap_err().kind, ErrorKind::Cancelled);
    {
        let _gate = live.gate.lock(&cancel).await.unwrap();
        live.state.lock().unwrap().compact_tool_update = false;
        live.settings_changed.send_replace(());
    }
    for waiter in waiters {
        drop(waiter.await.unwrap());
    }
    assert_eq!(live.settings_changed.receiver_count(), 0);
    owner.shutdown().await.unwrap();
}

#[test]
fn a_parked_history_walk_and_default_pool_leave_real_owner_io_available() {
    use super::super::stream::{Hub, Queued};
    use super::super::tests::{BlockingGate, bounded};

    #[derive(Clone)]
    struct HeldCopy(Arc<Mutex<Option<BlockingGate>>>);

    impl Queued for HeldCopy {
        type Output = ();

        fn needs_offload(&self, _: bool) -> bool {
            true
        }

        fn into_output(self) {
            let gate = self.0.lock().unwrap().take().unwrap();
            gate.wait();
        }
    }

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let f = Fixture::open(json!({})).await;
            let sessions = f.sessions();
            let id = "s1-long-walk";
            let peer = "s1-peer";
            f.create(&sessions, id, Some("Long walk"), None).await;
            f.create(&sessions, peer, Some("Peer"), None).await;
            let live = sessions.core.live(id).unwrap();
            let row = |i: usize| {
                object(json!({
                    "uuid": format!("row-{i}"),"role":"user","content":format!("message-{i}"),
                    "parent_uuid": i.checked_sub(1).map(|previous| format!("row-{previous}"))
                }))
            };
            live.log
                .append((0..512).map(row).collect(), &f.stop)
                .await
                .unwrap();
            let history = live.state.lock().unwrap().history.clone();
            let (gate, entered, pool_release) = BlockingGate::new();
            let hub = Hub::default();
            let mut stream = hub.subscribe((), f.stop.child_token()).unwrap();
            hub.publish(HeldCopy(Arc::new(Mutex::new(Some(gate)))), |_| true);
            let pool = tokio::spawn(async move { stream.next().await.unwrap().unwrap() });
            bounded(entered).await.unwrap();
            let (gate, entered, release) = BlockingGate::new();
            *history.chain_gate.lock().unwrap() = Some(gate);
            let old = tokio::spawn({
                let sessions = sessions.clone();
                let cancel = f.stop.clone();
                async move { sessions.branches(id, &cancel).await }
            });
            bounded(entered).await.unwrap();
            assert!(!old.is_finished());
            bounded(live.log.append(vec![row(512)], &f.stop))
                .await
                .unwrap();
            let newest = bounded(sessions.branches(id, &f.stop)).await.unwrap();
            let targets = newest["targets"].as_array().unwrap();
            assert_eq!(targets.len(), 514);
            assert_eq!(targets[512]["uuid"], "row-512");
            assert_eq!(
                bounded(sessions.info(peer, &f.stop)).await.unwrap()["session_name"],
                "Peer"
            );
            assert!(!old.is_finished());
            assert!(!pool.is_finished());
            release.send(()).unwrap();
            let frozen = bounded(old).await.unwrap().unwrap();
            let targets = frozen["targets"].as_array().unwrap();
            assert_eq!(targets.len(), 513);
            for (i, target) in targets[..512].iter().enumerate() {
                assert_eq!(target["uuid"], format!("row-{i}"));
            }
            assert_eq!(targets[512]["uuid"], "current");
            let (gate, entered, release) = BlockingGate::new();
            *history.chain_gate.lock().unwrap() = Some(gate);
            let cancel = f.stop.child_token();
            let read = tokio::spawn({
                let sessions = sessions.clone();
                let cancel = cancel.clone();
                async move { sessions.branches(id, &cancel).await }
            });
            bounded(entered).await.unwrap();
            cancel.cancel();
            assert_eq!(
                bounded(read).await.unwrap().unwrap_err().kind,
                ErrorKind::Cancelled
            );
            assert_eq!(
                bounded(sessions.branches(id, &f.stop)).await.unwrap(),
                newest
            );
            release.send(()).unwrap();
            pool_release.send(()).unwrap();
            bounded(pool).await.unwrap();
            f.finish(sessions).await;
        });
}
