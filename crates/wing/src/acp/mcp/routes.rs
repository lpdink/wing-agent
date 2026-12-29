use super::{Peer, Result, Snapshot, result, transport::Endpoint};
use crate::acp::ask;
use crate::gateway::RequestSender;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Weak};
use tokio::sync::{oneshot, watch};
use wing_api_client::models::WsToolCallRequest;
use wing_api_client::models::WsToolCallResult;

#[derive(Clone, Default)]
pub(in crate::acp) struct Bridge(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    connections: HashMap<String, Weak<AtomicBool>>,
    prompts: HashMap<String, Route>,
    calls: HashMap<String, (String, Option<oneshot::Sender<()>>)>,
}

struct Route {
    session: String,
    snapshot: Arc<Snapshot>,
    acknowledged: watch::Receiver<bool>,
}

pub(in crate::acp) struct Lease {
    acknowledged: watch::Sender<bool>,
    bridge: Bridge,
    origin: String,
}

impl Lease {
    pub fn acknowledged(&self) {
        self.acknowledged.send_replace(true);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.bridge.0.lock().unwrap();
        state.prompts.remove(&self.origin);
        state.calls.retain(|_, (origin, _)| origin != &self.origin);
    }
}

// T3 parses JSON into JavaScript Numbers, then stringifies the object for the MCP
// endpoint. Even an exactly representable unsafe integer can change on this hop.
fn js_numbers(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.as_f64().is_some_and(|x| {
            x.abs() <= 9_007_199_254_740_991.0 && !(x == 0.0 && x.is_sign_negative())
        }),
        Value::Array(items) => items.iter().all(js_numbers),
        Value::Object(fields) => fields.values().all(js_numbers),
        _ => true,
    }
}

impl Bridge {
    pub(super) fn register(&self, id: &str, changed: &Arc<AtomicBool>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.connections.retain(|_, flag| flag.strong_count() != 0);
        if state.connections.contains_key(id) {
            return Err("Duplicate MCP connection ID");
        }
        state
            .connections
            .insert(id.to_owned(), Arc::downgrade(changed));
        Ok(())
    }

    pub fn notify(&self, params: Value) {
        if params["method"] == "notifications/tools/list_changed"
            && let Some(id) = params["connectionId"].as_str()
            && let Some(flag) = self
                .0
                .lock()
                .unwrap()
                .connections
                .get(id)
                .and_then(Weak::upgrade)
        {
            flag.store(true, Ordering::Release);
        }
    }

    pub(super) fn publish(&self, sid: &str, origin: &str, snapshot: Arc<Snapshot>) -> Lease {
        let mut state = self.0.lock().unwrap();
        let (acknowledged, ready) = watch::channel(false);
        state.prompts.insert(
            origin.to_owned(),
            Route {
                session: sid.to_owned(),
                snapshot,
                acknowledged: ready,
            },
        );
        Lease {
            acknowledged,
            bridge: self.clone(),
            origin: origin.to_owned(),
        }
    }

    pub fn cancel(&self, id: &str) {
        if let Some((_, stop)) = self.0.lock().unwrap().calls.get_mut(id) {
            stop.take();
        }
    }

    pub fn stop(&self) {
        let mut state = self.0.lock().unwrap();
        state.prompts.clear();
        state.calls.clear();
    }

    pub fn dispatch(&self, peer: &Peer, sender: RequestSender, call: WsToolCallRequest) {
        let (Some(sid), Some(origin)) = (call.session_id, call.request_id) else {
            return;
        };
        let mut state = self.0.lock().unwrap();
        let Some(route) = state.prompts.get(&origin) else {
            return;
        };
        if route.session != sid
            || call.call_id.is_empty()
            || state.calls.contains_key(&call.call_id)
        {
            return;
        }
        let Some(tool) = route.snapshot.routes.get(&call.name).cloned() else {
            return;
        };
        let mut acknowledged = route.acknowledged.clone();
        let (stop, mut cancelled) = oneshot::channel();
        state
            .calls
            .insert(call.call_id.clone(), (origin, Some(stop)));
        let peer = peer.clone();
        tokio::spawn(async move {
            // Private RPCs bypass the subscription queue. Never stall the pump that delivers the commit.
            if peer.v2 {
                tokio::select! {
                    biased;
                    _ = &mut cancelled => return,
                    ready = acknowledged.wait_for(|sent| *sent) => if ready.is_err() { return; },
                }
            }
            let id = call.call_id;
            let execute = async {
                if !call.arguments.is_object() {
                    return Err(
                        "MCP call not executed. Arguments must be a lossless JSON object. Check numeric precision and reserved keys.",
                    );
                }
                if matches!(tool.endpoint, Endpoint::Acp { .. }) && !js_numbers(&call.arguments) {
                    return Err(
                        "MCP call not executed. Use JavaScript safe integers and avoid negative zero for T3.",
                    );
                }
                if !ask::allow_mcp(&peer, &sid, &tool.server, &tool.name, &call.arguments).await {
                    return Err("MCP tool permission denied");
                }
                let params = json!({"name": tool.name, "arguments": call.arguments});
                let value = tool.endpoint.request("tools/call", params).await?;
                result(&id, value)
            };
            let outcome = tokio::select! {
                biased;
                _ = &mut cancelled => return,
                reply = execute => reply,
            };
            let reply = outcome.unwrap_or_else(|e| WsToolCallResult::error(&id, e.into()));
            if sender.send_tool_result(reply).await.is_err() {
                tracing::warn!("acp: MCP result channel closed");
            }
        });
    }
}
