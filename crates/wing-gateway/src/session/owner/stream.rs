use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{sync::mpsc, time::Instant};

use crate::{
    boundary::{
        CancellationToken, ErrorKind, Result, ResultStream,
        event::{ConnectionRegistry, DELIVERY_FENCE, DeliveryFence, Event},
    },
    session::{api::SessionListChange, http::budget::event_resident_bytes_bounded},
};

use super::{
    error,
    live::{Delivery, Filter, Publication, SocketFilter},
};

const INLINE_CLONE_BYTES: usize = 256 * 1024;

pub(super) fn inline_clone(event: &Event) -> bool {
    matches!(
        event_resident_bytes_bounded(event, INLINE_CLONE_BYTES, 128),
        Ok(Some(_))
    )
}

pub(super) trait Queued: Clone + Send + Sync + 'static {
    type Output: Send;

    fn needs_offload(&self, _shared: bool) -> bool {
        false
    }

    fn into_output(self) -> Self::Output;
}

impl Queued for Publication {
    type Output = Delivery;

    fn needs_offload(&self, shared: bool) -> bool {
        match self {
            Self::Event(event, inline) | Self::Fenced(event, inline, _) => {
                !*inline && (shared || Arc::strong_count(event) > 1)
            }
            Self::Refresh(_) => false,
        }
    }

    fn into_output(self) -> Delivery {
        match self {
            Self::Event(event, _) => Delivery::Event(Arc::unwrap_or_clone(event)),
            Self::Fenced(event, _, marker) => {
                let mut event = Arc::unwrap_or_clone(event);
                event
                    .fields
                    .insert(DELIVERY_FENCE.into(), marker.to_string().into());
                Delivery::Event(event)
            }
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
        Err(event) if inline_clone(&event) => Ok(Arc::unwrap_or_clone(event)),
        Err(event) => copy(move || Arc::unwrap_or_clone(event)).await,
    }
}

async fn copy<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    super::projection::settle(move || Ok(work()))
        .await
        .map_err(|mut err| {
            err.detail = format!("session event copy failed: {}", err.detail);
            err
        })
}

async fn take_item<T: Queued>(
    value: Arc<T>,
    #[cfg(test)] copy_gate: &Mutex<Option<super::tests::BlockingGate>>,
) -> Result<T::Output> {
    if value.needs_offload(Arc::strong_count(&value) > 1) {
        #[cfg(test)]
        let gate = copy_gate.lock().unwrap().take();
        return copy(move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                gate.wait();
            }
            Arc::unwrap_or_clone(value).into_output()
        })
        .await;
    }
    Ok(Arc::unwrap_or_clone(value).into_output())
}

struct Subscriber<T, F> {
    filter: F,
    sender: mpsc::UnboundedSender<Arc<T>>,
    cancel: CancellationToken,
    failure: Arc<OnceLock<(ErrorKind, String)>>,
}

type Subscribers<T, F> = Mutex<HashMap<uuid::Uuid, Subscriber<T, F>>>;

pub(super) struct Hub<T, F> {
    members: Arc<Subscribers<T, F>>,
    #[cfg(test)]
    pub(super) copy_gate: Arc<Mutex<Option<super::tests::BlockingGate>>>,
    closed: AtomicBool,
    list_reset: OnceLock<Arc<Mutex<CancellationToken>>>,
}

