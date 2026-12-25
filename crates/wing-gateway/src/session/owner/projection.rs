use crate::boundary::storage::HistoryRecord;
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use serde_json::{Value, json};

use crate::agent::InstalledResources;
use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, agent::AgentSettings, event::Event,
    session::SessionStatus,
};
use crate::session::api::{SessionIdentity, SessionListRow};

use super::{
    error,
    history::{self, History, HistoryCut},
    invalid,
    live::{Live, State, Stats, event},
    metadata::{object, sort_time, status_name, str_field, tag_meta, tags},
    native::InstalledControl,
};

pub(super) fn validate_kinds(kinds: Option<&BTreeSet<String>>) -> Result<()> {
    const KINDS: &[&str] = &[
        "aside_delta",
        "aside_done",
        "aside_failed",
        "aside_started",
        "ask",
        "ask_settled",
        "assistant_turn",
        "branch_targets",
        "compact_done",
        "context_stats",
        "delivered",
        "diff_content",
        "done",
        "error",
        "interrupted",
        "llm_call_finished",
        "llm_call_metrics",
        "notice",
        "reasoning",
        "session_history_refreshed",
        "session_init",
        "session_state_changed",
        "settings_changed",
        "sync_session",
        "text",
        "tool_call",
        "tool_call_result",
        "tool_call_stream",
        "tool_execution_timing",
        "tool_result_turn",
        "turn_result",
        "turn_started",
        "user_message_accepted",
        "user_message_committed",
        "user_message_queued",
        "user_messages_dropped",
    ];
    let unknown: Vec<_> = kinds
        .into_iter()
        .flatten()
        .filter(|kind| KINDS.binary_search(&kind.as_str()).is_err())
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(format!(
            "unknown event kind(s): {} (known: {})",
            unknown.join(", "),
            KINDS.join(", ")
        )));
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(super) struct AgentView {
    pub(super) tools: Vec<String>,
    pub(super) resources: Option<InstalledResources>,
}

impl From<Vec<String>> for AgentView {
    fn from(tools: Vec<String>) -> Self {
        Self {
            tools,
            resources: None,
        }
    }
}

impl AgentView {
    pub(super) fn capture(control: &InstalledControl, settings: &AgentSettings) -> Self {
        if let Some(native) = &control.native {
            if let Some((tools, resources)) = native.owner_settings_view() {
                return Self {
                    tools: tools
                        .iter()
                        .map(|tool| tool.effective_llm_name().to_owned())
                        .collect(),
                    resources: Some(resources),
                };
            }
            if let Ok(installed) = native.installed_configuration()
                && same_resource_scope(settings, &installed.settings)
                && settings.tool_refs.iter().all(|name| {
                    installed
                        .settings
                        .tool_refs
                        .iter()
                        .any(|tool| super::native::tool_key(tool) == super::native::tool_key(name))
                })
            {
                return Self {
                    tools: installed
                        .executable_tools
                        .iter()
                        .filter(|tool| {
                            settings.tool_refs == installed.settings.tool_refs
                                || settings.tool_refs.iter().any(|name| {
                                    super::native::tool_key(name)
                                        == (tool.namespace.as_str(), tool.name.as_str())
                                })
                        })
                        .map(|tool| tool.effective_llm_name().to_owned())
                        .collect(),
                    resources: Some(installed.resources),
                };
            }
            return Self::from(settings.tool_refs.clone());
        }
        let tools = control.port.request_snapshot().map_or_else(
            |_| settings.tool_refs.clone(),
            |snapshot| {
                snapshot
                    .prefix
                    .tools
                    .iter()
                    .map(|tool| tool.effective_llm_name().to_owned())
                    .collect()
            },
        );
        Self::from(tools)
    }

    fn skills(&self) -> &[String] {
        self.resources
            .as_ref()
            .map_or(&[], |resources| resources.skills.as_ref())
    }

    fn rules(&self) -> &[String] {
        self.resources
            .as_ref()
            .map_or(&[], |resources| resources.rules.as_ref())
    }

