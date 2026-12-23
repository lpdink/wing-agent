use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::mpsc;

use crate::boundary::{CancellationToken, ErrorKind, Result, ResultStream};

use super::error;

const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const QUEUE_ITEMS: usize = 128;
const SUBSCRIBERS: usize = 256;

struct Budget {
    bytes: std::sync::atomic::AtomicUsize,
    lagged: AtomicBool,
}

struct Item<T> {
    value: Arc<T>,
    size: usize,
    budget: Arc<Budget>,
}

impl<T> Drop for Item<T> {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.size, Ordering::Relaxed);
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
}

impl<T, F> Default for Hub<T, F> {
    fn default() -> Self {
        Self {
            members: Arc::default(),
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
        let budget = Arc::new(Budget {
            bytes: 0.into(),
            lagged: false.into(),
        });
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
                yield Ok((*item.value).clone());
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

    pub(super) fn subscriber_count(&self) -> u64 {
        self.members
            .lock()
            .unwrap()
            .values()
            .filter(|member| !member.cancel.is_cancelled() && !member.sender.is_closed())
            .count() as u64
    }

    pub(super) fn publish(
        &self,
        value: T,
        size: impl FnOnce(&T) -> usize,
        accepts: impl Fn(&F) -> bool,
    ) -> u64 {
        let mut members = self.members.lock().unwrap();
        if !members
            .values()
            .any(|member| !member.cancel.is_cancelled() && accepts(&member.filter))
        {
            return 0;
        }
        let size = size(&value);
        let value = Arc::new(value);
        let mut rejected = 0;
        members.retain(|_, member| {
            if member.cancel.is_cancelled() || member.sender.is_closed() {
                return false;
            }
            if !accepts(&member.filter) {
                return true;
            }
            let previous = member.budget.bytes.fetch_add(size, Ordering::Relaxed);
            let item = Item {
                value: value.clone(),
                size,
                budget: member.budget.clone(),
            };
            if previous.saturating_add(size) > QUEUE_BYTES || member.sender.try_send(item).is_err()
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
