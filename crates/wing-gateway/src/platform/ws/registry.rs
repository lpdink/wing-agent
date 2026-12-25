use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use axum::http::StatusCode;
use futures_util::FutureExt;
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream, Shutdown,
    event::{
        ActivateSubscription, AdmittedSocketEvent, Audience, Connection, ConnectionKey,
        ConnectionRegistry, DELIVERY_FENCE, DeliveryFence, Event, EventSink, EventSubscription,
        PreparedSessionBinding, PublicationTurn, SessionBinding, SocketEvent, SocketOrder,
        SocketSubscription,
    },
    tools::{RemoteWrite, ToolHostWriter, ToolHosts},
};

use super::{
    Limits,
    delivery::Deliveries,
    queue::{AdmissionError, Outbox, Receipt, ToolWrite, Write, disconnected},
    wire::{
        Frames, Payload, direct_frame, encode_live, encode_text, event_frames, frame_text,
        opaque_id,
    },
};

#[derive(Clone, Copy)]
pub(super) struct Close {
    pub(super) code: u16,
    pub(super) reason: &'static str,
    recycle: Option<Recycle>,
}

impl Close {
    pub(super) const fn new(code: u16, reason: &'static str) -> Self {
        Self {
            code,
            reason,
            recycle: None,
        }
    }

    pub(super) fn recycling(self) -> bool {
        self.recycle.is_some()
    }

    pub(super) fn backlog(self) -> bool {
        matches!(self.recycle, Some(Recycle::Backlog))
    }

    fn detach_reason(self) -> &'static str {
        match self.recycle {
            Some(Recycle::Backlog) => "event backlog exceeds byte limit",
            Some(Recycle::WriteTimeout) => "WebSocket write timeout",
            Some(Recycle::SendFailed) => "WebSocket socket write failed",
            None => self.reason,
        }
    }

    const fn recycle(code: u16, reason: &'static str, recycle: Recycle) -> Self {
        Self {
            code,
            reason,
            recycle: Some(recycle),
        }
    }
}

#[derive(Clone, Copy)]
enum Recycle {
    Backlog,
    WriteTimeout,
    SendFailed,
}

pub(super) const SHUTDOWN: Close = Close::new(1001, "gateway shutting down");
pub(super) const PEER_CLOSE: Close = Close::new(1000, "connection closed");
pub(super) const SLOW: Close = Close::recycle(1013, "slow consumer", Recycle::Backlog);
pub(super) const WRITE_TIMEOUT: Close =
    Close::recycle(1013, "slow consumer", Recycle::WriteTimeout);
pub(super) const WRITE_FAILED: Close = Close::new(1011, "WebSocket write failed");
pub(super) const SEND_FAILED: Close = Close::recycle(1013, "slow consumer", Recycle::SendFailed);

#[derive(Default)]
struct Recycled {
    backlog: AtomicU64,
    write_timeout: AtomicU64,
    send_failed: AtomicU64,
}

/// Transport-owned sources for the gateway's connection backlog and recycle metrics.
#[derive(Default, Debug)]
pub struct MetricsSnapshot {
    pub visible_clients: u64,
    pub global_subscribers: u64,
    pub pending_bytes: usize,
    pub largest_pending_bytes: usize,
    pub backlog_exceeded: u64,
    pub write_timeout: u64,
    pub send_failed: u64,
}

struct Entries {
    open: bool,
    clients: HashMap<String, Arc<Client>>,
}

pub struct Registry {
    #[cfg(test)]
    pub(crate) before_initial_encoding: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) connection_hooks: super::connection::TestHooks,
    entries: Mutex<Entries>,
    jobs: TaskTracker,
    recycled: Arc<Recycled>,
    limits: Limits,
    deliveries: Arc<Deliveries>,
    pub(super) input_bytes: Arc<AtomicUsize>,
}

