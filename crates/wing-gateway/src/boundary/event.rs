use super::{Document, Result};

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
