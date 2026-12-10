//! Network actions and receipts for the draft composer.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use wing_api_client::{ApiClientError, models::CreateSessionRequest};

use crate::app::draft::{DraftCreation, DraftJob, FirstSend};
use crate::gateway::draft::{DraftHttp, ResolveAgentRequest, ResolvedAgent};
use crate::ui::chat_view::Submission;
use crate::ui::toast::Toast;

use super::{App, FetchPayload, FetchResult, OutgoingMessage, SessionUpdate, Transport};

pub struct DraftReply {
    client_id: String,
    job_id: String,
    outcome: Outcome,
}

enum Outcome {
    Resolve {
        request: ResolveAgentRequest,
        agent: Result<ResolvedAgent>,
        refresh: bool,
    },
    Workspace(Result<String>),
    Open {
        creation: Option<DraftCreation>,
        opened: Result<String>,
        message: OutgoingMessage,
    },
    Reset(Result<ResolvedAgent>),
    ReleaseFailed(anyhow::Error),
}

pub(in crate::app) async fn resolve_draft(app: &mut App, transport: &Transport) -> Result<()> {
    if let Some(draft) = app.draft_mut() {
        let request = draft.request.clone();
        let agent = transport.draft_http.resolve(&request).await?;
        app.apply_resolved_draft(request, agent);
    }
    Ok(())
}

pub(in crate::app) fn refresh_draft(
    app: &mut App,
    transport: Option<&Transport>,
    tx: &mpsc::Sender<FetchResult>,
) {
    if let (Some(transport), Some(draft)) = (transport, app.draft_mut())
        && draft.creation.is_none()
        && draft.job.is_none()
    {
        let request = draft.request.clone();
        let id = crate::protocol::generate_request_id();
        draft.job = Some(DraftJob::Resolve(id.clone()));
        let http = transport.draft_http.clone();
        spawn(transport, id, tx, async move {
            let agent = http.resolve(&request).await.map_err(anyhow::Error::from);
            Outcome::Resolve {
                request,
                agent,
                refresh: true,
            }
        });
    }
}

pub(in crate::app) fn new_draft(
    app: &mut App,
    transport: Option<&Transport>,
    tx: &mpsc::Sender<FetchResult>,
) {
    if app.draft_switch_blocked() {
        report_draft_error(app, "New draft", "wait for the current session operation");
        return;
    }
    let old_id = app.possible_subscription_target().map(str::to_owned);
    app.reset_to_draft();
    if let Some(transport) = transport {
        transport.forget_subscription();
        let id = crate::protocol::generate_request_id();
        app.draft_mut().unwrap().job = Some(DraftJob::Reset(id.clone()));
        let (http, draft_http, client_id) = (
            transport.http.clone(),
            transport.draft_http.clone(),
            transport.client_id.clone(),
        );
        spawn(transport, id, tx, async move {
            if let Some(id) = old_id
                && let Err(error) = release(&http, &id, &client_id).await
            {
                return Outcome::ReleaseFailed(error);
            }
            Outcome::Reset(
                draft_http
                    .resolve(&ResolveAgentRequest::default())
                    .await
                    .map_err(anyhow::Error::from),
            )
        });
    }
}

pub(super) async fn release(
    http: &wing_api_client::GatewayClient,
    id: &str,
    client_id: &str,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), http.unsubscribe(id, client_id))
        .await
        .context("unsubscribe timed out")?
        .context("unsubscribe failed")
}

