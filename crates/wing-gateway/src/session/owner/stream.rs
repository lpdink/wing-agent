use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use tokio::sync::mpsc;

use crate::{
    boundary::{CancellationToken, ErrorKind, Result, ResultStream},
    session::{api::SessionListChange, http::budget::JsonBudget},
};

use super::{error, live::Delivery};

const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const LARGE_EVENT_BYTES: usize = 64 * 1024 * 1024;
const QUEUE_ITEMS: usize = 128;
const SUBSCRIBERS: usize = 256;

pub(super) trait QueueCharge {
    fn event_bytes(&self) -> Option<usize>;
}

impl QueueCharge for Delivery {
    fn event_bytes(&self) -> Option<usize> {
        match self {
            Self::Event(event) => {
                let mut budget = JsonBudget::new(LARGE_EVENT_BYTES);
                Some(match budget.charge_event(event) {
                    Ok(()) => LARGE_EVENT_BYTES - budget.remaining(),
                    Err(_) => LARGE_EVENT_BYTES + 1,
                })
            }
            Self::Refresh(_) => None,
        }
    }
}

impl QueueCharge for SessionListChange {
    fn event_bytes(&self) -> Option<usize> {
        None
    }
}

#[derive(Default)]
struct Budget {
    bytes: AtomicUsize,
    large_pending: AtomicBool,
    lagged: AtomicBool,
}

enum Charge {
    Queued(usize),
    Large,
}

impl Budget {
    fn reserve(&self, bytes: usize) -> Option<Charge> {
        if bytes > QUEUE_BYTES {
            // A single event can exceed the backlog only when the transport can frame it.
            return (bytes <= LARGE_EVENT_BYTES
                && !self.large_pending.swap(true, Ordering::Relaxed))
            .then_some(Charge::Large);
        }
        self.bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                let next = previous + bytes;
                (next <= QUEUE_BYTES).then_some(next)
            })
            .ok()
            .map(|_| Charge::Queued(bytes))
    }
}

struct Item<T> {
    value: Arc<T>,
    charge: Charge,
    budget: Arc<Budget>,
}

impl<T> Drop for Item<T> {
    fn drop(&mut self) {
        match self.charge {
            Charge::Queued(bytes) => {
                self.budget.bytes.fetch_sub(bytes, Ordering::Relaxed);
            }
            Charge::Large => self.budget.large_pending.store(false, Ordering::Relaxed),
        }
    }
}

struct Subscriber<T, F> {
    filter: F,
    sender: mpsc::Sender<Item<T>>,
    cancel: CancellationToken,
    budget: Arc<Budget>,
}

type Subscribers<T, F> = Mutex<HashMap<uuid::Uuid, Subscriber<T, F>>>;

pub(super) struct Hub<T, F> {
    members: Arc<Subscribers<T, F>>,
    list_reset: OnceLock<Arc<Mutex<CancellationToken>>>,
}

impl<T, F> Default for Hub<T, F> {
    fn default() -> Self {
        Self {
            members: Arc::default(),
            list_reset: OnceLock::new(),
        }
    }
}

struct Registration<T, F> {
    id: uuid::Uuid,
    members: Weak<Subscribers<T, F>>,
}

impl<T, F> Drop for Registration<T, F> {
    fn drop(&mut self) {
        if let Some(members) = self.members.upgrade() {
            members.lock().unwrap().remove(&self.id);
        }
    }
}

impl<T: Clone + Send + Sync + 'static, F: Send + 'static> Hub<T, F> {
    pub(super) fn subscribe(
        &self,
        filter: F,
        cancel: CancellationToken,
    ) -> Result<ResultStream<T>> {
        let mut members = self.members.lock().unwrap();
        members.retain(|_, member| !member.cancel.is_cancelled());
        if members.len() == SUBSCRIBERS {
            return Err(error(ErrorKind::Overloaded, "too many subscriptions"));
        }
        let id = uuid::Uuid::new_v4();
        let registration = Registration {
            id,
            members: Arc::downgrade(&self.members),
        };
        let (sender, mut receiver) = mpsc::channel(QUEUE_ITEMS);
        let budget = Arc::new(Budget::default());
        members.insert(
            id,
            Subscriber {
                filter,
                sender,
                cancel: cancel.clone(),
                budget: budget.clone(),
            },
        );
        Ok(Box::pin(async_stream::stream! {
            let lagged = loop {
                if budget.lagged.load(Ordering::Acquire) { break true; }
                let item = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break false,
                    item = receiver.recv() => item,
                };
                if budget.lagged.load(Ordering::Acquire) { break true; }
                let Some(item) = item else { break false; };
                let value = (*item.value).clone();
                drop(item);
                yield Ok(value);
            };
            drop(registration);
            drop(receiver);
            if lagged {
                yield Err(error(ErrorKind::Lagged, "session subscription backlog exceeded"));
            }
        }))
    }

    pub(super) fn has_subscribers(&self) -> bool {
        self.members
            .lock()
            .unwrap()
            .values()
            .any(|member| !member.cancel.is_cancelled())
    }

    pub(super) fn publish(
        &self,
        value: T,
        size: impl FnOnce(&T) -> usize,
        accepts: impl Fn(&F) -> bool,
    ) -> u64
    where
        T: QueueCharge,
    {
        let mut members = self.members.lock().unwrap();
        if !members
            .values()
            .any(|member| !member.cancel.is_cancelled() && accepts(&member.filter))
        {
            return 0;
        }
        let size = value.event_bytes().unwrap_or_else(|| size(&value));
        let value = Arc::new(value);
        let mut rejected = 0;
        members.retain(|_, member| {
            if member.cancel.is_cancelled() || member.sender.is_closed() {
                return false;
            }
            if !accepts(&member.filter) {
                return true;
            }
            let Some(charge) = member.budget.reserve(size) else {
                member.budget.lagged.store(true, Ordering::Release);
                rejected += 1;
                return false;
            };
            if member
                .sender
                .try_send(Item {
                    value: value.clone(),
                    charge,
                    budget: member.budget.clone(),
                })
                .is_err()
            {
                member.budget.lagged.store(true, Ordering::Release);
                rejected += 1;
                return false;
            }
            true
        });
        rejected
    }

    pub(super) fn retire_lagged(&self) {
        for (_, member) in self.members.lock().unwrap().drain() {
            member.budget.lagged.store(true, Ordering::Release);
        }
    }

    pub(super) fn close(&self) {
        for (_, member) in self.members.lock().unwrap().drain() {
            member.cancel.cancel();
        }
    }
}

impl super::Sessions {
    pub(crate) fn list_reset_epoch(&self) -> Arc<Mutex<CancellationToken>> {
        self.core.list.list_reset.get_or_init(Arc::default).clone()
    }

    /// Invalidate pending list snapshots and retire established watches after a committed reload.
    pub fn reset_list_watchers(&self) {
        self.publish_list_reload(|| Ok::<_, std::convert::Infallible>(()))
            .unwrap();
    }

    /// Commit a prepared configuration and invalidate list snapshots at the same boundary.
    pub fn publish_list_reload<T, E>(
        &self,
        publish: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let epoch = self.list_reset_epoch();
        let mut previous = epoch.lock().unwrap();
        let result = publish()?;
        std::mem::take(&mut *previous).cancel();
        self.core.list.publish(
            crate::session::api::SessionListChange::Reset,
            |_| 0,
            |_| true,
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
