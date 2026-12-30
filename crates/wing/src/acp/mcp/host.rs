use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout, timeout_at};
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::{RemoteToolSpec, WsToolCallRequest, WsToolCallResult};

use super::transport::Endpoint;
use super::{DISCONNECT_TIMEOUT, Peer, Result, SETUP_TIMEOUT, Server, result};

const SYNC_ERROR: &str =
    "Could not register MCP tools with Wing. Check the gateway before retrying.";
const DISCONNECTED_ERROR: &str =
    "MCP connection disconnected. Reactivate the session to reconnect.";
const CHANGING_ERROR: &str = "MCP tool list kept changing. Retry when the server has settled.";

pub(crate) struct Host {
    inner: Mutex<HostState>,
    sync: tokio::sync::Mutex<()>,
    open: tokio::sync::Mutex<()>,
    key_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    http: GatewayApiClient,
    client_id: String,
    tokens: AtomicU64,
}

struct HostState {
    upstreams: HashMap<String, Upstream>,
    routes: HashMap<String, Route>,
    connections: HashMap<String, String>,
    sessions: HashMap<String, Vec<String>>,
    calls: HashMap<String, PendingCall>,
    // Host-level barriers: ordinary tool calls carry no session attribution.
    ack_barriers: Vec<watch::Receiver<bool>>,
    generation: u64,
    dirty: bool,
}

struct Upstream {
    key: String,
    token: u64,
    connection: Connection,
    specs: Vec<RemoteToolSpec>,
    routes: HashMap<String, Tool>,
    refresh_requested: bool,
    refresh_error: Option<&'static str>,
}

#[derive(Clone)]
pub(crate) struct Tool {
    pub name: String,
    pub endpoint: Endpoint,
}

#[derive(Clone)]
struct Route {
    endpoint: Endpoint,
    name: String,
    upstream_key: String,
    token: u64,
}

#[derive(Clone)]
pub(crate) struct Connection {
    pub name: String,
    pub endpoint: Endpoint,
    pub changed: Arc<AtomicBool>,
}