    fn skills_info(&self, settings: &AgentSettings) -> &str {
        if let Some(resources) = &self.resources {
            &resources.skills_info
        } else if settings.skill_patterns.is_empty() && settings.rule_patterns.is_empty() {
            "暂无已加载的 Skills"
        } else {
            ""
        }
    }
}

fn same_resource_scope(cut: &AgentSettings, installed: &AgentSettings) -> bool {
    cut.model.model_id == installed.model.model_id
        && cut.model.provider_name == installed.model.provider_name
        && cut.model.model_name == installed.model.model_name
        && cut.workspace == installed.workspace
        && cut.system_prompt == installed.system_prompt
        && cut.append_system_prompt == installed.append_system_prompt
        && cut.skill_patterns == installed.skill_patterns
        && cut.rule_patterns == installed.rule_patterns
}

pub(super) fn tools(live: &Live, settings: &AgentSettings) -> AgentView {
    let control = live.control.lock().unwrap().clone();
    AgentView::capture(&control, settings)
}

pub(super) fn identity(live: &Live) -> SessionIdentity {
    identity_using(live, |state| str_field(&state.meta, "template_name"))
}

pub(super) fn identity_using(
    live: &Live,
    effective_template: impl FnOnce(&State) -> Option<&str>,
) -> SessionIdentity {
    let state = live.state.lock().unwrap();
    let field = |name| str_field(&state.meta, name).map(str::to_owned);
    SessionIdentity {
        session_id: live.id().into(),
        template_name: effective_template(&state).map(str::to_owned),
        workspace: field("workspace"),
        backend: live.stored.backend.into(),
        parent_session_id: field("parent_session_id"),
        title: field("session_name"),
    }
}

pub(super) fn replayed_facts(sync: &Event) -> std::collections::HashSet<String> {
    sync.fields
        .get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|fact| fact.get("uuid")?.as_str().map(str::to_owned))
        .collect()
}

pub(super) struct Snapshot {
    meta: Arc<Document>,
    pub(super) template_name: Option<String>,
    pub(super) settings: AgentSettings,
    pub(super) history: Arc<History>,
    cut: HistoryCut,
    pub(super) tip: Option<String>,
    status: SessionStatus,
    started: Option<String>,
    asks: Vec<String>,
    assistant: Option<Arc<Event>>,
    reasoning: super::live::StreamText,
    text: super::live::StreamText,
    uncommitted_tools: Vec<(Arc<str>, super::live::ToolDraft)>,
    timings: Document,
    pending: Vec<Arc<Document>>,
    stats: Stats,
    pub(super) usage: Document,
}

impl Snapshot {
    pub(super) fn capture(state: &State) -> Self {
        Self::capture_fields(state, true)
    }
    pub(super) fn capture_read(state: &State) -> Self {
        Self::capture_fields(state, false)
    }
    pub(super) fn capture_replay(state: &State, cancel: &CancellationToken) -> Result<Self> {
        check_projection_cancel(cancel)?;
        Ok(Self::capture(state))
    }

    fn capture_fields(state: &State, replay: bool) -> Self {
        let mut cut = Self {
            meta: state.meta.clone(),
            template_name: str_field(&state.meta, "template_name").map(str::to_owned),
            settings: state.settings.clone(),
            history: state.history.clone(),
            cut: state.history.cut(),
            tip: state.tip.clone(),
            status: state.status(),
            started: None,
            asks: Vec::new(),
            assistant: None,
            reasoning: super::live::StreamText::default(),
            text: super::live::StreamText::default(),
            uncommitted_tools: Vec::new(),
            timings: Document::new(),
            pending: Vec::new(),
            stats: state.stats.clone(),
            usage: state.usage.clone(),
        };
        if replay {
            cut.started = state.active.as_ref().map(|active| active.started.clone());
            cut.asks = state.asks.iter().cloned().collect();
            cut.assistant = state.assistant.clone();
            cut.reasoning.clone_from(&state.reasoning);
            cut.text.clone_from(&state.text);
            cut.uncommitted_tools = state
                .tools
                .iter()
                .map(|(id, draft)| (id.clone(), draft.clone()))
                .collect();
            cut.timings = state.timing_snapshot();
            cut.pending = state.pending.values().cloned().collect();
        }
        cut
    }

