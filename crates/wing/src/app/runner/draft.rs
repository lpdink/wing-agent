//! Network actions and receipts for the draft composer.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use wing_api_client::models::{CreateSessionRequest, ResolveAgentRequest, ResolvedAgent};
use wing_api_client::{ApiClientError, GatewayClient};

use crate::app::draft::{DraftCreation, DraftJob, FirstSend};
use crate::app::transport::{SessionSubscriptions, draft_request};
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
    Open {
        creation: Option<DraftCreation>,
        opened: Result<String>,
        message: OutgoingMessage,
    },
    Reset {
        request: ResolveAgentRequest,
        agent: Result<ResolvedAgent>,
    },
    ReleaseFailed(anyhow::Error),
}

pub(in crate::app) async fn resolve_draft(app: &mut App, transport: &Transport) -> Result<()> {
    if let Some(draft) = app.draft_mut() {
        let request = draft.request.clone();
        let agent = draft_request(transport.http.resolve_agent(&request)).await?;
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
        let http = transport.http.clone();
        spawn(transport, id, tx, async move {
            let agent = draft_request(http.resolve_agent(&request))
                .await
                .map_err(anyhow::Error::from);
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
    app.reset_to_draft();
    if let Some(transport) = transport {
        transport.subscriptions.suspend();
        let id = crate::protocol::generate_request_id();
        let draft = app.draft_mut().unwrap();
        draft.job = Some(DraftJob::Reset(id.clone()));
        let request = draft.request.clone();
        let http = transport.http.clone();
        let subscriptions = transport.subscriptions.clone();
        spawn(transport, id, tx, async move {
            if let Err(error) = subscriptions.clear().await {
                return Outcome::ReleaseFailed(error);
            }
            let agent = draft_request(http.resolve_agent(&request))
                .await
                .map_err(anyhow::Error::from);
            Outcome::Reset { request, agent }
        });
    }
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
    let mut request = draft.updated_request(&update);
    let http = transport.http.clone();
    spawn(transport, id, tx, async move {
        let agent = async {
            if let Some(workspace) = update.workspace {
                request.workspace = Some(validate_workspace(&http, &workspace).await?);
            }
            Ok(draft_request(http.resolve_agent(&request)).await?)
        }
        .await;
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
        None => uuid::Uuid::new_v4().simple().to_string(),
    };
    let request = draft.create_request(session_id.clone());
    let previous = draft.creation.clone();
    let job_id = message.request_id.clone();
    draft.job = Some(DraftJob::Open(job_id.clone()));
    message.session_id = session_id;
    let http = transport.http.clone();
    let subscriptions = transport.subscriptions.clone();
    let ws = transport.ws.request_sender();
    spawn(transport, job_id, tx, async move {
        let mut creation = previous;
        let opened = open_session(&http, &subscriptions, &ws, request, &mut creation).await;
        Outcome::Open {
            creation,
            opened,
            message,
        }
    });
}

async fn open_session(
    http: &GatewayClient,
    subscriptions: &SessionSubscriptions,
    ws: &crate::gateway::RequestSender,
    request: CreateSessionRequest,
    creation: &mut Option<DraftCreation>,
) -> Result<String> {
    let needs_resume = matches!(creation, Some(DraftCreation::Created(_)));
    let id = if let Some(DraftCreation::Created(id)) = creation {
        id.clone()
    } else {
        create_or_confirm(http, &request, creation).await?
    };
    anyhow::ensure!(ws.is_open(), "event connection closed before subscription");
    let subscribed = subscriptions.subscribe(&id, Some(true)).await;
    if needs_resume && subscribed.as_ref().is_err_and(|error| error.is_not_found()) {
        draft_request(http.resume_session(&id))
            .await
            .context("resume created session")?;
        subscriptions
            .subscribe(&id, Some(true))
            .await
            .context("subscribe to session")?;
    } else {
        subscribed.context("subscribe to session")?;
    }
    anyhow::ensure!(ws.is_open(), "event connection closed during subscription");
    Ok(id)
}

async fn create_or_confirm(
    http: &GatewayClient,
    request: &CreateSessionRequest,
    creation: &mut Option<DraftCreation>,
) -> Result<String> {
    let id = request
        .session_id
        .as_ref()
        .context("missing draft session key")?;
    let retry = creation.is_some();
    *creation = Some(DraftCreation::Requested(id.clone()));
    let result = draft_request(http.create_session(request)).await;
    let id =
        match result {
            Ok(response) => response.session_id,
            Err(error)
                if matches!(
                    error.as_ref(),
                    ApiClientError::Api {
                        status: 400 | 401 | 403 | 422,
                        ..
                    }
                ) =>
            {
                if retry {
                    // Resume checks durable storage as well as the work set, without creating a session.
                    match draft_request(http.resume_session(id)).await {
                        Ok(response) => {
                            *creation = Some(DraftCreation::Created(response.session_id.clone()));
                            return Ok(response.session_id);
                        }
                        Err(lookup) if lookup.is_not_found() && !lookup.is_session_archived() => {}
                        Err(lookup) => return Err(lookup).context(format!(
                            "could not confirm whether {id} was created after rejection: {error}"
                        )),
                    }
                }
                *creation = None;
                return Err(error).context("create session");
            }
            Err(error) => return Err(error).context("create session"),
        };
    *creation = Some(DraftCreation::Created(id.clone()));
    Ok(id)
}

async fn validate_workspace(http: &GatewayClient, path: &str) -> Result<String> {
    let absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        let (kind, tail) = match path.split_once('/') {
            Some(("~", tail)) => ("home", tail),
            _ if path == "~" => ("home", ""),
            _ if path.starts_with('~') => {
                anyhow::bail!("Use an absolute path for another user's home directory")
            }
            _ => ("cwd", path),
        };
        let roots = draft_request(http.workspace_roots()).await?;
        let find = |kind| roots.iter().find(|root| root.kind == kind);
        // The gateway deduplicates its home and working directory.
        let root = find(kind)
            .or_else(|| if kind == "cwd" { find("home") } else { None })
            .ok_or_else(|| {
                anyhow::anyhow!("Gateway {kind} is unavailable; use an absolute path")
            })?;
        format!("{}/{tail}", root.path.trim_end_matches('/'))
    };
    Ok(draft_request(http.check_workspace_directory(&absolute)).await?)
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
        Outcome::Reset { request, agent } if current.is_some() => match agent {
            Ok(agent) => app.apply_resolved_draft(request, agent),
            Err(error) => report_draft_error(app, "Resolve", format_args!("{error:#}")),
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
