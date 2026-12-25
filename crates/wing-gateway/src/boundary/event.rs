use std::{
    collections::BTreeSet,
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use tokio::sync::Notify;

use super::{CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream};

pub struct Event {
    pub kind: String,
    pub session_id: Option<String>,
    pub request_id: String,
    pub created_at: chrono::NaiveDateTime,
    pub uuid: Option<String>,
    pub fields: Document,
}

impl Clone for Event {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind.clone(),
            session_id: self.session_id.clone(),
            request_id: self.request_id.clone(),
            created_at: self.created_at,
            uuid: self.uuid.clone(),
            fields: super::json::copy_document(&self.fields),
        }
    }
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Event")
            .field("kind", &self.kind)
            .field("session_id", &self.session_id)
            .field("request_id", &self.request_id)
            .field("created_at", &self.created_at)
            .field("uuid", &self.uuid)
            .field("fields", &super::json::DocumentDebug(&self.fields))
            .finish()
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        super::json::dispose_document(std::mem::take(&mut self.fields));
    }
}

#[derive(Clone, Debug)]
pub enum Audience {
    Session,
    Client(String),
    Global,
}

/// Completes admission of an already selected publication before its producer advances.
pub type EventAdmission = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Publication to an ordered owner. A slow subscriber is detached independently.
pub trait EventSink: Send + Sync {
    fn publish(&self, audience: Audience, event: Event) -> Result<()>;

    /// Select a committed tool fact in source order. Poll the returned admission outside source locks.
    fn prepare_tool_fact(&self, event: Event) -> Result<Option<EventAdmission>> {
        self.publish(Audience::Session, event)?;
        Ok(None)
    }