    fn stats(&self, chain: Option<&[Arc<HistoryRecord>]>) -> Document {
        let count = self
            .stats
            .get("message_count")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| {
                chain.map_or(0, |records| {
                    records
                        .iter()
                        .filter(|doc| str_field(doc, "role") != Some("event"))
                        .count() as u64
                })
            });
        object(
            json!({"message_count":count,"total_tokens":self.stats.get("total_tokens").and_then(Value::as_u64).unwrap_or_default(),
            "context_window_tokens":self.settings.model.context_window_tokens,"system_prompt_parts":self.stats.get("system_prompt_parts").cloned().unwrap_or_else(||json!([]))}),
        )
    }

    fn system_prompt<'a>(&self, agent: &'a AgentView) -> Cow<'a, str> {
        if let Some(resources) = &agent.resources {
            return Cow::Borrowed(&resources.system_prompt);
        }
        Cow::Owned(
            [
                self.settings.system_prompt.as_str(),
                self.settings
                    .append_system_prompt
                    .as_deref()
                    .unwrap_or_default(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        )
    }

    fn agent(&self, agent: &AgentView) -> Document {
        let model = &self.settings.model;
        object(
            json!({"model_name":model.model_name,"model_id":model.model_id,"provider_name":model.provider_name,
            "model_display_name":model.display_name,"system_prompt":self.system_prompt(agent),"tools":agent.tools,
            "skills":agent.skills(),"rules":agent.rules(),"workspace":self.settings.workspace}),
        )
    }

    fn get_with_chain(
        &self,
        id: &str,
        agent: &AgentView,
        chain: &[Arc<HistoryRecord>],
    ) -> HistoryRecord {
        let mut result = HistoryRecord::from(object(
            json!({"session_id":id,"name":self.meta.get("session_name"),"template_name":self.template_name,
            "workspace":self.settings.workspace,"status":status_name(self.status),"agent":self.agent(agent)}),
        ));
        result.insert(
            "messages".into(),
            projected_array(projected_messages(chain)),
        );
        result
    }

    pub(super) fn info(
        &self,
        agent: &AgentView,
        url: &str,
        thinking: bool,
        effort: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let chain = self
            .stats
            .get("message_count")
            .and_then(Value::as_u64)
            .is_none()
            .then(|| {
                self.history
                    .chain_at(self.tip.as_deref(), false, self.cut, cancel)
            })
            .transpose()?;
        let stats = self.stats(chain.as_deref());
        let model = &self.settings.model;
        let tags = tags(&self.meta);
        Ok(object(
            json!({"model":model.model_name,"model_id":model.model_id,"provider_name":model.provider_name,"model_display_name":model.display_name,
            "thinking":thinking,"reasoning_effort":effort,"api_url":url,"yolo":self.settings.yolo,"tools":agent.tools,
            "context_window_tokens":model.context_window_tokens,"keep_recent_tokens":model.keep_recent_tokens,"system_prompt":self.system_prompt(agent),
            "skills_info":agent.skills_info(&self.settings),"skills":agent.skills(),"rules":agent.rules(),"context_stats":{"message_count":stats.get("message_count"),"total_tokens":stats.get("total_tokens")},"total_tokens":stats.get("total_tokens"),
            "template_name":self.template_name,"session_name":self.meta.get("session_name"),"workdir":self.settings.workspace,
            "parent_session_id":self.meta.get("parent_session_id"),"status":status_name(self.status),"last_turn_end":self.meta.get("last_turn_end"),
            "last_turn_subtype":self.meta.get("last_turn_subtype"),"tags":tags,"tag_meta":tag_meta(&self.meta,&tags),"usage":self.usage}),
        ))
    }

    pub(super) fn branches(&self, cancel: &CancellationToken) -> Result<Document> {
        let mut targets = Vec::new();
        for record in self
            .history
            .chain_at(self.tip.as_deref(), true, self.cut, cancel)?
        {
            check_projection_cancel(cancel)?;
            if str_field(&record, "role") == Some("user")
                && let Some(content) = str_field(&record, "content").filter(|s| !s.is_empty())
            {
                let target = json!({"uuid":record.get("uuid"),"role":"user","content":content.chars().take(100).collect::<String>()});
                targets.push(target);
            }
        }
        targets.push(json!({"uuid":"current","content":"(current)","role":"user"}));
        Ok(object(json!({"targets":targets})))
    }

    fn sync(
        &self,
        id: &str,
        request: &str,
        view: &AgentView,
        chain: &[Arc<HistoryRecord>],
        agent: bool,
        draft: Option<String>,
    ) -> Event {
        let (uncommitted, tools_in_progress) = self.draft(chain);
        let timings: Document = self
            .timings
            .iter()
            .filter(|(_, timing)| timing.get("running").and_then(Value::as_bool) == Some(true))
            .map(|(id, timing)| (id.clone(), timing.clone()))
            .collect();
        let mut fields = HistoryRecord::default();
        if let Some(message) = uncommitted {
            fields.insert("uncommitted".into(), Value::Object(message.into_document()));
        }
        fields.extend(object(json!({"uncommitted_tools":tools_in_progress,
            "tool_execution_timings":timings,
            "status":status_name(self.status),"turn_started_at":self.started,"usage":self.usage,"draft":draft})));
        fields.insert(
            "pending_user_messages".into(),
            document_array(
                self.pending
                    .iter()
                    .map(|message| (**message).clone())
                    .collect(),
            ),
        );
        fields.insert(
            "messages".into(),
            projected_array(projected_messages(chain)),
        );
        fields.insert(
            "events".into(),
            projected_array(history::facts(chain, &self.asks)),
        );
        if agent {
            fields.insert("agent".into(), Value::Object(self.agent(view)));
            if let Some(name) = self.meta.get("session_name") {
                fields.insert("name".into(), name.clone());
            }
        }
        fields.retain(|_, value| !value.is_null());
        event(id, request, "sync_session", fields.into_document(), false)
    }

    fn draft(&self, chain: &[Arc<HistoryRecord>]) -> (Option<HistoryRecord>, Vec<Document>) {
        let assistant_tools: HashSet<_> = self
            .assistant
            .as_ref()
            .and_then(|draft| draft.fields.get("content_blocks"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            .filter_map(|block| block.get("id").and_then(Value::as_str))
            .collect();
        let assistant = self
            .assistant
            .as_ref()
            .filter(|_| !assistant_tools.is_empty())
            .map(|draft| {
                object(
                    json!({"role":"assistant", "content_blocks":draft.fields.get("content_blocks"),
                "ts":draft.fields.get("ts")}),
                )
            })
            .filter(|draft| !represented_in_history(draft, chain));
        let mut message = assistant.as_ref().map(|draft| {
            let mut message = history::message(draft);
            message.shift_remove("ts");
            message
        }).or_else(|| {
            (!self.text.is_empty() || !self.reasoning.is_empty()).then(|| {
                history::message(&object(json!({
                    "role":"assistant", "content":self.text.materialize(), "reasoning_content":self.reasoning.materialize(),
                })))
            })
        });
        let mut pending = Vec::new();
        for (call, tool) in &self.uncommitted_tools {
            if assistant_tools.contains(call.as_ref()) {
                continue;
            }
            let arguments = tool.arguments().cloned().or_else(|| {
                (tool.is_final || self.timings.contains_key(call.as_ref()))
                    .then(|| serde_json::from_str::<Document>(&tool.fragment.materialize()).ok())
                    .flatten()
            });
            let Some(arguments) = arguments else {
                pending.push(object(json!({"tool_call_id":call.as_ref(),"tool_name":tool.name(),"args_fragment":tool.fragment.materialize()})));
                continue;
            };
            let draft = message.get_or_insert_with(|| {
                object(json!({"role":"assistant","content":"","uuid":null})).into()
            });
            let calls = draft
                .entry("tool_calls")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(calls) = calls.as_array_mut() {
                calls.push(json!({"id":call.as_ref(),"name":tool.name(),"arguments":arguments}));
            }
        }
        (message, pending)
    }

    fn initial_with_chain(
        &self,
        id: &str,
        view: &AgentView,
        chain: Option<&[Arc<HistoryRecord>]>,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(chain) = chain {
            events.push(self.sync(id, "", view, chain, true, None));
        }
        events.push(event(
            id,
            "",
            "session_init",
            object(
                json!({"tools":view.tools,"model":self.settings.model.model_name,
            "permission_mode":if self.settings.yolo { "bypassPermissions" } else { "default" },
            "cwd":self.settings.workspace.as_deref().unwrap_or(std::path::Path::new(""))}),
            ),
            true,
        ));
        events.push(event(id, "", "context_stats", self.stats(chain), false));
        events
    }

    fn chain(&self, cancel: &CancellationToken) -> Result<Vec<Arc<HistoryRecord>>> {
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut cursor = self.tip.clone();
        while let Some(id) = cursor.take() {
            check_projection_cancel(cancel)?;
            if !seen.insert(id.clone()) {
                break;
            }
            let Some(record) = self.history.get_at(&id, self.cut) else {
                break;
            };
            cursor = str_field(&record, "parent_uuid").map(str::to_owned);
            chain.push(record);
        }
        chain.reverse();
        Ok(chain)
    }

    pub(super) fn get(
        &self,
        id: &str,
        view: &AgentView,
        cancel: &CancellationToken,
    ) -> Result<HistoryRecord> {
        check_projection_cancel(cancel)?;
        Ok(self.get_with_chain(id, view, &self.chain(cancel)?))
    }

    pub(super) fn initial(
        &self,
        id: &str,
        view: &AgentView,
        replay: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<Event>> {
        check_projection_cancel(cancel)?;
        let chain = replay.then(|| self.chain(cancel)).transpose()?;
        Ok(self.initial_with_chain(id, view, chain.as_deref()))
    }

    pub(super) fn materialize_refresh(
        &self,
        event: &Event,
        view: &AgentView,
        cancel: &CancellationToken,
    ) -> Result<Arc<Event>> {
        check_projection_cancel(cancel)?;
        let chain = self.chain(cancel)?;
        let mut frame = self.sync(
            event.session_id.as_deref().unwrap_or_default(),
            &event.request_id,
            view,
            &chain,
            true,
            None,
        );
        frame.kind.clone_from(&event.kind);
        frame.created_at = event.created_at;
        Ok(Arc::new(frame))
    }

    pub(super) fn materialize_rewind(
        &self,
        marker: &Event,
        cancel: &CancellationToken,
    ) -> Result<Arc<Event>> {
        let mut event = marker.clone();
        let sid = event.session_id.as_deref().unwrap_or_default();
        event.fields = match event.kind.as_str() {
            "context_stats" => self.stats(Some(&self.chain(cancel)?)),
            "sync_session" => {
                let mut frame = self.sync(
                    sid,
                    &event.request_id,
                    &AgentView::default(),
                    &self.chain(cancel)?,
                    false,
                    None,
                );
                std::mem::take(&mut frame.fields)
            }
            "branch_targets" => self.branches(cancel)?,
            _ => unreachable!("rewind refresh marker"),
        };
        Ok(Arc::new(event))
    }

    pub(super) fn recompute_stats(&mut self, cancel: &CancellationToken) -> Result<Document> {
        let chain = self
            .history
            .chain_at(self.tip.as_deref(), false, self.cut, cancel)?;
        let stats = stats_for_chain(&chain);
        self.stats = stats.clone().into();
        Ok(stats)
    }

    pub(super) fn rewind(
        &self,
        id: &str,
        request: &str,
        draft: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<[Event; 3]> {
        let agent = AgentView::default();
        let chain = self.chain(cancel)?;
        Ok([
            event(
                id,
                request,
                "context_stats",
                self.stats(Some(&chain)),
                false,
            ),
            self.sync(id, request, &agent, &chain, false, draft),
            event(id, request, "branch_targets", self.branches(cancel)?, false),
        ])
    }
}

pub(super) fn check_projection_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(error(ErrorKind::Cancelled, "projection cancelled"));
    }
    Ok(())
}
fn start<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<tokio::sync::oneshot::Receiver<Result<T>>> {
    let (reply, result) = tokio::sync::oneshot::channel();
    let span = tracing::Span::current();
    std::thread::Builder::new()
        .name("wing-session-history".into())
        .spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| span.in_scope(work)))
                    .unwrap_or_else(|panic| {
                        let detail = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("unknown panic");
                        Err(error(
                            ErrorKind::Internal,
                            format!("session history worker failed: {detail}"),
                        ))
                    });
            let _ = reply.send(result);
        })
        .map_err(|source| crate::boundary::GatewayError {
            kind: ErrorKind::Unavailable,
            detail: "could not start session history worker".into(),
            source: Some(source.into()),
        })?;
    Ok(result)
}

