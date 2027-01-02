use std::time::Duration;

use wing_api_client::models::{CreateSessionRequest, ResolveAgentRequest, ResolvedAgent};

use crate::protocol::ClientRequest;
use crate::ui::status_bar::{ModelUpdate, StatusData};
use crate::ui::toast::Toast;
use crate::ui::welcome::SessionFacts;

use super::{App, intent::SessionUpdate};

pub(super) enum SessionView {
    Draft(Box<Draft>),
    Session(String),
}

impl SessionView {
    pub fn session(id: String) -> Self {
        Self::Session(id)
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Draft(_) => None,
            Self::Session(id) => Some(id),
        }
    }
}

#[derive(Clone)]
pub(super) enum DraftCreation {
    Requested(String),
    Created(String),
}

pub(super) enum DraftJob {
    Resolve(String),
    Open(String),
    Reset(String),
}

impl DraftJob {
    pub fn id(&self) -> &str {
        match self {
            Self::Resolve(id) | Self::Open(id) | Self::Reset(id) => id,
        }
    }
}

pub(super) enum FirstSend {
    Pending,
    Attempting(String),
    Uncertain(ClientRequest),
    Confirmed(String),
}

#[derive(Default)]
pub(super) struct Draft {
    pub request: ResolveAgentRequest,
    pub resolved: Option<ResolvedAgent>,
    pub creation: Option<DraftCreation>,
    pub job: Option<DraftJob>,
}