impl Registry {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            #[cfg(test)]
            before_initial_encoding: Mutex::default(),
            #[cfg(test)]
            connection_hooks: Default::default(),
            entries: Mutex::new(Entries {
                open: true,
                clients: HashMap::new(),
            }),
            jobs: TaskTracker::new(),
            recycled: Arc::default(),
            limits,
            deliveries: Arc::default(),
            input_bytes: Arc::default(),
        }
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        declared: Option<String>,
        tool_only: bool,
    ) -> std::result::Result<(Lease, Channels), StatusCode> {
        if (tool_only && declared.is_none()) || declared.as_deref() == Some("default") {
            return Err(StatusCode::FORBIDDEN);
        }
        let is_declared = declared.is_some();
        let client_id = declared.unwrap_or_else(opaque_id);
        let mut entries = self.entries.lock().unwrap();
        if !entries.open {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if entries.clients.contains_key(&client_id) {
            return Err(StatusCode::FORBIDDEN);
        }
        let (outbox, writes, tools) = Outbox::new(self.limits.outbound_bytes);
        let (subscriptions, streams) = mpsc::unbounded_channel();
        let client = Arc::new(Client {
            key: ConnectionKey {
                client_id: client_id.clone(),
                instance: Uuid::new_v4(),
            },
            closed: CancellationToken::new(),
            terminated: CancellationToken::new(),
            close: OnceLock::new(),
            recycled: self.recycled.clone(),
            ready: AtomicBool::new(false),
            declared: is_declared,
            list_token: (!tool_only).then(opaque_id),
            subscription_state: Mutex::default(),
            event_order: Arc::default(),
            subscriptions,
            outbox,
            deliveries: self.deliveries.clone(),
            frame_bytes: self.limits.frame_bytes,
        });
        entries.clients.insert(client_id, client.clone());
        Ok((
            Lease {
                client,
                registry: self.clone(),
                hosts: None,
                _token: self.jobs.token(),
            },
            Channels {
                writes,
                tools,
                streams,
            },
        ))
    }

    pub(in crate::platform) fn queue_samples(&self, output: &mut String) {
        let _ = writeln!(
            output,
            "# TYPE wing_ws_queue_reserved_bytes gauge\nwing_ws_queue_reserved_bytes{{direction=\"in\"}} {}\nwing_ws_queue_reserved_bytes{{direction=\"out\"}} {}",
            self.input_bytes.load(Ordering::Relaxed),
            self.metrics().pending_bytes
        );
    }

    pub fn metrics(&self) -> MetricsSnapshot {
        let clients: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .clients
            .values()
            .cloned()
            .collect();
        let mut snapshot = MetricsSnapshot {
            backlog_exceeded: self.recycled.backlog.load(Ordering::Relaxed),
            write_timeout: self.recycled.write_timeout.load(Ordering::Relaxed),
            send_failed: self.recycled.send_failed.load(Ordering::Relaxed),
            ..MetricsSnapshot::default()
        };
        for client in clients.into_iter().filter(|client| client.visible()) {
            snapshot.visible_clients += 1;
            if client.list_token.is_some() {
                snapshot.global_subscribers += 1;
            }
            let bytes = client.outbox.pending_bytes();
            snapshot.pending_bytes += bytes;
            snapshot.largest_pending_bytes = snapshot.largest_pending_bytes.max(bytes);
        }
        snapshot
    }

    /// Queue the complete initial prefix before starting the matching live stream.
    /// A live peer that exceeds its pending-byte limit is recycled.
    pub fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        let batch = self.encode_initial(&subscription.session_id, initial)?;
        let events = Box::pin(futures_util::StreamExt::map(subscription.events, |item| {
            item.map(Into::into)
        }));
        self.commit_session_binding(
            key,
            SocketSubscription {
                session_id: subscription.session_id,
                events,
            },
            batch,
            Box::new(|| (None, None)),
        )
        .map(drop)
    }

    fn encode_initial(
        &self,
        session_id: &str,
        initial: Vec<Event>,
    ) -> Result<Option<Vec<Arc<Frames>>>> {
        #[cfg(test)]
        if !initial.is_empty() {
            let before_encode = self.before_initial_encoding.lock().unwrap().take();
            if let Some(before_encode) = before_encode {
                before_encode();
            }
        }
        let mut batch = Some(Vec::with_capacity(initial.len()));
        let mut remaining = self.limits.outbound_bytes;
        for mut event in initial {
            if event.session_id.as_ref().is_some_and(|id| id != session_id) {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    "invalid initial session subscription events",
                ));
            }
            event.session_id = Some(session_id.to_owned());
            let payload = Payload::Event(event);
            let text = encode_text(&payload)?;
            // Chunk envelopes and escaping can only add bytes to the serialized event.
            if let Some(batch) = &mut batch
                && text.len() <= remaining
            {
                let frames =
                    Frames::new(frame_text(payload.kind(), text, self.limits.frame_bytes)?);
                if let Some(left) = remaining.checked_sub(frames.bytes) {
                    remaining = left;
                    batch.push(frames);
                    continue;
                }
            }
            batch = None;
        }
        Ok(batch)
    }

    fn commit_session_binding(
        &self,
        key: &ConnectionKey,
        subscription: SocketSubscription,
        batch: Option<Vec<Arc<Frames>>>,
        activate: ActivateSubscription,
    ) -> Result<SessionBinding> {
        let client = self.current(key, ErrorKind::InvalidInput)?;
        let SocketSubscription { session_id, events } = subscription;
        let mut bindings = client.subscription_state.lock().unwrap();
        client.check_live(ErrorKind::InvalidInput)?;
        check_binding_cancel()?;
        let batch = match batch
            .ok_or(AdmissionError::Backlog)
            .and_then(|batch| client.outbox.prepare_initial(batch))
        {
            Ok(batch) => batch,
            Err(AdmissionError::Backlog) => {
                check_binding_cancel()?;
                client.stop_locked(&bindings, SLOW);
                return Ok(SessionBinding::Recycled);
            }
            Err(AdmissionError::Closed) => {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    "client not connected",
                ));
            }
        };
        let generation = uuid::Uuid::new_v4();
        let (start, initial) = oneshot::channel();
        let cancel = client.subscribe(Feed::Session {
            session_id: session_id.clone(),
            generation,
            events,
            initial,
        })?;
        let (turn, settle) = activate();
        if turn.is_none()
            && let Err(error) = check_binding_cancel()
        {
            cancel.cancel();
            return Err(error);
        }
        let feeds = bindings.sessions.entry(session_id).or_default();
        let batch = if turn.is_none() {
            for (_, previous) in feeds.drain(..) {
                previous.cancel();
            }
            if let Some(batch) = batch {
                client
                    .outbox
                    .push_prepared(batch)
                    .map_err(AdmissionError::gateway)?;
            }
            None
        } else {
            batch
        };
        feeds.push((generation, cancel));
        let _ = start.send((turn, batch));
        Ok(SessionBinding::Bound(settle))
    }

    /// Public list unsubscribe semantics. Exact unbind is reserved for internal cleanup.
    pub fn unbind_list_through(&self, key: &ConnectionKey, generation: u64) -> Result<()> {
        let client = self.current(key, ErrorKind::InvalidInput)?;
        let mut bindings = client.subscription_state.lock().unwrap();
        client.check_live(ErrorKind::InvalidInput)?;
        if generation >= bindings.list_generation {
            bindings.list_generation = generation;
            if let Some(old) = bindings.list.take() {
                old.cancel();
            }
        }
        Ok(())
    }

    pub(super) fn cpu_job(&self) -> TaskTrackerToken {
        self.jobs.token()
    }

    fn client(&self, client_id: &str) -> Option<Arc<Client>> {
        self.entries
            .lock()
            .unwrap()
            .clients
            .get(client_id)
            .filter(|client| client.visible())
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn termination(&self, key: &ConnectionKey) -> Result<CancellationToken> {
        Ok(self
            .current(key, ErrorKind::InvalidInput)?
            .terminated
            .clone())
    }

    fn current(&self, key: &ConnectionKey, kind: ErrorKind) -> Result<Arc<Client>> {
        self.client(&key.client_id)
            .filter(|client| client.key == *key && client.list_token.is_some())
            .ok_or_else(|| GatewayError::new(kind, "client not connected"))
    }
}

