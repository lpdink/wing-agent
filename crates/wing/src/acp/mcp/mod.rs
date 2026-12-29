//! An activation owns the connections. Each prompt publishes one immutable routing table.

mod routes;
mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol::Error;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::timeout;
use wing_api_client::models::{ScopedToolSpec, ToolImage, WsToolCallResult};

use super::wire::Peer;
pub(super) use routes::{Bridge, Lease};
use transport::Endpoint;

const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
type Result<T> = std::result::Result<T, &'static str>;

pub(crate) enum Server {
    T3,
}

pub(super) fn servers(
    params: &Value,
    v2: bool,
    trusted: bool,
) -> std::result::Result<Vec<Server>, Error> {
    let Some(raw) = params.get("mcpServers") else {
        return Ok(Vec::new());
    };
    let Some(entries) = raw.as_array() else {
        return Err(Error::new(-32602, "Expected an MCP server array"));
    };
    let mut servers = Vec::new();
    for entry in entries {
        if v2 && entry == &json!({"type":"acp", "name":"t3-code", "serverId":"t3-code"}) {
            if !trusted {
                return Err(Error::new(
                    -32602,
                    "MCP access denied. Trust this T3 client explicitly with --trust-mcp-acp t3-code.",
                ));
            }
            if !servers.is_empty() {
                return Err(Error::new(-32602, "Duplicate MCP server"));
            }
            servers.push(Server::T3);
        } else {
            return Err(Error::new(-32602, "Unsupported or unauthorized MCP server"));
        }
    }
    Ok(servers)
}

#[derive(Default)]
pub(super) struct Activation {
    connections: Vec<Connection>,
    snapshot: Arc<Snapshot>,
    refreshing: bool,
}

struct Connection {
    name: String,
    endpoint: Endpoint,
    changed: Arc<AtomicBool>,
}

#[derive(Default)]
struct Snapshot {
    specs: Vec<ScopedToolSpec>,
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
        &mut self,
        peer: &Peer,
        bridge: &Bridge,
        servers: Vec<Server>,
    ) -> Result<()> {
        self.close().await?;
        let result = timeout(SETUP_TIMEOUT, self.open(peer, bridge, servers))
            .await
            .unwrap_or(Err("MCP initialization timed out"));
        if result.is_err() {
            let _ = self.close().await;
        }
        result
    }

    async fn open(&mut self, peer: &Peer, bridge: &Bridge, servers: Vec<Server>) -> Result<()> {
        for server in servers {
            let changed = Arc::new(AtomicBool::new(true));
            let (name, endpoint) = match server {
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

    pub async fn close(&mut self) -> Result<()> {
        self.snapshot = Arc::default();
        self.refreshing = false;
        let mut result = Ok(());
        for connection in self.connections.drain(..) {
            if connection.endpoint.close().await.is_err() {
                result = Err("MCP disconnect failed");
            }
        }
        result
    }

    async fn refresh(&mut self) -> Result<()> {
        // A failed or cancelled page must be retried before a prompt can use this catalog.
        self.refreshing = true;
        let mut snapshot = Snapshot::default();
        for server in &self.connections {
            server.list(&mut snapshot).await?;
        }
        self.snapshot = Arc::new(snapshot);
        self.refreshing = false;
        Ok(())
    }

    pub async fn publish(
        &mut self,
        bridge: &Bridge,
        sid: &str,
        origin: &str,
    ) -> Result<(Vec<ScopedToolSpec>, Option<Lease>)> {
        if self.refreshing
            || self
                .connections
                .iter()
                .any(|c| c.changed.load(Ordering::Acquire))
        {
            timeout(SETUP_TIMEOUT, self.refresh())
                .await
                .unwrap_or(Err("MCP refresh timed out"))?;
        }
        let specs = self.snapshot.specs.clone();
        let lease =
            (!specs.is_empty()).then(|| bridge.publish(sid, origin, Arc::clone(&self.snapshot)));
        Ok((specs, lease))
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
                snapshot.specs.push(ScopedToolSpec {
                    name,
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                    input_schema: item["inputSchema"].clone(),
                });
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
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Block {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime: String,
        data: String,
    },
}

fn result(id: &str, value: Value) -> Result<WsToolCallResult> {
    let output: Output = serde_json::from_value(value)
        .map_err(|_| "Unsupported MCP content. Expected inline text or image data.")?;
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for item in output.content {
        match item {
            Block::Text { text } => texts.push(text),
            Block::Image { mime, data } => images.push(ToolImage { mime, data }),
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