async fn finish<T>(result: tokio::sync::oneshot::Receiver<Result<T>>) -> Result<T> {
    result
        .await
        .map_err(|source| crate::boundary::GatewayError {
            kind: ErrorKind::Internal,
            detail: "session history worker failed".into(),
            source: Some(source.into()),
        })?
}

pub(super) async fn settle<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    finish(start(work)?).await
}

pub(super) async fn run<T: Send + 'static>(
    cancel: &CancellationToken,
    work: impl FnOnce(&CancellationToken) -> Result<T> + Send + 'static,
) -> Result<T> {
    check_projection_cancel(cancel)?;
    let worker_cancel = cancel.child_token();
    let _abandoned = worker_cancel.clone().drop_guard();
    let result = start(move || {
        check_projection_cancel(&worker_cancel)?;
        work(&worker_cancel)
    })?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "projection cancelled")),
        result = finish(result) => result,
    }
}

fn document_array(documents: Vec<Document>) -> Value {
    Value::Array(documents.into_iter().map(Value::Object).collect())
}

fn projected_array(documents: Vec<HistoryRecord>) -> Value {
    Value::Array(
        documents
            .into_iter()
            .map(|row| Value::Object(row.into_document()))
            .collect(),
    )
}

fn projected_messages(chain: &[Arc<HistoryRecord>]) -> Vec<HistoryRecord> {
    let mut messages = history::messages(chain);
    for message in &mut messages {
        if let Some(media) = message.get_mut("media").and_then(Value::as_array_mut) {
            for item in media.iter_mut().filter_map(Value::as_object_mut) {
                // Persisted media omit optional values. BASE exposes name on each public reference.
                item.entry("name".to_owned()).or_insert(Value::Null);
            }
        }
    }
    messages
}

