use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use axum::http::StatusCode;
use tokio_util::sync::DropGuard;

use super::wire::{HttpError, HttpResult};
use crate::boundary::{
    CancellationToken,
    event::{Connection, ConnectionKey},
};

const MAX_PENDING: usize = 64;
const MAX_FENCES: usize = 256;

type Table = Mutex<HashMap<ConnectionKey, Arc<Bindings>>>;

#[derive(Clone)]
pub(super) struct Connections(Arc<ConnectionStates>);

struct ConnectionStates {
    table: Arc<Table>,
    stop: CancellationToken,
    _stop_on_drop: DropGuard,
}

impl Default for Connections {
    fn default() -> Self {
        let stop = CancellationToken::new();
        Self(Arc::new(ConnectionStates {
            table: Arc::default(),
            _stop_on_drop: stop.clone().drop_guard(),
            stop,
        }))
    }
}

impl Connections {
    pub(super) fn get(&self, connection: &Connection) -> Arc<Bindings> {
        let mut table = self
            .0
            .table
            .lock()
            .expect("connection bindings lock poisoned");
        table
            .entry(connection.key.clone())
            .or_insert_with(|| {
                tokio::spawn(reap(
                    Arc::downgrade(&self.0.table),
                    connection.key.clone(),
                    connection.closed.clone(),
                    self.0.stop.clone(),
                ));
                Arc::new(Bindings::default())
            })
            .clone()
    }
}

async fn reap(
    table: Weak<Table>,
    key: ConnectionKey,
    closed: CancellationToken,
    stop: CancellationToken,
) {
    tokio::select! {
        () = stop.cancelled() => return,
        () = closed.cancelled() => {},
    }
    if let Some(table) = table.upgrade() {
        table
            .lock()
            .expect("connection bindings lock poisoned")
            .remove(&key);
    }
}

#[derive(Default)]
pub(super) struct Bindings {
    pub(super) list: Mutex<ListState>,
    ordinary: Mutex<Ordinary>,
}

#[derive(Default)]
pub(super) struct ListState {
    pub(super) generation: u64,
    pub(super) active: Option<u64>,
    pub(super) pending: Option<Arc<ListScan>>,
}

pub(super) struct ListScan {
    pub(super) generation: u64,
    pub(super) cancel: CancellationToken,
    pub(super) reset: CancellationToken,
}

#[derive(Default)]
struct Ordinary {
    order: u64,
    pending: HashMap<u64, Pending>,
    applied: HashMap<String, u64>,
    active: HashMap<String, CancellationToken>,
}

struct Pending {
    requested_sid: String,
    binding: bool,
    cancel: CancellationToken,
}

pub(super) struct Change {
    bindings: Arc<Bindings>,
    order: u64,
    pub(super) cancel: CancellationToken,
}

impl Bindings {
    pub(super) fn begin(
        self: &Arc<Self>,
        requested_sid: &str,
        binding: bool,
        closed: &CancellationToken,
    ) -> HttpResult<Change> {
        let mut state = self
            .ordinary
            .lock()
            .expect("session bindings lock poisoned");
        if state.pending.len() >= MAX_PENDING {
            return Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many pending session subscription changes",
            ));
        }
        state.order += 1;
        let order = state.order;
        let cancel = closed.child_token();
        state.pending.insert(
            order,
            Pending {
                requested_sid: requested_sid.to_owned(),
                binding,
                cancel: cancel.clone(),
            },
        );
        Ok(Change {
            bindings: self.clone(),
            order,
            cancel,
        })
    }
}

impl Ordinary {
    fn prune(&mut self) {
        self.active.retain(|_, stream| !stream.is_cancelled());
        if self.applied.len() > MAX_FENCES {
            // A stuck older request cannot retain an unbounded history of later binds and unbinds.
            if let Some(oldest_fence) = self.applied.values().copied().min() {
                self.pending.retain(|order, operation| {
                    let keep = *order > oldest_fence;
                    if !keep {
                        operation.cancel.cancel();
                    }
                    keep
                });
            }
        }
        let oldest_pending = self.pending.keys().copied().min().unwrap_or(u64::MAX);
        self.applied.retain(|_, order| *order > oldest_pending);
    }
}

impl Change {
    pub(super) fn apply(
        self,
        canonical: &str,
        bind: bool,
        action: impl FnOnce() -> HttpResult<()>,
    ) -> HttpResult<bool> {
        let mut state = self
            .bindings
            .ordinary
            .lock()
            .expect("session bindings lock poisoned");
        let Some(operation) = state.pending.remove(&self.order) else {
            return Ok(false);
        };
        if self.cancel.is_cancelled()
            || state
                .applied
                .get(canonical)
                .is_some_and(|order| *order > self.order)
        {
            state.prune();
            return Ok(false);
        }
        if let Err(error) = action() {
            state.prune();
            return Err(error);
        }
        let previous = if bind {
            state.active.insert(canonical.to_owned(), operation.cancel)
        } else {
            state.active.remove(canonical)
        };
        if let Some(previous) = previous {
            previous.cancel();
        }
        if !bind {
            for (order, pending) in &state.pending {
                if *order < self.order
                    && pending.binding
                    && (pending.requested_sid == operation.requested_sid
                        || pending.requested_sid == canonical)
                {
                    pending.cancel.cancel();
                }
            }
        }
        state.applied.insert(canonical.to_owned(), self.order);
        state.prune();
        Ok(true)
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        let mut state = self
            .bindings
            .ordinary
            .lock()
            .expect("session bindings lock poisoned");
        if let Some(operation) = state.pending.remove(&self.order) {
            operation.cancel.cancel();
            state.prune();
        }
    }
}

#[cfg(test)]
mod tests;