fn check_binding_cancel() -> Result<()> {
    if crate::session::http::SOCKET_BIND_CANCEL
        .try_with(CancellationToken::is_cancelled)
        .unwrap_or_default()
    {
        return Err(
            GatewayError::new(ErrorKind::Conflict, "session subscription superseded")
                .with_code(crate::session::http::SOCKET_BIND_SUPERSEDED),
        );
    }
    Ok(())
}

#[async_trait::async_trait]
impl Shutdown for Registry {
    async fn shutdown(&self) -> Result<()> {
        let clients: Vec<_> = {
            let mut entries = self.entries.lock().unwrap();
            entries.open = false;
            self.jobs.close();
            entries.clients.values().cloned().collect()
        };
        for client in clients {
            client.stop(SHUTDOWN);
        }
        self.jobs.wait().await;
        self.deliveries.clear();
        Ok(())
    }
}

impl EventSink for Registry {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        let mut recipients = match audience {
            Audience::Client(id) => self.client(&id).into_iter().collect::<Vec<_>>(),
            Audience::Global => self
                .entries
                .lock()
                .unwrap()
                .clients
                .values()
                .filter(|client| client.visible())
                .cloned()
                .collect(),
            Audience::Session => {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    "session events must use the ordered subscription stream",
                ));
            }
        };
        recipients.retain(|client| client.list_token.is_some());
        if recipients.is_empty() || event.kind == "llm_call_finished" {
            return Ok(());
        }
        let recipients: Vec<_> = recipients
            .into_iter()
            .map(|client| {
                let turn = client.event_order.reserve();
                (client, turn)
            })
            .collect();
        let payload = Payload::Event(event);
        let frames = event_frames(&payload, self.limits.frame_bytes)?;
        let mut result = Ok(());
        for (client, turn) in recipients {
            if let Err(error) = client.publish(turn, frames.clone(), payload.delivery_id()) {
                result = Err(error);
            }
        }
        result
    }
}