fn represented_in_history(draft: &Document, chain: &[Arc<HistoryRecord>]) -> bool {
    // S4's post-commit assistant event has its own UUID and carries the message timestamp.
    let Some(record) = chain
        .iter()
        .rev()
        .find(|record| str_field(record, "role") == Some("assistant"))
    else {
        return false;
    };
    if draft
        .get("uuid")
        .and_then(Value::as_str)
        .is_some_and(|id| str_field(record, "uuid") == Some(id))
    {
        return true;
    }
    if draft.get("ts").is_none_or(Value::is_null)
        || !matches!((draft.get("ts"), record.get("ts")), (Some(a), Some(b)) if crate::boundary::json::equal(a,b))
    {
        return false;
    }
    let draft = history::message(draft);
    let record = history::message(record);
    ["content", "reasoning_content", "tool_calls"]
        .into_iter()
        .all(|key| match (draft.get(key), record.get(key)) {
            (Some(a), Some(b)) => crate::boundary::json::equal(a, b),
            (None, None) => true,
            _ => false,
        })
}

pub(super) fn row(
    id: String,
    meta: &Document,
    settings: &AgentSettings,
    status: SessionStatus,
    first: Option<&str>,
) -> Option<SessionListRow> {
    let name = str_field(meta, "session_name")
        .filter(|name| !name.is_empty())
        .or(first.filter(|name| !name.is_empty()));
    let tags = tags(meta);
    if name.is_none() && tags.is_empty() {
        return None;
    }
    let model = &settings.model;
    Some(SessionListRow {
        sort_time: sort_time(&id, meta),
        id,
        fields: object(json!({"name":name,
        "created_at":meta.get("creation").and_then(|v| v.get("created_at")),"template_name":null,
        "workspace":meta.get("workspace"),"parent_session_id":meta.get("parent_session_id"),"last_interaction":meta.get("last_interaction"),
        "last_turn_end":meta.get("last_turn_end"),"last_turn_subtype":meta.get("last_turn_subtype"),"status":status_name(status),
        "tags":tags,"tag_meta":tag_meta(meta,&tags),"model_id":model.model_id,"model_name":model.model_name,"provider_name":model.provider_name,
        "model_display_name":model.display_name})),
    })
}

