use std::time::Duration;

use axum::{
    Json,
    extract::{OriginalUri, State},
    http::StatusCode,
    response::IntoResponse,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{
    HttpState, dto,
    wire::{self, Body, ClientId, HttpError, HttpResult, RequestCancel, ok},
};
use crate::boundary::{
    Document, ErrorKind, GatewayError,
    event::{SocketEvent, SocketSubscription},
    message::InboundMessage,
    session::{SessionStatus, SessionSubscription},
};
use crate::provider::token_count::{CountFields, RECEIPT_KEYS};

pub(super) async fn create(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(dto::Create(body)): Body<dto::Create>,
) -> HttpResult {
    let identity = state
        .sessions
        .create(body, &request.token)
        .await
        .map_err(HttpError::create)?;
    Ok(Json(json!({
        "session_id": identity.session_id,
        "template_name": identity.template_name.unwrap_or_default(),
        "workspace": identity.workspace,
        "backend": identity.backend,
        "parent_session_id": identity.parent_session_id,
        "title": identity.title,
    }))
    .into_response())
}

pub(super) async fn resume(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Resume>,
) -> HttpResult {
    let identity = state
        .sessions
        .resume(&body.session_id, body.agent.map(Into::into), &request.token)
        .await
        .map_err(HttpError::missing_session)?;
    Ok(Json(json!({"session_id": identity.session_id, "template_name": identity.template_name, "workspace": identity.workspace})).into_response())
}

pub(super) async fn fork(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Fork>,
) -> HttpResult {
    let (session_id, draft) = state
        .sessions
        .fork(&body.source_session_id, &body.target_uuid, &request.token)
        .await
        .map_err(|error| HttpError::missing(error, "session or uuid not found"))?;
    #[derive(serde::Serialize)]
    struct Forked {
        session_id: String,
        draft: Option<String>,
    }
    wire::json(&request.jobs, Forked { session_id, draft }).await
}

pub(super) async fn send(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Send>,
) -> HttpResult {
    let context = dto::context(body.session_id, body.request_id);
    let content = match body.content {
        dto::MessageText::Encodable(content) => content,
        dto::MessageText::Unencodable => {
            state
                .sessions
                .resume(&context.session_id, None, &request.token)
                .await
                .map_err(HttpError::missing_session)?;
            return Err(HttpError::bad(
                "message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)",
            ));
        }
    };
    let request_id = context.request_id.clone();
    let media = body
        .media
        .unwrap_or_default()
        .into_iter()
        .map(Into::into)
        .collect();
    state
        .sessions
        .post(
            InboundMessage {
                context,
                content,
                media,
                tool_call_id: body.tool_call_id,
                origin_session_id: body.origin_session_id,
                sender: None,
            },
            &request.token,
        )
        .await
        .map_err(HttpError::missing_session)?;
    Ok(Json(json!({"ok": true, "request_id": request_id})).into_response())
}

tokio::task_local! {
    pub(crate) static SOCKET_REBIND: (u64, bool, bool);
    pub(crate) static SOCKET_BIND_CANCEL: crate::boundary::CancellationToken;
}

pub(super) async fn subscribe(
    State(state): State<HttpState>,
    request: RequestCancel,
    ClientId(client_id): ClientId,
    Body(body): Body<dto::Subscribe>,
) -> HttpResult {
    let connection = state
        .connections
        .lookup(&client_id)
        .map_err(HttpError::connection)?;
    let change = state
        .bindings
        .get(&connection)
        .begin(&body.session_id, true, &connection.closed);
    let stream_cancel = change.cancel.clone();
    let guard = stream_cancel.clone().drop_guard();
    let replay = body.replay;
    let (kinds, private_assistant) = super::replay::with_pair_marker(replay, body.kinds);
    let subscription = SessionSubscription {
        session_id: body.session_id,
        client_id: connection.key.client_id.clone(),
        replay: body.replay,
        kinds,
    };
    let (
        SocketSubscription {
            session_id,
            mut events,
        },
        activate,
    ) = tokio::select! {
        biased;
        () = request.token.cancelled() => return Err(HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "request cancelled")),
        () = stream_cancel.cancelled() => return Err(subscription_cancelled(&connection.closed)),
        result = SOCKET_REBIND.scope((change.order(), replay, private_assistant), state.sessions.subscribe_socket(subscription, connection.key.clone(), state.connections.clone(), private_assistant, stream_cancel.clone())) => result.map_err(HttpError::missing_session)?,
    };
    let mut initial = Vec::with_capacity(if replay { 3 } else { 2 });
    for expected in [
        replay.then_some("sync_session"),
        Some("session_init"),
        Some("context_stats"),
    ]
    .into_iter()
    .flatten()
    {
        let next = tokio::select! {
            biased;
            () = request.token.cancelled() => return Err(HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "request cancelled")),
            () = stream_cancel.cancelled() => return Err(subscription_cancelled(&connection.closed)),
            next = events.next() => next,
        };
        let first = next
            .transpose()
            .map_err(HttpError::missing_session)?
            .map(|selected| selected.event);
        let first = first
            .filter(|event| event.kind == expected)
            .ok_or_else(|| {
                HttpError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session subscription initial frames are incomplete",
                )
            })?;
        initial.push(first);
    }
    let prepare = wire::offload(&request.jobs, {
        let registry = state.connections.clone();
        let key = connection.key.clone();
        let session_id = session_id.clone();
        move || {
            let cut = if replay && super::history_wire::snapshot_encodable(&initial[0]) {
                super::replay::Cut::capture(&initial[0])
            } else {
                if replay {
                    initial.remove(0);
                }
                super::replay::Cut::default()
            };
            let prepared = registry
                .prepare_session_binding(key, session_id, initial)
                .map_err(HttpError::connection)?;
            Ok::<_, HttpError>((prepared, cut))
        }
    });
    let (prepared, mut cut) = tokio::select! {
        biased;
        () = request.token.cancelled() => return Err(HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "request cancelled")),
        () = stream_cancel.cancelled() => return Err(subscription_cancelled(&connection.closed)),
        result = prepare => result??,
    };
    let jobs = request.jobs.clone();
    #[cfg(test)]
    let before_refresh = state.before_refresh;
    let bind_cancel = stream_cancel.clone();
    let events = Box::pin(async_stream::stream! {
        let failure = loop {
            let next = tokio::select! {
                biased;
                () = stream_cancel.cancelled() => break None,
                next = events.next() => next,
            };
            match next {
                Some(Ok(SocketEvent { event, turn, admitted })) => {
                    let (event, repeated) = if matches!(event.kind.as_str(), "sync_session" | "session_history_refreshed") {
                        #[cfg(test)]
                        let before_capture = before_refresh.lock().unwrap().take();
                        let snapshot = wire::offload(&jobs, move || {
                            #[cfg(test)]
                            if let Some(before_capture) = before_capture {
                                before_capture();
                            }
                            super::history_wire::snapshot_encodable(&event).then(|| {
                                let cut = replay.then(|| super::replay::Cut::capture(&event));
                                (event, cut)
                            })
                        });
                        match tokio::select! {
                            biased;
                            () = stream_cancel.cancelled() => break None,
                            result = snapshot => result,
                        } {
                            Ok(Some((event, snapshot_cut))) => {
                                if let Some(snapshot_cut) = snapshot_cut {
                                    cut = snapshot_cut;
                                }
                                (event, false)
                            }
                            Ok(None) => continue,
                            Err(_) => break Some(GatewayError::new(ErrorKind::Unavailable, "session refresh could not be processed")),
                        }
                    } else {
                        let repeated = replay && cut.observe(&event);
                        (event, repeated)
                    };
                    if !(repeated || private_assistant && event.kind == "assistant_turn") {
                        yield Ok(SocketEvent { event, turn, admitted });
                    }
                }
                Some(Err(error)) => break Some(error),
                None => break None,
            }
        };
        drop(events);
        drop(guard);
        if let Some(error) = failure { yield Err(error); }
    });
    let mut settle = None;
    if !change.apply(&session_id, true, || {
        if request.token.is_cancelled() {
            return Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "request cancelled",
            ));
        }
        if let crate::boundary::event::SessionBinding::Bound(work) = SOCKET_BIND_CANCEL
            .sync_scope(bind_cancel, || prepared(events, activate))
            .map_err(|error| {
                if error.code() == Some(super::SOCKET_BIND_SUPERSEDED) {
                    subscription_cancelled(&connection.closed)
                } else {
                    HttpError::connection(error)
                }
            })?
        {
            settle = work;
        }
        Ok(())
    })? {
        return Err(subscription_cancelled(&connection.closed));
    }
    if let Some(settle) = settle {
        wire::offload(&request.jobs, settle).await?;
    }
    Ok(ok())
}