pub(in crate::app) fn update_draft(
    app: &mut App,
    transport: Option<&Transport>,
    update: SessionUpdate,
    tx: &mpsc::Sender<FetchResult>,
) {
    let Some(draft) = app.draft_mut() else {
        return;
    };
    if update.title.is_some() {
        super::report_no_session(app);
        return;
    }
    if draft.job.is_some() || draft.creation.is_some() {
        report_draft_error(app, "Update", "finish the current draft operation first");
        return;
    }
    let Some(transport) = transport else {
        report_draft_error(app, "Update", "gateway disconnected");
        return;
    };
    let id = crate::protocol::generate_request_id();
    draft.job = Some(DraftJob::Resolve(id.clone()));
    let request = draft.updated_request(&update);
    let http = transport.draft_http.clone();
    spawn(transport, id, tx, async move {
        if let Some(workspace) = update.workspace {
            return Outcome::Workspace(http.validate_workspace(&workspace).await);
        }
        let agent = http.resolve(&request).await.map_err(anyhow::Error::from);
        Outcome::Resolve {
            request,
            agent,
            refresh: false,
        }
    });
}

pub(in crate::app) fn send_from_draft(
    app: &mut App,
    transport: Option<&Transport>,
    mut message: OutgoingMessage,
    tx: &mpsc::Sender<FetchResult>,
) {
    let Some(transport) = transport.filter(|_| app.user_input_ready()) else {
        restore_opening(app, message, "gateway disconnected");
        return;
    };
    let Some(draft) = app.draft_mut() else {
        return;
    };
    if draft.job.is_some() {
        restore_opening(app, message, "wait for the current draft operation");
        return;
    }
    if draft.resolved.is_none() {
        restore_opening(
            app,
            message,
            "agent settings are unavailable. Change the settings or use /sync",
        );
        return;
    }
    let session_id = match &draft.creation {
        Some(DraftCreation::Requested(id) | DraftCreation::Created(id)) => id.clone(),
        None => format!(
            "{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            uuid::Uuid::new_v4().simple()
        ),
    };
    let request = draft.create_request(session_id.clone());
    let thinking = draft.request.thinking;
    let previous = draft.creation.clone();
    let job_id = message.request_id.clone();
    draft.job = Some(DraftJob::Open(job_id.clone()));
    message.session_id = session_id;
    let (http, draft_http, client_id) = (
        transport.http.clone(),
        transport.draft_http.clone(),
        transport.client_id.clone(),
    );
    let ws = transport.ws.request_sender();
    spawn(transport, job_id, tx, async move {
        let mut creation = previous;
        let opened = open_session(
            &http,
            &draft_http,
            &ws,
            &client_id,
            request,
            thinking,
            &mut creation,
        )
        .await;
        Outcome::Open {
            creation,
            opened,
            message,
        }
    });
}

async fn open_session(
    http: &wing_api_client::GatewayClient,
    draft_http: &DraftHttp,
    ws: &crate::gateway::RequestSender,
    client_id: &str,
    request: CreateSessionRequest,
    thinking: Option<bool>,
    creation: &mut Option<DraftCreation>,
) -> Result<String> {
    let needs_resume = matches!(creation, Some(DraftCreation::Created(_)));
    let id = if let Some(DraftCreation::Created(id)) = creation {
        id.clone()
    } else {
        let first_attempt = creation.is_none();
        *creation = request.session_id.clone().map(DraftCreation::Requested);
        let response = draft_http.create(&request, thinking).await;
        if first_attempt
            && matches!(
                response.as_ref().map_err(Box::as_ref),
                Err(ApiClientError::Api {
                    status: 400 | 401 | 403 | 422,
                    ..
                })
            )
        {
            *creation = None;
        }
        let id = response.context("create session")?.session_id;
        *creation = Some(DraftCreation::Created(id.clone()));
        id
    };
    anyhow::ensure!(ws.is_open(), "event connection closed before subscription");
    let subscribed = draft_http.subscribe(&id, client_id).await;
    if needs_resume && subscribed.as_ref().is_err_and(|error| error.is_not_found()) {
        tokio::time::timeout(Duration::from_secs(8), http.resume_session(&id))
            .await
            .context("resume created session timed out")?
            .context("resume created session")?;
        draft_http
            .subscribe(&id, client_id)
            .await
            .context("subscribe to session")?;
    } else {
        subscribed.context("subscribe to session")?;
    }
    anyhow::ensure!(ws.is_open(), "event connection closed during subscription");
    Ok(id)
}

