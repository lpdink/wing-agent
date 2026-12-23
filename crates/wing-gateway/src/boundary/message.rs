use super::storage::MediaRef;

#[derive(Clone, Debug)]
pub struct RequestContext {
    pub session_id: String,
    pub request_id: String,
    pub client_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageSender {
    User,
    Agent,
    Wake,
    System,
    Compaction,
    Mixed,
}

pub struct InboundMessage {
    pub context: RequestContext,
    pub content: String,
    pub media: Vec<MediaRef>,
    pub tool_call_id: Option<String>,
    pub origin_session_id: Option<String>,
    pub sender: Option<MessageSender>,
}
