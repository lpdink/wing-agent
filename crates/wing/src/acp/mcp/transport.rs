use agent_client_protocol::UntypedMessage;
use serde_json::{Value, json};

use super::input::INVALID_LIST;
use super::stdio::Process;
use super::{Peer, Result};

// T3 effect-acp uses connectionId and the inner result directly. The SDK's native
// serverId/requestId draft has no connect handshake and wraps the result again.
#[derive(Clone)]
pub(crate) enum Endpoint {
    Acp { peer: Peer, id: String },
    Stdio(Process),
}

async fn rpc(peer: &Peer, method: &str, params: Value) -> Result<Value> {
    let request = UntypedMessage::new(method, params).map_err(|_| "Invalid MCP request")?;
    peer.cx
        .send_request(request)
        .block_task()
        .await
        .map_err(|error| {
            if error.message == INVALID_LIST {
                INVALID_LIST
            } else {
                "MCP client request failed"
            }
        })
}

impl Endpoint {
    pub async fn connect(peer: &Peer, server_id: &str) -> Result<Self> {
        let response = rpc(peer, "mcp/connect", json!({"serverId":server_id})).await?;
        let id = response["connectionId"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or("Invalid MCP connection ID")?;
        Ok(Self::Acp {
            peer: peer.clone(),
            id: id.to_owned(),
        })
    }

    pub fn is_connection_lost(&self, error: &str) -> bool {
        match self {
            Self::Acp { .. } => error == "MCP client request failed",
            Self::Stdio(process) => process.is_connection_lost_error(error),
        }
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        match self {
            Self::Acp { peer, id } => {
                rpc(
                    peer,
                    "mcp/message",
                    json!({"connectionId":id,"method":method,"params":params}),
                )
                .await
            }
            Self::Stdio(child) => child.request(method, params).await,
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
                peer.cx
                    .send_notification(message)
                    .map_err(|_| "MCP client unavailable")
            }
            Self::Stdio(child) => child.notify(method, params).await,
        }
    }

    pub async fn close(&self) -> Result<()> {
        match self {
            Self::Acp { peer, id } => {
                rpc(peer, "mcp/disconnect", json!({"connectionId":id}))
                    .await
                    .map_err(|_| "MCP disconnect failed")?;
            }
            Self::Stdio(child) => child.close().await,
        }
        Ok(())
    }
}
