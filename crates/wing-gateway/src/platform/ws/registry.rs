use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use axum::http::StatusCode;
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream, Shutdown,
    event::{
        Audience, Connection, ConnectionKey, ConnectionRegistry, DELIVERY_FENCE, DeliveryFence,
        Event, EventSink, EventSubscription,
    },
    tools::{RemoteWrite, ToolHostWriter, ToolHosts},
};

use super::{
    Limits,
    delivery::Deliveries,
    queue::{Budget, Outbox, Pending, Pressure, ProcessOutput, QueuedPayload, Receipt},
    wire::{Payload, opaque_id},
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

    pub(super) fn backlog(self) -> bool {
        matches!(self.recycle, Some(Recycle::Backlog))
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
pub(super) const WRITE_FAILED: Close =
    Close::recycle(1011, "WebSocket write failed", Recycle::SendFailed);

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
    entries: Mutex<Entries>,
    jobs: TaskTracker,
    recycled: Arc<Recycled>,
    limits: Limits,
    pub(super) output: Arc<ProcessOutput>,
    deliveries: Arc<Deliveries>,
    pub(super) input: Arc<Budget>,
}

impl Registry {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            entries: Mutex::new(Entries {
                open: true,
                clients: HashMap::new(),
            }),
            jobs: TaskTracker::new(),
            recycled: Arc::default(),
            limits,
            output: ProcessOutput::new(limits.global_outbound_bytes, limits.connections),
            deliveries: Arc::default(),
            input: Budget::new(0, limits.global_inbound_bytes),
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
        if !entries.open || entries.clients.len() >= self.limits.connections {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if entries.clients.contains_key(&client_id) {
            return Err(StatusCode::FORBIDDEN);
        }
        let (outbox, writes) = Outbox::new(
            self.limits.outbound_slots,
            self.limits.outbound_bytes,
            self.output.clone(),
        );
        let (subscriptions, streams) = mpsc::channel(self.limits.subscriptions * 2);
        let client = Arc::new(Client {
            key: ConnectionKey {
                client_id: client_id.clone(),
                instance: Uuid::new_v4(),
            },
            closed: CancellationToken::new(),
            close: OnceLock::new(),
            recycled: self.recycled.clone(),
            ready: AtomicBool::new(false),
            declared: is_declared,
            list_token: (!tool_only).then(opaque_id),
            subscription_slots: Arc::new(Semaphore::new(self.limits.subscriptions * 2)),
            subscription_state: Mutex::default(),
            subscriptions,
            outbox,
            deliveries: self.deliveries.clone(),
            outbound_bytes: self.limits.outbound_bytes,
        });
        entries.clients.insert(client_id, client.clone());
        Ok((
            Lease {
                client,
                registry: self.clone(),
                hosts: None,
                _token: self.jobs.token(),
            },
            Channels { writes, streams },
        ))
    }

    pub(in crate::platform) fn queue_samples(&self, output: &mut String) {
        let _ = writeln!(
            output,
            "# TYPE wing_ws_queue_reserved_bytes gauge\nwing_ws_queue_reserved_bytes{{direction=\"in\"}} {}\nwing_ws_queue_reserved_bytes{{direction=\"out\"}} {}",
            self.input.bytes(),
            self.output.bytes()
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

    /// Queue the complete initial prefix before acknowledging a session subscription.
    /// The stream starts immediately after that prefix, at the same S3 snapshot cut.
    pub fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        let client = self.current(key, ErrorKind::InvalidInput)?;
        let EventSubscription { session_id, events } = subscription;
        let mut batch = Vec::with_capacity(initial.len().min(3));
        for mut event in initial {
            if batch.len() == 3
                || event
                    .session_id
                    .as_ref()
                    .is_some_and(|id| id != &session_id)
            {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    "invalid initial session subscription events",
                ));
            }
            event.session_id = Some(session_id.clone());
            let payload = QueuedPayload::new(Payload::Event(event));
            let bytes = payload
                .payload
                .queued_bytes(self.limits.outbound_bytes)
                .map_err(|_| client.recycle_subscription())?;
            batch.push((payload, bytes));
        }
        let mut bindings = client.subscription_state.lock().unwrap();
        client.check_live(ErrorKind::InvalidInput)?;
        if !bindings.sessions.contains_key(&session_id) {
            bindings.check_capacity(self.limits.subscriptions)?;
        }
        let cancel = client.subscribe(Feed::Session {
            session_id: session_id.clone(),
            events,
        })?;
        if !batch.is_empty()
            && let Err(error) = client.outbox.push_initial(batch)
        {
            cancel.cancel();
            return Err(match error {
                Pressure::Connection => client.recycle_subscription(),
                Pressure::Closed => {
                    GatewayError::new(ErrorKind::InvalidInput, "client not connected")
                }
                Pressure::Process => error.gateway(),
            });
        }
        if let Some(old) = bindings.sessions.insert(session_id, cancel) {
            old.cancel();
        }
        Ok(())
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

    fn current(&self, key: &ConnectionKey, kind: ErrorKind) -> Result<Arc<Client>> {
        self.client(&key.client_id)
            .filter(|client| client.key == *key && client.list_token.is_some())
            .ok_or_else(|| GatewayError::new(kind, "client not connected"))
    }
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
        let payload = QueuedPayload::new(Payload::Event(event));
        let bytes = match payload.payload.queued_bytes(self.limits.outbound_bytes) {
            Ok(bytes) => bytes,
            Err(error) => {
                for client in recipients {
                    client.stop(SLOW);
                }
                return Err(error);
            }
        };
        let mut result = Ok(());
        for client in recipients {
            if let Err(error) = client.push(payload.clone(), bytes, None) {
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
        if !entries.open || recipients.len() > self.limits.connections {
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

    fn unbind_session(&self, key: &ConnectionKey, session_id: &str) {
        if let Ok(client) = self.current(key, ErrorKind::InvalidInput)
            && let Some(cancel) = client
                .subscription_state
                .lock()
                .unwrap()
                .sessions
                .remove(session_id)
        {
            cancel.cancel();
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
        if bindings.list.is_none() {
            bindings.check_capacity(self.limits.subscriptions)?;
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

impl Drop for Lease {
    fn drop(&mut self) {
        self.client.stop(PEER_CLOSE);
        if let Some(hosts) = &self.hosts {
            hosts.detach(
                &self.client.key.client_id,
                self.client.close_reason().reason,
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

pub(super) struct Channels {
    pub(super) writes: mpsc::Receiver<Pending>,
    pub(super) streams: mpsc::Receiver<Subscription>,
}

#[derive(Default)]
struct Bindings {
    sessions: HashMap<String, CancellationToken>,
    list_generation: u64,
    list: Option<CancellationToken>,
}

impl Bindings {
    fn check_capacity(&self, limit: usize) -> Result<()> {
        if self.sessions.len() + usize::from(self.list.is_some()) >= limit {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "WebSocket subscription limit exceeded",
            ));
        }
        Ok(())
    }
}

pub(super) enum Feed {
    Session {
        session_id: String,
        events: ResultStream<Event>,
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
    _slot: OwnedSemaphorePermit,
}

pub(super) struct Client {
    pub(super) key: ConnectionKey,
    pub(super) closed: CancellationToken,
    close: OnceLock<Close>,
    recycled: Arc<Recycled>,
    ready: AtomicBool,
    pub(super) declared: bool,
    pub(super) list_token: Option<String>,
    subscription_slots: Arc<Semaphore>,
    subscription_state: Mutex<Bindings>,
    subscriptions: mpsc::Sender<Subscription>,
    outbox: Outbox,
    deliveries: Arc<Deliveries>,
    outbound_bytes: usize,
}

impl Client {
    pub(super) fn stop(&self, close: Close) {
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

    fn recycle_subscription(&self) -> GatewayError {
        self.stop(SLOW);
        GatewayError::new(ErrorKind::Conflict, "client not connected")
    }

    pub(super) fn close_reason(&self) -> Close {
        self.close.get().copied().unwrap_or(PEER_CLOSE)
    }

    pub(super) fn activate(&self) {
        self.ready.store(true, Ordering::Release);
    }

    fn visible(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.closed.is_cancelled()
    }

    fn check_live(&self, kind: ErrorKind) -> Result<()> {
        if self.closed.is_cancelled() {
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
        let busy = || {
            GatewayError::new(
                ErrorKind::Overloaded,
                "WebSocket subscription limit exceeded",
            )
        };
        let slot = self
            .subscription_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let cancel = self.closed.child_token();
        self.subscriptions
            .try_send(Subscription {
                feed,
                cancel: cancel.clone(),
                _slot: slot,
            })
            .map_err(|_| busy())?;
        Ok(cancel)
    }

    pub(super) fn send(&self, payload: Payload) -> Result<()> {
        self.send_with(payload, None)
    }

    fn send_with(&self, payload: Payload, receipt: Option<Receipt>) -> Result<()> {
        let bytes = payload
            .queued_bytes(self.outbound_bytes)
            .inspect_err(|_| self.stop(SLOW))?;
        self.push(QueuedPayload::new(payload), bytes, receipt)
    }

    fn push(
        &self,
        payload: Arc<QueuedPayload>,
        bytes: usize,
        receipt: Option<Receipt>,
    ) -> Result<()> {
        self.check_live(ErrorKind::Unavailable)?;
        let delivery = payload
            .payload
            .delivery_id()
            .and_then(|id| self.deliveries.take(id, &self.key));
        self.outbox
            .push(payload, bytes, receipt, delivery)
            .map_err(|error| {
                if matches!(error, Pressure::Connection) {
                    self.stop(SLOW);
                }
                error.gateway()
            })
    }

    pub(super) fn forward(&self, cancel: &CancellationToken, payload: Payload) -> Result<()> {
        let bytes = payload.queued_bytes(self.outbound_bytes);
        let _bindings = self.subscription_state.lock().unwrap();
        if cancel.is_cancelled() {
            return Ok(());
        }
        let bytes = bytes.inspect_err(|_| self.stop(SLOW))?;
        self.push(QueuedPayload::new(payload), bytes, None)
    }

    pub(super) fn retire_session(
        &self,
        cancel: &CancellationToken,
        session_id: &str,
        request_id: String,
    ) {
        let mut bindings = self.subscription_state.lock().unwrap();
        if !cancel.is_cancelled() {
            let context = crate::boundary::message::RequestContext {
                session_id: session_id.into(),
                request_id,
                client_id: None,
            };
            let notice = super::wire::error_frame(
                Some(&context),
                503,
                "session subscription ended: gateway output capacity exhausted".into(),
            );
            if let Err(error) = self.send(notice) {
                tracing::warn!(kind = ?error.kind, %session_id, "WebSocket subscription overflow notice was rejected");
            }
            if let Some(cancel) = bindings.sessions.remove(session_id) {
                cancel.cancel();
            }
        }
    }

    pub(super) fn fail_subscription(&self, cancel: &CancellationToken, close: Close) {
        let _bindings = self.subscription_state.lock().unwrap();
        if !cancel.is_cancelled() {
            self.stop(close);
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
        let payload = Payload::Document(Document::from_iter([
            ("type".into(), "tool_call_request".into()),
            ("call_id".into(), write.call.call_id.into()),
            ("name".into(), write.call.name.into()),
            ("arguments".into(), write.call.arguments.into()),
        ]));
        self.send_with(payload, Some(receipt))?;
        Ok(completed)
    }
}
