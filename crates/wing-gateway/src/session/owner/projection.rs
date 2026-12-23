use std::{borrow::Cow, collections::BTreeSet, sync::Arc};

use serde_json::{Value, json};

use crate::agent::InstalledResources;
use crate::boundary::{
    Document, Result, agent::AgentSettings, event::Event, session::SessionStatus,
};
use crate::session::api::{SessionIdentity, SessionListRow};

use super::{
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
            if let Ok(installed) = native.installed_configuration()
                && same_resource_scope(settings, &installed.settings)
            {
                return Self {
                    tools: installed
                        .executable_tools
                        .iter()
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

    pub(super) fn wire_bytes(&self) -> usize {
        fn strings(values: &[String]) -> usize {
            values.iter().map(|value| value.len() + 4).sum()
        }
        let resources = self.resources.as_ref().map_or(0, |resources| {
            resources.system_prompt.len()
                + resources.skills_info.len()
                + strings(&resources.skills)
                + strings(&resources.rules)
        });
        strings(&self.tools)
            .saturating_add(resources)
            .saturating_mul(6)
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
        && cut.tool_refs == installed.tool_refs
}

pub(super) fn tools(live: &Live, settings: &AgentSettings) -> AgentView {
    let control = live.control.lock().unwrap().clone();
    AgentView::capture(&control, settings)
}

pub(super) fn identity(live: &Live) -> SessionIdentity {
    let state = live.state.lock().unwrap();
    let field = |name| str_field(&state.meta, name).map(str::to_owned);
    SessionIdentity {
        session_id: live.id().into(),
        template_name: field("template_name"),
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
    pub(super) settings: AgentSettings,
    pub(super) history: Arc<History>,
    pub(super) tip: Option<String>,
    status: SessionStatus,
    started: Option<String>,
    asks: Vec<String>,
    assistant: Option<Arc<Document>>,
    reasoning: String,
    text: String,
    uncommitted_tools: Vec<Document>,
    timings: Document,
    pending: Vec<Document>,
    stats: Document,
    pub(super) usage: Document,
}

impl Snapshot {
    pub(super) fn capture(state: &State) -> Self {
        Self {
            meta: state.meta.clone(),
            settings: state.settings.clone(),
            history: state.history.clone(),
            tip: state.tip.clone(),
            status: state.status(),
            started: state.active.as_ref().map(|active| active.started.clone()),
            asks: state.asks.iter().cloned().collect(),
            assistant: state.assistant.clone(),
            reasoning: state.reasoning.clone(),
            text: state.text.clone(),
            uncommitted_tools: state.tools.values().cloned().collect(),
            timings: state.timings.clone(),
            pending: state
                .pending
                .values()
                .map(|(value, _)| value.clone())
                .collect(),
            stats: state.stats.clone(),
            usage: state.usage.clone(),
        }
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

    pub(super) fn get(&self, id: &str, agent: &AgentView) -> Document {
        let chain = self.history.chain(self.tip.clone(), false);
        object(
            json!({"session_id":id,"name":self.meta.get("session_name"),"template_name":self.meta.get("template_name"),
            "workspace":self.settings.workspace,"status":status_name(self.status),"messages":history::messages(&chain),"agent":self.agent(agent)}),
        )
    }

    pub(super) fn info(
        &self,
        agent: &AgentView,
        url: &str,
        thinking: bool,
        effort: Option<&str>,
    ) -> Document {
        let chain = self.history.chain(self.tip.clone(), false);
        let stats = self.stats(Some(&chain));
        let model = &self.settings.model;
        let tags = tags(&self.meta);
        object(
            json!({"model":model.model_name,"model_id":model.model_id,"provider_name":model.provider_name,"model_display_name":model.display_name,
            "thinking":thinking,"reasoning_effort":effort,"api_url":url,"yolo":self.settings.yolo,"tools":agent.tools,
            "context_window_tokens":model.context_window_tokens,"keep_recent_tokens":model.keep_recent_tokens,"system_prompt":self.system_prompt(agent),
            "skills_info":agent.skills_info(&self.settings),"skills":agent.skills(),"rules":agent.rules(),"context_stats":{"message_count":stats.get("message_count"),"total_tokens":stats.get("total_tokens")},"total_tokens":stats.get("total_tokens"),
            "template_name":self.meta.get("template_name"),"session_name":self.meta.get("session_name"),"workdir":self.settings.workspace,
            "parent_session_id":self.meta.get("parent_session_id"),"status":status_name(self.status),"last_turn_end":self.meta.get("last_turn_end"),
            "last_turn_subtype":self.meta.get("last_turn_subtype"),"tags":tags,"tag_meta":tag_meta(&self.meta,&tags),"usage":self.usage}),
        )
    }

    pub(super) fn branches(&self) -> Document {
        let mut targets: Vec<_> = self
            .history
            .chain(self.tip.clone(), true)
            .iter()
            .filter_map(|record| {
                if str_field(record, "role") != Some("user") {
                    return None;
                }
                let content = str_field(record, "content").filter(|s| !s.is_empty())?;
                Some(json!({"uuid":record.get("uuid"),"role":"user","content":content.chars().take(100).collect::<String>()}))
            })
            .collect();
        targets.push(json!({"uuid":"current","content":"(current)","role":"user"}));
        object(json!({"targets":targets}))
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
        let mut fields = object(
            json!({"messages":history::messages(chain),"events":history::facts(chain,&self.asks),"uncommitted":uncommitted,
            "uncommitted_tools":tools_in_progress,"tool_execution_timings":self.timings,"pending_user_messages":self.pending,
            "status":status_name(self.status),"turn_started_at":self.started,"usage":self.usage,"draft":draft}),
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
        let assistant = self
            .assistant
            .as_deref()
            .filter(|draft| !represented_in_history(draft, chain));
        let mut message = assistant.map(history::message).or_else(|| {
            (!self.text.is_empty() || !self.reasoning.is_empty()).then(|| {
                history::message(&object(json!({
                    "role":"assistant", "content":self.text, "reasoning_content":self.reasoning,
                })))
            })
        });
        let mut pending = Vec::new();
        for tool in &self.uncommitted_tools {
            let Some(call) = str_field(tool, "tool_call_id") else {
                continue;
            };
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
            let arguments = tool
                .get("tool_args")
                .and_then(Value::as_object)
                .cloned()
                .or_else(|| {
                    if tool.get("is_final").and_then(Value::as_bool) != Some(true)
                        && !self.timings.contains_key(call)
                    {
                        return None;
                    }
                    str_field(tool, "args_fragment")
                        .and_then(|raw| serde_json::from_str::<Document>(raw).ok())
                });
            let Some(arguments) = arguments else {
                pending.push(object(json!({"tool_call_id":call,"tool_name":tool.get("tool_name"),"args_fragment":tool.get("args_fragment")})));
                continue;
            };
            let draft = message.get_or_insert_with(|| {
                object(json!({"role":"assistant","content":"","uuid":null}))
            });
            let calls = draft
                .entry("tool_calls")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(calls) = calls.as_array_mut() {
                calls.push(json!({"id":call,"name":tool.get("tool_name"),"arguments":arguments}));
            }
        }
        (message, pending)
    }

    pub(super) fn initial(&self, id: &str, view: impl Into<AgentView>, replay: bool) -> Vec<Event> {
        let view = view.into();
        let request = uuid::Uuid::new_v4().simple().to_string();
        let chain = replay.then(|| self.history.chain(self.tip.clone(), false));
        let mut events = Vec::new();
        if let Some(chain) = &chain {
            events.push(self.sync(id, &request, &view, chain, true, None));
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
            self.stats(chain.as_deref()),
            false,
        ));
        events
    }

    pub(super) fn recompute_stats(&mut self) -> Document {
        self.stats = cold_stats(&self.history, self.tip.clone());
        self.stats.clone()
    }

    pub(super) fn rewind(&self, id: &str, request: &str, draft: Option<String>) -> [Event; 3] {
        let chain = self.history.chain(self.tip.clone(), false);
        [
            event(
                id,
                request,
                "context_stats",
                self.stats(Some(&chain)),
                false,
            ),
            self.sync(id, request, &AgentView::default(), &chain, false, draft),
            event(id, request, "branch_targets", self.branches(), false),
        ]
    }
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
mod tests;