struct PendingCall {
    stop: Option<oneshot::Sender<CancelReason>>,
    upstream_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelReason {
    Gateway,
    UpstreamLost,
}

pub(crate) struct AttachOutcome {
    pub keys: Vec<String>,
    previous_keys: Vec<String>,
    created_keys: Vec<String>,
}

struct Prepared {
    upstream: Upstream,
    notify: Option<mpsc::UnboundedReceiver<()>>,
}

impl Host {
    pub fn new(http: GatewayApiClient, client_id: String) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HostState {
                upstreams: HashMap::new(),
                routes: HashMap::new(),
                connections: HashMap::new(),
                sessions: HashMap::new(),
                calls: HashMap::new(),
                ack_barriers: Vec::new(),
                generation: 0,
                dirty: false,
            }),
            sync: tokio::sync::Mutex::new(()),
            open: tokio::sync::Mutex::new(()),
            key_locks: Mutex::new(HashMap::new()),
            http,
            client_id,
            tokens: AtomicU64::new(1),
        })
    }

    pub fn notify(&self, params: &Value) -> Option<String> {
        if params["method"] != "notifications/tools/list_changed" {
            return None;
        }
        let id = params["connectionId"].as_str()?;
        let state = self.inner.lock().unwrap();
        let key = state.connections.get(id)?.clone();
        let upstream = state.upstreams.get(&key)?;
        upstream.connection.changed.store(true, Ordering::Release);
        Some(key)
    }

    pub fn trigger_refresh(self: &Arc<Self>, key: String) {
        {
            let mut state = self.inner.lock().unwrap();
            let Some(upstream) = state.upstreams.get_mut(&key) else {
                return;
            };
            upstream.connection.changed.store(true, Ordering::Release);
            upstream.refresh_requested = true;
        }
        let host = Arc::clone(self);
        tokio::spawn(async move { host.background_refresh(&key).await });
    }

    pub fn register_ack_barrier(&self, receiver: watch::Receiver<bool>) {
        self.inner.lock().unwrap().ack_barriers.push(receiver);
    }

    fn ack_barriers(&self) -> Vec<watch::Receiver<bool>> {
        let mut state = self.inner.lock().unwrap();
        state
            .ack_barriers
            .retain(|rx| !*rx.borrow() && rx.has_changed().is_ok());
        state.ack_barriers.clone()
    }

    pub fn has_upstream(&self, key: &str) -> bool {
        self.inner.lock().unwrap().upstreams.contains_key(key)
    }

    pub async fn attach_servers(
        self: &Arc<Self>,
        peer: &Peer,
        session_id: &str,
        servers: Vec<Server>,
    ) -> Result<AttachOutcome> {
        let _open = self.open.lock().await;
        let previous_keys = self
            .inner
            .lock()
            .unwrap()
            .sessions
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let mut prepared = Vec::<Prepared>::new();
        let mut pending_ids = HashSet::<String>::new();
        let mut keys = Vec::<String>::new();
        let mut seen = HashSet::<String>::new();
        for server in servers {
            let key = server.identity_key();
            if !seen.insert(key.clone()) {
                continue;
            }
            keys.push(key.clone());
            if self.has_upstream(&key) {
                continue;
            }
            let prepared_result = self
                .prepare_upstream(peer, &server, &key, deadline, &mut pending_ids)
                .await;
            match prepared_result {
                Ok(upstream) => prepared.push(upstream),
                Err((error, partial)) => {
                    let mut endpoints = prepared
                        .iter()
                        .map(|item| item.upstream.connection.endpoint.clone())
                        .collect::<Vec<_>>();
                    if let Some(endpoint) = partial {
                        endpoints.push(*endpoint);
                    }
                    let timeout_error = close_endpoints(endpoints).await;
                    return Err(timeout_error.unwrap_or(error));
                }
            }
        }
        let created_keys = prepared
            .iter()
            .map(|item| item.upstream.key.clone())
            .collect::<Vec<_>>();
        if prepared.is_empty() {
            self.inner
                .lock()
                .unwrap()
                .sessions
                .insert(session_id.to_owned(), keys.clone());
            if let Err(error) = self.sync_if_dirty().await {
                let mut state = self.inner.lock().unwrap();
                if previous_keys.is_empty() {
                    state.sessions.remove(session_id);
                } else {
                    state.sessions.insert(session_id.to_owned(), previous_keys);
                }
                return Err(error);
            }
            return Ok(AttachOutcome {
                keys,
                previous_keys,
                created_keys,
            });
        }
        let mut notify_receivers = Vec::new();
        let conflict = {
            let state = self.inner.lock().unwrap();
            let mut pending_ids = HashSet::new();
            let mut conflict = None;
            for item in &prepared {
                for alias in item.upstream.routes.keys() {
                    if state.routes.contains_key(alias) {
                        conflict = Some("MCP tool name conflict");
                    }
                }
                if let Endpoint::Acp { id, .. } = &item.upstream.connection.endpoint
                    && (state.connections.contains_key(id) || !pending_ids.insert(id.clone()))
                {
                    conflict = Some("Duplicate MCP connection ID");
                }
            }
            conflict
        };
        if let Some(error) = conflict {
            let endpoints = prepared
                .into_iter()
                .map(|item| item.upstream.connection.endpoint)
                .collect::<Vec<_>>();
            let timeout_error = close_endpoints(endpoints).await;
            return Err(timeout_error.unwrap_or(error));
        }
        {
            let mut state = self.inner.lock().unwrap();
            for mut item in prepared {
                let key = item.upstream.key.clone();
                if let Endpoint::Acp { id, .. } = &item.upstream.connection.endpoint {
                    state.connections.insert(id.clone(), key.clone());
                }
                for (alias, tool) in &item.upstream.routes {
                    state.routes.insert(
                        alias.clone(),
                        Route {
                            endpoint: tool.endpoint.clone(),
                            name: tool.name.clone(),
                            upstream_key: key.clone(),
                            token: item.upstream.token,
                        },
                    );
                }
                state.upstreams.insert(key.clone(), item.upstream);
                if let Some(notify) = item.notify.take() {
                    notify_receivers.push((key, notify));
                }
            }
            state.sessions.insert(session_id.to_owned(), keys.clone());
            state.generation += 1;
            state.dirty = true;
        }
        // Note: prepared items moved into state above; rebuild watcher list from state.
        if let Err(error) = self.sync().await {
            let timeout_error = self
                .rollback_session_attach(
                    session_id,
                    &AttachOutcome {
                        keys: keys.clone(),
                        previous_keys: previous_keys.clone(),
                        created_keys: created_keys.clone(),
                    },
                )
                .await;
            return Err(timeout_error.unwrap_or(error));
        }
        for (key, notify) in notify_receivers {
            self.spawn_stdio_listener(key, notify);
        }
        let watchers = {
            let state = self.inner.lock().unwrap();
            created_keys
                .iter()
                .filter_map(|key| {
                    let upstream = state.upstreams.get(key)?;
                    match &upstream.connection.endpoint {
                        Endpoint::Stdio(process) => {
                            Some((key.clone(), upstream.token, process.clone()))
                        }
                        Endpoint::Acp { .. } => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        for (key, token, process) in watchers {
            self.spawn_stdio_watcher(key, token, process);
        }
        Ok(AttachOutcome {
            keys,
            previous_keys,
            created_keys,
        })
    }

    fn spawn_stdio_watcher(
        self: &Arc<Self>,
        key: String,
        token: u64,
        process: super::stdio::Process,
    ) {
        let host = Arc::downgrade(self);
        tokio::spawn(async move {
            process.closed().await;
            if let Some(host) = host.upgrade() {
                host.upstream_lost(&key, token).await;
            }
        });
    }

    fn spawn_stdio_listener(
        self: &Arc<Self>,
        key: String,
        mut notify: mpsc::UnboundedReceiver<()>,
    ) {
        let host = Arc::downgrade(self);
        tokio::spawn(async move {
            while notify.recv().await.is_some() {
                if let Some(host) = host.upgrade() {
                    host.trigger_refresh(key.clone());
                }
            }
        });
    }

    async fn prepare_upstream(
        self: &Arc<Self>,
        peer: &Peer,
        server: &Server,
        key: &str,
        deadline: Instant,
        pending_ids: &mut HashSet<String>,
    ) -> std::result::Result<Prepared, (&'static str, Option<Box<Endpoint>>)> {
        let changed = Arc::new(AtomicBool::new(false));
        let token = self.tokens.fetch_add(1, Ordering::Relaxed);
        let mut notify = None;
        let endpoint = match server {
            Server::Stdio(spec) => {
                let (tx, rx) = mpsc::unbounded_channel();
                notify = Some(rx);
                match super::stdio::Process::spawn(spec, Arc::clone(&changed), tx) {
                    Ok(process) => Endpoint::Stdio(process),
                    Err(error) => return Err((error, None)),
                }
            }
            Server::Acp { server_id, .. } => {
                match timeout_at(deadline, Endpoint::connect(peer, server_id)).await {
                    Ok(Ok(endpoint)) => endpoint,
                    Ok(Err(error)) => return Err((error, None)),
                    Err(_) => return Err(("MCP initialization timed out", None)),
                }
            }
        };
        if let Endpoint::Acp { id, .. } = &endpoint {
            let duplicate =
                self.inner.lock().unwrap().connections.contains_key(id) || pending_ids.contains(id);
            if duplicate {
                return Err(("Duplicate MCP connection ID", None));
            }
            pending_ids.insert(id.clone());
        }
        let connection = Connection {
            name: server.name().to_owned(),
            endpoint: endpoint.clone(),
            changed,
        };
        if let Err(error) = timeout_at(deadline, connection.initialize())
            .await
            .unwrap_or(Err("MCP initialization timed out"))
        {
            return Err((error, Some(Box::new(endpoint))));
        }
        let (specs, routes) = match timeout_at(deadline, connection.list(key))
            .await
            .unwrap_or(Err("MCP initialization timed out"))
        {
            Ok(value) => value,
            Err(error) => return Err((error, Some(Box::new(endpoint)))),
        };
        Ok(Prepared {
            upstream: Upstream {
                key: key.to_owned(),
                token,
                connection,
                specs,
                routes,
                refresh_requested: false,
                refresh_error: None,
            },
            notify,
        })
    }

    pub async fn rollback_session_attach(
        &self,
        session_id: &str,
        outcome: &AttachOutcome,
    ) -> Option<&'static str> {
        let mut endpoints = Vec::new();
        let mut removed = false;
        {
            let mut state = self.inner.lock().unwrap();
            if outcome.previous_keys.is_empty() {
                state.sessions.remove(session_id);
            } else {
                state
                    .sessions
                    .insert(session_id.to_owned(), outcome.previous_keys.clone());
            }
            for key in &outcome.created_keys {
                if state.sessions.values().any(|keys| keys.contains(key)) {
                    continue;
                }
                if let Some(upstream) = state.upstreams.remove(key) {
                    state.connections.retain(|_, mapped| mapped != key);
                    state.routes.retain(|_, route| route.upstream_key != *key);
                    endpoints.push(upstream.connection.endpoint);
                    removed = true;
                }
            }
            if removed {
                state.generation += 1;
                state.dirty = true;
            }
        }
        let timeout_error = close_endpoints(endpoints).await;
        if removed {
            let _ = self.sync().await;
        }
        timeout_error
    }

    pub fn release_session(&self, session_id: &str) {
        self.inner.lock().unwrap().sessions.remove(session_id);
    }

    pub fn tool_refs_for_keys(&self, keys: &[String]) -> Vec<String> {
        let state = self.inner.lock().unwrap();
        let mut refs = std::collections::BTreeSet::new();
        for key in keys {
            if let Some(upstream) = state.upstreams.get(key) {
                for spec in &upstream.specs {
                    refs.insert(format!("{}.{}", self.client_id, spec.name));
                }
            }
        }
        refs.into_iter().collect()
    }

    pub async fn prepare_session(&self, keys: &[String]) -> Result<()> {
        self.sync_if_dirty().await?;
        for key in keys {
            if !self.has_upstream(key) {
                return Err(DISCONNECTED_ERROR);
            }
            if let Err(error) = self.refresh_key_on_demand(key).await {
                if !self.has_upstream(key) {
                    return Err(DISCONNECTED_ERROR);
                }
                return Err(error);
            }
        }
        self.sync_if_dirty().await
    }

    pub fn is_dirty(&self) -> bool {
        self.inner.lock().unwrap().dirty
    }

    pub async fn sync_if_dirty(&self) -> Result<()> {
        if !self.is_dirty() {
            return Ok(());
        }
        self.sync().await
    }

    pub async fn sync(&self) -> Result<()> {
        let _guard = self.sync.lock().await;
        loop {
            let (generation, specs) = {
                let state = self.inner.lock().unwrap();
                let mut specs = state
                    .upstreams
                    .values()
                    .flat_map(|upstream| upstream.specs.iter().cloned())
                    .collect::<Vec<_>>();
                specs.sort_by(|left, right| left.name.cmp(&right.name));
                (state.generation, specs)
            };
            if let Err(_error) = self.http.register_tools(&self.client_id, specs).await {
                let mut state = self.inner.lock().unwrap();
                state.dirty = true;
                tracing::warn!(client_id = %self.client_id, "acp: MCP catalog registration failed");
                return Err(SYNC_ERROR);
            }
            let mut state = self.inner.lock().unwrap();
            if state.generation == generation {
                state.dirty = false;
                return Ok(());
            }
        }
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.key_locks
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn background_refresh(self: &Arc<Self>, key: &str) {
        let lock = self.key_lock(key);
        let _guard = lock.lock().await;
        {
            let mut state = self.inner.lock().unwrap();
            let Some(upstream) = state.upstreams.get_mut(key) else {
                return;
            };
            if !upstream.refresh_requested {
                return;
            }
            upstream.refresh_requested = false;
            if !upstream.connection.changed.load(Ordering::Acquire) {
                return;
            }
        }
        if let Err(error) = self.refresh_key_locked(key).await {
            let mut state = self.inner.lock().unwrap();
            if let Some(upstream) = state.upstreams.get_mut(key)
                && error != SYNC_ERROR
            {
                upstream.refresh_error = Some(error);
                upstream.connection.changed.store(true, Ordering::Release);
            }
        }
    }

    async fn refresh_key_on_demand(&self, key: &str) -> Result<()> {
        let lock = self.key_lock(key);
        let _guard = lock.lock().await;
        let (stored, changed) = {
            let mut state = self.inner.lock().unwrap();
            let Some(upstream) = state.upstreams.get_mut(key) else {
                return Err(DISCONNECTED_ERROR);
            };
            let stored = upstream.refresh_error.take();
            upstream.refresh_requested = false;
            let changed = upstream.connection.changed.load(Ordering::Acquire);
            (stored, changed)
        };
        if let Some(error) = stored {
            return Err(error);
        }
        if !changed {
            return Ok(());
        }
        self.refresh_key_locked(key).await
    }

    async fn refresh_key_locked(&self, key: &str) -> Result<()> {
        for _ in 0..3 {
            let (token, connection) = {
                let state = self.inner.lock().unwrap();
                let Some(upstream) = state.upstreams.get(key) else {
                    return Err(DISCONNECTED_ERROR);
                };
                (upstream.token, upstream.connection.clone())
            };
            let listed = timeout(SETUP_TIMEOUT, connection.list(key))
                .await
                .unwrap_or(Err("MCP refresh timed out"));
            let (specs, routes) = match listed {
                Ok(value) => value,
                Err(error) => {
                    if connection.endpoint.is_connection_lost(error) {
                        self.upstream_lost(key, token).await;
                    } else {
                        let mut state = self.inner.lock().unwrap();
                        if let Some(upstream) = state.upstreams.get_mut(key) {
                            upstream.connection.changed.store(true, Ordering::Release);
                        }
                    }
                    return Err(error);
                }
            };
            if connection.changed.load(Ordering::Acquire) {
                continue;
            }
            {
                let mut state = self.inner.lock().unwrap();
                let Some(existing) = state.upstreams.get(key) else {
                    return Err(DISCONNECTED_ERROR);
                };
                if existing.token != token {
                    return Err(DISCONNECTED_ERROR);
                }
                let mut rebuilt = HashMap::new();
                for other in state.upstreams.values() {
                    if other.key == key {
                        continue;
                    }
                    for (alias, tool) in &other.routes {
                        rebuilt.insert(
                            alias.clone(),
                            Route {
                                endpoint: tool.endpoint.clone(),
                                name: tool.name.clone(),
                                upstream_key: other.key.clone(),
                                token: other.token,
                            },
                        );
                    }
                }
                for (alias, tool) in &routes {
                    if rebuilt.contains_key(alias) {
                        return Err("MCP tool name conflict");
                    }
                    rebuilt.insert(
                        alias.clone(),
                        Route {
                            endpoint: tool.endpoint.clone(),
                            name: tool.name.clone(),
                            upstream_key: key.to_owned(),
                            token,
                        },
                    );
                }
                let upstream = state.upstreams.get_mut(key).expect("checked above");
                upstream.specs = specs;
                upstream.routes = routes;
                upstream.refresh_error = None;
                state.routes = rebuilt;
                state.generation += 1;
                state.dirty = true;
            }
            self.sync().await?;
            return Ok(());
        }
        let mut state = self.inner.lock().unwrap();
        if let Some(upstream) = state.upstreams.get_mut(key) {
            upstream.connection.changed.store(true, Ordering::Release);
        }
        Err(CHANGING_ERROR)
    }

    pub async fn upstream_lost(&self, key: &str, token: u64) {
        let stops = {
            let mut state = self.inner.lock().unwrap();
            let Some(upstream) = state.upstreams.get(key) else {
                return;
            };
            if upstream.token != token {
                return;
            }
            state.upstreams.remove(key);
            state.connections.retain(|_, mapped| mapped != key);
            state.routes.retain(|_, route| route.upstream_key != key);
            let call_ids = state
                .calls
                .iter()
                .filter(|(_, call)| call.upstream_key == key)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let mut stops = Vec::new();
            for id in call_ids {
                if let Some(mut call) = state.calls.remove(&id)
                    && let Some(stop) = call.stop.take()
                {
                    stops.push(stop);
                }
            }
            state.generation += 1;
            state.dirty = true;
            stops
        };
        for stop in stops {
            let _ = stop.send(CancelReason::UpstreamLost);
        }
        if self.sync().await.is_err() {
            tracing::warn!(client_id = %self.client_id, "acp: lost MCP catalog sync");
        }
    }

    pub fn cancel(&self, id: &str) {
        let stop = {
            let mut state = self.inner.lock().unwrap();
            state.calls.get_mut(id).and_then(|call| call.stop.take())
        };
        if let Some(stop) = stop {
            let _ = stop.send(CancelReason::Gateway);
        }
    }

    pub fn stop(&self) {
        let mut state = self.inner.lock().unwrap();
        for (_, mut call) in state.calls.drain() {
            if let Some(stop) = call.stop.take() {
                let _ = stop.send(CancelReason::Gateway);
            }
        }
        state.upstreams.clear();
        state.routes.clear();
        state.connections.clear();
        state.sessions.clear();
        state.ack_barriers.clear();
        state.dirty = false;
    }

    pub async fn shutdown(&self) {
        let (upstreams, calls) = {
            let mut state = self.inner.lock().unwrap();
            let upstreams = std::mem::take(&mut state.upstreams);
            let calls = std::mem::take(&mut state.calls);
            state.routes.clear();
            state.connections.clear();
            state.sessions.clear();
            state.ack_barriers.clear();
            state.dirty = false;
            (upstreams, calls)
        };
        for (_, mut call) in calls {
            if let Some(stop) = call.stop.take() {
                let _ = stop.send(CancelReason::UpstreamLost);
            }
        }
        let endpoints = upstreams
            .into_values()
            .map(|upstream| upstream.connection.endpoint)
            .collect::<Vec<_>>();
        let closes = endpoints
            .into_iter()
            .map(|endpoint| async move { endpoint.close().await });
        let _ = timeout(DISCONNECT_TIMEOUT, futures_util::future::join_all(closes)).await;
    }

    pub fn dispatch(
        self: &Arc<Self>,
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
            let route = state.routes.get(&call.name).cloned();
            let Some(route) = route else {
                let host = Arc::clone(self);
                let id = call.call_id;
                let dirty = state.dirty;
                drop(state);
                tokio::spawn(async move {
                    let mut message = "MCP tool unavailable.".to_owned();
                    if dirty && host.sync_if_dirty().await.is_err() {
                        message = format!("MCP tool unavailable: {SYNC_ERROR}");
                    }
                    let reply = WsToolCallResult::error(&id, message);
                    let _ = sender.send_tool_result(reply).await;
                });
                return;
            };
            let (stop, cancelled) = oneshot::channel();
            state.calls.insert(
                call.call_id.clone(),
                PendingCall {
                    stop: Some(stop),
                    upstream_key: route.upstream_key.clone(),
                },
            );
            (route, cancelled)
        };
        let (route, mut cancelled) = route;
        let barriers = self.ack_barriers();
        let host = Arc::clone(self);
        let id = call.call_id;
        let arguments = call.arguments;
        tokio::spawn(async move {
            let cancelled_reply =
                |reason: std::result::Result<CancelReason, oneshot::error::RecvError>| {
                    matches!(reason, Ok(CancelReason::UpstreamLost))
                        .then_some("MCP tool unavailable: upstream disconnected.")
                };
            let early = tokio::select! {
                biased;
                reason = &mut cancelled => Some(cancelled_reply(reason)),
                () = wait_barriers(barriers) => None,
            };
            if let Some(reply) = early {
                if let Some(message) = reply {
                    let _ = sender
                        .send_tool_result(WsToolCallResult::error(&id, message.to_owned()))
                        .await;
                }
                host.inner.lock().unwrap().calls.remove(&id);
                return;
            }
            if host.is_dirty() {
                let result = tokio::select! {
                    biased;
                    reason = &mut cancelled => Err((cancelled_reply(reason), false)),
                    result = host.sync_if_dirty() => result.map_err(|_| (None, true)),
                };
                match result {
                    Ok(()) => {}
                    Err((reply, sync_failed)) => {
                        let message = reply.map(str::to_owned).or_else(|| {
                            sync_failed.then(|| format!("MCP tool unavailable: {SYNC_ERROR}"))
                        });
                        if let Some(message) = message {
                            let _ = sender
                                .send_tool_result(WsToolCallResult::error(&id, message))
                                .await;
                        }
                        host.inner.lock().unwrap().calls.remove(&id);
                        return;
                    }
                }
            }
            let live = {
                let state = host.inner.lock().unwrap();
                state.routes.get(&call.name).is_some_and(|current| {
                    current.upstream_key == route.upstream_key && current.token == route.token
                })
            };
            if !live {
                let reply = WsToolCallResult::error(&id, "MCP tool unavailable.".to_owned());
                let _ = sender.send_tool_result(reply).await;
                host.inner.lock().unwrap().calls.remove(&id);
                return;
            }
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
                route
                    .endpoint
                    .request("tools/call", params)
                    .await
                    .and_then(|value| result(&id, value))
            };
            let execute = std::pin::pin!(execute);
            let (outcome, executed) = tokio::select! {
                biased;
                reason = &mut cancelled => match cancelled_reply(reason) {
                    Some(message) => (Err(message), false),
                    None => {
                        host.inner.lock().unwrap().calls.remove(&id);
                        return;
                    }
                },
                reply = execute => (reply, true),
            };
            if executed
                && let Err(error) = &outcome
                && route.endpoint.is_connection_lost(error)
            {
                host.upstream_lost(&route.upstream_key, route.token).await;
            }
            let reply = outcome.unwrap_or_else(|err| WsToolCallResult::error(&id, err.into()));
            if sender.send_tool_result(reply).await.is_err() {
                tracing::warn!("acp: MCP result channel closed");
            }
            host.inner.lock().unwrap().calls.remove(&id);
        });
    }
}

async fn wait_barriers(mut barriers: Vec<watch::Receiver<bool>>) {
    for receiver in &mut barriers {
        if *receiver.borrow() {
            continue;
        }
        let _ = receiver.wait_for(|done| *done).await;
    }
}

async fn close_endpoints(endpoints: Vec<Endpoint>) -> Option<&'static str> {
    if endpoints.is_empty() {
        return None;
    }
    let deadline = Instant::now() + DISCONNECT_TIMEOUT;
    let closes = endpoints.into_iter().map(|endpoint| async move {
        match timeout_at(deadline, endpoint.close()).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some("MCP disconnect timed out"),
        }
    });
    let results = futures_util::future::join_all(closes).await;
    let mut first = None;
    let mut timeout = false;
    for result in results.into_iter().flatten() {
        timeout |= result == "MCP disconnect timed out";
        if first.is_none() {
            first = Some(result);
        }
    }
    if timeout {
        Some("MCP disconnect timed out")
    } else {
        first
    }
}

