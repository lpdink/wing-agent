use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::agent::InstalledResources;
use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, agent::AgentSettings, event::Event,
    session::SessionStatus,
};
use crate::session::{
    api::{SessionIdentity, SessionListRow},
    http::budget::{
        JsonBudget, MAX_HTTP_HISTORY_BYTES, MAX_PROJECTION_SOURCE_BYTES, MAX_RESIDENT_EVENT_BYTES,
        MAX_SNAPSHOT_BYTES, check_replay_event, event_resident_bytes,
    },
};

use super::{
    error,
    history::{self, History},
    invalid,
    live::{Live, State, event},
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

    pub(super) fn resident_bytes(&self) -> usize {
        let tools = self.tools.iter().map(|tool| 32 + tool.len()).sum::<usize>();
        self.resources.as_ref().map_or(tools, |resources| {
            tools
                .saturating_add(resources.system_prompt.len())
                .saturating_add(resources.skills_info.len())
                .saturating_add(
                    resources
                        .skills
                        .iter()
                        .chain(resources.rules.iter())
                        .map(|entry| 32 + entry.len())
                        .sum::<usize>(),
                )
        })
    }

    fn charge(&self, budget: &mut JsonBudget) -> std::io::Result<()> {
        budget.charge(&self.tools)?;
        if let Some(resources) = &self.resources {
            budget.charge(&(
                resources.system_prompt.as_ref(),
                resources.skills_info.as_ref(),
                resources.skills.as_ref(),
                resources.rules.as_ref(),
            ))?;
        }
        Ok(())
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
    pub(super) tip: Option<String>,
    status: SessionStatus,
    started: Option<String>,
    asks: Vec<String>,
    assistant: Option<Arc<super::live::AssistantDraft>>,
    reasoning: super::live::StreamText,
    text: super::live::StreamText,
    uncommitted_tools: Vec<(Arc<str>, super::live::ToolDraft)>,
    timings: Document,
    pending: Vec<Arc<Document>>,
    stats: Arc<Document>,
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
        let pending = state
            .pending
            .values()
            .fold(0usize, |total, (_, bytes)| total.saturating_add(*bytes));
        let text = state.text.len().saturating_add(state.reasoning.len());
        if state.snapshot_overflow || pending.saturating_add(text) > MAX_SNAPSHOT_BYTES {
            return Err(projection_size());
        }
        Ok(Self::capture(state))
    }

    fn capture_fields(state: &State, replay: bool) -> Self {
        let mut cut = Self {
            meta: state.meta.clone(),
            template_name: str_field(&state.meta, "template_name").map(str::to_owned),
            settings: state.settings.clone(),
            history: state.history.clone(),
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
            cut.pending = state
                .pending
                .values()
                .map(|(value, _)| value.clone())
                .collect();
        }
        cut
    }

    fn stats(&self, chain: Option<&[Arc<Document>]>) -> Document {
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

    fn get_with_chain(&self, id: &str, agent: &AgentView, chain: &[Arc<Document>]) -> Document {
        let mut result = object(
            json!({"session_id":id,"name":self.meta.get("session_name"),"template_name":self.template_name,
            "workspace":self.settings.workspace,"status":status_name(self.status),"agent":self.agent(agent)}),
        );
        result.insert("messages".into(), document_array(projected_messages(chain)));
        result
    }

    pub(super) fn info(
        &self,
        agent: &AgentView,
        url: &str,
        thinking: bool,
        effort: Option<&str>,
    ) -> Document {
        let chain = self
            .stats
            .get("message_count")
            .and_then(Value::as_u64)
            .is_none()
            .then(|| self.history.chain(self.tip.clone(), false));
        let stats = self.stats(chain.as_deref());
        let model = &self.settings.model;
        let tags = tags(&self.meta);
        object(
            json!({"model":model.model_name,"model_id":model.model_id,"provider_name":model.provider_name,"model_display_name":model.display_name,
            "thinking":thinking,"reasoning_effort":effort,"api_url":url,"yolo":self.settings.yolo,"tools":agent.tools,
            "context_window_tokens":model.context_window_tokens,"keep_recent_tokens":model.keep_recent_tokens,"system_prompt":self.system_prompt(agent),
            "skills_info":agent.skills_info(&self.settings),"skills":agent.skills(),"rules":agent.rules(),"context_stats":{"message_count":stats.get("message_count"),"total_tokens":stats.get("total_tokens")},"total_tokens":stats.get("total_tokens"),
            "template_name":self.template_name,"session_name":self.meta.get("session_name"),"workdir":self.settings.workspace,
            "parent_session_id":self.meta.get("parent_session_id"),"status":status_name(self.status),"last_turn_end":self.meta.get("last_turn_end"),
            "last_turn_subtype":self.meta.get("last_turn_subtype"),"tags":tags,"tag_meta":tag_meta(&self.meta,&tags),"usage":self.usage}),
        )
    }

    pub(super) fn checked_branches(&self, cancel: &CancellationToken) -> Result<Document> {
        let mut budget = JsonBudget::new(MAX_SNAPSHOT_BYTES);
        let mut targets = Vec::new();
        for record in self.history.chain(self.tip.clone(), true) {
            check_projection_cancel(cancel)?;
            if str_field(&record, "role") == Some("user")
                && let Some(content) = str_field(&record, "content").filter(|s| !s.is_empty())
            {
                let target = json!({"uuid":record.get("uuid"),"role":"user","content":content.chars().take(100).collect::<String>()});
                budget
                    .spend(1)
                    .and_then(|()| budget.charge(&target))
                    .map_err(|_| projection_size())?;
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
        chain: &[Arc<Document>],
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
        let mut fields = object(
            json!({"uncommitted":uncommitted,"uncommitted_tools":tools_in_progress,
            "tool_execution_timings":timings,
            "status":status_name(self.status),"turn_started_at":self.started,"usage":self.usage,"draft":draft}),
        );
        fields.insert(
            "pending_user_messages".into(),
            document_array(
                self.pending
                    .iter()
                    .map(|message| (**message).clone())
                    .collect(),
            ),
        );
        fields.insert("messages".into(), document_array(projected_messages(chain)));
        fields.insert(
            "events".into(),
            document_array(history::facts(chain, &self.asks)),
        );
        if agent {
            fields.insert("agent".into(), Value::Object(self.agent(view)));
            if let Some(name) = self.meta.get("session_name") {
                fields.insert("name".into(), name.clone());
            }
        }
        fields.retain(|_, value| !value.is_null());
        event(id, request, "sync_session", fields, false)
    }

    fn draft(&self, chain: &[Arc<Document>]) -> (Option<Document>, Vec<Document>) {
        let assistant = self.assistant.as_ref().map(|draft| {
            object(json!({"role":"assistant", "content_blocks":draft.event.fields.get("content_blocks"),
                "ts":draft.event.fields.get("ts")}))
        }).filter(|draft| !represented_in_history(draft, chain));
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
            if message
                .as_ref()
                .and_then(|draft| draft.get("tool_calls"))
                .and_then(Value::as_array)
                .is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(call))
                })
            {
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
                object(json!({"role":"assistant","content":"","uuid":null}))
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
        chain: Option<&[Arc<Document>]>,
    ) -> Vec<Event> {
        let request = uuid::Uuid::new_v4().simple().to_string();
        let mut events = Vec::new();
        if let Some(chain) = chain {
            events.push(self.sync(id, &request, view, chain, true, None));
        }
        events.push(event(
            id,
            &request,
            "session_init",
            object(
                json!({"tools":view.tools,"model":self.settings.model.model_name,
            "permission_mode":if self.settings.yolo { "bypassPermissions" } else { "default" },
            "cwd":self.settings.workspace.as_deref().unwrap_or(std::path::Path::new(""))}),
            ),
            true,
        ));
        events.push(event(
            id,
            &request,
            "context_stats",
            self.stats(chain),
            false,
        ));
        events
    }

    fn checked_chain(
        &self,
        cancel: &CancellationToken,
        budget: &mut JsonBudget,
    ) -> Result<Vec<Arc<Document>>> {
        budget
            .spend(self.history.replay_bytes(self.tip.as_deref()))
            .map_err(|_| projection_size())?;
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut cursor = self.tip.clone();
        while let Some(id) = cursor.take() {
            check_projection_cancel(cancel)?;
            if !seen.insert(id.clone()) {
                break;
            }
            let Some(record) = self.history.get(&id) else {
                break;
            };
            cursor = str_field(&record, "parent_uuid").map(str::to_owned);
            chain.push(record);
        }
        chain.reverse();
        Ok(chain)
    }

    fn capture_budget(&self, view: &AgentView) -> Result<JsonBudget> {
        let mut budget = JsonBudget::new(MAX_SNAPSHOT_BYTES);
        if view.resources.is_none() {
            budget
                .charge(&(
                    &self.settings.system_prompt,
                    &self.settings.append_system_prompt,
                ))
                .map_err(|_| projection_size())?;
        }
        view.charge(&mut budget)
            .and_then(|()| {
                for message in &self.pending {
                    budget.charge(message.as_ref())?;
                    budget.spend(1)?;
                }
                for (id, tool) in &self.uncommitted_tools {
                    budget.spend(tool.fragment.wire_bytes().saturating_add(64))?;
                    budget.charge(&(id.as_ref(), tool.name(), tool.arguments()))?;
                }
                budget.spend(self.reasoning.wire_bytes() + self.text.wire_bytes() + 4)?;
                budget.charge(&(
                    self.assistant
                        .as_ref()
                        .and_then(|draft| draft.event.fields.get("content_blocks")),
                    &self.timings,
                    &self.usage,
                    self.stats.as_ref(),
                ))
            })
            .map_err(|_| projection_size())?;
        let mut source = JsonBudget::new(MAX_PROJECTION_SOURCE_BYTES);
        source
            .spend(MAX_SNAPSHOT_BYTES - budget.remaining())
            .map_err(|_| projection_size())?;
        Ok(source)
    }
    pub(super) fn checked_get(
        &self,
        id: &str,
        view: &AgentView,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        check_projection_cancel(cancel)?;
        let chain = self.checked_chain(cancel, &mut self.capture_budget(view)?)?;
        let result = self.get_with_chain(id, view, &chain);
        JsonBudget::new(MAX_HTTP_HISTORY_BYTES)
            .charge(&result)
            .map_err(|_| projection_size())?;
        Ok(result)
    }
    pub(super) fn checked_initial(
        &self,
        id: &str,
        view: &AgentView,
        replay: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<Event>> {
        check_projection_cancel(cancel)?;
        let chain = if replay {
            Some(self.checked_chain(cancel, &mut self.capture_budget(view)?)?)
        } else {
            None
        };
        let initial = self.initial_with_chain(id, view, chain.as_deref());
        initial
            .iter()
            .try_for_each(check_replay_event)
            .map_err(|_| projection_size())?;
        Ok(initial)
    }
    pub(super) fn materialize_refresh(
        &self,
        event: &Event,
        view: &AgentView,
        limits: &ProjectionLimits,
        cancel: &CancellationToken,
    ) -> Result<MaterializedRefresh> {
        check_projection_cancel(cancel)?;
        let mut permit = limits
            .retained
            .clone()
            .try_acquire_many_owned(MAX_RESIDENT_EVENT_BYTES as u32)
            .map_err(|_| {
                error(
                    ErrorKind::Overloaded,
                    "session refresh memory budget is busy",
                )
            })?;
        let chain = self.checked_chain(cancel, &mut self.capture_budget(view)?)?;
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
        check_replay_event(&frame).map_err(|_| projection_size())?;
        let bytes =
            event_resident_bytes(&frame, MAX_RESIDENT_EVENT_BYTES).ok_or_else(projection_size)?;
        drop(permit.split(MAX_RESIDENT_EVENT_BYTES - bytes));
        Ok(MaterializedRefresh {
            event: frame,
            _permit: permit,
        })
    }

    pub(super) fn recompute_stats(&mut self) -> Document {
        let stats = cold_stats(&self.history, self.tip.clone());
        self.stats = Arc::new(stats.clone());
        stats
    }

    pub(super) fn rewind(
        &self,
        id: &str,
        request: &str,
        draft: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<[Event; 3]> {
        let agent = AgentView::default();
        let mut budget = self.capture_budget(&agent)?;
        budget.charge(&draft).map_err(|_| projection_size())?;
        let chain = self.checked_chain(cancel, &mut budget)?;
        let events = [
            event(
                id,
                request,
                "context_stats",
                self.stats(Some(&chain)),
                false,
            ),
            self.sync(id, request, &agent, &chain, false, draft),
            event(
                id,
                request,
                "branch_targets",
                self.checked_branches(cancel)?,
                false,
            ),
        ];
        events
            .iter()
            .try_for_each(check_replay_event)
            .map_err(|_| projection_size())?;
        Ok(events)
    }
}

fn projection_size() -> crate::boundary::GatewayError {
    error(
        ErrorKind::Overloaded,
        "session snapshot exceeds its byte budget",
    )
}

fn check_projection_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(error(ErrorKind::Cancelled, "projection cancelled"));
    }
    Ok(())
}
pub(super) struct ProjectionLimits {
    workers: Arc<Semaphore>,
    retained: Arc<Semaphore>,
}

impl Default for ProjectionLimits {
    fn default() -> Self {
        Self {
            workers: Arc::new(Semaphore::new(2)),
            retained: Arc::new(Semaphore::new(2 * MAX_RESIDENT_EVENT_BYTES)),
        }
    }
}

impl ProjectionLimits {
    pub(super) fn reserve(&self, cancel: &CancellationToken) -> Result<ProjectionPermit> {
        check_projection_cancel(cancel)?;
        self.workers
            .clone()
            .try_acquire_owned()
            .map(ProjectionPermit)
            .map_err(|_| error(ErrorKind::Overloaded, "session read projection is busy"))
    }
}
pub(super) struct ProjectionPermit(OwnedSemaphorePermit);

impl ProjectionPermit {
    pub(super) async fn run<T: Send + 'static>(
        self,
        cancel: &CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        check_projection_cancel(cancel)?;
        let token = cancel.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = self.0;
            check_projection_cancel(&token)?;
            work(&token)
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "projection cancelled")),
            result = worker => result.map_err(|error| super::error(ErrorKind::Internal, format!("read projection failed: {error}")))?,
        }
    }
}
pub(super) struct MaterializedRefresh {
    pub(super) event: Event,
    _permit: OwnedSemaphorePermit,
}

fn document_array(documents: Vec<Document>) -> Value {
    Value::Array(documents.into_iter().map(Value::Object).collect())
}

fn projected_messages(chain: &[Arc<Document>]) -> Vec<Document> {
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

fn represented_in_history(draft: &Document, chain: &[Arc<Document>]) -> bool {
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
    if draft.get("ts").is_none_or(Value::is_null) || draft.get("ts") != record.get("ts") {
        return false;
    }
    let draft = history::message(draft);
    let record = history::message(record);
    ["content", "reasoning_content", "tool_calls"]
        .into_iter()
        .all(|key| draft.get(key) == record.get(key))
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

pub(super) fn cold_stats(history: &History, tip: Option<String>) -> Document {
    let chain = history.chain(tip, false);
    let boundary = chain
        .iter()
        .rev()
        .find_map(|record| str_field(record, "usage_boundary_uuid"));
    let trusted = match boundary {
        Some(uuid) => chain
            .iter()
            .position(|record| str_field(record, "uuid") == Some(uuid))
            .map(|index| &chain[index + 1..]),
        None => Some(chain.as_slice()),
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
                let _ = write!(text, "{name}({arguments})");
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
