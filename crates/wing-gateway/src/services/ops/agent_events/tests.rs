use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    boundary::{
        BackgroundService, ErrorKind, GatewayError, Shutdown,
        agent::AgentSettings,
        config::{ModelBinding, Paths},
    },
    services::ops::{query, sql, tests::config},
    storage,
};

use super::*;

#[derive(Default)]
struct Sink(AtomicUsize);

impl EventSink for Sink {
    fn publish(&self, _: Audience, _: Event) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct FixtureFactory;

#[async_trait]
impl AgentFactory for FixtureFactory {
    async fn open(&self, session: AgentSession, _: &CancellationToken) -> Result<Box<dyn Agent>> {
        let events: Vec<Document> =
            serde_json::from_str(include_str!("../fixtures/agent-audit-events.json")).unwrap();
        for mut fields in events {
            let mut take = |key| {
                fields
                    .shift_remove(key)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let event = Event {
                kind: take("type"),
                session_id: Some(take("session_id")),
                request_id: take("request_id"),
                created_at: take("created_at").parse().unwrap(),
                uuid: None,
                fields,
            };
            session
                .events
                .publish(Audience::Client("client".into()), event.clone())?;
            session.events.publish(Audience::Session, event)?;
        }
        Err(GatewayError::new(ErrorKind::Cancelled, "fixture completed"))
    }

    async fn aside(&self, _: AsideRequest, _: CancellationToken) -> Result<Document> {
        unreachable!()
    }
}

#[tokio::test]
async fn observed_agent_uses_real_audit_writer_without_counting_direct_events() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let paths = Paths {
        core: dir.path().join("core"),
        sessions: dir.path().join("sessions"),
    };
    let store = storage::open(paths, cancel.child_token()).await.unwrap();
    let ops = Ops::new(
        config(true),
        store.db.clone(),
        store.usage_reads.clone(),
        store.audit_writer.clone(),
        store.audit_witness.clone(),
    )
    .unwrap();
    let worker = tokio::spawn({
        let (audit, stop) = (ops.audit.clone(), cancel.child_token());
        async move { audit.run(stop).await }
    });
    ops.audit.wait_ready(&cancel).await.unwrap();
    let agents = ops.observe_agent_events(Arc::new(FixtureFactory), store.database_readiness());
    let files = &store.file;
    let stored = files.claim("audit-source", &cancel).await.unwrap();
    let sink = Arc::new(Sink::default());
    let result = agents
        .open(
            AgentSession {
                session_id: stored.id.clone(),
                settings: AgentSettings {
                    model: ModelBinding {
                        model_id: None,
                        model_name: "model-one".into(),
                        provider_name: "provider-one".into(),
                        display_name: None,
                        vision: false,
                        context_window_tokens: 64,
                        keep_recent_tokens: 8,
                    },
                    workspace: None,
                    system_prompt: String::new(),
                    append_system_prompt: None,
                    tool_refs: vec![],
                    skill_patterns: vec![],
                    rule_patterns: vec![],
                    max_turns: None,
                    yolo: false,
                    thinking: None,
                    reasoning_effort: None,
                },
                events: sink.clone(),
                history: files.open_log(&stored, &cancel).await.unwrap(),
                files: files.files(&stored, &cancel).await.unwrap(),
                memory: None,
            },
            &cancel,
        )
        .await;
    assert_eq!(result.err().unwrap().kind, ErrorKind::Cancelled);
    assert_eq!(sink.0.load(Ordering::Relaxed), 8);
    ops.audit.wait_for_usage(&cancel).await.unwrap();
    query(store.usage_reads.as_ref(), &cancel, |conn| {
        let user = conn
            .query_row(
                "SELECT sender_kind,origin_session_id FROM audit_user_message",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(sql)?;
        assert_eq!(user, ("wake".into(), "wake-source".into()));
        let tools: (i64, String, i64) = conn
            .query_row(
                "SELECT COUNT(*), tool_call_id, duration_ms FROM audit_tool_call",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(sql)?;
        assert_eq!(tools, (1, "executed".into(), 12));
        let llm: (i64, String, i64, String) = conn
            .query_row(
                "SELECT COUNT(*), request_id, prompt_tokens, stop_reason FROM audit_llm_call",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(sql)?;
        assert_eq!(llm, (1, "request".into(), 13, "stop".into()));
        Ok(())
    })
    .await
    .unwrap();
    ops.audit.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    store.shutdown.shutdown().await.unwrap();
}