    /// Select a background Aside terminal for admission by its existing producer task.
    fn prepare_aside_done(&self, event: Event) -> Result<Option<EventAdmission>> {
        self.publish(Audience::Session, event)?;
        Ok(None)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ConnectionKey {
    pub client_id: String,
    pub instance: uuid::Uuid,
}

pub struct Connection {
    pub key: ConnectionKey,
    pub closed: CancellationToken,
}

pub struct EventSubscription {
    pub session_id: String,
    pub events: ResultStream<Event>,
}

/// Publication order on one physical socket.
#[derive(Default)]
pub struct SocketOrder {
    state: Mutex<OrderState>,
    changed: Notify,
}

#[derive(Default)]
struct OrderState {
    issued: u64,
    inserted: u64,
    pending: BTreeSet<(u64, u64)>,
}

pub struct PublicationTurn {
    order: Arc<SocketOrder>,
    position: (u64, u64),
}

impl SocketOrder {
    pub fn reserve(self: &Arc<Self>) -> PublicationTurn {
        let mut state = self.state.lock().unwrap();
        state.issued = state
            .issued
            .checked_add(1)
            .expect("socket publication sequence exhausted");
        let position = (state.issued, 0);
        state.pending.insert(position);
        PublicationTurn {
            order: self.clone(),
            position,
        }
    }

    pub(crate) fn last_reserved(&self) -> u64 {
        self.state.lock().unwrap().issued
    }
}

impl PublicationTurn {
    pub(crate) fn reserve_after(&self, predecessor: u64) -> Self {
        // The initial prefix still owns its turn, so none of the affected writers can have passed it.
        let mut state = self.order.state.lock().unwrap();
        state.inserted = state
            .inserted
            .checked_add(1)
            .expect("socket publication sequence exhausted");
        let position = (self.position.0.max(predecessor), state.inserted);
        state.pending.insert(position);
        Self {
            order: self.order.clone(),
            position,
        }
    }

    pub async fn ready(&self) {
        loop {
            let changed = self.order.changed.notified();
            if self.order.state.lock().unwrap().pending.first() == Some(&self.position) {
                return;
            }
            changed.await;
        }
    }
}

impl Drop for PublicationTurn {
    fn drop(&mut self) {
        let mut state = self.order.state.lock().unwrap();
        let was_first = state.pending.first() == Some(&self.position);
        state.pending.remove(&self.position);
        if was_first {
            self.order.changed.notify_waiters();
        }
    }
}

/// A selected socket already owns the encoded event's exact pending byte charge.
pub type AdmittedSocketEvent = Box<dyn FnOnce() -> Result<()> + Send>;

pub struct SocketEvent {
    pub event: Event,
    pub turn: Option<PublicationTurn>,
    pub admitted: Option<AdmittedSocketEvent>,
}

impl From<Event> for SocketEvent {
    fn from(event: Event) -> Self {
        Self {
            event,
            turn: None,
            admitted: None,
        }
    }
}

pub struct SocketSubscription {
    pub session_id: String,
    pub events: ResultStream<SocketEvent>,
}

pub type SettleSubscription = Box<dyn FnOnce() + Send>;
pub type ActivateSubscription =
    Box<dyn FnOnce() -> (Option<PublicationTurn>, Option<SettleSubscription>) + Send>;

/// Encoding is complete. Commit rechecks the connection and installs the ordered prefix and feed.
pub type PreparedSessionBinding = Box<
    dyn FnOnce(ResultStream<SocketEvent>, ActivateSubscription) -> Result<SessionBinding> + Send,
>;

pub enum SessionBinding {
    Bound(Option<SettleSubscription>),
    Recycled,
}

/// A bounded wait for the selected connection instances to flush an event to their sockets.
pub type DeliveryFence = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Internal routing metadata excluded from the WebSocket projection.
pub(crate) const DELIVERY_FENCE: &str = "_wing_delivery_fence";

pub trait ConnectionRegistry: EventSink + 'static {
    fn lookup(&self, client_id: &str) -> Result<Connection>;
    fn authorize_list(&self, client_id: &str, token: &str) -> Result<Connection>;
    fn socket_order(&self, _key: &ConnectionKey) -> Option<Arc<SocketOrder>> {
        None
    }
    /// Encode once and reserve on the exact selected instances. Called off the async executor.
    fn admit_live_event(
        &self,
        _event: &Event,
        _delivery: Option<&str>,
        recipients: &[(ConnectionKey, CancellationToken)],
    ) -> Result<Vec<Option<AdmittedSocketEvent>>> {
        Ok(recipients.iter().map(|_| None).collect())
    }
    /// Atomically binds against this live instance and replaces its previous session stream.
    fn bind_session(&self, key: &ConnectionKey, subscription: EventSubscription) -> Result<()>;
    /// Queues the initial prefix before the live stream can publish.
    fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        if initial.is_empty() {
            return self.bind_session(key, subscription);
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "initial session frame admission is unavailable",
        ))
    }

    /// Prepare initial events outside subscription locks, without changing the connection.
    /// Registries that encode initial events override this. The default inserts existing events.
    fn prepare_session_binding(
        self: Arc<Self>,
        key: ConnectionKey,
        session_id: String,
        initial: Vec<Event>,
    ) -> Result<PreparedSessionBinding> {
        Ok(Box::new(move |events, activate| {
            let events = Box::pin(events.map(|item| item.map(|selected| selected.event)));
            self.bind_session_with_initial(
                &key,
                EventSubscription { session_id, events },
                initial,
            )?;
            let (_, settle) = activate();
            Ok(SessionBinding::Bound(settle))
        }))
    }

    /// Register against the exact filtered recipients before publishing this event.
    /// Drop the returned fence on cancellation. No socket I/O happens at registration.
    fn fence_delivery(
        &self,
        _event: &mut Event,
        recipients: &[ConnectionKey],
        _deadline: tokio::time::Instant,
    ) -> Result<DeliveryFence> {
        if recipients.is_empty() {
            return Ok(Box::pin(async { Ok(()) }));
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "WebSocket delivery fences are unavailable",
        ))
    }

    fn unbind_session(&self, key: &ConnectionKey, session_id: &str);
    fn bind_list(
        &self,
        key: &ConnectionKey,
        generation: u64,
        frames: ResultStream<Document>,
    ) -> Result<()>;
    fn unbind_list(&self, key: &ConnectionKey, generation: u64);

    /// Fences this generation and any earlier list stream, including scans still in flight.
    fn unbind_list_through(&self, _key: &ConnectionKey, _generation: u64) -> Result<()> {
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "session list unsubscribe watermark is unavailable",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct LegacyRegistry;

    impl EventSink for LegacyRegistry {
        fn publish(&self, _: Audience, _: Event) -> Result<()> {
            unreachable!()
        }
    }

    impl ConnectionRegistry for LegacyRegistry {
        fn lookup(&self, _: &str) -> Result<Connection> {
            unreachable!()
        }
        fn authorize_list(&self, _: &str, _: &str) -> Result<Connection> {
            unreachable!()
        }
        fn bind_session(&self, _: &ConnectionKey, subscription: EventSubscription) -> Result<()> {
            assert_eq!(subscription.session_id, "session");
            Ok(())
        }
        fn unbind_session(&self, _: &ConnectionKey, _: &str) {
            unreachable!()
        }
        fn bind_list(&self, _: &ConnectionKey, _: u64, _: ResultStream<Document>) -> Result<()> {
            unreachable!()
        }
        fn unbind_list(&self, _: &ConnectionKey, _: u64) {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn cancelling_a_later_publication_preserves_the_earlier_turn() {
        let order = Arc::new(SocketOrder::default());
        let early = order.reserve();
        let cancelled = order.reserve();
        let late = order.reserve();
        drop(cancelled);
        assert!(futures_util::poll!(std::pin::pin!(late.ready())).is_pending());
        early.ready().await;
        drop(early);
        late.ready().await;
    }

    #[tokio::test]
    async fn activated_publications_follow_their_predecessors_across_feeds() {
        let order = Arc::new(SocketOrder::default());
        let before_prefix = order.last_reserved();
        let prefix = order.reserve();
        let shared = order.reserve();
        let after_shared = order.last_reserved();
        let old_only = order.reserve();
        let after_old_only = order.last_reserved();
        let global = order.reserve();
        let opening = prefix.reserve_after(before_prefix);
        let assistant = prefix.reserve_after(after_shared);
        let followup = prefix.reserve_after(after_old_only);

        for turn in [
            prefix, opening, shared, assistant, old_only, followup, global,
        ] {
            assert!(futures_util::poll!(std::pin::pin!(turn.ready())).is_ready());
            drop(turn);
        }
    }

    #[tokio::test]
    async fn an_empty_delivery_cut_has_no_transport_dependency() {
        let registry: &dyn ConnectionRegistry = &LegacyRegistry;
        let mut event = Event {
            kind: "aside_done".into(),
            session_id: None,
            request_id: "request".into(),
            created_at: chrono::NaiveDateTime::default(),
            uuid: None,
            fields: Document::new(),
        };
        let deadline = tokio::time::Instant::now();
        registry
            .fence_delivery(&mut event, &[], deadline)
            .unwrap()
            .await
            .unwrap();
        let key = ConnectionKey {
            client_id: "client".into(),
            instance: uuid::Uuid::nil(),
        };
        assert!(
            matches!(registry.fence_delivery(&mut event, &[key], deadline), Err(error) if error.kind == ErrorKind::Unavailable)
        );
        assert!(!event.fields.contains_key(DELIVERY_FENCE));
    }

    #[test]
    fn original_registries_explicitly_reject_unsupported_admission_guarantees() {
        let registry: &dyn ConnectionRegistry = &LegacyRegistry;
        let key = ConnectionKey {
            client_id: "client".into(),
            instance: uuid::Uuid::nil(),
        };
        let stream = || EventSubscription {
            session_id: "session".into(),
            events: Box::pin(futures_util::stream::pending()),
        };
        registry
            .bind_session_with_initial(&key, stream(), vec![])
            .unwrap();
        let prefix = Event {
            kind: "session_init".into(),
            session_id: None,
            request_id: String::new(),
            created_at: chrono::NaiveDateTime::default(),
            uuid: None,
            fields: Document::new(),
        };
        assert_eq!(
            registry
                .bind_session_with_initial(&key, stream(), vec![prefix])
                .unwrap_err()
                .kind,
            ErrorKind::Unavailable
        );
        assert_eq!(
            registry.unbind_list_through(&key, 1).unwrap_err().kind,
            ErrorKind::Unavailable
        );
    }
}
