use agent_client_protocol::UntypedMessage;
use serde_json::{Value, json};

use super::input::INVALID_LIST;
use super::stdio::Process;
use super::{Peer, Result};

pub(super) const REQUEST_FAILED: &str = "MCP client request failed";
pub(super) const CONNECT_FAILED: &str = "MCP proxy mcp/connect failed";
pub(super) const UNAVAILABLE: &str = "MCP client unavailable";

// T3 effect-acp uses connectionId and the inner result directly. The SDK's native
// serverId/requestId draft has no connect handshake and wraps the result again.
#[derive(Clone)]
pub(crate) enum Endpoint {
    Acp { peer: Peer, id: String },
    Stdio(Process),
}

async fn rpc<G>(
    peer: &Peer,
    method: &str,
    params: Value,
    guard: impl FnOnce() -> Result<G>,
) -> Result<Value> {
    let request = UntypedMessage::new(method, params).map_err(|_| "Invalid MCP request")?;
    let sent = {
        let _guard = guard()?;
        peer.cx.send_request(request)
    };
    sent.block_task().await.map_err(|error| {
        if error.message == INVALID_LIST {
            INVALID_LIST
        } else {
            REQUEST_FAILED
        }
    })
}

impl Endpoint {
    pub async fn connect(peer: &Peer, server_id: &str) -> Result<Self> {
        let response = rpc(
            peer,
            "mcp/connect",
            json!({"serverId":server_id}),
            || Ok(()),
        )
        .await
        .map_err(|_| CONNECT_FAILED)?;
        let id = response["connectionId"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or("Invalid MCP connection ID")?;
        Ok(Self::Acp {
            peer: peer.clone(),
            id: id.to_owned(),
        })
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_guarded(method, params, || Ok(())).await
    }

    // Hold the route check through enqueue only. Waiting for a reply must not block catalog changes.
    pub async fn request_guarded<G>(
        &self,
        method: &str,
        params: Value,
        guard: impl FnOnce() -> Result<G>,
    ) -> Result<Value> {
        match self {
            Self::Acp { peer, id } => {
                rpc(
                    peer,
                    "mcp/message",
                    json!({"connectionId":id,"method":method,"params":params}),
                    guard,
                )
                .await
            }
            Self::Stdio(child) => child.request(method, params, guard).await,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        match self {
            Self::Acp { peer, id } => {
                let message = UntypedMessage::new(
                    "mcp/message",
                    json!({"connectionId":id,"method":method,"params":params}),
                )
                .map_err(|_| "Invalid MCP notification")?;
                peer.cx.send_notification(message).map_err(|_| UNAVAILABLE)
            }
            Self::Stdio(child) => child.notify(method, params).await,
        }
    }

    pub async fn close(&self) -> Result<()> {
        match self {
            Self::Acp { peer, id } => {
                rpc(
                    peer,
                    "mcp/disconnect",
                    json!({"connectionId":id}),
                    || Ok(()),
                )
                .await
                .map_err(|_| "MCP disconnect failed")?;
            }
            Self::Stdio(child) => child.close().await,
        }
        Ok(())
    }
}
