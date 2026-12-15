//! Session-history record types — the typed mirror of the Message projection.
//!
//! Mirrors `wing/session/session.py::serialize_message`: the per-message dict the
//! backend sends as `SyncSessionEvent.messages` / `SyncSessionEvent.uncommitted`
//! and as `GET /api/session/get` → `messages`. Fact-event nodes are not
//! records — they decode through [`crate::protocol::WingEvent`].
//!
//! Decoding rules are deliberately the same as the decoders this module
//! replaced (in-place shadow structs / raw `Value` sniffing): missing optional
//! fields default, `null` optional fields count as absent, unknown fields are
//! ignored (forward tolerant), and a payload that is not a Message projection
//! fails to decode — callers skip it. One field goes further on purpose:
//! malformed `media` entries never fail the record (see [`super::media::user_media_refs`]).
//!
//! Decode-only on purpose: serializing a mirror would drop unknown fields and
//! change key order, which would break `wing tail --json --type all` (raw
//! payloads verbatim); named filters hand-build stripped records from the
//! typed view.

use serde::Deserialize;

use super::{MediaRef, MessageSender};

/// One tool call on a history message.
///
/// Mirrors the projection's `tool_calls[]` entries (`{id, name, arguments}`).
/// `arguments` keeps "absent" ([`None`]) apart from "explicit null"
/// (`Some(Value::Null)`): replay renders both as null, while `wing tail`
/// prints `()` vs `(null)`.
///
/// Decode-only on purpose — serializing this mirror would drop unknown fields
/// and change key order, which would break `wing tail --json --type all` (raw
/// payloads verbatim); named filters hand-build stripped records from the
/// typed view.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SessionToolCall {
    pub id: String,
    pub name: String,
    #[serde(default, deserialize_with = "optional_value")]
    pub arguments: Option<serde_json::Value>,
}

/// Deserialize an optional value while keeping an explicit `null` (`Some(Value::Null)`)
/// apart from an absent key (`None` — never reaches this function).
///
/// Serde's plain `Option<Value>` would collapse both to `None`.
fn optional_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// A Message record of the session history (the frontend replay projection).
///
/// Decode-only (`SessionMessage::from_json`); see [`SessionToolCall`] for why
/// there is no `Serialize` mirror.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SessionMessage {
    /// `user` | `assistant` | `tool` | `system`.
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    /// `null` / absent → `None`; `[]` → `Some(vec![])` (not a tool call, see
    /// [`SessionMessage::has_tool_calls`]).
    #[serde(default)]
    pub tool_calls: Option<Vec<SessionToolCall>>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Stored result status for tool messages. Absence means the outcome is unknown.
    #[serde(default)]
    pub tool_success: Option<bool>,
    /// The pictures the message carries (`serialize_message` projects
    /// `Message.media`). Always a list — see [`super::media::user_media_refs`] for the decoding
    /// rules (absent / `null` / a malformed entry all degrade to "fewer
    /// pictures", never to a dropped record).
    #[serde(default, deserialize_with = "super::media::user_media_refs")]
    pub media: Vec<MediaRef>,
    #[serde(default)]
    pub sender: Option<MessageSender>,
    /// The source session, if known, independent of the sender kind.
    #[serde(default)]
    pub origin_session_id: Option<String>,
}

impl SessionMessage {
    /// Decode one history payload — the single entry point for the Message
    /// projection (TUI replay, `wing tail/head`, `wing wait`).
    ///
    /// The projection is always a JSON object; sequences are rejected here
    /// because the derived decoder would otherwise read them positionally.
    pub fn from_json(value: &serde_json::Value) -> Result<Self, serde_json::Error> {
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "history payload is not a JSON object",
            ));
        }
        SessionMessage::deserialize(value)
    }

    /// Tool calls as a slice; absent / `null` / empty list → `&[]`.
    pub fn tool_calls(&self) -> &[SessionToolCall] {
        self.tool_calls.as_deref().unwrap_or(&[])
    }

    /// Whether the message carries at least one tool call.
    ///
    /// Absent, `null` and empty list all count as none. `tool_calls` must be a
    /// non-empty array to count.
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls().is_empty()
    }
}