fn subscription_cancelled(closed: &crate::boundary::CancellationToken) -> HttpError {
    if closed.is_cancelled() {
        return HttpError::bad("client not connected");
    }
    HttpError::new(StatusCode::CONFLICT, "session subscription superseded")
}

pub(super) async fn unsubscribe(
    State(state): State<HttpState>,
    request: RequestCancel,
    ClientId(client_id): ClientId,
    Body(body): Body<dto::Sid>,
) -> HttpResult {
    let connection = match state.connections.lookup(&client_id) {
        Ok(connection) => connection,
        Err(error)
            if matches!(
                error.kind,
                ErrorKind::InvalidInput | ErrorKind::NotFound | ErrorKind::Cancelled
            ) =>
        {
            return Ok(ok());
        }
        Err(error) => return Err(error.into()),
    };
    let change = state
        .bindings
        .get(&connection)
        .begin(&body.session_id, false, &connection.closed);
    let canonical = tokio::select! {
        biased;
        () = change.cancel.cancelled() => {
            if connection.closed.is_cancelled() { return Ok(ok()); }
            return Err(subscription_cancelled(&connection.closed));
        }
        result = state.sessions.canonical_session_id(&body.session_id, &request.token) => result?,
    };
    request.check()?;
    let canonical = canonical.as_deref().unwrap_or(&body.session_id);
    change.apply(canonical, false, || {
        state.connections.unbind_session(&connection.key, canonical);
        Ok(())
    })?;
    Ok(ok())
}

