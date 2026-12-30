//! MCP upstream connections and tool catalogs are owned by the host connection.

mod host;
mod input;
mod stdio;
mod transport;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::timeout;
use wing_api_client::models::{ToolImage, WsToolCallResult};

use super::wire::Peer;
pub(crate) use host::AttachOutcome;
pub(crate) use host::Host;
pub(super) use input::transport as acp_transport;

pub(super) const FRAME_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const TOO_LARGE: &str = "MCP tools exceed the 16 MiB WebSocket limit";
pub(super) const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const DISCONNECTED_ERROR: &str =
    "MCP connection disconnected. Reactivate the session to reconnect.";
pub(super) type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StdioSpec {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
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
        let mut parts = Vec::<String>::new();
        match self {
            Self::Acp { name, server_id } => {
                parts.push("acp".into());
                parts.push(name.clone());
                parts.push(server_id.clone());
            }
            Self::Stdio(spec) => {
                parts.push("stdio".into());
                parts.push(spec.name.clone());
                parts.push(spec.command.to_string_lossy().into_owned());
                parts.push(spec.args.len().to_string());
                for arg in &spec.args {
                    parts.push(arg.len().to_string());
                    parts.push(arg.clone());
                }
                let mut env = spec.env.clone();
                env.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
                parts.push(env.len().to_string());
                for (name, value) in env {
                    parts.push(name.len().to_string());
                    parts.push(name);
                    parts.push(value.len().to_string());
                    parts.push(value);
                }
            }
        }
        parts.join("\0")
    }
}

#[derive(Default)]
pub(crate) struct Activation {
    server_keys: Vec<String>,
    needs_reactivation: bool,
}

impl Activation {
    pub async fn attach(
        slot: &Mutex<Self>,
        host: &Arc<Host>,
        peer: &Peer,
        session_id: &str,
        servers: Vec<Server>,
    ) -> Result<AttachOutcome> {
        let mut activation = timeout(SETUP_TIMEOUT, slot.lock())
            .await
            .map_err(|_| "MCP initialization timed out")?;
        match host.attach_servers(peer, session_id, servers).await {
            Ok(outcome) => {
                activation.server_keys = outcome.keys.clone();
                activation.needs_reactivation = false;
                Ok(outcome)
            }
            Err(error) => {
                activation.needs_reactivation = true;
                Err(error)
            }
        }
    }

    pub fn mark_failed(&mut self) {
        self.needs_reactivation = true;
    }

    pub async fn prepare(&mut self, host: &Arc<Host>) -> Result<Vec<String>> {
        if self.needs_reactivation {
            return Err("MCP activation failed. Reactivate the session before prompting.");
        }
        host.prepare_session(&self.server_keys).await?;
        for key in &self.server_keys {
            if !host.has_upstream(key) {
                return Err(DISCONNECTED_ERROR);
            }
        }
        Ok(host.tool_refs_for_keys(&self.server_keys))
    }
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
