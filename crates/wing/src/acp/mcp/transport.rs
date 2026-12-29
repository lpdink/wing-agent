use super::*;
use agent_client_protocol::UntypedMessage;

// T3 effect-acp uses connectionId and the inner result directly. The SDK's native
// serverId/requestId draft has no connect handshake and wraps the result again.
#[derive(Clone)]
pub(super) struct Endpoint {
    peer: Peer,
    id: String,
}

async fn rpc(peer: &Peer, method: &str, params: Value) -> Result<Value> {
    let request = UntypedMessage::new(method, params).map_err(|_| "Invalid MCP request")?;
    peer.cx
        .send_request(request)
        .block_task()
        .await
        .map_err(|_| "MCP client request failed")
}

impl Endpoint {
    pub async fn connect(peer: &Peer, bridge: &Bridge, changed: &Arc<AtomicBool>) -> Result<Self> {
        let response = rpc(peer, "mcp/connect", json!({"serverId":"t3-code"})).await?;
        let id = response["connectionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Invalid MCP connection ID")?;
        bridge.register(id, changed)?;
        Ok(Self {
            peer: peer.clone(),
            id: id.to_owned(),
        })
    }

    fn message(&self, method: &str, params: Value) -> Value {
        json!({"connectionId":self.id,"method":method,"params":params})
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        rpc(&self.peer, "mcp/message", self.message(method, params)).await
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let message = UntypedMessage::new("mcp/message", self.message(method, params))
            .map_err(|_| "Invalid MCP notification")?;
        self.peer
            .cx
            .send_notification(message)
            .map_err(|_| "MCP client unavailable")
    }

    pub async fn close(&self) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            rpc(
                &self.peer,
                "mcp/disconnect",
                json!({"connectionId":self.id}),
            ),
        )
        .await
        .map_err(|_| "MCP disconnect timed out")??;
        Ok(())
    }
}
