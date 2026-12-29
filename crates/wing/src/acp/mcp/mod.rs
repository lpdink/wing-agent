//! An activation owns the connections. Each prompt publishes one immutable routing table.

mod input;
mod policy;
mod routes;
mod stdio;
mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) use input::transport as acp_transport;
pub(super) use policy::{Policy, Server};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout, timeout_at};
use wing_api_client::models::{ScopedToolSpec, ToolImage, WsToolCallResult};

use super::wire::Peer;
use crate::protocol::ClientRequest;
pub(super) use routes::{Bridge, Lease};
use transport::Endpoint;

const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const TOO_LARGE: &str = "MCP tools and prompt exceed the 16 MiB WebSocket limit";
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Default)]
pub(super) struct Activation {
    connections: Vec<Connection>,
    snapshot: Arc<Snapshot>,
    refreshing: bool,
    needs_reactivation: bool,
}

struct Connection {
    name: String,
    endpoint: Endpoint,
    changed: Arc<AtomicBool>,
}

#[derive(Default)]
struct Snapshot {
    specs: Vec<ScopedToolSpec>,
    spec_bytes: usize,
    routes: HashMap<String, Tool>,
}

#[derive(Clone)]
struct Tool {
    server: String,
    name: String,
    endpoint: Endpoint,
}

impl Activation {
    pub async fn replace(
        slot: &Mutex<Self>,
        peer: &Peer,
        bridge: &Bridge,
        servers: Vec<Server>,
    ) -> Result<()> {
        timeout(SETUP_TIMEOUT, async {
            Self::close(slot).await?;
            let mut activation = slot.lock().await;
            activation.open(peer, bridge, servers).await?;
            activation.needs_reactivation = false;
            Ok(())
        })
        .await
        .unwrap_or(Err("MCP initialization timed out"))
    }

    async fn open(&mut self, peer: &Peer, bridge: &Bridge, servers: Vec<Server>) -> Result<()> {
        for server in servers {
            let changed = Arc::new(AtomicBool::new(true));
            let (name, endpoint) = match server {
                Server::Stdio(program) => (
                    program.name.clone(),
                    Endpoint::Stdio(stdio::Process::spawn(&program, Arc::clone(&changed))?),
                ),
                Server::T3 => (
                    "t3-code".to_owned(),
                    Endpoint::connect(peer, bridge, &changed).await?,
                ),
            };
            let connection = Connection {
                name,
                endpoint,
                changed,
            };
            self.connections.push(connection);
            self.connections.last().unwrap().initialize().await?;
        }
        self.refresh().await
    }

    pub async fn close(slot: &Mutex<Self>) -> Result<()> {
        let deadline = Instant::now() + DISCONNECT_TIMEOUT;
        let timed_out = |_| "MCP disconnect timed out";
        let mut activation = timeout_at(deadline, slot.lock()).await.map_err(timed_out)?;
        activation.needs_reactivation = true;
        activation.snapshot = Arc::default();
        activation.refreshing = false;
        // An interrupted shutdown must leave the workers reachable for the outer cleanup.
        let stops = activation.connections.iter().map(|c| c.endpoint.close());
        let results = timeout_at(deadline, futures_util::future::join_all(stops)).await;
        activation.connections.clear();
        results.map_err(timed_out)?.into_iter().collect()
    }

    async fn refresh(&mut self) -> Result<()> {
        // A failed or cancelled page must be retried before a prompt can use this catalog.
        self.refreshing = true;
        // All attempts share the caller's setup deadline. Recheck *all* servers at commit,
        // since a notification may also invalidate a server whose last page arrived earlier.
        for _ in 0..3 {
            let mut snapshot = Snapshot::default();
            for server in &self.connections {
                server.list(&mut snapshot).await?;
            }
            if !self.changed() {
                self.snapshot = Arc::new(snapshot);
                self.refreshing = false;
                return Ok(());
            }
        }
        Err("MCP tool list kept changing. Retry when the server has settled.")
    }

    fn changed(&self) -> bool {
        self.connections
            .iter()
            .any(|c| c.changed.load(Ordering::Acquire))
    }