impl<T, F> Default for Hub<T, F> {
    fn default() -> Self {
        Self {
            members: Arc::default(),
            #[cfg(test)]
            copy_gate: Arc::default(),
            closed: AtomicBool::default(),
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
        if self.closed.load(Ordering::Relaxed) {
            return Err(error(
                ErrorKind::Unavailable,
                "session subscription source closed",
            ));
        }
        let cancel = cancel.child_token();
        let lifetime = cancel.clone().drop_guard();
        let id = uuid::Uuid::new_v4();
        let registration = Registration {
            id,
            members: Arc::downgrade(&self.members),
        };
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let failure = Arc::new(OnceLock::new());
        members.insert(
            id,
            Subscriber {
                filter,
                sender,
                cancel: cancel.clone(),
                failure: failure.clone(),
            },
        );
        #[cfg(test)]
        let copy_gate = self.copy_gate.clone();
        Ok(Box::pin(async_stream::stream! {
            let _lifetime = lifetime;
            loop {
                if failure.get().is_some() { break; }
                let item = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    item = receiver.recv() => item,
                };
                if failure.get().is_some() { break; }
                let Some(item) = item else { break; };
                let value = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    value = take_item(item, #[cfg(test)] &copy_gate) => value,
                };
                if failure.get().is_some() { break; }
                yield value;
            }
            drop(registration);
            drop(receiver);
            if let Some((kind, detail)) = failure.get() {
                yield Err(error(*kind, detail.clone()));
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

    pub(super) fn publish(&self, value: T, accepts: impl Fn(&F) -> bool) {
        self.publish_group([value], |filter, _| accepts(filter));
    }

    pub(super) fn publish_group<const N: usize>(
        &self,
        values: [T; N],
        accepts: impl Fn(&F, &T) -> bool,
    ) {
        let values = values.map(Arc::new);
        self.members.lock().unwrap().retain(|_, member| {
            !member.cancel.is_cancelled()
                && !member.sender.is_closed()
                && values.iter().all(|value| {
                    !accepts(&member.filter, value) || member.sender.send(value.clone()).is_ok()
                })
        });
    }

    pub(super) fn fail(&self, kind: ErrorKind, detail: &str) {
        self.fail_matching(kind, detail, |_| true);
    }

    fn fail_matching(&self, kind: ErrorKind, detail: &str, accepts: impl Fn(&F) -> bool) {
        self.members.lock().unwrap().retain(|_, member| {
            if accepts(&member.filter) {
                let _ = member.failure.set((kind, detail.into()));
                member.cancel.cancel();
                false
            } else {
                true
            }
        });
    }

    pub(super) fn finish(&self) {
        let mut members = self.members.lock().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        members.clear();
    }

    pub(super) fn close(&self) {
        let mut members = self.members.lock().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        for (_, member) in members.drain() {
            member.cancel.cancel();
        }
    }
}

impl Hub<Publication, Filter> {
    pub(super) fn activate_socket(&self, binding: &SocketFilter) {
        let mut members = self.members.lock().unwrap();
        for member in members.values_mut() {
            if let Some(socket) = &mut member.filter.socket
                && socket.key == binding.key
            {
                socket.active = socket.binding == binding.binding;
            }
        }
    }

    pub(super) fn publish_aside(
        &self,
        mut event: Event,
        inline: bool,
        connections: &dyn ConnectionRegistry,
        accepts: impl Fn(&Filter) -> bool,
    ) -> Result<Option<DeliveryFence>> {
        let mut members = self.members.lock().unwrap();
        let mut admitted = Vec::new();
        let mut recipients = Vec::new();
        let cancellations = FuturesUnordered::new();
        // Keep socket activation, receipt assignment, and ordered enqueue in one critical section.
        members.retain(|_, member| {
            if member.cancel.is_cancelled() || member.sender.is_closed() {
                return false;
            }
            if !accepts(&member.filter) {
                return true;
            }
            let fenced = member.filter.socket.as_ref().filter(|socket| socket.active);
            if let Some(socket) = fenced {
                recipients.push(socket.key.clone());
                cancellations.push(member.cancel.clone().cancelled_owned());
            }
            admitted.push((member.sender.clone(), fenced.is_some()));
            true
        });
        let fence = if recipients.is_empty() {
            Ok(None)
        } else {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            connections.fence_delivery(&mut event, &recipients, deadline).map(|fence| {
                let mut cancellations = cancellations;
                let wait: DeliveryFence = Box::pin(async move {
                    tokio::select! {
                        biased;
                        result = fence => result,
                        _ = cancellations.next() => Err(error(ErrorKind::Unavailable, "WebSocket delivery subscription ended")),
                    }
                });
                Some(wait)
            })
        };
        let marker = event.fields.shift_remove(DELIVERY_FENCE);
        let event = Arc::new(event);
        let marked = marker.and_then(|value| {
            value.as_str().map(|marker| {
                Arc::new(Publication::Fenced(
                    event.clone(),
                    inline,
                    Arc::from(marker),
                ))
            })
        });
        let plain = Arc::new(Publication::Event(event, inline));
        for (sender, fenced) in admitted {
            let value = if fenced {
                marked.as_ref().unwrap_or(&plain)
            } else {
                &plain
            };
            let _ = sender.send(value.clone());
        }
        fence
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
        self.core
            .list
            .publish(crate::session::api::SessionListChange::Reset, |_| true);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