pub(super) async fn get_session(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let sid = dto::query_sid(&uri)?;
    let result = state
        .sessions
        .get(&sid, &request.token)
        .await
        .map_err(HttpError::session_read)?;
    wire::history_json(&request.jobs, result).await
}

pub(super) async fn info(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let sid = dto::query_sid(&uri)?;
    let result = state
        .sessions
        .info(&sid, &request.token)
        .await
        .map_err(HttpError::session_read)?;
    wire::json(&request.jobs, result).await
}

pub(super) async fn status(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let result = state
        .sessions
        .status(&dto::query_sid(&uri)?, &request.token)
        .await
        .map_err(HttpError::session_read)?;
    if result.status == SessionStatus::Inactive {
        return Err(HttpError::new(StatusCode::NOT_FOUND, "session not found"));
    }
    Ok(Json(
        json!({"session_id": result.session_id, "status": dto::status_name(result.status),
        "last_turn_end": result.last_turn_end, "last_turn_subtype": result.last_turn_subtype}),
    )
    .into_response())
}

pub(super) async fn branches(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let sid = dto::query_sid(&uri)?;
    let result = state
        .sessions
        .branches(&sid, &request.token)
        .await
        .map_err(HttpError::missing_session)?;
    wire::json(&request.jobs, result).await
}

pub(super) async fn cache(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let (sid, limit) = dto::cache_query(&uri)?;
    let result = state.sessions.cache(&sid, limit, &request.token).await?;
    wire::json(&request.jobs, result).await
}

pub(super) async fn update(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Update>,
) -> HttpResult {
    let (session_id, update) = body.split()?;
    state
        .sessions
        .update(dto::context(session_id, None), update, &request.token)
        .await?;
    Ok(ok())
}

fn with_ok(mut result: Document) -> Document {
    result.insert("ok".to_owned(), Value::Bool(true));
    result
}

