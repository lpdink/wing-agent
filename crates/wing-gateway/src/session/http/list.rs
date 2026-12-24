use std::{
    collections::{HashSet, VecDeque},
    io::{self, Write},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{OriginalUri, State},
    http::StatusCode,
};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::DropGuard;

use super::{
    HttpState,
    binding::{Bindings, ListScan},
    dto,
    wire::{self, Body, ClientId, HttpError, HttpResult, RequestCancel, ok},
};
use crate::{
    boundary::{
        CancellationToken, Document, ErrorKind, ResultStream,
        event::{Connection, ConnectionKey},
    },
    session::api::{SessionHttp, SessionListChange, SessionListRow, SessionListWatch},
};

const COALESCE: Duration = Duration::from_millis(25);
const ROWS_PER_BATCH: usize = 8;
const FRAME_LIMIT: usize = 8 * 1024 * 1024;

struct Reservation {
    bindings: Arc<Bindings>,
    key: ConnectionKey,
    scan: Arc<ListScan>,
}

impl Reservation {
    fn reserve(state: &HttpState, connection: &Connection, generation: u64) -> HttpResult<Self> {
        let reset = state.list_reset.lock().unwrap();
        if !state
            .sessions
            .list_configuration_current()
            .map_err(HttpError::list_read)?
        {
            return Err(HttpError::invalidated());
        }
        let bindings = state.bindings.get(connection);
        let mut list = bindings
            .list
            .lock()
            .expect("session list bindings lock poisoned");
        if let Some(prior) = list.pending.take_if(|scan| scan.reset.is_cancelled()) {
            prior.cancel.cancel();
        }
        let threshold = list
            .pending
            .as_ref()
            .map_or(list.generation, |scan| scan.generation);
        if generation <= threshold {
            return Err(HttpError::new(
                StatusCode::CONFLICT,
                "session list generation is obsolete",
            ));
        }
        let scan = Arc::new(ListScan {
            generation,
            cancel: connection.closed.child_token(),
            reset: reset.clone(),
        });
        if let Some(prior) = list.pending.replace(scan.clone()) {
            prior.cancel.cancel();
        }
        drop(list);
        Ok(Self {
            bindings,
            key: connection.key.clone(),
            scan,
        })
    }

    fn bind(
        &self,
        state: &HttpState,
        frames: ResultStream<Document>,
        request: &CancellationToken,
    ) -> HttpResult<()> {
        // Use the same lock order as reserve and serialize binding against reload.
        let _reset = state.list_reset.lock().unwrap();
        let mut list = self
            .bindings
            .list
            .lock()
            .expect("session list bindings lock poisoned");
        if self.scan.reset.is_cancelled()
            || self.scan.cancel.is_cancelled()
            || request.is_cancelled()
            || !list
                .pending
                .as_ref()
                .is_some_and(|scan| Arc::ptr_eq(scan, &self.scan))
        {
            return Err(HttpError::invalidated());
        }
        state
            .connections
            .bind_list(&self.key, self.scan.generation, frames)
            .map_err(|error| {
                if self.scan.cancel.is_cancelled()
                    || matches!(error.kind, ErrorKind::NotFound | ErrorKind::Cancelled)
                {
                    HttpError::invalidated()
                } else {
                    error.into()
                }
            })?;
        list.pending = None;
        list.generation = self.scan.generation;
        list.active = Some(self.scan.generation);
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut list = self
            .bindings
            .list
            .lock()
            .expect("session list bindings lock poisoned");
        if list
            .pending
            .as_ref()
            .is_some_and(|scan| Arc::ptr_eq(scan, &self.scan))
        {
            list.pending = None;
            self.scan.cancel.cancel();
        }
    }
}

fn project(row: SessionListRow, watch: bool) -> Document {
    let mut fields = row.fields;
    fields.insert("id".to_owned(), Value::String(row.id));
    if watch {
        fields.insert("sort_time".to_owned(), Value::from(row.sort_time));
    }
    fields
}

pub(super) async fn list(
    State(state): State<HttpState>,
    request: RequestCancel,
    OriginalUri(uri): OriginalUri,
) -> HttpResult {
    let filter = dto::list_filter(&uri)?;
    let rows = state
        .sessions
        .list(filter, &request.token)
        .await
        .map_err(HttpError::list_read)?;
    #[derive(Serialize)]
    struct OrdinaryList {
        sessions: Vec<Document>,
    }
    let bytes = wire::offload(move || {
        wire::encode(&OrdinaryList {
            sessions: rows.into_iter().map(|row| project(row, false)).collect(),
        })
    })
    .await??;
    Ok(wire::respond(bytes))
}

fn authorize(state: &HttpState, client_id: &str, body: &dto::ListWatch) -> HttpResult<Connection> {
    state
        .connections
        .authorize_list(client_id, &body.token.0)
        .map_err(|error| match error.kind {
            ErrorKind::NotFound => HttpError::bad(error.detail),
            _ => HttpError::connection(error),
        })
}