    pub async fn publish(
        &mut self,
        bridge: &Bridge,
        request: &mut ClientRequest,
    ) -> Result<Option<Lease>> {
        if self.needs_reactivation {
            return Err("MCP activation failed. Reactivate the session before prompting.");
        }
        if self
            .connections
            .iter()
            .any(|c| matches!(&c.endpoint, Endpoint::Stdio(process) if process.is_closed()))
        {
            return Err("MCP process disconnected. Reactivate the session to reconnect.");
        }
        if self.refreshing || self.changed() {
            timeout(SETUP_TIMEOUT, self.refresh())
                .await
                .unwrap_or(Err("MCP refresh timed out"))?;
        }
        let snapshot = &self.snapshot;
        if snapshot.specs.is_empty() {
            return Ok(None);
        }
        // The empty request omits scoped_tools. spec_bytes includes one separator per spec.
        let bytes = serde_json::to_vec(&request)
            .map_err(|_| "Cannot encode MCP prompt")?
            .len();
        if bytes + br#","scoped_tools":[]"#.len() + snapshot.spec_bytes - 1 > FRAME_LIMIT {
            return Err(TOO_LARGE);
        }
        request.scoped_tools = snapshot.specs.clone();
        Ok(Some(bridge.publish(
            &request.session_id,
            &request.request_id,
            Arc::clone(snapshot),
        )))
    }
}

impl Connection {
    async fn initialize(&self) -> Result<()> {
        let hello = self
            .endpoint
            .request(
                "initialize",
                json!({
                    "protocolVersion":"2025-06-18", "capabilities":{},
                    "clientInfo":{"name":"wing", "version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if !matches!(
            hello["protocolVersion"].as_str(),
            Some("2025-06-18" | "2025-11-25" | "2025-03-26" | "2024-11-05")
        ) || !hello["capabilities"]["tools"].is_object()
        {
            return Err("MCP server requires an unsupported protocol or does not offer tools");
        }
        self.endpoint
            .notify("notifications/initialized", json!({}))
            .await
    }

    async fn list(&self, snapshot: &mut Snapshot) -> Result<()> {
        self.changed.store(false, Ordering::Release);
        let mut cursors = HashSet::new();
        let mut params = json!({});
        loop {
            let page = self.endpoint.request("tools/list", params).await?;
            for item in page["tools"]
                .as_array()
                .ok_or("Invalid MCP tools/list response")?
            {
                let original = item["name"]
                    .as_str()
                    .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                    .ok_or("Invalid MCP tool name")?;
                if item["inputSchema"]["type"] != "object" {
                    return Err("Expected an object MCP inputSchema");
                }
                let name = alias(&self.name, original);
                let tool = Tool {
                    server: self.name.clone(),
                    name: original.to_owned(),
                    endpoint: self.endpoint.clone(),
                };
                if snapshot.routes.insert(name.clone(), tool).is_some() {
                    return Err("Duplicate MCP tool name");
                }
                let spec = ScopedToolSpec {
                    name,
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                    input_schema: item["inputSchema"].clone(),
                };
                snapshot.spec_bytes += 1 + serde_json::to_vec(&spec)
                    .map_err(|_| "Cannot encode MCP declaration")?
                    .len();
                if snapshot.spec_bytes > FRAME_LIMIT {
                    return Err(TOO_LARGE);
                }
                snapshot.specs.push(spec);
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(()),
                Some(Value::String(cursor))
                    if !cursor.is_empty() && cursors.insert(cursor.clone()) =>
                {
                    params = json!({"cursor":cursor})
                }
                _ => return Err("Invalid or repeated MCP cursor"),
            }
        }
    }
}

fn alias(server: &str, name: &str) -> String {
    let hash = Sha256::digest(format!("{server}\0{name}"));
    let stem: String = format!("{server}_{name}")
        .chars()
        .take(43)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let suffix = u64::from_be_bytes(hash[..8].try_into().unwrap());
    format!("mcp_{stem}_{suffix:016x}")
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

fn result(id: &str, value: Value) -> Result<WsToolCallResult> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
