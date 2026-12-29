//! ClientRequest — messages the TUI sends to Gateway.
//!
//! The gateway decodes these fields into `sendBody` in `gateway/internal/httpapi/session.go`.

use serde::Deserialize;
use serde::Serialize;
use wing_api_client::models::ScopedToolSpec;

use crate::protocol::MediaRef;

/// Request sent from TUI → Gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientRequest {
    /// Correlation id for the request.
    pub request_id: String,
    /// Target session id.
    pub session_id: String,
    /// Message content or magic command.
    pub content: String,
    /// When replying to an Ask event, its tool_call_id — routes the message
    /// to the matching feedback waiter instead of the session inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 消息携带的图片引用（由 `POST /api/session/media` 上传得到，按提交顺序）。
    ///
    /// `None` = 无媒体：序列化**不产生 `media` 键**（空媒体不上线）。
    /// `Some(vec![])` 与 `None` 等价，前端不发空表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Vec<MediaRef>>,
    /// 谁发的（事实，不是正文）：`wing run` 在 agent 的 shell 里报
    /// `WING_SESSION_ID`。TUI / ACP 是人在打字，传 `None`（帧里不出现该键）；
    /// 能报事实的外部前端经 [`crate::gateway::client::RequestSender::send_message`]
    /// 的最后一个参数填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<String>,
    /// Private tools for this prompt on a socket with an explicit client ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scoped_tools: Vec<ScopedToolSpec>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media_ref() -> MediaRef {
        MediaRef {
            id: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            mime: "image/jpeg".into(),
            bytes: 1234,
            width: 64,
            height: 48,
            name: None,
        }
    }

    #[test]
    fn serialize_message_request() {
        let req = ClientRequest {
            request_id: "abc".into(),
            session_id: "sid".into(),
            content: "hello".into(),
            tool_call_id: None,
            media: None,
            origin_session_id: None,
            scoped_tools: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"silent\""));
        assert!(json.contains("\"content\":\"hello\""));
        // None tool_call_id is omitted from the payload.
        assert!(!json.contains("tool_call_id"));

        let req = ClientRequest {
            request_id: "abc2".into(),
            session_id: "sid".into(),
            content: "hi".into(),
            tool_call_id: Some("tc_1".into()),
            media: None,
            origin_session_id: None,
            scoped_tools: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"tool_call_id\":\"tc_1\""));
    }

    /// 帧形状红线：纯文本请求**逐字节**就是这三个键。
    ///
    /// 整串比较（不是 `contains`）：字段顺序、缺键、值形状都被钉住；空媒体不上线。
    #[test]
    fn a_text_only_request_is_byte_for_byte_three_keys() {
        let req = ClientRequest {
            request_id: "req-1".into(),
            session_id: "sid".into(),
            content: "hello".into(),
            tool_call_id: None,
            media: None,
            origin_session_id: None,
            scoped_tools: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"request_id":"req-1","session_id":"sid","content":"hello"}"#
        );

        // 纯文本帧没有 `media` 键；解码后按无媒体处理。
        let decoded: ClientRequest =
            serde_json::from_str(r#"{"request_id":"req-1","session_id":"sid","content":"hello"}"#)
                .unwrap();
        assert!(decoded.media.is_none());
    }

    /// 发送方事实：`Some` 才上帧，`None` 整键缺席（与 HTTP 的 `SendMessageRequest` 同口径）。
    #[test]
    fn a_request_declares_the_sender_only_when_it_has_one() {
        let mut req = ClientRequest {
            request_id: "req-3".into(),
            session_id: "sid".into(),
            content: "done".into(),
            tool_call_id: None,
            media: None,
            origin_session_id: None,
            scoped_tools: Vec::new(),
        };
        assert!(
            !serde_json::to_string(&req)
                .unwrap()
                .contains("origin_session_id")
        );

        req.origin_session_id = Some("20261015-211837-child".into());
        let json = serde_json::to_string(&req).unwrap();
        assert!(
            json.contains("\"origin_session_id\":\"20261015-211837-child\""),
            "{json}"
        );
        let decoded: ClientRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.origin_session_id, req.origin_session_id);
    }

    /// 媒体引用保留原有的 `id/mime/bytes/width/height/name` 六个字段，未命名时显式发送 `"name": null`。
    #[test]
    fn a_request_with_media_matches_the_python_media_ref_dump() {
        let req = ClientRequest {
            request_id: "req-2".into(),
            session_id: "sid".into(),
            content: "看这张图".into(),
            tool_call_id: None,
            media: Some(vec![media_ref()]),
            origin_session_id: None,
            scoped_tools: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"request_id":"req-2","session_id":"sid","content":"看这张图","media":[{"id":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","mime":"image/jpeg","bytes":1234,"width":64,"height":48,"name":null}]}"#
        );

        // 回程（网关侧回放的帧 / 测试）能无损解码。
        let json = serde_json::to_string(&req).unwrap();
        let decoded: ClientRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.media, req.media);
    }
}
