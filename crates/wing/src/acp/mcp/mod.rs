//! MCP activation owns upstream connections; the shared host publishes the catalog.

mod host;
mod input;
mod stdio;
mod transport;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout, timeout_at};
use wing_api_client::models::{RemoteToolSpec, ToolImage, WsToolCallResult};

use super::wire::Peer;
pub(crate) use host::Connection;
pub(crate) use host::Host;
pub(super) use input::transport as acp_transport;
use transport::Endpoint;

const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const TOO_LARGE: &str = "MCP tools exceed the 16 MiB WebSocket limit";
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
type Result<T> = std::result::Result<T, &'static str>;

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

#[derive(Default)]
pub(super) struct Activation {
    connections: Vec<Connection>,
    snapshot: Arc<Snapshot>,
    needs_reactivation: bool,
    refreshing: bool,
    session_id: String,
    token: Option<u64>,
    catalog_pending: bool,
    selection_dirty: bool,
}

#[derive(Default)]
struct Snapshot {
    specs: Vec<RemoteToolSpec>,
    spec_bytes: usize,
    routes: HashMap<String, host::Tool>,
}

impl Activation {
    pub async fn replace(
        slot: &Mutex<Self>,
        host: &Arc<Host>,
        peer: &Peer,
        session_id: &str,
        servers: Vec<Server>,
    ) -> Result<()> {
        timeout(SETUP_TIMEOUT, async {
            Self::close(slot, Some(host), session_id).await?;
            let mut activation = slot.lock().await;
            activation.session_id = session_id.to_owned();
            activation.token = Some(host.alloc_token());
            activation.needs_reactivation = false;
            activation.catalog_pending = false;
            activation.selection_dirty = false;
            activation.refreshing = false;
            activation.open(host, peer, servers).await?;
            activation.publish(host).await?;
            activation.spawn_watchers(host);
            Ok(())
        })
        .await
        .unwrap_or(Err("MCP initialization timed out"))
    }

    async fn open(&mut self, host: &Arc<Host>, peer: &Peer, servers: Vec<Server>) -> Result<()> {
        for server in servers {
            let changed = Arc::new(AtomicBool::new(true));
            let (name, endpoint) = match server {
                Server::Stdio(program) => (
                    program.name.clone(),
                    Endpoint::Stdio(stdio::Process::spawn(&program, Arc::clone(&changed))?),
                ),
                Server::Acp { name, server_id } => {
                    let endpoint =
                        Endpoint::connect(peer, host, &changed, &server_id, &self.session_id)
                            .await?;
                    (name, endpoint)
                }
            };
            let connection = Connection {
                name,
                endpoint,
                changed,
            };
            self.connections.push(connection);
            self.connections.last().unwrap().initialize().await?;
        }
        self.refresh().await?;
        Ok(())
    }

    fn spawn_watchers(&self, host: &Arc<Host>) {
        let Some(token) = self.token else {
            return;
        };
        for connection in &self.connections {
            let Endpoint::Stdio(process) = &connection.endpoint else {
                continue;
            };
            let process = process.clone();
            let host = Arc::clone(host);
            let session_id = self.session_id.clone();
            let server = connection.name.clone();
            tokio::spawn(async move {
                process.closed().await;
                host.upstream_lost(&session_id, token, &server).await;
            });
        }
    }

    pub async fn close(
        slot: &Mutex<Self>,
        host: Option<&Arc<Host>>,
        session_id: &str,
    ) -> Result<()> {
        let deadline = Instant::now() + DISCONNECT_TIMEOUT;
        let timed_out = |_| "MCP disconnect timed out";
        let mut activation = timeout_at(deadline, slot.lock()).await.map_err(timed_out)?;
        activation.needs_reactivation = true;
        activation.snapshot = Arc::default();
        activation.catalog_pending = false;
        activation.selection_dirty = false;
        let closes = activation
            .connections
            .iter()
            .map(|connection| connection.endpoint.close());
        let outcome = timeout_at(deadline, futures_util::future::join_all(closes))
            .await
            .map_err(timed_out)
            .and_then(|results| results.into_iter().collect::<Result<Vec<()>>>());
        activation.connections.clear();
        let token = activation.token.take();
        drop(activation);
        let mut sync_error = Ok(());
        if let (Some(host), Some(token)) = (host, token)
            && host.withdraw(session_id, token)
            && let Err(error) = host.sync().await
        {
            sync_error = Err(error);
        }
        outcome?;
        sync_error?;
        Ok(())
    }

    async fn refresh(&mut self) -> Result<bool> {
        // A failed or cancelled page must be retried before a prompt can use this catalog.
        self.refreshing = true;
        for _ in 0..3 {
            let mut snapshot = Snapshot::default();
            for server in &self.connections {
                server.list(&mut snapshot).await?;
            }
            if !self.changed() {
                let changed = !same_catalog(&self.snapshot, &snapshot);
                self.snapshot = Arc::new(snapshot);
                self.refreshing = false;
                return Ok(changed);
            }
        }
        Err("MCP tool list kept changing. Retry when the server has settled.")
    }

    fn changed(&self) -> bool {
        self.connections
            .iter()
            .any(|connection| connection.changed.load(Ordering::Acquire))
    }

    pub async fn ensure_ready(&mut self) -> Result<bool> {
        if self.needs_reactivation {
            return Err("MCP activation failed. Reactivate the session before prompting.");
        }
        if self.connections.iter().any(|connection| {
            matches!(&connection.endpoint, Endpoint::Stdio(process) if process.is_closed())
        }) {
            return Err("MCP process disconnected. Reactivate the session to reconnect.");
        }
        if !self.refreshing && !self.changed() {
            return Ok(false);
        }
        timeout(SETUP_TIMEOUT, self.refresh())
            .await
            .unwrap_or(Err("MCP refresh timed out"))
    }

    pub async fn publish(&mut self, host: &Arc<Host>) -> Result<()> {
        let token = self.token.unwrap_or(0);
        let changed = host.publish(
            &self.session_id,
            token,
            self.snapshot.specs.clone(),
            self.snapshot.routes.clone(),
        );
        self.selection_dirty |= changed;
        self.catalog_pending |= changed;
        if self.catalog_pending {
            host.sync().await?;
            self.catalog_pending = false;
        }
        Ok(())
    }

    pub fn selection_dirty(&self) -> bool {
        self.selection_dirty
    }

    pub fn mark_selection_synced(&mut self) {
        self.selection_dirty = false;
    }

    pub fn tool_refs(&self, client_id: &str) -> Vec<String> {
        self.snapshot
            .specs
            .iter()
            .map(|spec| format!("{client_id}.{}", spec.name))
            .collect()
    }
}

fn same_catalog(left: &Snapshot, right: &Snapshot) -> bool {
    left.specs == right.specs
        && left.routes.len() == right.routes.len()
        && left.routes.iter().all(|(name, tool)| {
            right
                .routes
                .get(name)
                .is_some_and(|other| tool.server == other.server && tool.name == other.name)
        })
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
                let tool = host::Tool {
                    server: self.name.clone(),
                    name: original.to_owned(),
                    endpoint: self.endpoint.clone(),
                };
                if snapshot.routes.insert(name.clone(), tool).is_some() {
                    return Err("Duplicate MCP tool name");
                }
                let spec = RemoteToolSpec {
                    name,
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                    llm_name: None,
                    params: Vec::new(),
                    input_schema: Some(item["inputSchema"].clone()),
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