impl Connection {
    pub async fn initialize(&self) -> Result<()> {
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

    pub async fn list(
        &self,
        identity: &str,
    ) -> Result<(Vec<RemoteToolSpec>, HashMap<String, Tool>)> {
        self.changed.store(false, Ordering::Release);
        let mut cursors = HashSet::new();
        let mut params = json!({});
        let mut specs = Vec::new();
        let mut routes = HashMap::new();
        let mut bytes = 0usize;
        loop {
            let page = self.endpoint.request("tools/list", params).await?;
            for item in page["tools"]
                .as_array()
                .ok_or("Invalid MCP tools/list response")?
            {
                let original = item["name"]
                    .as_str()
                    .filter(|name| !name.is_empty() && !name.contains(char::is_control))
                    .ok_or("Invalid MCP tool name")?;
                if item["inputSchema"]["type"] != "object" {
                    return Err("Expected an object MCP inputSchema");
                }
                let name = alias(identity, &self.name, original);
                let tool = Tool {
                    name: original.to_owned(),
                    endpoint: self.endpoint.clone(),
                };
                if routes.insert(name.clone(), tool).is_some() {
                    return Err("Duplicate MCP tool name");
                }
                let spec = RemoteToolSpec {
                    name,
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                    llm_name: None,
                    params: Vec::new(),
                    input_schema: Some(item["inputSchema"].clone()),
                };
                bytes += 1 + serde_json::to_vec(&spec)
                    .map_err(|_| "Cannot encode MCP declaration")?
                    .len();
                if bytes > super::FRAME_LIMIT {
                    return Err(super::TOO_LARGE);
                }
                specs.push(spec);
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok((specs, routes)),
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

fn alias(identity: &str, server: &str, name: &str) -> String {
    let hash = Sha256::digest(format!("{server}\0{name}\0{identity}"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::mcp::StdioSpec;
    use crate::acp::mcp::stdio::Process;
    use std::path::PathBuf;

    fn test_host() -> Arc<Host> {
        Host::new(
            GatewayApiClient::new("http://127.0.0.1:9", None).expect("client"),
            "unit-host".into(),
        )
    }

    fn stdio_spec(command: &str, args: &[&str]) -> StdioSpec {
        StdioSpec {
            name: "unit".into(),
            command: PathBuf::from(command),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: Vec::new(),
        }
    }

    async fn dead_endpoint() -> Endpoint {
        let (notify, _) = mpsc::unbounded_channel();
        let process = Process::spawn(
            &stdio_spec("/bin/true", &[]),
            Arc::new(AtomicBool::new(false)),
            notify,
        )
        .expect("spawn /bin/true");
        process.closed().await;
        Endpoint::Stdio(process)
    }

    fn upstream(
        key: &str,
        token: u64,
        endpoint: Endpoint,
        refresh_error: Option<&'static str>,
    ) -> Upstream {
        Upstream {
            key: key.into(),
            token,
            connection: Connection {
                name: "peer".into(),
                endpoint,
                changed: Arc::new(AtomicBool::new(false)),
            },
            specs: Vec::new(),
            routes: HashMap::new(),
            refresh_requested: false,
            refresh_error,
        }
    }

    fn install_route(host: &Host, key: &str, token: u64, alias: &str, endpoint: Endpoint) {
        let tool = Tool {
            name: "echo".into(),
            endpoint: endpoint.clone(),
        };
        let mut item = upstream(key, token, endpoint.clone(), None);
        item.routes.insert(alias.into(), tool);
        let mut state = host.inner.lock().unwrap();
        state.upstreams.insert(key.into(), item);
        state.routes.insert(
            alias.into(),
            Route {
                endpoint,
                name: "echo".into(),
                upstream_key: key.into(),
                token,
            },
        );
    }

    #[tokio::test]
    async fn notify_and_trigger_refresh_ignore_unknown_targets() {
        let host = test_host();
        assert!(host.notify(&json!({"method": "other"})).is_none());
        assert!(
            host.notify(
                &json!({"method": "notifications/tools/list_changed", "connectionId": "missing"})
            )
            .is_none()
        );
        host.trigger_refresh("missing".into());
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn ack_barriers_wait_for_all_receivers() {
        let host = test_host();
        let (first_tx, first_rx) = watch::channel(false);
        let (_done_tx, done_rx) = watch::channel(true);
        host.register_ack_barrier(first_rx);
        host.register_ack_barrier(done_rx);
        let barriers = host.ack_barriers();
        assert_eq!(barriers.len(), 1);
        let waiting = tokio::spawn(wait_barriers(barriers));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        first_tx.send(true).unwrap();
        waiting.await.unwrap();
        let (pending_tx, pending_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = watch::channel(false);
        ready_tx.send(true).unwrap();
        let waiting = tokio::spawn(wait_barriers(vec![ready_rx, pending_rx]));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        pending_tx.send(true).unwrap();
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn rollback_session_attach_restores_and_withdraws_only_unshared_upstreams() {
        let host = test_host();
        let endpoint = dead_endpoint().await;
        let shared = upstream("shared", 1, endpoint, None);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("shared".into(), shared);
            state
                .connections
                .insert("conn-shared".into(), "shared".into());
            let endpoint = state.upstreams["shared"].connection.endpoint.clone();
            state.routes.insert(
                "alias".into(),
                Route {
                    endpoint,
                    name: "echo".into(),
                    upstream_key: "shared".into(),
                    token: 1,
                },
            );
            state.sessions.insert("other".into(), vec!["shared".into()]);
        }
        let outcome = AttachOutcome {
            keys: vec!["shared".into()],
            previous_keys: Vec::new(),
            created_keys: vec!["shared".into()],
        };
        assert!(host.rollback_session_attach("s1", &outcome).await.is_none());
        assert!(host.has_upstream("shared"));
        let endpoint = dead_endpoint().await;
        let fresh = upstream("fresh", 2, endpoint, None);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("fresh".into(), fresh);
            state
                .connections
                .insert("conn-fresh".into(), "fresh".into());
            let endpoint = state.upstreams["fresh"].connection.endpoint.clone();
            state.routes.insert(
                "fresh-alias".into(),
                Route {
                    endpoint,
                    name: "echo".into(),
                    upstream_key: "fresh".into(),
                    token: 2,
                },
            );
            state.sessions.insert("s2".into(), vec!["fresh".into()]);
        }
        let outcome = AttachOutcome {
            keys: vec!["fresh".into()],
            previous_keys: vec!["old".into()],
            created_keys: vec!["fresh".into()],
        };
        assert!(host.rollback_session_attach("s2", &outcome).await.is_none());
        let state = host.inner.lock().unwrap();
        assert_eq!(state.sessions.get("s2"), Some(&vec!["old".to_owned()]));
        assert!(!state.upstreams.contains_key("fresh"));
        assert!(!state.connections.contains_key("conn-fresh"));
        assert!(!state.routes.contains_key("fresh-alias"));
        assert!(state.dirty);
    }

    #[tokio::test]
    async fn prepare_session_and_refresh_errors_are_reported() {
        let host = test_host();
        assert_eq!(
            host.prepare_session(&["missing".into()]).await,
            Err(DISCONNECTED_ERROR)
        );
        let endpoint = dead_endpoint().await;
        let stored = upstream("stored", 1, endpoint, Some("refresh failed"));
        host.inner
            .lock()
            .unwrap()
            .upstreams
            .insert("stored".into(), stored);
        assert_eq!(
            host.prepare_session(&["stored".into()]).await,
            Err("refresh failed")
        );
        assert_eq!(
            host.refresh_key_on_demand("gone").await,
            Err(DISCONNECTED_ERROR)
        );
        let idle = upstream("idle", 2, dead_endpoint().await, None);
        host.inner
            .lock()
            .unwrap()
            .upstreams
            .insert("idle".into(), idle);
        assert_eq!(host.refresh_key_on_demand("idle").await, Ok(()));
        let lost = upstream("lost", 3, dead_endpoint().await, None);
        lost.connection.changed.store(true, Ordering::Release);
        host.inner
            .lock()
            .unwrap()
            .upstreams
            .insert("lost".into(), lost);
        assert!(host.refresh_key_on_demand("lost").await.is_err());
        assert!(!host.has_upstream("lost"));
    }

    #[tokio::test]
    async fn background_refresh_ignores_missing_idle_and_unchanged_upstreams() {
        let host = test_host();
        host.background_refresh("missing").await;
        let idle = upstream("idle", 1, dead_endpoint().await, None);
        host.inner
            .lock()
            .unwrap()
            .upstreams
            .insert("idle".into(), idle);
        host.background_refresh("idle").await;
        host.inner
            .lock()
            .unwrap()
            .upstreams
            .get_mut("idle")
            .unwrap()
            .refresh_requested = true;
        host.background_refresh("idle").await;
    }

    #[tokio::test]
    async fn host_cancel_stop_and_shutdown_abort_pending_calls() {
        let host = test_host();
        let endpoint = dead_endpoint().await;
        let item = upstream("k", 7, endpoint, None);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("k".into(), item);
            let (stop, _drop) = oneshot::channel();
            state.calls.insert(
                "stale".into(),
                PendingCall {
                    stop: Some(stop),
                    upstream_key: "k".into(),
                },
            );
        }
        host.upstream_lost("k", 6).await;
        assert!(host.has_upstream("k"));
        let (stop, receiver) = oneshot::channel();
        host.inner.lock().unwrap().calls.insert(
            "c1".into(),
            PendingCall {
                stop: Some(stop),
                upstream_key: "k".into(),
            },
        );
        host.cancel("c1");
        assert_eq!(receiver.await.unwrap(), CancelReason::Gateway);
        let (stop, receiver) = oneshot::channel();
        host.inner.lock().unwrap().calls.insert(
            "c2".into(),
            PendingCall {
                stop: Some(stop),
                upstream_key: "k".into(),
            },
        );
        host.stop();
        assert_eq!(receiver.await.unwrap(), CancelReason::Gateway);
        {
            let state = host.inner.lock().unwrap();
            assert!(
                state.upstreams.is_empty() && state.calls.is_empty() && state.routes.is_empty()
            );
        }
        let item = upstream("k", 8, dead_endpoint().await, None);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("k".into(), item);
            let (stop, _drop) = oneshot::channel();
            state.calls.insert(
                "shutdown".into(),
                PendingCall {
                    stop: Some(stop),
                    upstream_key: "k".into(),
                },
            );
        }
        let (stop, receiver) = oneshot::channel();
        host.inner.lock().unwrap().calls.insert(
            "c3".into(),
            PendingCall {
                stop: Some(stop),
                upstream_key: "k".into(),
            },
        );
        host.shutdown().await;
        assert_eq!(receiver.await.unwrap(), CancelReason::UpstreamLost);
        assert!(host.inner.lock().unwrap().upstreams.is_empty());
    }

    fn request(call_id: &str, name: &str, arguments: Value) -> WsToolCallRequest {
        WsToolCallRequest {
            frame_type: "tool_call_request".into(),
            call_id: call_id.into(),
            name: name.into(),
            arguments,
        }
    }

    #[tokio::test]
    async fn dispatch_rejects_invalid_duplicate_and_cancels_behind_ack_barrier() {
        let host = test_host();
        let (sender, mut results) = crate::gateway::client::test_request_channel();
        host.dispatch(sender.clone(), request("", "echo", json!({})));
        install_route(&host, "k", 7, "echo", dead_endpoint().await);
        let (stop, _drop) = oneshot::channel();
        host.inner.lock().unwrap().calls.insert(
            "duplicate".into(),
            PendingCall {
                stop: Some(stop),
                upstream_key: "k".into(),
            },
        );
        host.dispatch(sender.clone(), request("duplicate", "echo", json!({})));
        let (barrier_tx, barrier_rx) = watch::channel(false);
        host.register_ack_barrier(barrier_rx);
        host.dispatch(sender.clone(), request("barrier", "echo", json!({})));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        host.upstream_lost("k", 7).await;
        let reply = timeout(std::time::Duration::from_secs(2), results.recv())
            .await
            .expect("result timeout")
            .expect("result channel");
        assert!(
            reply.is_error && reply.result.contains("upstream disconnected"),
            "{reply:?}"
        );
        drop(barrier_tx);
        assert!(!host.inner.lock().unwrap().calls.contains_key("barrier"));
    }

    #[tokio::test]
    async fn dispatch_reports_dirty_sync_failure_and_stale_routes() {
        let host = test_host();
        let (sender, mut results) = crate::gateway::client::test_request_channel();
        install_route(&host, "k", 7, "echo", dead_endpoint().await);
        host.inner.lock().unwrap().dirty = true;
        host.dispatch(sender.clone(), request("dirty", "echo", json!({})));
        let reply = timeout(std::time::Duration::from_secs(2), results.recv())
            .await
            .expect("result timeout")
            .expect("result channel");
        assert!(
            reply.is_error && reply.result.contains("Could not register MCP tools"),
            "{reply:?}"
        );

        let host = test_host();
        let (sender, mut results) = crate::gateway::client::test_request_channel();
        install_route(&host, "k", 8, "echo", dead_endpoint().await);
        let (barrier_tx, barrier_rx) = watch::channel(false);
        host.register_ack_barrier(barrier_rx);
        host.dispatch(sender, request("stale", "echo", json!({})));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        host.inner.lock().unwrap().routes.remove("echo");
        barrier_tx.send(true).unwrap();
        let reply = timeout(std::time::Duration::from_secs(2), results.recv())
            .await
            .expect("result timeout")
            .expect("result channel");
        assert!(
            reply.is_error && reply.result.contains("MCP tool unavailable"),
            "{reply:?}"
        );
        assert!(!host.inner.lock().unwrap().calls.contains_key("stale"));
    }

    #[tokio::test]
    async fn dispatch_reports_send_failure_to_closed_sender() {
        let host = test_host();
        install_route(&host, "k", 9, "echo", dead_endpoint().await);
        host.dispatch(
            crate::gateway::client::closed_request_sender(),
            request("closed", "echo", json!({})),
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while host.inner.lock().unwrap().calls.contains_key("closed") {
            assert!(
                Instant::now() < deadline,
                "closed-reply call did not settle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn js_numbers_recurses_arrays_and_accepts_non_numbers() {
        assert!(!js_numbers(&json!({"nested": [9007199254740993_i64]})));
        assert!(js_numbers(
            &json!({"text": "9007199254740993", "flag": true, "none": null})
        ));
    }
}