pub(super) async fn subscribe(
    State(state): State<HttpState>,
    request: RequestCancel,
    ClientId(client_id): ClientId,
    Body(body): Body<dto::ListWatch>,
) -> HttpResult {
    let connection = authorize(&state, &client_id, &body)?;
    let reservation = Reservation::reserve(&state, &connection, body.generation)?;
    let cancel = reservation.scan.cancel.clone();
    let guard = cancel.clone().drop_guard();
    let generation = body.generation;
    let SessionListWatch { rows, changes } = tokio::select! {
        biased;
        () = request.token.cancelled() => return Err(HttpError::invalidated()),
        () = cancel.cancelled() => return Err(HttpError::invalidated()),
        () = reservation.scan.reset.cancelled() => return Err(HttpError::invalidated()),
        result = state.sessions.watch_list(cancel.clone()) => result.map_err(HttpError::list_read)?,
    };
    let prepare = wire::offload(move || {
        #[derive(Serialize)]
        struct Snapshot {
            generation: u64,
            seq: u64,
            sessions: Vec<Document>,
        }
        let visible = rows.iter().map(|row| row.id.clone()).collect();
        let sessions = rows.into_iter().map(|row| project(row, true)).collect();
        (
            wire::encode(&Snapshot {
                generation,
                seq: 0,
                sessions,
            }),
            visible,
        )
    });
    let (snapshot, visible) = tokio::select! {
        biased;
        () = request.token.cancelled() => return Err(HttpError::invalidated()),
        () = cancel.cancelled() => return Err(HttpError::invalidated()),
        () = reservation.scan.reset.cancelled() => return Err(HttpError::invalidated()),
        result = prepare => result?,
    };
    let snapshot = snapshot?;
    let frames = frames(
        state.sessions.clone(),
        reservation.scan.clone(),
        changes,
        visible,
        guard,
    );
    reservation.bind(&state, frames, &request.token)?;
    Ok(wire::respond(snapshot))
}

pub(super) async fn unsubscribe(
    State(state): State<HttpState>,
    request: RequestCancel,
    ClientId(client_id): ClientId,
    Body(body): Body<dto::ListWatch>,
) -> HttpResult {
    let connection = authorize(&state, &client_id, &body)?;
    request.check()?;
    let bindings = state.bindings.get(&connection);
    let mut list = bindings
        .list
        .lock()
        .expect("session list bindings lock poisoned");
    state
        .connections
        .unbind_list_through(&connection.key, body.generation)
        .map_err(HttpError::connection)?;
    if list
        .pending
        .as_ref()
        .is_some_and(|scan| scan.generation <= body.generation)
    {
        let scan = list.pending.take().expect("matching scan present");
        scan.cancel.cancel();
    }
    if list.active.is_some_and(|active| active <= body.generation) {
        list.active = None;
    }
    list.generation = list.generation.max(body.generation);
    Ok(ok())
}

#[derive(Default)]
struct Dirty {
    ids: VecDeque<String>,
    seen: HashSet<String>,
    archive: bool,
}

struct Batch {
    ids: Vec<String>,
    archive: bool,
}

impl Dirty {
    fn accept(&mut self, change: Option<crate::boundary::Result<SessionListChange>>) -> bool {
        match change {
            Some(Ok(SessionListChange::Changed(id))) => {
                if self.seen.insert(id.clone()) {
                    self.ids.push_back(id);
                }
                true
            }
            Some(Ok(SessionListChange::ArchiveChanged)) => {
                self.archive = true;
                true
            }
            Some(Ok(SessionListChange::Reset)) => false,
            Some(Err(error)) => {
                tracing::warn!(kind = ?error.kind, "Session list invalidation stream failed");
                false
            }
            None => {
                tracing::warn!("Session list invalidation stream ended");
                false
            }
        }
    }
}

async fn next_batch(
    changes: &mut ResultStream<SessionListChange>,
    pending: &mut Dirty,
) -> Option<Batch> {
    if pending.ids.is_empty() && !pending.archive {
        if !pending.accept(changes.next().await) {
            return None;
        }
        let wait = tokio::time::sleep(COALESCE);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                biased;
                () = &mut wait => break,
                change = changes.next() => if !pending.accept(change) { return None; },
            }
        }
    }
    let mut ids = Vec::new();
    for _ in 0..ROWS_PER_BATCH {
        let Some(id) = pending.ids.pop_front() else {
            break;
        };
        pending.seen.remove(&id);
        ids.push(id);
    }
    Some(Batch {
        ids,
        archive: std::mem::take(&mut pending.archive),
    })
}

