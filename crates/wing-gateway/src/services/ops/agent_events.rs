use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::Value;

use crate::{
    boundary::{
        CancellationToken, Document, Result,
        agent::{Agent, AgentFactory, AgentSession, AsideRequest},
        event::{Audience, Event, EventSink},
        message::MessageSender,
    },
    storage::database::DatabaseReadiness,
};

use super::{AuditFact, Ops};

struct ObservedFactory {
    agents: Arc<dyn AgentFactory>,
    ops: Arc<Ops>,
    database: DatabaseReadiness,
}

impl Ops {
    pub(crate) fn observe_agent_events(
        self: &Arc<Self>,
        agents: Arc<dyn AgentFactory>,
        database: DatabaseReadiness,
    ) -> Arc<dyn AgentFactory> {
        Arc::new(ObservedFactory {
            agents,
            ops: self.clone(),
            database,
        })
    }
}

#[async_trait]
impl AgentFactory for ObservedFactory {
    async fn open(
        &self,
        mut session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>> {
        session.events = Arc::new(AgentEvents {
            events: session.events,
            ops: self.ops.clone(),
            database: self.database.clone(),
        });
        self.agents.open(session, cancel).await
    }

    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        self.agents.aside(request, cancel).await
    }
}

struct AgentEvents {
    events: Arc<dyn EventSink>,
    ops: Arc<Ops>,
    database: DatabaseReadiness,
}

impl EventSink for AgentEvents {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        if matches!(audience, Audience::Session)
            && let Some(fact) = self.observe(&event)
        {
            // The audit writer owns settlement after admission, including when there are no subscribers.
            let _ = self.ops.audit.submit(fact, &CancellationToken::new());
        }
        self.events.publish(audience, event)
    }
}

impl AgentEvents {
    fn observe(&self, event: &Event) -> Option<AuditFact> {
        let durable = self.database.is_ready();
        let fields = &event.fields;
        let text = |key| fields.get(key).and_then(Value::as_str);
        let integer = |key| fields.get(key).and_then(Value::as_u64);
        let number = |key| fields.get(key).and_then(Value::as_f64);
        let at = event.created_at;
        match event.kind.as_str() {
            "user_message_accepted" => {
                self.ops.metrics.user_message_accepted();
                if !durable {
                    return None;
                }
                Some(AuditFact::UserMessage {
                    at,
                    session_id: event.session_id.clone()?,
                    origin_session_id: text("origin_session_id").map(str::to_owned),
                    sender: match text("sender") {
                        Some("user") => Some(MessageSender::User),
                        Some("agent") => Some(MessageSender::Agent),
                        Some("wake") => Some(MessageSender::Wake),
                        Some("system") => Some(MessageSender::System),
                        Some("compaction") => Some(MessageSender::Compaction),
                        Some("mixed") => Some(MessageSender::Mixed),
                        _ => None,
                    },
                    tool_call_id: None,
                })
            }
            "tool_call_result" => {
                let name = text("tool_name")?;
                let success = fields.get("tool_success")?.as_bool()?;
                let duration = integer("duration_ms");
                self.ops
                    .metrics
                    .tool_finished(name, success, duration.map(Duration::from_millis));
                if !durable {
                    return None;
                }
                Some(AuditFact::Tool {
                    at,
                    session_id: event.session_id.clone(),
                    request_id: Some(event.request_id.clone()),
                    name: name.to_owned(),
                    call_id: text("tool_call_id").map(str::to_owned),
                    success,
                    duration_ms: duration?,
                })
            }
            "llm_call_metrics" => {
                let reason = text("stop_reason");
                if let Some(reason) = reason {
                    self.ops.metrics.llm_finished(reason);
                }
                if let Some(verdict) = text("cache_verdict").filter(|value| !value.is_empty()) {
                    self.ops
                        .metrics
                        .cache_observed(verdict, integer("cache_expected_tokens"));
                }
                if !durable {
                    return None;
                }
                Some(AuditFact::Llm {
                    at,
                    session_id: event.session_id.clone(),
                    request_id: Some(event.request_id.clone()),
                    model: text("model")?.to_owned(),
                    provider: text("provider").map(str::to_owned),
                    prompt_tokens: integer("prompt_tokens")?,
                    completion_tokens: integer("completion_tokens")?,
                    cached_tokens: integer("cached_tokens")?,
                    first_chunk_rt_ms: number("first_chunk_rt_ms")?,
                    tokens_per_sec: number("tokens_per_sec")?,
                    duration_ms: integer("duration_ms")?,
                    stop_reason: reason.map(str::to_owned),
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
