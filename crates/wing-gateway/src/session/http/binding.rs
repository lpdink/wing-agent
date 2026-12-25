use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak},
};

use tokio_util::sync::DropGuard;

use super::wire::HttpResult;
use crate::boundary::{
    CancellationToken,
    event::{Connection, ConnectionKey},
};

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
    pending: BTreeMap<u64, Pending>,
    applied: HashMap<String, u64>,
    fences: BTreeMap<u64, String>,
    active: HashMap<String, Active>,
}

struct Pending {
    requested_sid: String,
    binding: bool,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct Active {
    order: u64,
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
    ) -> Change {
        let mut state = self
            .ordinary
            .lock()
            .expect("session bindings lock poisoned");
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
        Change {
            bindings: self.clone(),
            order,
            cancel,
        }
    }
}

impl Ordinary {
    fn record_fence(&mut self, canonical: &str, order: u64) {
        if let Some(previous) = self.applied.insert(canonical.to_owned(), order) {
            self.fences.remove(&previous);
        }
        self.fences.insert(order, canonical.to_owned());
    }

    fn prune_fences(&mut self) {
        // An unresolved alias can still name any SID with a newer applied change.
        let oldest = self
            .pending
            .first_key_value()
            .map_or(u64::MAX, |(order, _)| *order);
        while self
            .fences
            .first_key_value()
            .is_some_and(|(order, _)| *order <= oldest)
        {
            let (_, canonical) = self.fences.pop_first().unwrap();
            self.applied.remove(&canonical);
        }
    }
}

async fn retire_active(bindings: Weak<Bindings>, canonical: String, active: Active) {
    active.cancel.cancelled().await;
    if let Some(bindings) = bindings.upgrade() {
        let mut state = bindings
            .ordinary
            .lock()
            .expect("session bindings lock poisoned");
        if state
            .active
            .get(&canonical)
            .is_some_and(|current| current.order == active.order)
        {
            state.active.remove(&canonical);
        }
    }
}

impl Change {
    pub(super) fn order(&self) -> u64 {
        self.order
    }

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
            state.prune_fences();
            return Ok(false);
        }
        if let Err(error) = action() {
            state.prune_fences();
            return Err(error);
        }
        let previous = if bind {
            let active = Active {
                order: self.order,
                cancel: operation.cancel,
            };
            tokio::spawn(retire_active(
                Arc::downgrade(&self.bindings),
                canonical.to_owned(),
                active.clone(),
            ));
            state.active.insert(canonical.to_owned(), active)
        } else {
            state.active.remove(canonical)
        };
        if !bind {
            if let Some(previous) = previous {
                previous.cancel.cancel();
            }
            for (_, pending) in state.pending.range(..self.order) {
                if pending.binding
                    && (pending.requested_sid == operation.requested_sid
                        || pending.requested_sid == canonical)
                {
                    pending.cancel.cancel();
                }
            }
        }
        state.record_fence(canonical, self.order);
        state.prune_fences();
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
            state.prune_fences();
        }
    }
}

#[cfg(test)]
mod tests;
