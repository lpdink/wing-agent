use super::{CancellationToken, Document, Result, ResultStream};

#[derive(Clone, Debug)]
pub struct Event {
    pub kind: String,
    pub session_id: Option<String>,
    pub request_id: String,
    pub created_at: chrono::NaiveDateTime,
    pub uuid: Option<String>,
    pub fields: Document,
}

#[derive(Clone, Debug)]
pub enum Audience {
    Session,
    Client(String),
    Global,
}

/// Non-blocking publication to an ordered owner. A slow subscriber is detached independently.
pub trait EventSink: Send + Sync {
    fn publish(&self, audience: Audience, event: Event) -> Result<()>;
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

pub trait ConnectionRegistry: EventSink {
    fn lookup(&self, client_id: &str) -> Result<Connection>;
    fn authorize_list(&self, client_id: &str, token: &str) -> Result<Connection>;
    /// Atomically binds against this live instance and replaces its previous session stream.
    fn bind_session(&self, key: &ConnectionKey, subscription: EventSubscription) -> Result<()>;
    fn unbind_session(&self, key: &ConnectionKey, session_id: &str);
    fn bind_list(
        &self,
        key: &ConnectionKey,
        generation: u64,
        frames: ResultStream<Document>,
    ) -> Result<()>;
    fn unbind_list(&self, key: &ConnectionKey, generation: u64);
}