impl Draft {
    pub fn new(workspace: Option<String>) -> Self {
        Self {
            request: ResolveAgentRequest {
                workspace,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn updated_request(&self, update: &SessionUpdate) -> ResolveAgentRequest {
        // Switching templates starts from the new template's settings, as in a session.
        let mut request = if let Some(template) = &update.agent {
            ResolveAgentRequest {
                template: Some(template.clone()),
                workspace: self.request.workspace.clone(),
                ..Default::default()
            }
        } else {
            self.request.clone()
        };
        if let Some(model_id) = &update.model_id {
            request.agent.get_or_insert_with(Default::default).model_id = Some(model_id.clone());
        }
        if let Some(effort) = &update.reasoning_effort {
            request.agent.get_or_insert_with(Default::default).effort = Some(effort.clone());
        }
        if let Some(yolo) = update.yolo {
            request.agent.get_or_insert_with(Default::default).yolo = Some(yolo);
        }
        if let Some(thinking) = update.thinking {
            request.thinking = Some(thinking);
        }
        request
    }

    pub fn create_request(&self, session_id: String) -> CreateSessionRequest {
        CreateSessionRequest {
            template_name: self
                .resolved
                .as_ref()
                .map(|agent| agent.template_name.clone()),
            workspace: self.request.workspace.clone(),
            thinking: self.request.thinking,
            agent: self.request.agent.clone(),
            session_id: Some(session_id),
            parent_session_id: crate::cmd::common::session_id_from_env(),
            ..Default::default()
        }
    }
}

impl App {
    pub(super) fn draft_mut(&mut self) -> Option<&mut Draft> {
        match &mut self.view {
            SessionView::Draft(draft) => Some(draft),
            SessionView::Session(_) => None,
        }
    }

    pub(super) fn reset_to_draft(&mut self) {
        if let Some(id) = self.subscription_target().map(str::to_owned) {
            self.mark_send_stream_lost(Some(&id));
        }
        self.first_send = None;
        self.pending_session_snapshot = None;
        self.recover_live_only = false;
        self.history_incomplete = false;
        self.draft_recovery_epoch = self.draft_recovery_epoch.wrapping_add(1);
        self.view = SessionView::Draft(Box::new(Draft::new(self.launch_workspace.clone())));
        self.clear_ask_state();
        self.close_model_panel();
        self.popup
            .invalidate_branch_session(super::popup_state::BRANCH_NO_SESSION);
        self.popup.close_active();
        self.cancel_selection();
        self.chat.clear();
        self.clear_aside();
        self.session_facts = None;
        self.status = StatusData {
            connected: self.connected,
            workdir: self.launch_workspace.clone(),
            ..Default::default()
        };
        self.finish_compaction();
        self.finish_turn();
        self.turn.reset_usage();
        self.turn.last_result = false;
        self.invalidate_session_cache();
        self.refresh_title();
        self.sync_program_status();
    }

    pub(super) fn apply_resolved_draft(
        &mut self,
        request: ResolveAgentRequest,
        agent: ResolvedAgent,
    ) {
        let Some(draft) = self.draft_mut() else {
            return;
        };
        draft.request = request;
        let workspace = draft.request.workspace.clone();
        let model = ModelUpdate {
            id: agent.model_id.clone(),
            name: agent.model.clone(),
            provider: agent.provider_name.clone(),
            display_name: agent.model_display_name.clone(),
        };
        let window = agent.context_window_tokens;
        let effort = agent.reasoning_effort.clone();
        let (template, thinking, yolo) = (agent.template_name.clone(), agent.thinking, agent.yolo);
        let facts = SessionFacts {
            skills: agent.skills.len(),
            rules: agent.rules.len(),
        };
        draft.resolved = Some(agent);
        self.session_facts = Some(facts);
        self.status.set_model(model);
        self.status.agent = Some(template);
        self.status.thinking = thinking;
        self.status.reasoning_effort = effort;
        self.status.yolo = yolo;
        self.status.context_window_tokens = window;
        self.status.workdir = workspace;
        self.refresh_title();
    }

    pub(super) fn show_draft_details(&mut self, skills: bool) -> bool {
        let SessionView::Draft(draft) = &self.view else {
            return false;
        };
        let Some(agent) = &draft.resolved else {
            self.show_toast(Toast::warning(
                "Agent configuration unavailable. Use /sync to retry.",
                Duration::from_secs(4),
            ));
            return true;
        };
        let text = if skills {
            skills_details(&agent.skills_info)
        } else {
            let usage = context_usage(0, 0, agent.context_window_tokens);
            let mut text = format!(
                "Agent: {}\n{usage}Keep recent tokens: {}\nTools: {}\n",
                agent.template_name,
                agent.keep_recent_tokens,
                agent.tools.join(", "),
            );
            append_system_prompt(&mut text, &agent.system_prompt);
            text
        };
        self.chat
            .push(crate::ui::chat_view::ChatCell::SystemMessage(text));
        true
    }

    pub(super) fn draft_opening(&self) -> bool {
        matches!(&self.view, SessionView::Draft(draft) if matches!(draft.job, Some(DraftJob::Open(_))))
    }

    pub(super) fn draft_switch_blocked(&self) -> bool {
        matches!(&self.view, SessionView::Draft(draft) if matches!(draft.job, Some(DraftJob::Open(_) | DraftJob::Reset(_))))
    }

    pub(super) fn has_unconfirmed_first_send(&self, session_id: &str) -> bool {
        self.session_id() == Some(session_id)
            && self.first_send.as_ref().is_some_and(|state| {
                matches!(
                    *state.lock().unwrap(),
                    FirstSend::Attempting(_) | FirstSend::Uncertain(_)
                )
            })
    }

    pub(super) fn confirm_first_send(&mut self, session_id: &str, request_id: &str) -> bool {
        if self.session_id() != Some(session_id) {
            return false;
        }
        let Some(state) = &self.first_send else {
            return false;
        };
        {
            let mut state = state.lock().unwrap();
            let id = match &*state {
                FirstSend::Attempting(id) | FirstSend::Confirmed(id) => id,
                FirstSend::Uncertain(request) => &request.request_id,
                FirstSend::Pending => return false,
            };
            if id != request_id {
                return false;
            }
            // Queued sends can still hold the shared state after the app releases it.
            *state = FirstSend::Confirmed(request_id.to_owned());
        }
        self.first_send = None;
        true
    }
}

pub(super) fn skills_details(skills: &str) -> String {
    if skills.is_empty() {
        "No skills loaded.".into()
    } else {
        skills.into()
    }
}

pub(super) fn context_usage(message_count: i64, tokens: i64, window: i64) -> String {
    format!("Messages: {message_count}\nTokens: {tokens} / {window}\n")
}

pub(super) fn append_system_prompt(text: &mut String, prompt: &str) {
    if !prompt.is_empty() {
        text.push_str("\n--- System Prompt ---\n");
        text.push_str(prompt);
    }
}