#[cfg(test)]
pub(crate) fn history_wire_fixture() -> super::WingEvent {
    include_str!("../../tests/fixtures/wire_events.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("gateway fixture decodes"))
        .find(|event| matches!(event, super::WingEvent::SyncSession(_)))
        .expect("fixture has a sync_session frame")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_full_projection() {
        let msg = SessionMessage::from_json(&json!({
            "role": "assistant",
            "content": "the answer",
            "uuid": "u1",
            "reasoning_content": "thinking",
            "tool_calls": [
                {"id": "tc1", "name": "Bash", "arguments": {"command": "ls"}}
            ],
            "tool_call_id": null
        }))
        .unwrap();
        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, "the answer");
        assert_eq!(msg.uuid.as_deref(), Some("u1"));
        assert_eq!(msg.reasoning_content.as_deref(), Some("thinking"));
        assert!(msg.has_tool_calls());
        let tc = &msg.tool_calls()[0];
        assert_eq!(tc.id, "tc1");
        assert_eq!(tc.name, "Bash");
        assert_eq!(tc.arguments, Some(json!({"command": "ls"})));
        assert!(msg.tool_call_id.is_none());
    }

    #[test]
    fn missing_fields_default() {
        // The projection omits reasoning_content / tool_calls / tool_call_id
        // when falsy — every one of them must default rather than fail.
        let msg = SessionMessage::from_json(&json!({"role": "assistant", "content": ""})).unwrap();
        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, "");
        assert!(msg.uuid.is_none());
        assert!(msg.reasoning_content.is_none());
        assert!(msg.tool_calls.is_none());
        assert!(msg.tool_call_id.is_none());
        assert!(!msg.has_tool_calls());
    }

    /// 发送方事实：带 origin 的记录解出 `Some`；旧记录（缺键 / null）解出 `None`
    /// ——两者语义都是"来源未知"，不是兼容分支。
    #[test]
    fn origin_session_id_decodes_and_defaults_to_none() {
        let declared = SessionMessage::from_json(&json!({
            "role": "user",
            "content": "fix the widget",
            "origin_session_id": "20261015-211837-sched"
        }))
        .unwrap();
        assert_eq!(
            declared.origin_session_id.as_deref(),
            Some("20261015-211837-sched")
        );
        assert_eq!(declared.content, "fix the widget", "正文原样");

        for payload in [
            json!({"role": "user", "content": "old record"}),
            json!({"role": "user", "content": "old record", "origin_session_id": null}),
        ] {
            let msg = SessionMessage::from_json(&payload).unwrap();
            assert!(msg.origin_session_id.is_none(), "{payload}");
        }
    }

    #[test]
    fn sender_decodes_all_wire_values_and_defaults_to_none() {
        for (wire, sender) in [
            ("user", MessageSender::User),
            ("agent", MessageSender::Agent),
            ("wake", MessageSender::Wake),
            ("system", MessageSender::System),
            ("compaction", MessageSender::Compaction),
            ("mixed", MessageSender::Mixed),
        ] {
            let message = SessionMessage::from_json(&json!({
                "role": "user", "content": "body", "sender": wire
            }))
            .unwrap();
            assert_eq!(message.sender, Some(sender));
        }
        for message in [
            json!({"role": "user", "content": "body"}),
            json!({"role": "user", "content": "body", "sender": null}),
        ] {
            assert_eq!(SessionMessage::from_json(&message).unwrap().sender, None);
        }
    }

    #[test]
    fn role_and_content_are_required() {
        // Latest serialize_message always emits both; a record without them is
        // not a Message projection.
        assert!(SessionMessage::from_json(&json!({"content": "hi"})).is_err());
        assert!(SessionMessage::from_json(&json!({"role": "assistant"})).is_err());
        assert!(SessionMessage::from_json(&json!({})).is_err());
    }

    #[test]
    fn null_optionals_count_as_absent() {
        let msg = SessionMessage::from_json(&json!({
            "role": "assistant",
            "content": "",
            "uuid": null,
            "reasoning_content": null,
            "tool_calls": null,
            "tool_call_id": null
        }))
        .unwrap();
        assert!(msg.uuid.is_none());
        assert!(msg.reasoning_content.is_none());
        assert!(msg.tool_calls.is_none());
        assert!(msg.tool_call_id.is_none());
        assert!(!msg.has_tool_calls());
    }

    #[test]
    fn null_content_is_not_tolerated() {
        // `content` is a required string in the projection (the backend emits
        // `msg.content or ""`), so `null` keeps the old decoder's behavior:
        // decode failure, the caller skips the record.
        assert!(SessionMessage::from_json(&json!({"role": "assistant", "content": null})).is_err());
    }

    #[test]
    fn empty_tool_calls_is_no_tool_call() {
        // A tool call requires a *non-empty* array; an empty one is not a tool
        // call.
        let msg = SessionMessage::from_json(
            &json!({"role": "assistant", "content": "", "tool_calls": []}),
        )
        .unwrap();
        assert!(msg.tool_calls.is_some());
        assert_eq!(msg.tool_calls(), &[] as &[SessionToolCall]);
        assert!(!msg.has_tool_calls());
    }

    #[test]
    fn arguments_keep_absent_apart_from_null() {
        // Replay renders both as null; `wing tail` prints `()` vs `(null)`.
        let absent = SessionMessage::from_json(&json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "a", "name": "Bash"}]
        }))
        .unwrap();
        assert_eq!(absent.tool_calls()[0].arguments, None);

        let null = SessionMessage::from_json(&json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "a", "name": "Bash", "arguments": null}]
        }))
        .unwrap();
        assert_eq!(
            null.tool_calls()[0].arguments,
            Some(serde_json::Value::Null)
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // Forward tolerance: a projection gaining fields must not break the
        // mirror.
        let msg = SessionMessage::from_json(&json!({
            "role": "tool",
            "content": "ok",
            "tool_call_id": "tc1",
            "usage": {"input_tokens": 1},
            "stop_reason": "end_turn",
            "ts": "2026-01-01T00:00:00"
        }))
        .unwrap();
        assert_eq!(msg.role, "tool");
        assert_eq!(msg.tool_call_id.as_deref(), Some("tc1"));
    }

    #[test]
    fn media_decodes_the_full_projection() {
        // The shape `serialize_message` emits: `Message.media` dumped field by
        // field (`name` is present-and-null when there is none).
        let msg = SessionMessage::from_json(&json!({
            "role": "user",
            "content": "看这两张",
            "media": [
                {"id": "a".repeat(64), "mime": "image/jpeg", "bytes": 393216,
                 "width": 1024, "height": 768, "name": null},
                {"id": "b".repeat(64), "mime": "image/png", "bytes": 7,
                 "width": 8, "height": 8, "name": "shot.png"}
            ]
        }))
        .unwrap();
        assert_eq!(msg.media.len(), 2, "顺序即消息内顺序");
        assert_eq!(msg.media[0].mime, "image/jpeg");
        assert_eq!(msg.media[0].bytes, 393_216);
        assert_eq!((msg.media[0].width, msg.media[0].height), (1024, 768));
        assert!(msg.media[0].name.is_none());
        assert_eq!(msg.media[1].name.as_deref(), Some("shot.png"));
    }

    #[test]
    fn media_absent_null_and_empty_all_mean_no_pictures() {
        let absent = SessionMessage::from_json(&json!({"role": "user", "content": "hi"})).unwrap();
        assert!(absent.media.is_empty(), "缺省 = 没有图片");

        let null = SessionMessage::from_json(&json!({
            "role": "user", "content": "hi", "media": null
        }))
        .unwrap();
        assert!(null.media.is_empty(), "null = 没有图片");

        let empty = SessionMessage::from_json(&json!({
            "role": "user", "content": "hi", "media": []
        }))
        .unwrap();
        assert!(empty.media.is_empty(), "空数组 = 没有图片");
    }

    #[test]
    fn a_malformed_media_entry_costs_one_picture_not_the_record() {
        // A picture is a rendering adornment: the record must survive the entry
        // (the backend's model layer is tolerant for the same reason).
        let msg = SessionMessage::from_json(&json!({
            "role": "user",
            "content": "mixed",
            "media": [
                {"id": "a".repeat(64), "mime": "image/jpeg", "bytes": 1,
                 "width": 2, "height": 3},
                {"mime": "image/png", "bytes": 1, "width": 2, "height": 3},
                {"id": "b".repeat(64), "mime": "image/png", "bytes": "lots",
                 "width": 2, "height": 3},
                "not an object",
                {"id": "c".repeat(64), "mime": "image/webp", "bytes": 5,
                 "width": 4, "height": 6}
            ]
        }))
        .unwrap();
        assert_eq!(msg.content, "mixed", "坏条目不影响记录本身");
        assert_eq!(msg.media.len(), 2, "好的条目照旧（顺序不变）");
        assert_eq!(msg.media[0].mime, "image/jpeg");
        assert_eq!(msg.media[1].mime, "image/webp");
    }

    #[test]
    fn a_non_array_media_value_is_no_pictures() {
        // Not a shape the gateway sends — but a corrupt record must degrade to
        // "no pictures" rather than to "no message".
        for value in [json!("image/png"), json!({"id": "x"}), json!(42)] {
            let msg = SessionMessage::from_json(
                &json!({"role": "user", "content": "hi", "media": value}),
            )
            .unwrap();
            assert!(msg.media.is_empty(), "{value} 不炸也不产出图片");
            assert_eq!(msg.content, "hi");
        }
    }

    #[test]
    fn non_projection_payloads_fail() {
        // Not an object.
        assert!(SessionMessage::from_json(&json!(["role", "user"])).is_err());
        assert!(SessionMessage::from_json(&json!(42)).is_err());
        assert!(SessionMessage::from_json(&json!(null)).is_err());
        // Key field of the wrong type.
        assert!(SessionMessage::from_json(&json!({"role": 5})).is_err());
        assert!(SessionMessage::from_json(&json!({"role": "user", "content": 5})).is_err());
        assert!(
            SessionMessage::from_json(&json!({"role": "user", "reasoning_content": 5})).is_err()
        );
        assert!(
            SessionMessage::from_json(&json!({"role": "assistant", "tool_calls": {}})).is_err()
        );
        // Tool call missing its required id / name.
        assert!(
            SessionMessage::from_json(&json!({
                "role": "assistant",
                "tool_calls": [{"id": "a"}]
            }))
            .is_err()
        );
        assert!(
            SessionMessage::from_json(&json!({
                "role": "assistant",
                "tool_calls": [{"name": "Bash"}]
            }))
            .is_err()
        );
    }
}