pub(super) fn cold_stats(
    history: &History,
    tip: Option<String>,
    cancel: &CancellationToken,
) -> Result<Document> {
    let chain = history.chain_at(tip.as_deref(), false, history.cut(), cancel)?;
    Ok(stats_for_chain(&chain))
}

fn stats_for_chain(chain: &[Arc<HistoryRecord>]) -> Document {
    let boundary = chain
        .iter()
        .rev()
        .find_map(|record| str_field(record, "usage_boundary_uuid"));
    let trusted = match boundary {
        Some(uuid) => chain
            .iter()
            .position(|record| str_field(record, "uuid") == Some(uuid))
            .map(|index| &chain[index + 1..]),
        None => Some(chain),
    };
    let server = trusted.into_iter().flatten().rev().find_map(|record| {
        record
            .get("usage")?
            .get("prompt_tokens")?
            .as_u64()
            .filter(|count| *count > 0)
    });
    let messages: Vec<_> = chain
        .iter()
        .filter(|record| str_field(record, "role") != Some("event"))
        .collect();
    let tokens = server.unwrap_or_else(|| messages.iter().map(|record| estimate(record)).sum());
    object(json!({"message_count":messages.len(),"total_tokens":tokens}))
}

fn estimate(record: &Document) -> u64 {
    use std::fmt::Write;
    let projected = history::message(record);
    let role = str_field(record, "role").unwrap_or_default();
    let mut text = format!("Message({role}");
    if let Some(id) = str_field(&projected, "tool_call_id") {
        let _ = write!(text, " tool_call_id={id}");
    }
    for (name, key) in [("reasoning", "reasoning_content"), ("content", "content")] {
        if let Some(value) = str_field(&projected, key).filter(|text| !text.is_empty()) {
            let _ = write!(text, " {name}={value:?}");
        }
    }
    if let Some(calls) = projected.get("tool_calls").and_then(Value::as_array) {
        text.push_str(" tool_calls=[");
        for (index, call) in calls.iter().enumerate() {
            if index != 0 {
                text.push_str(", ");
            }
            if let (Some(name), Some(arguments)) = (
                call.get("name").and_then(Value::as_str),
                call.get("arguments"),
            ) {
                let _ = write!(
                    text,
                    "{name}({})",
                    crate::boundary::json::value_text(arguments, serde_json::ser::CompactFormatter)
                );
            }
        }
        text.push(']');
    }
    text.push(')');
    let weighted: u64 = text.chars().map(|ch| if matches!(ch,'\u{4e00}'..='\u{9fff}'|'\u{3400}'..='\u{4dbf}'|'\u{f900}'..='\u{faff}'|'\u{2e80}'..='\u{2eff}') {7} else {3}).sum();
    let images: u64 = record
        .get("media")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|media| {
            let dimension = |name| media.get(name).and_then(Value::as_u64).unwrap_or_default();
            dimension("width")
                .saturating_mul(dimension("height"))
                .div_ceil(750)
        })
        .sum();
    weighted / 10 + images
}

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod tests;
