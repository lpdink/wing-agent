use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use tokio::sync::{Semaphore, mpsc};

use crate::{
    boundary::{CancellationToken, ErrorKind, Result, ResultStream, event::Event},
    session::{
        api::SessionListChange,
        http::budget::{MAX_RESIDENT_EVENT_BYTES, event_resident_bytes_bounded},
    },
};

use super::{
    error,
    live::{Delivery, Publication},
};

const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const LARGE_EVENT_BYTES: usize = MAX_RESIDENT_EVENT_BYTES;
const INLINE_CLONE_BYTES: usize = 256 * 1024;
static CLONE_WORKERS: Semaphore = Semaphore::const_new(2);
const QUEUE_ITEMS: usize = 128;
const SUBSCRIBERS: usize = 256;

pub(super) trait Queued: Clone + Send + Sync + 'static {
    type Output: Send;

    fn owns_payload(&self) -> bool {
        true
    }

    fn into_output(self) -> Self::Output;
}

impl Queued for Publication {
    type Output = Delivery;

    fn owns_payload(&self) -> bool {
        match self {
            Self::Event(event, _) => Arc::strong_count(event) == 1,
            Self::Refresh(_) => true,
        }
    }

    fn into_output(self) -> Delivery {
        match self {
            Self::Event(event, _) => Delivery::Event(Arc::unwrap_or_clone(event)),
            Self::Refresh(refresh) => Delivery::Refresh(refresh),
        }
    }
}

impl Queued for SessionListChange {
    type Output = Self;

    fn into_output(self) -> Self {
        self
    }
}

pub(super) async fn clone_event(event: Arc<Event>) -> Result<Event> {
    match Arc::try_unwrap(event) {
        Ok(event) => Ok(event),
        Err(event)
            if matches!(
                event_resident_bytes_bounded(&event, INLINE_CLONE_BYTES, 128),
                Ok(Some(_))
            ) =>
        {
            Ok(Arc::unwrap_or_clone(event))
        }
        Err(event) => copy(move || Arc::unwrap_or_clone(event)).await,
    }
}

async fn copy<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let permit = CLONE_WORKERS
        .acquire()
        .await
        .expect("session clone pool stays open");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| error(ErrorKind::Internal, "session event copy failed"))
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
            // One large resident item is allowed in addition to the ordinary backlog.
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
    resident_bytes: usize,
    _charge: QueueReservation,
}

struct QueueReservation {
    charge: Charge,
    budget: Arc<Budget>,
}

impl Drop for QueueReservation {
    fn drop(&mut self) {
        match self.charge {
            Charge::Queued(bytes) => {
                self.budget.bytes.fetch_sub(bytes, Ordering::Relaxed);
            }
            Charge::Large => self.budget.large_pending.store(false, Ordering::Relaxed),
        }
    }
}

async fn take_item<T: Queued>(item: Item<T>) -> Result<T::Output> {
    let Item {
        value,
        resident_bytes,
        _charge,
    } = item;
    if resident_bytes <= INLINE_CLONE_BYTES
        || (Arc::strong_count(&value) == 1 && value.owns_payload())
    {
        return Ok(Arc::unwrap_or_clone(value).into_output());
    }
    copy(move || {
        let _charge = _charge;
        Arc::unwrap_or_clone(value).into_output()
    })
    .await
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
    publishing: Mutex<()>,
    list_reset: OnceLock<Arc<Mutex<CancellationToken>>>,
}

impl<T, F> Default for Hub<T, F> {
    fn default() -> Self {
        Self {
            members: Arc::default(),
            publishing: Mutex::default(),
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

impl<T: Queued, F: Send + 'static> Hub<T, F> {
    pub(super) fn subscribe(
        &self,
        filter: F,
        cancel: CancellationToken,
    ) -> Result<ResultStream<T::Output>> {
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
                let value = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break false,
                    value = take_item(item) => value,
                };
                if budget.lagged.load(Ordering::Acquire) { break true; }
                yield value;
            };
            drop(registration);
            drop(receiver);
            if lagged {
                yield Err(error(ErrorKind::Lagged, "session subscription backlog exceeded"));
            }
        }))
    }

    pub(super) fn has_subscribers(&self) -> bool {
        self.has_recipient(|_| true)
    }

    pub(super) fn has_recipient(&self, accepts: impl Fn(&F) -> bool) -> bool {
        self.members
            .lock()
            .unwrap()
            .values()
            .any(|member| !member.cancel.is_cancelled() && accepts(&member.filter))
    }

    pub(super) fn publish(
        &self,
        value: T,
        size: impl FnOnce(&T) -> usize,
        accepts: impl Fn(&F) -> bool,
    ) -> u64 {
        let _publication = self.publishing.lock().unwrap();
        let recipients: Vec<_> = self
            .members
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, member)| {
                (!member.cancel.is_cancelled() && accepts(&member.filter)).then_some(*id)
            })
            .collect();
        if recipients.is_empty() {
            return 0;
        }
        let size = size(&value);
        let value = Arc::new(value);
        let mut members = self.members.lock().unwrap();
        let mut rejected = 0;
        for id in recipients {
            let Some(member) = members.get(&id) else {
                continue;
            };
            if member.cancel.is_cancelled() || member.sender.is_closed() {
                members.remove(&id);
                continue;
            }
            let sent = member.budget.reserve(size).is_some_and(|charge| {
                member
                    .sender
                    .try_send(Item {
                        value: value.clone(),
                        resident_bytes: size,
                        _charge: QueueReservation {
                            charge,
                            budget: member.budget.clone(),
                        },
                    })
                    .is_ok()
            });
            if !sent {
                member.budget.lagged.store(true, Ordering::Release);
                members.remove(&id);
                rejected += 1;
            }
        }
        rejected
    }

    pub(super) fn retire_matching(&self, accepts: impl Fn(&F) -> bool) {
        self.members.lock().unwrap().retain(|_, member| {
            if accepts(&member.filter) {
                member.budget.lagged.store(true, Ordering::Release);
                false
            } else {
                true
            }
        });
    }

    pub(super) fn retire_lagged(&self) {
        self.retire_matching(|_| true);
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