async fn collect_during<T>(
    changes: &mut ResultStream<SessionListChange>,
    pending: &mut Dirty,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result = &mut work => return Some(result),
            change = changes.next() => if !pending.accept(change) { return None; },
        }
    }
}

#[derive(Default)]
struct Delta {
    upsert: Vec<SessionListRow>,
    remove: Vec<String>,
    archive: bool,
}

async fn resolve(
    sessions: &dyn SessionHttp,
    visible: &mut HashSet<String>,
    batch: Batch,
    cancel: &CancellationToken,
) -> crate::boundary::Result<Delta> {
    let mut delta = Delta {
        archive: batch.archive,
        ..Delta::default()
    };
    for id in batch.ids {
        match sessions.list_row(&id, cancel).await? {
            Some(row) => {
                visible.insert(row.id.clone());
                delta.upsert.push(row);
            }
            None if visible.remove(&id) => delta.remove.push(id),
            None => {}
        }
    }
    Ok(delta)
}

fn frames(
    sessions: Arc<dyn SessionHttp>,
    scan: Arc<ListScan>,
    mut changes: ResultStream<SessionListChange>,
    mut visible: HashSet<String>,
    guard: DropGuard,
) -> ResultStream<Document> {
    Box::pin(async_stream::stream! {
        let _guard = guard;
        let generation = scan.generation;
        let cancel = &scan.cancel;
        let mut seq = 0;
        let mut pending = Dirty::default();
        'delivery: loop {
            let dirty = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = scan.reset.cancelled() => break,
                batch = next_batch(&mut changes, &mut pending) => batch,
            };
            let Some(batch) = dirty else { break; };
            let delta = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = scan.reset.cancelled() => break,
                result = collect_during(&mut changes, &mut pending, resolve(sessions.as_ref(), &mut visible, batch, cancel)) => result,
            };
            let Some(delta) = delta else { break; };
            let delta = match delta {
                Ok(delta) => delta,
                Err(error) => {
                    tracing::warn!(kind = ?error.kind, %error, "Session list row projection failed");
                    break;
                }
            };
            if delta.upsert.is_empty() && delta.remove.is_empty() && !delta.archive { continue; }
            let encoded = wire::offload(move || build_deltas(generation, seq, delta, FRAME_LIMIT));
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = scan.reset.cancelled() => break,
                result = collect_during(&mut changes, &mut pending, encoded) => result,
            };
            let Some(Ok((batch, complete))) = result else { break; };
            for frame in batch {
                if cancel.is_cancelled() { return; }
                if scan.reset.is_cancelled() { break 'delivery; }
                seq += 1;
                yield Ok(frame);
            }
            if !complete {
                tracing::warn!(generation, "Session list delta cannot be split at the wire frame limit");
                break;
            }
        }
        drop(changes);
        cancel.cancel();
        yield Ok(Document::from_iter([
            ("type".to_owned(), json!("session_list_reset")),
            ("generation".to_owned(), json!(generation)),
            ("seq".to_owned(), json!(seq + 1)),
        ]));
    })
}

// BASE measures delta size with ASCII escaping before the WS writer takes ownership.
#[derive(Default)]
struct AsciiSize(usize);

impl Write for AsciiSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes
            .iter()
            .map(|byte| match byte {
                0..=0x7e => 1,
                0x7f | 0xc0..=0xef => 6,
                0xf0..=0xff => 12,
                _ => 0,
            })
            .sum::<usize>();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn build_deltas(generation: u64, seq: u64, delta: Delta, limit: usize) -> (Vec<Document>, bool) {
    let mut stack = vec![(
        delta
            .upsert
            .into_iter()
            .map(|row| Value::Object(project(row, true)))
            .collect::<Vec<_>>(),
        delta.remove,
        delta.archive,
    )];
    let mut batch = Vec::new();
    while let Some((upsert, remove, archive)) = stack.pop() {
        let mut frame = Document::from_iter([
            ("type".to_owned(), json!("session_list_changed")),
            ("generation".to_owned(), json!(generation)),
            ("seq".to_owned(), json!(seq + batch.len() as u64 + 1)),
            ("upsert".to_owned(), Value::Array(upsert)),
            ("remove".to_owned(), json!(remove)),
        ]);
        if archive {
            frame.insert("archive_changed".to_owned(), Value::Bool(true));
        }
        let mut size = AsciiSize::default();
        if serde_json::to_writer(&mut size, &frame).is_err() {
            return (batch, false);
        }
        if size.0 <= limit {
            batch.push(frame);
            continue;
        }
        let Some(Value::Array(mut upsert)) = frame.swap_remove("upsert") else {
            return (batch, false);
        };
        if upsert.len() < 2 {
            return (batch, false);
        }
        let second = upsert.split_off(upsert.len() / 2);
        stack.push((second, remove, archive));
        stack.push((upsert, Vec::new(), false));
    }
    (batch, true)
}

#[cfg(test)]
mod tests;