impl ConnectionRegistry for Registry {
    fn lookup(&self, client_id: &str) -> Result<Connection> {
        self.client(client_id)
            .filter(|client| client.list_token.is_some())
            .map(|client| client.connection())
            .ok_or_else(|| GatewayError::new(ErrorKind::InvalidInput, "client not connected"))
    }

    fn authorize_list(&self, client_id: &str, token: &str) -> Result<Connection> {
        let client = self
            .client(client_id)
            .ok_or_else(|| GatewayError::new(ErrorKind::InvalidInput, "client not connected"))?;
        let Some(expected) = &client.list_token else {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "client is not connected for session list events",
            ));
        };
        if !bool::from(token.as_bytes().ct_eq(expected.as_bytes())) {
            return Err(GatewayError::new(
                ErrorKind::Forbidden,
                "invalid session list subscription token",
            ));
        }
        Ok(client.connection())
    }

    fn bind_session(&self, key: &ConnectionKey, subscription: EventSubscription) -> Result<()> {
        self.bind_session_with_initial(key, subscription, Vec::new())
    }

    fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        Registry::bind_session_with_initial(self, key, subscription, initial)
    }

    fn prepare_session_binding(
        self: Arc<Self>,
        key: ConnectionKey,
        session_id: String,
        initial: Vec<Event>,
    ) -> Result<PreparedSessionBinding> {
        let batch = self.encode_initial(&session_id, initial)?;
        Ok(Box::new(move |events, activate| {
            self.commit_session_binding(
                &key,
                SocketSubscription { session_id, events },
                batch,
                activate,
            )
        }))
    }

    fn unbind_list_through(&self, key: &ConnectionKey, generation: u64) -> Result<()> {
        Registry::unbind_list_through(self, key, generation)
    }

    fn fence_delivery(
        &self,
        event: &mut Event,
        recipients: &[ConnectionKey],
        deadline: tokio::time::Instant,
    ) -> Result<DeliveryFence> {
        let entries = self.entries.lock().unwrap();
        if !entries.open {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "invalid WebSocket delivery recipients",
            ));
        }
        let clients = recipients
            .iter()
            .map(|key| {
                entries
                    .clients
                    .get(&key.client_id)
                    .filter(|client| {
                        client.key == *key && client.visible() && client.list_token.is_some()
                    })
                    .cloned()
                    .ok_or_else(|| {
                        GatewayError::new(
                            ErrorKind::Unavailable,
                            "WebSocket delivery recipient disconnected",
                        )
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        if clients.is_empty() {
            return Ok(Box::pin(async { Ok(()) }));
        }
        let (id, wait) = self.deliveries.register(clients, deadline)?;
        event.fields.insert(DELIVERY_FENCE.into(), id.into());
        Ok(wait)
    }

    fn socket_order(&self, key: &ConnectionKey) -> Option<Arc<SocketOrder>> {
        self.current(key, ErrorKind::InvalidInput)
            .ok()
            .map(|client| client.event_order.clone())
    }

    fn admit_live_event(
        &self,
        event: &Event,
        delivery: Option<&str>,
        recipients: &[(ConnectionKey, CancellationToken)],
    ) -> Result<Vec<Option<AdmittedSocketEvent>>> {
        let active: Vec<_> = recipients
            .iter()
            .map(|(key, cancel)| {
                if cancel.is_cancelled() {
                    return None;
                }
                self.current(key, ErrorKind::Unavailable).ok()
            })
            .collect();
        if active.iter().all(Option::is_none) {
            return Ok(active.into_iter().map(|_| None).collect());
        }
        let frames = encode_live(event, self.limits.frame_bytes)?;
        Ok(active
            .into_iter()
            .zip(recipients)
            .map(|(client, (_, cancel))| {
                let client = client?;
                let write = client
                    .reserve_event(cancel, frames.clone(), delivery)
                    .ok()?;
                let cancel = cancel.clone();
                let admitted: AdmittedSocketEvent = Box::new(move || client.admit(&cancel, write));
                Some(admitted)
            })
            .collect())
    }

    fn unbind_session(&self, key: &ConnectionKey, session_id: &str) {
        if let Ok(client) = self.current(key, ErrorKind::InvalidInput)
            && let Some(feeds) = client
                .subscription_state
                .lock()
                .unwrap()
                .sessions
                .remove(session_id)
        {
            for (_, cancel) in feeds {
                cancel.cancel();
            }
        }
    }

    fn bind_list(
        &self,
        key: &ConnectionKey,
        generation: u64,
        frames: ResultStream<Document>,
    ) -> Result<()> {
        let client = self.current(key, ErrorKind::Conflict)?;
        let mut bindings = client.subscription_state.lock().unwrap();
        client.check_live(ErrorKind::Conflict)?;
        if generation <= bindings.list_generation {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "session list generation is obsolete",
            ));
        }
        let cancel = client.subscribe(Feed::List {
            generation,
            frames,
            seq: 0,
        })?;
        bindings.list_generation = generation;
        if let Some(old) = bindings.list.replace(cancel) {
            old.cancel();
        }
        Ok(())
    }

    fn unbind_list(&self, key: &ConnectionKey, generation: u64) {
        if let Ok(client) = self.current(key, ErrorKind::Conflict) {
            let mut bindings = client.subscription_state.lock().unwrap();
            if generation == bindings.list_generation
                && let Some(old) = bindings.list.take()
            {
                old.cancel();
            }
        }
    }
}

