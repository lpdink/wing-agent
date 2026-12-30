//! MCP upstream connections and tool catalogs are owned by the host connection.

mod host;
mod input;
mod stdio;
mod transport;

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use wing_api_client::models::{ToolImage, WsToolCallResult};

use super::wire::Peer;
pub(crate) use host::AttachOutcome;
pub(crate) use host::Host;
pub(super) use input::transport as acp_transport;

pub(super) const FRAME_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const TOO_LARGE: &str = "MCP tools exceed the 16 MiB WebSocket limit";
pub(super) const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StdioSpec {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Server {
    Stdio(StdioSpec),
    Acp { name: String, server_id: String },
}

impl Server {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio(spec) => &spec.name,
            Self::Acp { name, .. } => name,
        }
    }

    pub fn identity_key(&self) -> String {
        match self {
            Self::Acp { name, server_id } => format!("acp\0{name}\0{server_id}"),
            Self::Stdio(spec) => format!("stdio\0{}", spec.name),
        }
    }
}

pub(super) fn host_id(
    explicit: Option<&str>,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Result<String> {
    if let Some(id) = explicit {
        if id.is_empty() || id == "default" || id.contains('.') || id.trim() != id {
            return Err(
                "Invalid --host-id. Choose a nonempty name without dots or surrounding whitespace. The name 'default' is reserved.",
            );
        }
        return Ok(id.to_owned());
    }
    let keys = lookup("WING_ACP_HOST_ID_ENV").unwrap_or_default();
    for key in keys.split(',').map(str::trim).filter(|key| !key.is_empty()) {
        if let Some(value) = lookup(key).filter(|value| !value.trim().is_empty()) {
            let hash = Sha256::digest(format!("{key}\0{value}"));
            return Ok(format!(
                "acp-{:032x}",
                u128::from_be_bytes(hash[..16].try_into().unwrap())
            ));
        }
    }
    Ok(format!("acp-{}", uuid::Uuid::new_v4().simple()))
}

pub(super) fn result(id: &str, value: Value) -> Result<WsToolCallResult> {
    let output: Output = serde_json::from_value(value)
        .map_err(|_| "Unsupported MCP content. Expected inline text or image data.")?;
    if output.content.is_empty() && output.structured_content.is_some() {
        return Err("Unsupported structured-only MCP result. Provide text or image content.");
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for item in output.content {
        match item {
            Block::Text { text, .. } => texts.push(text),
            Block::Image { mime, data, .. } => images.push(ToolImage { mime, data }),
        }
    }
    let text = texts.join("\n");
    Ok(if output.is_error {
        WsToolCallResult::error(id, text)
    } else {
        WsToolCallResult::success(id, text)
    }
    .with_media(images))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    #[serde(default)]
    is_error: bool,
    content: Vec<Block>,
    structured_content: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Block {
    Text {
        text: String,
        #[serde(rename = "annotations")]
        _annotations: Option<serde::de::IgnoredAny>,
        _meta: Option<serde::de::IgnoredAny>,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime: String,
        data: String,
        #[serde(rename = "annotations")]
        _annotations: Option<serde::de::IgnoredAny>,
        _meta: Option<serde::de::IgnoredAny>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_name_is_resolved_once_in_priority_order() {
        for id in ["", "default", "spaces ", " spaces", "a.b"] {
            assert!(host_id(Some(id), |_| panic!()).is_err());
        }
        assert_eq!(host_id(Some("fixed"), |_| panic!()).unwrap(), "fixed");
        let mut seen = Vec::new();
        let first = host_id(None, |key| {
            seen.push(key.to_owned());
            match key {
                "WING_ACP_HOST_ID_ENV" => Some(" ,absent, empty, first,second".into()),
                "absent" => None,
                "empty" => Some(" ".into()),
                "first" => Some(" raw ".into()),
                _ => panic!(),
            }
        })
        .unwrap();
        assert_eq!(seen, ["WING_ACP_HOST_ID_ENV", "absent", "empty", "first"]);
        let from = |key: &str, value: &str| {
            host_id(None, |k| {
                Some(
                    if k == "WING_ACP_HOST_ID_ENV" {
                        key
                    } else {
                        value
                    }
                    .into(),
                )
            })
            .unwrap()
        };
        assert_eq!(first, from("first", " raw "));
        assert_ne!(first, from("second", " raw "));
        assert_ne!(first, from("first", "raw"));
        assert_ne!(host_id(None, |_| None), host_id(None, |_| None));
    }

    #[test]
    fn optional_metadata_is_never_forwarded_as_tool_output() {
        for failed in [false, true] {
            let value = json!({"isError":failed,"content":[
                {"type":"text","text":"readable","annotations":{"audience":["user"]},"_meta":{"key":"private"}},
                {"type":"image","mimeType":"image/png","data":"YQ==","annotations":{"priority":0.5},"_meta":{"note":"private"}}
            ]});
            let output = result("rpc", value).unwrap();
            assert_eq!(output.is_error, failed);
            assert_eq!(output.result, "readable");
            assert_eq!(output.media.len(), 1);
            assert!(!serde_json::to_string(&output).unwrap().contains("private"));
        }
    }

    #[test]
    fn invalid_content_rejects_the_entire_reply() {
        for block in [
            json!({"type":"audio","data":"YQ==","mimeType":"audio/wav"}),
            json!({"type":"image","path":"/private"}),
            json!({"type":"resource"}),
        ] {
            let value = json!({"content":[{"type":"text","text":"partial"},block]});
            assert!(
                result("rpc", value)
                    .unwrap_err()
                    .contains("Unsupported MCP content")
            );
        }
        let value = json!({"content":[],"structuredContent":{"key":"private"}});
        assert!(
            result("rpc", value)
                .unwrap_err()
                .contains("structured-only")
        );
    }
}
