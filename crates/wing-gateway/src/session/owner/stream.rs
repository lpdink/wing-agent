use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::{
    boundary::{
        CancellationToken, ErrorKind, Result, ResultStream,
        event::{
            AdmittedSocketEvent, ConnectionKey, ConnectionRegistry, DELIVERY_FENCE, DeliveryFence,
            Event, PublicationTurn, SocketOrder,
        },
    },
    session::api::SessionListChange,
};

use super::{
    error,
    live::{Delivery, Filter, Publication, SocketFilter},
};

const INLINE_CLONE_BYTES: usize = 256 * 1024;

pub(super) fn inline_clone(event: &Event) -> bool {
    use serde_json::Value;
    let mut bytes = INLINE_CLONE_BYTES;
    let mut visits = 128usize;
    fn spend(left: &mut usize, amount: usize) -> bool {
        match left.checked_sub(amount) {
            Some(rest) => {
                *left = rest;
                true
            }
            None => false,
        }
    }
    fn fields(fields: &crate::boundary::Document, left: &mut usize, visits: &mut usize) -> bool {
        fields
            .iter()
            .all(|(key, value)| spend(left, 48 + key.capacity()) && fits(value, left, visits))
    }
    fn fits(value: &Value, left: &mut usize, visits: &mut usize) -> bool {
        spend(visits, 1)
            && match value {
                Value::String(text) => spend(left, text.capacity()),
                Value::Array(values) => {
                    spend(
                        left,
                        values
                            .capacity()
                            .saturating_mul(std::mem::size_of::<Value>()),
                    ) && values.iter().all(|value| fits(value, left, visits))
                }
                Value::Object(values) => fields(values, left, visits),
                _ => true,
            }
    }
    spend(
        &mut bytes,
        128 + event.kind.capacity()
            + event.request_id.capacity()
            + event.session_id.as_ref().map_or(0, String::capacity)
            + event.uuid.as_ref().map_or(0, String::capacity),
    ) && fields(&event.fields, &mut bytes, &mut visits)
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

pub(super) struct Route {
    key: ConnectionKey,
    order: Arc<SocketOrder>,
    registry: Arc<dyn ConnectionRegistry>,
    active: bool,
    staged: Vec<Weak<Staged>>,
}

impl Route {
    pub(super) fn new(
        key: ConnectionKey,
        order: Arc<SocketOrder>,
        registry: Arc<dyn ConnectionRegistry>,
    ) -> Self {
        Self {
            key,
            order,
            registry,
            active: false,
            staged: Vec::new(),
        }
    }

    fn activate(&mut self) -> PublicationTurn {
        let prefix = self.order.reserve();
        self.active = true;
        for selected in self.staged.drain(..).filter_map(|entry| entry.upgrade()) {
            if !selected.claimed.swap(true, Ordering::Relaxed) {
                *selected.turn.lock().unwrap() = Some(self.order.reserve());
            }
        }
        prefix
    }
}

struct Staged {
    claimed: Arc<AtomicBool>,
    turn: Mutex<Option<PublicationTurn>>,
}

enum Selection {
    Internal,
    Active(PublicationTurn),
    Staged(Arc<Staged>),
}

type Admission = oneshot::Receiver<Result<Option<AdmittedSocketEvent>>>;

struct Selected<T> {
    value: Arc<T>,
    route: Selection,
    admission: Option<Admission>,
}

type SelectedStream<T> = ResultStream<(T, Option<PublicationTurn>, Option<AdmittedSocketEvent>)>;

struct Subscriber<T, F> {
    filter: F,
    sender: mpsc::UnboundedSender<Selected<T>>,
    route: Option<Route>,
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
        Ok(Box::pin(
            self.subscribe_selected(filter, cancel, None)?
                .map(|item| item.map(|(value, _, _)| value)),
        ))
    }

    pub(super) fn subscribe_selected(
        &self,
        filter: F,
        cancel: CancellationToken,
        route: Option<Route>,
    ) -> Result<SelectedStream<T::Output>> {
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
                route,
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
                let Some(Selected { value: item, route, admission }) = item else { break; };
                let turn = match route {
                    Selection::Internal => None,
                    Selection::Active(turn) => Some(turn),
                    Selection::Staged(staged) => {
                        let Some(turn) = staged.turn.lock().unwrap().take() else { continue; };
                        Some(turn)
                    }
                };
                let admitted = if let Some(admission) = admission {
                    let result = tokio::select! {
                        biased;
                        () = cancel.cancelled() => break,
                        result = admission => result,
                    };
                    match result {
                        Ok(Ok(Some(admitted))) => Some(admitted),
                        Ok(Ok(None)) => continue,
                        Ok(Err(error)) => { yield Err(error); break; }
                        Err(_) => { yield Err(error(ErrorKind::Unavailable, "live publication admission stopped")); break; }
                    }
                } else {
                    None
                };
                let value = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    value = take_item(item, #[cfg(test)] &copy_gate) => value,
                };
                if failure.get().is_some() { break; }
                yield value.map(|value| (value, turn, admitted));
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
        let mut members = self.members.lock().unwrap();
        for value in values.map(Arc::new) {
            Self::dispatch(&mut members, &|filter| accepts(filter, &value), |_, _| {
                (value.clone(), None)
            });
        }
    }

    fn dispatch(
        members: &mut HashMap<uuid::Uuid, Subscriber<T, F>>,
        accepts: &impl Fn(&F) -> bool,
        mut payload: impl FnMut(&Subscriber<T, F>, &Selection) -> (Arc<T>, Option<Admission>),
    ) {
        members.retain(|_, member| !member.cancel.is_cancelled() && !member.sender.is_closed());
        let active: HashSet<_> = members
            .values()
            .filter_map(|member| {
                let route = member.route.as_ref()?;
                (route.active && accepts(&member.filter)).then(|| route.key.clone())
            })
            .collect();
        // Copies staged for competing binds share the claim for this exact publication and socket.
        let mut claims = HashMap::<_, Arc<AtomicBool>>::new();
        members.retain(|_, member| {
            if !accepts(&member.filter) {
                return true;
            }
            let route = match member.route.as_mut() {
                None => Selection::Internal,
                Some(route) if route.active => Selection::Active(route.order.reserve()),
                Some(route) if active.contains(&route.key) => return true,
                Some(route) => {
                    let claimed = claims.entry(route.key.clone()).or_default().clone();
                    let staged = Arc::new(Staged {
                        claimed,
                        turn: Mutex::new(None),
                    });
                    route.staged.push(Arc::downgrade(&staged));
                    Selection::Staged(staged)
                }
            };
            let (value, admission) = payload(member, &route);
            member
                .sender
                .send(Selected {
                    value,
                    route,
                    admission,
                })
                .is_ok()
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
    pub(super) fn select_live(
        &self,
        event: &Arc<Event>,
        accepts: impl Fn(&Filter) -> bool,
    ) -> LiveAdmissions {
        let raw = Arc::new(Publication::shared(event.clone()));
        let mut marker = None;
        let mut pending = LiveAdmissions::default();
        Self::dispatch(
            &mut self.members.lock().unwrap(),
            &accepts,
            |member, selection| {
                if let Selection::Active(_) = selection {
                    let route = member.route.as_ref().unwrap();
                    let (send, receive) = oneshot::channel();
                    pending
                        .registry
                        .get_or_insert_with(|| route.registry.clone());
                    pending
                        .targets
                        .push((route.key.clone(), member.cancel.clone()));
                    pending.replies.push(send);
                    // Streaming deltas have no replay identity. Keep only metadata in the feed.
                    let marker = marker.get_or_insert_with(|| {
                        Arc::new(Publication::measure(Event {
                            kind: event.kind.clone(),
                            session_id: event.session_id.clone(),
                            request_id: event.request_id.clone(),
                            created_at: event.created_at,
                            uuid: None,
                            fields: crate::boundary::Document::new(),
                        }))
                    });
                    (marker.clone(), Some(receive))
                } else {
                    (raw.clone(), None)
                }
            },
        );
        pending
    }

    pub(super) fn activate_socket(&self, binding: &SocketFilter) -> Option<PublicationTurn> {
        let mut members = self.members.lock().unwrap();
        let mut prefix = None;
        members.retain(|_, member| {
            if let Some(socket) = &mut member.filter.socket
                && socket.key == binding.key
            {
                if socket.binding == binding.binding {
                    socket.active = true;
                    prefix = member.route.as_mut().map(Route::activate);
                } else if socket.active && member.route.is_some() {
                    // Dropping only the sender lets the old feed settle already-selected work.
                    return false;
                } else {
                    socket.active = false;
                }
            }
            true
        });
        prefix
    }

    pub(super) fn publish_aside(
        &self,
        mut event: Event,
        inline: bool,
        connections: &dyn ConnectionRegistry,
        accepts: impl Fn(&Filter) -> bool,
    ) -> Result<Option<DeliveryFence>> {
        let mut members = self.members.lock().unwrap();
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
        Self::dispatch(&mut members, &accepts, |member, _| {
            let value = if member
                .filter
                .socket
                .as_ref()
                .is_some_and(|socket| socket.active)
            {
                marked.as_ref().unwrap_or(&plain)
            } else {
                &plain
            };
            (value.clone(), None)
        });
        fence
    }
}

#[derive(Default)]
pub(super) struct LiveAdmissions {
    registry: Option<Arc<dyn ConnectionRegistry>>,
    targets: Vec<(ConnectionKey, CancellationToken)>,
    replies: Vec<oneshot::Sender<Result<Option<AdmittedSocketEvent>>>>,
}

impl LiveAdmissions {
    pub(super) fn settle(self, event: &Event) {
        let Some(registry) = self.registry else {
            return;
        };
        match registry.admit_live_event(event, &self.targets) {
            Ok(writes) => {
                assert_eq!(self.replies.len(), writes.len());
                for (reply, write) in self.replies.into_iter().zip(writes) {
                    let _ = reply.send(Ok(write));
                }
            }
            Err(failure) => {
                tracing::warn!(%failure, "could not encode live session publication");
                for reply in self.replies {
                    let _ = reply.send(Err(error(failure.kind, &failure.detail)));
                }
            }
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
        self.core
            .list
            .publish(crate::session::api::SessionListChange::Reset, |_| true);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