pub(super) struct Lease {
    pub(super) client: Arc<Client>,
    pub(super) hosts: Option<Arc<dyn ToolHosts>>,
    registry: Arc<Registry>,
    _token: TaskTrackerToken,
}

impl Lease {
    pub(super) fn detach(&mut self) {
        if let Some(hosts) = self.hosts.take() {
            hosts.detach(
                &self.client.key.client_id,
                self.client.close_reason().detach_reason(),
            );
        }
        let mut entries = self.registry.entries.lock().unwrap();
        if entries
            .clients
            .get(&self.client.key.client_id)
            .is_some_and(|client| client.key == self.client.key)
        {
            entries.clients.remove(&self.client.key.client_id);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.client.stop(PEER_CLOSE);
        self.detach();
        self.client.terminated.cancel();
    }
}

pub(super) struct Channels {
    pub(super) writes: mpsc::UnboundedReceiver<Write>,
    pub(super) tools: mpsc::UnboundedReceiver<ToolWrite>,
    pub(super) streams: mpsc::UnboundedReceiver<Subscription>,
}

#[derive(Default)]
struct Bindings {
    sessions: HashMap<String, Vec<(uuid::Uuid, CancellationToken)>>,
    list_generation: u64,
    list: Option<CancellationToken>,
}

pub(super) enum Feed {
    Publication {
        turn: PublicationTurn,
        write: Write,
    },
    Session {
        session_id: String,
        generation: uuid::Uuid,
        events: ResultStream<SocketEvent>,
        initial: oneshot::Receiver<(Option<PublicationTurn>, Option<Write>)>,
    },
    List {
        generation: u64,
        seq: u64,
        frames: ResultStream<Document>,
    },
}

pub(super) struct Subscription {
    pub(super) feed: Feed,
    pub(super) cancel: CancellationToken,
}

pub(super) struct Client {
    pub(super) key: ConnectionKey,
    pub(super) closed: CancellationToken,
    pub(super) terminated: CancellationToken,
    close: OnceLock<Close>,
    recycled: Arc<Recycled>,
    ready: AtomicBool,
    pub(super) declared: bool,
    pub(super) list_token: Option<String>,
    subscription_state: Mutex<Bindings>,
    event_order: Arc<SocketOrder>,
    subscriptions: mpsc::UnboundedSender<Subscription>,
    outbox: Outbox,
    deliveries: Arc<Deliveries>,
    frame_bytes: usize,
}

impl Client {
    pub(super) fn stop(&self, close: Close) {
        let state = self.subscription_state.lock().unwrap();
        self.stop_locked(&state, close);
    }