pub(super) async fn tag(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Tag>,
) -> HttpResult {
    let result = state
        .sessions
        .tag(
            &body.session_id,
            body.add.unwrap_or_default(),
            body.remove.unwrap_or_default(),
            &request.token,
        )
        .await?;
    Ok(Json(with_ok(result)).into_response())
}

pub(super) async fn interrupt(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Sid>,
) -> HttpResult {
    state
        .sessions
        .interrupt(&body.session_id, &request.token)
        .await
        .map_err(HttpError::missing_session)?;
    Ok(ok())
}

pub(super) async fn release(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Sid>,
) -> HttpResult {
    let (released, detail) = state
        .sessions
        .release(&body.session_id, &request.token)
        .await
        .map_err(HttpError::missing_session)?;
    Ok(Json(json!({"ok": true, "released": released, "detail": detail})).into_response())
}

pub(super) async fn rewind(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Rewind>,
) -> HttpResult {
    let draft = state
        .sessions
        .rewind(
            dto::context(body.session_id, None),
            &body.target_uuid,
            &request.token,
        )
        .await?;
    #[derive(serde::Serialize)]
    struct Rewound {
        ok: bool,
        draft: Option<String>,
    }
    wire::json(&request.jobs, Rewound { ok: true, draft }).await
}

pub(super) async fn archive(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Archive>,
) -> HttpResult {
    let result = state
        .sessions
        .set_archived(&body.session_id, body.archived, &request.token)
        .await
        .map_err(|error| {
            if error.kind == ErrorKind::WriteUncertain {
                return HttpError::new(StatusCode::CONFLICT, error.detail);
            }
            HttpError::missing_session(error)
        })?;
    Ok(Json(with_ok(result)).into_response())
}

pub(super) async fn archives(State(state): State<HttpState>, request: RequestCancel) -> HttpResult {
    let sessions = state.sessions.list_archived(&request.token).await?;
    #[derive(serde::Serialize)]
    struct ArchivedSessions {
        sessions: Vec<Document>,
    }
    wire::json(&request.jobs, ArchivedSessions { sessions }).await
}

pub(super) async fn compact(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Compact>,
) -> HttpResult {
    const TIMEOUT: Duration = Duration::from_secs(1200);
    let compact = state.sessions.compact(
        dto::context(body.session_id, None),
        body.instruction,
        &request.token,
    );
    let result = tokio::time::timeout(TIMEOUT, compact).await;
    let result = match result {
        Ok(result) => result.map_err(|error| match error.kind {
            ErrorKind::TimedOut => {
                HttpError::new(StatusCode::GATEWAY_TIMEOUT, "compact timed out (1200s)")
            }
            ErrorKind::Cancelled if !request.token.is_cancelled() => {
                HttpError::new(StatusCode::CONFLICT, error.detail)
            }
            _ => HttpError::compact(error),
        })?,
        Err(_) => {
            request.token.cancel();
            return Err(HttpError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "compact timed out (1200s)",
            ));
        }
    };
    let mut result = result;
    result.insert("ok".into(), true.into());
    Ok(Json(CountFields(&result, &RECEIPT_KEYS)).into_response())
}

pub(super) async fn aside(
    State(state): State<HttpState>,
    request: RequestCancel,
    Body(body): Body<dto::Aside>,
) -> HttpResult {
    let context = dto::context(body.session_id, body.request_id);
    let request_id = context.request_id.clone();
    let mut result = state
        .sessions
        .aside_socket(
            context,
            body.content,
            request.token.clone(),
            state.connections.clone(),
        )
        .await
        .map_err(|error| match error.kind {
            ErrorKind::Cancelled if !request.token.is_cancelled() => {
                HttpError::new(StatusCode::CONFLICT, error.detail)
            }
            ErrorKind::Internal if error.detail.starts_with("aside failed: ") => {
                HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, error.detail)
            }
            _ => HttpError::missing_session(error),
        })?;
    result.insert("request_id".to_owned(), Value::String(request_id));
    wire::json(&request.jobs, with_ok(result)).await
}