fn spawn(
    transport: &Transport,
    job_id: String,
    tx: &mpsc::Sender<FetchResult>,
    work: impl Future<Output = Outcome> + Send + 'static,
) {
    let client_id = transport.client_id.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = work.await;
        let _ = tx
            .send(FetchResult {
                session_id: String::new(),
                payload: FetchPayload::Draft(Box::new(DraftReply {
                    client_id,
                    job_id,
                    outcome,
                })),
            })
            .await;
    });
}

pub(super) fn apply_reply(
    app: &mut App,
    transport: &mut Option<Transport>,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
    tx: &mpsc::Sender<FetchResult>,
    reply: DraftReply,
) {
    let Some(draft) = app.draft_mut().filter(|draft| {
        draft
            .job
            .as_ref()
            .is_some_and(|job| job.id() == reply.job_id)
    }) else {
        return;
    };
    draft.job = None;
    let current = transport
        .as_ref()
        .filter(|t| t.client_id == reply.client_id);
    match reply.outcome {
        Outcome::Open {
            creation,
            opened,
            mut message,
        } => {
            draft.creation = creation;
            let opened = opened.and_then(|id| {
                current
                    .filter(|t| t.ws.request_sender().is_open())
                    .map(|t| (id, t))
                    .context("event connection closed before first submission")
            });
            match opened {
                Ok((id, transport)) => {
                    message.session_id = id.clone();
                    transport.remember_subscription(id.clone());
                    app.adopt_session_identity(id.clone());
                    app.await_session_snapshot(id.clone());
                    app.invalidate_session_cache();
                    app.first_sends.insert(
                        id.clone(),
                        std::sync::Arc::new(std::sync::Mutex::new(FirstSend::Pending)),
                    );
                    app.track_local_send(&id, &message.request_id);
                    super::spawn_send_message(transport, send_chain, message, tx.clone(), app);
                }
                Err(error) => restore_opening(app, message, format_args!("{error:#}")),
            }
        }
        Outcome::ReleaseFailed(error) if current.is_some() => {
            *transport = None;
            app.set_connected(false);
            report_draft_error(
                app,
                "Disconnecting old subscription",
                format_args!("{error:#}"),
            );
        }
        Outcome::Resolve {
            request,
            agent,
            refresh,
        } if current.is_some() => match agent {
            Ok(agent) => app.apply_resolved_draft(request, agent),
            Err(error) => {
                if refresh {
                    draft.resolved = None;
                }
                report_draft_error(app, "Resolve", format_args!("{error:#}"));
            }
        },
        Outcome::Reset(agent) if current.is_some() => match agent {
            Ok(agent) => app.apply_resolved_draft(ResolveAgentRequest::default(), agent),
            Err(error) => report_draft_error(app, "Resolve", format_args!("{error:#}")),
        },
        Outcome::Workspace(result) if current.is_some() => match result {
            Ok(workspace) => {
                draft.workspace = Some(workspace.clone());
                app.status.workdir = Some(workspace);
                app.refresh_title();
            }
            Err(error) => report_draft_error(app, "Workdir", format_args!("{error:#}")),
        },
        _ => {
            if app.connected {
                app.push_intent(crate::app::AppIntent::ResolveDraft);
            }
        }
    }
}

fn restore_opening(app: &mut App, message: OutgoingMessage, error: impl std::fmt::Display) {
    let submission = app
        .chat
        .take_pending(&message.request_id)
        .unwrap_or_else(|| Submission::new(message.content, message.images));
    app.restore_draft(submission);
    report_draft_error(app, "First message", error);
}

pub(super) fn report_draft_error(app: &mut App, action: &str, error: impl std::fmt::Display) {
    app.show_toast(Toast::warning(
        format!("{action} failed: {error}"),
        Duration::from_secs(5),
    ));
}