    fn stop_locked(&self, _state: &MutexGuard<'_, Bindings>, close: Close) {
        if self.close.set(close).is_ok()
            && let Some(reason) = close.recycle
        {
            let counter = match reason {
                Recycle::Backlog => &self.recycled.backlog,
                Recycle::WriteTimeout => &self.recycled.write_timeout,
                Recycle::SendFailed => &self.recycled.send_failed,
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        self.closed.cancel();
    }

    pub(super) fn close_reason(&self) -> Close {
        self.close.get().copied().unwrap_or(PEER_CLOSE)
    }

    pub(super) fn draining_deliveries(&self) -> bool {
        self.close_reason().code == SHUTDOWN.code && self.outbox.has_deliveries()
    }

    pub(super) fn activate(&self) {
        self.ready.store(true, Ordering::Release);
    }

    fn visible(&self) -> bool {
        self.ready.load(Ordering::Acquire) && self.close.get().is_none()
    }

    fn check_live(&self, kind: ErrorKind) -> Result<()> {
        if self.close.get().is_some() {
            return Err(GatewayError::new(kind, "client not connected"));
        }
        Ok(())
    }

    fn connection(&self) -> Connection {
        Connection {
            key: self.key.clone(),
            closed: self.closed.child_token(),
        }
    }

    fn subscribe(&self, feed: Feed) -> Result<CancellationToken> {
        let cancel = self.closed.child_token();
        self.subscriptions
            .send(Subscription {
                feed,
                cancel: cancel.clone(),
            })
            .map_err(|_| {
                GatewayError::new(ErrorKind::Unavailable, "WebSocket subscription closed")
            })?;
        Ok(cancel)
    }

    pub(super) fn hello(&self, hello: Document) -> Result<()> {
        let frames = Frames::new(vec![direct_frame(&hello)?]);
        let _state = self.subscription_state.lock().unwrap();
        self.check_live(ErrorKind::Unavailable)?;
        self.outbox
            .push_hello(frames)
            .map_err(AdmissionError::gateway)
    }

    pub(super) fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    pub(super) fn reply(
        &self,
        frames: Arc<Frames>,
        delivery: Option<&str>,
    ) -> Result<oneshot::Receiver<()>> {
        let (reply, settled) = oneshot::channel();
        self.push(frames, delivery, Some(reply))?;
        Ok(settled)
    }

    fn push(
        &self,
        frames: Arc<Frames>,
        delivery: Option<&str>,
        reply: Option<oneshot::Sender<()>>,
    ) -> Result<()> {
        let state = self.subscription_state.lock().unwrap();
        self.push_locked(&state, frames, delivery, reply)
    }

    fn push_locked(
        &self,
        state: &MutexGuard<'_, Bindings>,
        frames: Arc<Frames>,
        delivery: Option<&str>,
        reply: Option<oneshot::Sender<()>>,
    ) -> Result<()> {
        self.check_live(ErrorKind::Unavailable)?;
        let delivery = delivery.and_then(|id| self.deliveries.take(id, &self.key));
        self.outbox
            .push_event(frames, delivery, reply)
            .map_err(|error| {
                if matches!(error, AdmissionError::Backlog) {
                    self.stop_locked(state, SLOW);
                }
                error.gateway()
            })
    }

    fn publish(
        &self,
        turn: PublicationTurn,
        frames: Arc<Frames>,
        delivery: Option<&str>,
    ) -> Result<()> {
        let write = self.reserve_event(&self.closed, frames, delivery)?;
        if turn.ready().now_or_never().is_some() {
            return self.admit(&self.closed, write);
        }
        self.subscribe(Feed::Publication { turn, write })?;
        Ok(())
    }

    pub(super) fn list_turn(
        &self,
        generation: u64,
        cancel: &CancellationToken,
    ) -> Option<PublicationTurn> {
        let state = self.subscription_state.lock().unwrap();
        (generation == state.list_generation && !cancel.is_cancelled())
            .then(|| self.event_order.reserve())
    }

    pub(super) fn event_turn(&self) -> PublicationTurn {
        self.event_order.reserve()
    }

    pub(super) fn fail_subscription(&self, cancel: &CancellationToken, close: Close) {
        let state = self.subscription_state.lock().unwrap();
        if !cancel.is_cancelled() {
            self.stop_locked(&state, close);
        }
    }

    pub(super) fn reserve_event(
        &self,
        cancel: &CancellationToken,
        frames: Arc<Frames>,
        delivery: Option<&str>,
    ) -> Result<Write> {
        let state = self.subscription_state.lock().unwrap();
        if cancel.is_cancelled() {
            return Err(disconnected());
        }
        self.check_live(ErrorKind::Unavailable)?;
        let delivery = delivery.and_then(|id| self.deliveries.take(id, &self.key));
        self.outbox
            .prepare_event(frames, delivery, None)
            .map_err(|error| {
                if matches!(error, AdmissionError::Backlog) {
                    self.stop_locked(&state, SLOW);
                }
                error.gateway()
            })
    }

    pub(super) fn admit(&self, cancel: &CancellationToken, batch: Write) -> Result<()> {
        let _state = self.subscription_state.lock().unwrap();
        if cancel.is_cancelled() {
            return Err(disconnected());
        }
        self.check_live(ErrorKind::Unavailable)?;
        self.outbox
            .push_prepared(batch)
            .map_err(AdmissionError::gateway)
    }

    pub(super) fn retire_session(&self, session: &str, generation: uuid::Uuid) {
        let mut bindings = self.subscription_state.lock().unwrap();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            bindings.sessions.entry(session.to_owned())
        {
            entry.get_mut().retain(|(id, _)| *id != generation);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }

    pub(super) fn retire_list(&self, generation: u64) {
        let mut bindings = self.subscription_state.lock().unwrap();
        if generation == bindings.list_generation {
            bindings.list.take();
        }
    }
}

impl ToolHostWriter for Client {
    fn try_send(&self, write: RemoteWrite) -> Result<oneshot::Receiver<Result<()>>> {
        self.check_live(ErrorKind::Unavailable)?;
        write.check_active()?;
        let (receipt, completed) = Receipt::new(write.deadline, write.cancel);
        let _state = self.subscription_state.lock().unwrap();
        self.check_live(ErrorKind::Unavailable)?;
        self.outbox
            .push_tool(write.call, receipt)
            .map_err(AdmissionError::gateway)?;
        Ok(completed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    #[test]
    fn a_candidate_cancelled_during_activation_cannot_enqueue_a_prefix() {
        let registry = Arc::new(Registry::new(Limits::default()));
        let (lease, mut channels) = registry.reserve(None, false).unwrap();
        lease.client.activate();
        let key = lease.client.key.clone();
        let candidate = CancellationToken::new();
        let result = crate::session::http::SOCKET_BIND_CANCEL.sync_scope(candidate.clone(), || {
            registry.commit_session_binding(
                &key,
                SocketSubscription {
                    session_id: "same".into(),
                    events: Box::pin(futures_util::stream::pending()),
                },
                Some(vec![Frames::new(vec!["obsolete prefix".into()])]),
                Box::new(move || {
                    candidate.cancel();
                    (None, None)
                }),
            )
        });
        assert_eq!(result.err().unwrap().kind, ErrorKind::Conflict);
        assert!(channels.writes.try_recv().is_err());
        assert_eq!(lease.client.outbox.pending_bytes(), 0);
        assert!(channels.streams.try_recv().unwrap().cancel.is_cancelled());
        assert!(!lease.client.closed.is_cancelled());
    }

    #[test]
    fn terminal_reason_and_subscription_commit_use_the_same_connection_order() {
        let registry = Arc::new(Registry::new(Limits {
            outbound_bytes: 2,
            ..Limits::default()
        }));
        let (overflow, mut overflow_channels) = registry.reserve(None, false).unwrap();
        let (shutdown, mut shutdown_channels) = registry.reserve(None, false).unwrap();
        let (rebound, mut rebound_channels) = registry.reserve(None, false).unwrap();
        for lease in [&overflow, &shutdown, &rebound] {
            lease.client.activate();
        }
        let too_large = Frames::new(vec!["123".into()]);
        let synchronize = Barrier::new(2);
        std::thread::scope(|scope| {
            let state = overflow.client.subscription_state.lock().unwrap();
            scope.spawn(|| {
                synchronize.wait();
                overflow.client.stop(SHUTDOWN);
            });
            synchronize.wait();
            assert_eq!(
                overflow
                    .client
                    .push_locked(&state, too_large.clone(), None, None)
                    .unwrap_err()
                    .kind,
                ErrorKind::Overloaded
            );
            drop(state);
        });
        assert_eq!(overflow.client.close_reason().code, SLOW.code);
        assert!(
            registry
                .bind_list(
                    &overflow.client.key,
                    1,
                    Box::pin(futures_util::stream::pending())
                )
                .is_err()
        );
        assert!(overflow_channels.streams.try_recv().is_err());

        std::thread::scope(|scope| {
            let state = shutdown.client.subscription_state.lock().unwrap();
            scope.spawn(|| {
                synchronize.wait();
                assert_eq!(
                    shutdown
                        .client
                        .push(too_large.clone(), None, None)
                        .unwrap_err()
                        .kind,
                    ErrorKind::Unavailable
                );
            });
            synchronize.wait();
            shutdown.client.stop_locked(&state, SHUTDOWN);
            drop(state);
        });
        assert_eq!(shutdown.client.close_reason().code, SHUTDOWN.code);
        assert!(
            registry
                .bind_session(
                    &shutdown.client.key,
                    EventSubscription {
                        session_id: "closed".into(),
                        events: Box::pin(futures_util::stream::pending())
                    }
                )
                .is_err()
        );
        assert!(shutdown_channels.streams.try_recv().is_err());

        registry
            .bind_list(
                &rebound.client.key,
                1,
                Box::pin(futures_util::stream::pending()),
            )
            .unwrap();
        let feed = rebound_channels.streams.try_recv().unwrap();
        registry
            .bind_list(
                &rebound.client.key,
                2,
                Box::pin(futures_util::stream::pending()),
            )
            .unwrap();
        assert!(feed.cancel.is_cancelled());
        let replacement = rebound_channels.streams.try_recv().unwrap();
        assert!(!replacement.cancel.is_cancelled());
        assert_eq!(
            rebound.client.push(too_large, None, None).unwrap_err().kind,
            ErrorKind::Overloaded
        );
        assert!(replacement.cancel.is_cancelled());
        assert_eq!(registry.metrics().backlog_exceeded, 2);
    }
}
