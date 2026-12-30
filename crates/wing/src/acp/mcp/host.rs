use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Value, json};
use tokio::sync::oneshot;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::{RemoteToolSpec, WsToolCallRequest, WsToolCallResult};

use super::transport::Endpoint;
use super::{Peer, Result, result};

pub(crate) struct Host {
    inner: Mutex<HostState>,
    sync: tokio::sync::Mutex<()>,
    http: GatewayApiClient,
    client_id: String,
    tokens: AtomicU64,
}

struct HostState {
    connections: HashMap<String, (Weak<AtomicBool>, String)>,
    contributions: HashMap<String, Contribution>,
    calls: HashMap<String, Option<oneshot::Sender<()>>>,
    generation: u64,
}

struct Contribution {
    token: u64,
    specs: Vec<RemoteToolSpec>,
    routes: HashMap<String, Tool>,
}

#[derive(Clone)]
pub(crate) struct Tool {
    pub server: String,
    pub name: String,
    pub endpoint: Endpoint,
}

pub(crate) struct Connection {
    pub name: String,
    pub endpoint: Endpoint,
    pub changed: Arc<AtomicBool>,
}

impl Host {
    pub fn new(http: GatewayApiClient, client_id: String) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HostState {
                connections: HashMap::new(),
                contributions: HashMap::new(),
                calls: HashMap::new(),
                generation: 0,
            }),
            sync: tokio::sync::Mutex::new(()),
            http,
            client_id,
            tokens: AtomicU64::new(1),
        })
    }

    pub fn alloc_token(&self) -> u64 {
        self.tokens.fetch_add(1, Ordering::Relaxed)
    }

    pub fn register_connection(
        &self,
        id: &str,
        changed: &Arc<AtomicBool>,
        session_id: &str,
    ) -> Result<()> {
        let mut state = self.inner.lock().unwrap();
        state
            .connections
            .retain(|_, (flag, _)| flag.strong_count() != 0);
        if state.connections.contains_key(id) {
            return Err("Duplicate MCP connection ID");
        }
        state.connections.insert(
            id.to_owned(),
            (Arc::downgrade(changed), session_id.to_owned()),
        );
        Ok(())
    }

    pub fn notify(&self, params: &Value) -> Option<String> {
        if params["method"] != "notifications/tools/list_changed" {
            return None;
        }
        let id = params["connectionId"].as_str()?;
        let state = self.inner.lock().unwrap();
        let (flag, session) = state.connections.get(id)?;
        let flag = flag.upgrade()?;
        flag.store(true, Ordering::Release);
        Some(session.clone())
    }

    pub fn publish(
        &self,
        session_id: &str,
        token: u64,
        specs: Vec<RemoteToolSpec>,
        routes: HashMap<String, Tool>,
    ) -> bool {
        let mut state = self.inner.lock().unwrap();
        let changed = if specs.is_empty() {
            state.contributions.remove(session_id).is_some()
        } else {
            let same = state.contributions.get(session_id).is_some_and(|old| {
                old.token == token && old.specs == specs && same_routes(&old.routes, &routes)
            });
            if same {
                false
            } else {
                state.contributions.insert(
                    session_id.to_owned(),
                    Contribution {
                        token,
                        specs,
                        routes,
                    },
                );
                true
            }
        };
        if changed {
            state.generation += 1;
        }
        changed
    }

    pub fn withdraw(&self, session_id: &str, token: u64) -> bool {
        let mut state = self.inner.lock().unwrap();
        let changed = state
            .contributions
            .get(session_id)
            .is_some_and(|contribution| contribution.token == token);
        if changed {
            state.contributions.remove(session_id);
            state.generation += 1;
        }
        changed
    }

    pub async fn sync(&self) -> Result<()> {
        let _guard = self.sync.lock().await;
        loop {
            let (generation, specs) = {
                let state = self.inner.lock().unwrap();
                let mut sessions = state.contributions.iter().collect::<Vec<_>>();
                sessions.sort_by_key(|(id, _)| *id);
                let mut by_name = BTreeMap::<String, RemoteToolSpec>::new();
                for (_, contribution) in sessions {
                    for spec in &contribution.specs {
                        by_name
                            .entry(spec.name.clone())
                            .or_insert_with(|| spec.clone());
                    }
                }
                (
                    state.generation,
                    by_name.into_values().collect::<Vec<RemoteToolSpec>>(),
                )
            };
            self.http
                .register_tools(&self.client_id, specs)
                .await
                .map_err(|err| {
                    tracing::warn!(client_id = %self.client_id, error = %err, "acp: MCP catalog registration failed");
                    "Could not register MCP tools with Wing. Check the gateway before retrying."
                })?;
            if self.inner.lock().unwrap().generation == generation {
                return Ok(());
            }
        }
    }

    pub async fn upstream_lost(&self, session_id: &str, token: u64, server: &str) {
        let changed = {
            let mut state = self.inner.lock().unwrap();
            let Some(contribution) = state.contributions.get_mut(session_id) else {
                return;
            };
            if contribution.token != token {
                return;
            }
            let before = contribution.routes.len();
            contribution
                .routes
                .retain(|_, route| route.server != server);
            let names = contribution
                .routes
                .keys()
                .cloned()
                .collect::<std::collections::HashSet<_>>();
            contribution.specs.retain(|spec| names.contains(&spec.name));
            let changed = contribution.routes.len() != before;
            if contribution.specs.is_empty() {
                state.contributions.remove(session_id);
            }
            if changed {
                state.generation += 1;
            }
            changed
        };
        if changed && self.sync().await.is_err() {
            tracing::warn!(client_id = %self.client_id, "acp: lost MCP catalog sync");
        }
    }

    pub fn cancel(&self, id: &str) {
        if let Some(stop) = self.inner.lock().unwrap().calls.get_mut(id) {
            stop.take();
        }
    }

    pub fn stop(&self) {
        let mut state = self.inner.lock().unwrap();
        state.calls.clear();
        state.connections.clear();
    }

    pub fn dispatch(
        self: &Arc<Self>,
        _peer: &Peer,
        sender: crate::gateway::RequestSender,
        call: WsToolCallRequest,
    ) {
        if call.call_id.is_empty() {
            return;
        }
        let route = {
            let mut state = self.inner.lock().unwrap();
            if state.calls.contains_key(&call.call_id) {
                return;
            }
            let route = state
                .contributions
                .values()
                .find_map(|contribution| contribution.routes.get(&call.name).cloned());
            let Some(route) = route else {
                drop(state);
                let id = call.call_id;
                tokio::spawn(async move {
                    let reply = WsToolCallResult::error(&id, "MCP tool unavailable.".to_owned());
                    let _ = sender.send_tool_result(reply).await;
                });
                return;
            };
            let (stop, cancelled) = oneshot::channel();
            state.calls.insert(call.call_id.clone(), Some(stop));
            (route, cancelled)
        };
        let (route, mut cancelled) = route;
        let host = Arc::clone(self);
        let id = call.call_id;
        let arguments = call.arguments;
        tokio::spawn(async move {
            let execute = async {
                if !arguments.is_object() {
                    return Err(
                        "MCP call not executed. Arguments must be a lossless JSON object. Check numeric precision and reserved keys.",
                    );
                }
                if matches!(route.endpoint, Endpoint::Acp { .. }) && !js_numbers(&arguments) {
                    return Err(
                        "MCP call not executed. Use JavaScript safe integers and avoid negative zero for T3.",
                    );
                }
                let params = json!({"name": route.name, "arguments": arguments});
                let value = route.endpoint.request("tools/call", params).await?;
                result(&id, value)
            };
            let outcome = tokio::select! {
                biased;
                _ = &mut cancelled => None,
                reply = execute => Some(reply),
            };
            if let Some(outcome) = outcome {
                let reply = outcome.unwrap_or_else(|err| WsToolCallResult::error(&id, err.into()));
                if sender.send_tool_result(reply).await.is_err() {
                    tracing::warn!("acp: MCP result channel closed");
                }
            }
            host.inner.lock().unwrap().calls.remove(&id);
        });
    }
}

fn same_routes(left: &HashMap<String, Tool>, right: &HashMap<String, Tool>) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, tool)| {
            right
                .get(name)
                .is_some_and(|other| tool.server == other.server && tool.name == other.name)
        })
}

fn js_numbers(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some_and(|value| {
            value.abs() <= 9_007_199_254_740_991.0 && !(value == 0.0 && value.is_sign_negative())
        }),
        Value::Array(items) => items.iter().all(js_numbers),
        Value::Object(fields) => fields.values().all(js_numbers),
        _ => true,
    }
}
