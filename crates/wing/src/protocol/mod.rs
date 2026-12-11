//! WingEvent protocol types — Rust mirror of wing Python event definitions.
//!
//! Every event type from `wing/event/` is represented here with serde
//! derive for JSON (de)serialization. The `type` field acts as the
//! discriminator via `#[serde(tag = "type")]`.
//!
//! Session-history records (the Message projection from `wing/session/session.py`)
//! live in [`history`] and decode through `SessionMessage::from_json`.

pub(crate) mod attribution;
mod client_request;
mod connect_response;
mod events;
mod history;
pub mod media;

pub use client_request::ClientRequest;
pub use connect_response::ConnectResponse;
pub use events::*;
pub use history::*;
pub use media::{is_media_id, media_id_of, predicted_ref};

/// Sender of a user-role message, as classified by the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSender {
    User,
    Agent,
    Wake,
    System,
    Compaction,
    Mixed,
}
/// 媒体引用（镜像 Python `wing.schema.MediaRef`）。
///
/// 与 `SyncSession.usage` 同一条纪律：同一份线格式只定义一次——本体在
/// [`wing_api_client::models::MediaRef`]，这里只是把它抬到协议层的公共名字
/// （上行 `ClientRequest.media`、上传回执、下行 `tool_media` 共用）。
pub use wing_api_client::models::MediaRef;

/// Generate a request ID for correlation across clients on the same session.
pub fn generate_request_id() -> String {
    format!("wing_{}", uuid::Uuid::new_v4().simple())
}

/// Generate a fresh session id in the authoritative format
/// `{YYYYMMDD-HHMMSS}-{8 hex}` (local naive time).
///
/// Mirrors `wing/common/utils.py::generate_session_id`: the timestamp prefix
/// lets users see roughly when a session was created, and the 8 hex chars of
/// a v4 UUID keep ids unique. Client-generated ids double as the retry
/// idempotency key for create-or-adopt; the retry protocol treats the id as
/// opaque and never parses its format.
pub fn generate_session_id() -> String {
    let short_uuid = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        &short_uuid[..8],
    )
}

pub(crate) const FEEDBACK_WAITER_INACTIVE: &str = "feedback_waiter_inactive";

#[cfg(test)]
mod tests {
    use super::generate_session_id;

    /// The authoritative format is `{YYYYMMDD-HHMMSS}-{8 hex}` — the same
    /// shape the backend's `generate_session_id` produces.
    #[test]
    fn session_id_carries_the_timestamp_prefix() {
        let id = generate_session_id();
        let shape = regex::Regex::new(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$").unwrap();
        assert!(shape.is_match(&id), "unexpected session id shape: {id}");

        // The prefix is a *local* naive timestamp close to now, not UTC or noise.
        let stamp = chrono::NaiveDateTime::parse_from_str(&id[..15], "%Y%m%d-%H%M%S")
            .expect("timestamp prefix parses");
        let drift = (chrono::Local::now().naive_local() - stamp)
            .num_seconds()
            .abs();
        assert!(
            drift <= 5,
            "timestamp prefix drifted {drift}s from local now: {id}"
        );
    }
}
