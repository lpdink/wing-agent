use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::{
    RegisterToolsRequest, RemoteToolSpec, WsToolCallRequest, WsToolCallResult,
};

use super::transport::Endpoint;
use super::{DISCONNECT_TIMEOUT, Peer, Result, SETUP_TIMEOUT, Server, result};

const SUPERSEDED: &str = "A newer connection has taken over this MCP host.";
const CATALOG_LIMIT: &str = "Combined MCP catalog exceeds the 16 MiB registration limit.";
const SYNC_ERROR: &str =
    "Could not register MCP tools with Wing. Check the gateway before retrying.";
const DISCONNECTED_ERROR: &str = "MCP connection disconnected.";
const CHANGING_ERROR: &str = "MCP tool list kept changing. Retry when the server has settled.";

const RESTORE_WAIT: Duration = Duration::from_secs(1);
const SETUP_TIMED_OUT: &str = "MCP initialization timed out";
const RETRY_MIN: Duration = Duration::from_millis(250);

fn retryable_setup_error(error: &str) -> bool {
    matches!(
        error,
        SETUP_TIMED_OUT
            | DISCONNECTED_ERROR
            | super::stdio::CLOSED
            | super::stdio::START_FAILED
            | super::stdio::MONITOR_FAILED
            | super::stdio::REQUEST_FAILED
            | super::transport::REQUEST_FAILED
            | super::transport::UNAVAILABLE
            | super::transport::CONNECT_FAILED
    )
}

async fn backoff(delay: &mut Duration) {
    sleep(*delay).await;
    *delay = (*delay * 2).min(Duration::from_secs(15));
}

pub(crate) struct Host {
    inner: Mutex<HostState>,
    sync: tokio::sync::Mutex<()>,
    open: Arc<tokio::sync::Mutex<()>>,
    host_id: String,
    http: GatewayApiClient,
    client_id: String,
    tokens: AtomicU64,
}

struct HostState {
    upstreams: HashMap<String, Upstream>,
    routes: HashMap<String, Route>,
    connections: HashMap<String, watch::Sender<()>>,
    opening: HashMap<u64, Endpoint>,
    sessions: HashMap<String, Vec<String>>,
    calls: HashMap<String, PendingCall>,
    // Host-level barriers: ordinary tool calls carry no session attribution.
    ack_barriers: Vec<watch::Receiver<bool>>,
    // WS calls carry an alias but no schema version, even after removal and rediscovery.
    inputs: HashMap<String, [u8; 32]>,
    tools_budget: usize,
    superseded: bool,
    generation: u64,
    dirty: bool,
}

#[derive(Clone)]
struct Upstream {
    key: String,
    token: u64,
    connection: Result<Connection>,
    tools: Vec<Arc<ListedTool>>,
    server: Arc<Server>,
}

struct ListedTool {
    spec: RemoteToolSpec,
    original: String,
    input: [u8; 32],
    bytes: usize,
}

impl ListedTool {
    fn new(spec: RemoteToolSpec, original: &str) -> Result<Arc<Self>> {
        let bytes = 1 + serde_json::to_vec(&spec)
            .map_err(|_| "Cannot encode MCP declaration")?
            .len();
        // Canonicalize only the comparison copy. Registration preserves the server's order.
        let mut schema = spec.input_schema.clone();
        if let Some(value) = &mut schema {
            value.sort_all_objects();
        }
        let input =
            Sha256::digest(serde_json::to_vec(&schema).map_err(|_| "Cannot encode MCP input")?)
                .into();
        Ok(Arc::new(Self {
            spec,
            original: original.to_owned(),
            input,
            bytes,
        }))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    Installed,
    Oversized,
    Stopped,
}

#[derive(Clone)]
struct Route {
    endpoint: Endpoint,
    name: String,
    upstream_key: String,
    token: u64,
}

#[derive(Clone)]
struct Connection {
    name: String,
    endpoint: Endpoint,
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

// An attach may be cancelled after connect, including while another server is still opening.
struct Opening {
    host: Arc<Host>,
    token: u64,
}

impl Opening {
    fn take(&self) -> Option<Endpoint> {
        self.host.inner.lock().unwrap().opening.remove(&self.token)
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(endpoint) = self.take() {
            tokio::spawn(close_endpoints(vec![endpoint]));
        }
    }
}

struct Prepared {
    opening: Option<Opening>,
    upstream: Upstream,
    changes: watch::Receiver<()>,
}

impl Upstream {
    fn endpoint(&self) -> Option<&Endpoint> {
        self.connection.as_ref().ok().map(|c| &c.endpoint)
    }
}

impl HostState {
    fn current(&self, key: &str, token: u64) -> bool {
        !self.superseded && self.upstreams.get(key).is_some_and(|u| u.token == token)
    }

    fn filter_inputs(&self, upstream: &mut Upstream) {
        upstream.tools.retain(|tool| {
            if self.inputs.get(&tool.spec.name).is_some_and(|input| *input != tool.input) {
                tracing::warn!(alias = %tool.spec.name, "acp: MCP input schema changed, withholding tool until restored or renamed");
                return false;
            }
            true
        });
    }

    fn fits<'a>(&self, candidates: impl Iterator<Item = &'a Upstream>) -> bool {
        candidates
            .flat_map(|u| &u.tools)
            .map(|tool| tool.bytes)
            .sum::<usize>()
            <= self.tools_budget
    }

    fn install(&mut self, upstream: &Upstream) {
        self.opening.remove(&upstream.token);
        self.upstreams
            .insert(upstream.key.clone(), upstream.clone());
        let Some(endpoint) = upstream.endpoint() else {
            return;
        };
        for tool in &upstream.tools {
            let alias = &tool.spec.name;
            self.inputs.entry(alias.clone()).or_insert(tool.input);
            self.routes.insert(
                alias.clone(),
                Route {
                    endpoint: endpoint.clone(),
                    name: tool.original.clone(),
                    upstream_key: upstream.key.clone(),
                    token: upstream.token,
                },
            );
        }
        self.generation += 1;
        self.dirty = true;
    }
}

impl Host {
    pub fn new(http: GatewayApiClient, client_id: String, host_id: String) -> Arc<Self> {
        // Each cached tool size includes a comma. The first entry needs no separator.
        let envelope = RegisterToolsRequest {
            host_id: Some(host_id.clone()),
            tools: Vec::new(),
        };
        let overhead = serde_json::to_vec(&envelope)
            .expect("registration envelope")
            .len();
        Arc::new(Self {
            inner: Mutex::new(HostState {
                upstreams: HashMap::new(),
                routes: HashMap::new(),
                connections: HashMap::new(),
                opening: HashMap::new(),
                sessions: HashMap::new(),
                calls: HashMap::new(),
                ack_barriers: Vec::new(),
                inputs: HashMap::new(),
                tools_budget: (super::FRAME_LIMIT + 1).saturating_sub(overhead),
                superseded: false,
                generation: 0,
                dirty: false,
            }),
            sync: tokio::sync::Mutex::new(()),
            open: Arc::default(),
            host_id,
            http,
            client_id,
            tokens: AtomicU64::new(1),
        })
    }

    pub fn notify(&self, params: &Value) {
        if params["method"] == "notifications/tools/list_changed"
            && let Some(id) = params["connectionId"].as_str()
            && let Some(changes) = self.inner.lock().unwrap().connections.get(id)
        {
            let _ = changes.send(());
        }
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

    pub async fn attach_servers(
        self: &Arc<Self>,
        peer: &Peer,
        session_id: &str,
        servers: Vec<Server>,
        restoring: bool,
    ) -> Result<AttachOutcome> {
        let open = self.open.clone().lock_owned().await;
        let keys = servers.iter().map(Server::identity_key).collect::<Vec<_>>();
        let mut missing = Vec::new();
        let previous_keys = {
            let state = self.inner.lock().unwrap();
            if !servers.is_empty() && state.superseded {
                return Err(SUPERSEDED);
            }
            for (key, server) in keys.iter().zip(servers) {
                match state.upstreams.get(key) {
                    Some(active) if *active.server != server => {
                        return Err(
                            "MCP server name already in use with a different launch configuration",
                        );
                    }
                    Some(_) => (),
                    None => missing.push(Arc::new(server)),
                }
            }
            state.sessions.get(session_id).cloned().unwrap_or_default()
        };
        let mut prepared = self.prepare_missing(peer, missing, restoring).await?;
        let created_keys = prepared
            .iter()
            .map(|item| item.upstream.key.clone())
            .collect::<Vec<_>>();
        let outcome = AttachOutcome {
            keys,
            previous_keys,
            created_keys,
        };
        let rejected = {
            let mut state = self.inner.lock().unwrap();
            for item in &mut prepared {
                state.filter_inputs(&mut item.upstream);
            }
            let mut aliases = HashSet::new();
            if state.superseded && !outcome.keys.is_empty() {
                Some(SUPERSEDED)
            } else if prepared
                .iter()
                .flat_map(|item| &item.upstream.tools)
                .any(|tool| {
                    state.routes.contains_key(&tool.spec.name) || !aliases.insert(&tool.spec.name)
                })
            {
                Some("MCP tool name conflict")
            } else if !state.fits(
                state
                    .upstreams
                    .values()
                    .chain(prepared.iter().map(|item| &item.upstream)),
            ) {
                Some(CATALOG_LIMIT)
            } else {
                for item in &prepared {
                    state.install(&item.upstream);
                }
                state
                    .sessions
                    .insert(session_id.to_owned(), outcome.keys.clone());
                None
            }
        };
        if let Some(error) = rejected {
            return Err(close_prepared(&prepared, None).await.unwrap_or(error));
        }
        if prepared.is_empty() {
            return Ok(outcome);
        }
        // Closing the session can drop the waiter. The host owns registration and cleanup from here.
        let host = Arc::clone(self);
        let session_id = session_id.to_owned();
        let peer = peer.clone();
        tokio::spawn(async move {
            let _open = open;
            if let Err(error) = timeout(SETUP_TIMEOUT, host.sync())
                .await
                .unwrap_or(Err(SYNC_ERROR))
            {
                let close_error = host.rollback(&session_id, &outcome, false).await;
                return Err(close_error.unwrap_or(error));
            }
            for item in prepared {
                let host = Arc::clone(&host);
                let peer = peer.clone();
                tokio::spawn(async move { host.monitor(item, &peer).await });
            }
            Ok(outcome)
        })
        .await
        .map_err(|_| SYNC_ERROR)?
    }

    async fn prepare_missing(
        self: &Arc<Self>,
        peer: &Peer,
        missing: Vec<Arc<Server>>,
        restoring: bool,
    ) -> Result<Vec<Prepared>> {
        let deadline = Instant::now()
            + if restoring {
                RESTORE_WAIT
            } else {
                SETUP_TIMEOUT
            };
        let concurrency = if restoring { missing.len().max(1) } else { 1 };
        let mut attempts = futures_util::stream::iter(missing)
            .map(|server| async move {
                let result = self.prepare_upstream(peer, server.clone(), deadline).await;
                (server, result)
            })
            .buffered(concurrency);
        let mut prepared = Vec::new();
        while let Some((server, attempt)) = attempts.next().await {
            match attempt {
                Ok(item) => prepared.push(item),
                Err((error, partial)) if restoring && retryable_setup_error(error) => {
                    // A closed change stream takes the ordinary restart path after partial cleanup.
                    let (tx, changes) = watch::channel(());
                    if let Some(endpoint) = partial {
                        tokio::spawn(async move {
                            close_endpoints(vec![*endpoint]).await;
                            drop(tx);
                        });
                    }
                    prepared.push(Prepared {
                        opening: None,
                        upstream: Upstream {
                            key: server.identity_key(),
                            token: self.tokens.fetch_add(1, Ordering::Relaxed),
                            connection: Err(error),
                            tools: Vec::new(),
                            server,
                        },
                        changes,
                    });
                }
                Err((error, partial)) => {
                    drop(attempts);
                    return Err(close_prepared(&prepared, partial).await.unwrap_or(error));
                }
            }
        }
        Ok(prepared)
    }

    async fn prepare_upstream(
        self: &Arc<Self>,
        peer: &Peer,
        server: Arc<Server>,
        deadline: Instant,
    ) -> std::result::Result<Prepared, (&'static str, Option<Box<Endpoint>>)> {
        let (tx, mut changes) = watch::channel(());
        let endpoint = match server.as_ref() {
            Server::Stdio(spec) => {
                Endpoint::Stdio(super::stdio::Process::spawn(spec, tx).map_err(|e| (e, None))?)
            }
            Server::Acp { server_id, .. } => {
                let endpoint = timeout_at(deadline, Endpoint::connect(peer, server_id))
                    .await
                    .unwrap_or(Err(SETUP_TIMED_OUT))
                    .map_err(|e| (e, None))?;
                if let Endpoint::Acp { id, .. } = &endpoint {
                    let mut state = self.inner.lock().unwrap();
                    state.connections.retain(|_, tx| !tx.is_closed());
                    if state.connections.contains_key(id) {
                        return Err(("Duplicate MCP connection ID", None));
                    }
                    state.connections.insert(id.clone(), tx);
                }
                endpoint
            }
        };
        let token = self.tokens.fetch_add(1, Ordering::Relaxed);
        self.inner
            .lock()
            .unwrap()
            .opening
            .insert(token, endpoint.clone());
        let opening = Opening {
            host: self.clone(),
            token,
        };
        let key = server.identity_key();
        let connection = Connection {
            name: server.name().to_owned(),
            endpoint,
        };
        let tools = timeout_at(deadline, async {
            connection.initialize().await?;
            connection.list(&self.host_id, &key, &mut changes).await
        })
        .await
        .unwrap_or(Err(SETUP_TIMED_OUT))
        .map_err(|error| (error, opening.take().map(Box::new)))?;
        Ok(Prepared {
            opening: Some(opening),
            upstream: Upstream {
                key,
                token,
                connection: Ok(connection),
                tools,
                server,
            },
            changes,
        })
    }

    pub async fn rollback_session_attach(
        &self,
        session_id: &str,
        outcome: &AttachOutcome,
    ) -> Option<&'static str> {
        self.rollback(session_id, outcome, true).await
    }

    async fn rollback(
        &self,
        session_id: &str,
        outcome: &AttachOutcome,
        published: bool,
    ) -> Option<&'static str> {
        let mut endpoints = Vec::new();
        let mut removed = false;
        {
            let mut state = self.inner.lock().unwrap();
            if outcome.previous_keys.is_empty() || !state.sessions.contains_key(session_id) {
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
                    if let Some(Endpoint::Acp { id, .. }) = upstream.endpoint() {
                        state.connections.remove(id);
                    }
                    state.routes.retain(|_, route| route.upstream_key != *key);
                    endpoints.extend(upstream.endpoint().cloned());
                    removed = true;
                }
            }
            if removed {
                state.generation += 1;
                state.dirty = published || !state.upstreams.is_empty();
            }
        }
        let timeout_error = close_endpoints(endpoints).await;
        if removed && published {
            let _ = self.sync().await;
        }
        timeout_error
    }

    pub fn release_session(&self, session_id: &str) {
        self.inner.lock().unwrap().sessions.remove(session_id);
    }

    pub fn restore_failures(&self, keys: &[String]) -> Vec<(usize, &'static str)> {
        let state = self.inner.lock().unwrap();
        keys.iter()
            .enumerate()
            .filter_map(|(i, key)| {
                let reason = state.upstreams.get(key)?.connection.as_ref().err()?;
                Some((i + 1, *reason))
            })
            .collect()
    }

    pub fn initial_tool_refs(&self, keys: &[String]) -> Result<Vec<String>> {
        let state = self.inner.lock().unwrap();
        let mut refs = std::collections::BTreeSet::new();
        for key in keys {
            let upstream = state.upstreams.get(key).ok_or(DISCONNECTED_ERROR)?;
            let Some(endpoint) = upstream.endpoint() else {
                return Err(
                    "MCP server is reconnecting. Check the server and retry session/new when it is available.",
                );
            };
            if matches!(endpoint, Endpoint::Stdio(p) if p.is_closed()) {
                return Err(
                    "MCP stdio server is restarting. Check the server and retry session/new when its tools appear in wing tools.",
                );
            }
            for tool in &upstream.tools {
                refs.insert(format!("{}.{}", self.host_id, tool.spec.name));
            }
        }
        Ok(refs.into_iter().collect())
    }

    async fn sync(&self) -> Result<()> {
        let _guard = self.sync.lock().await;
        loop {
            let (generation, tools) = {
                let state = self.inner.lock().unwrap();
                if state.superseded {
                    return Err(SUPERSEDED);
                }
                if !state.dirty {
                    return Ok(());
                }
                let tools = state
                    .upstreams
                    .values()
                    .flat_map(|u| u.tools.iter().cloned())
                    .collect::<Vec<_>>();
                (state.generation, tools)
            };
            let mut specs = tools
                .iter()
                .map(|tool| tool.spec.clone())
                .collect::<Vec<_>>();
            specs.sort_by(|left, right| left.name.cmp(&right.name));
            if let Err(error) = self
                .http
                .register_tools(&self.client_id, Some(&self.host_id), specs)
                .await
            {
                if error.is_tool_host_superseded() {
                    self.inner.lock().unwrap().superseded = true;
                    tracing::info!(client_id = %self.client_id, "acp: MCP host superseded, stopping registration");
                    return Err(SUPERSEDED);
                }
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

    // Each upstream has a single reader for changes, including during initial pagination.
    async fn monitor(self: &Arc<Self>, mut item: Prepared, peer: &Peer) {
        let mut delay = RETRY_MIN;
        loop {
            let disconnected = item.changes.changed().await.is_err();
            let current = &item.upstream;
            let token = current.token;
            if !self.inner.lock().unwrap().current(&current.key, token) {
                return;
            }
            if let (false, Ok(connection)) = (disconnected, &current.connection) {
                let listed = timeout(
                    SETUP_TIMEOUT,
                    connection.list(&self.host_id, &current.key, &mut item.changes),
                )
                .await
                .unwrap_or(Err("MCP refresh timed out"));
                match listed {
                    Ok(tools) => item.upstream.tools = tools,
                    Err(error) => {
                        tracing::warn!(error, "acp: MCP catalog refresh failed");
                        if item.changes.has_changed().is_ok() {
                            backoff(&mut delay).await;
                            item.changes.mark_changed();
                        }
                        continue;
                    }
                }
            } else {
                let Some(restarted) = self.restart(current, peer).await else {
                    return;
                };
                item = restarted;
            }
            let refresh = self.replace(&mut item.upstream, token);
            if refresh == Refresh::Stopped {
                return;
            }
            while let Err(error) = self.sync().await {
                if error == SUPERSEDED {
                    return;
                }
                backoff(&mut delay).await;
                if !matches!(item.changes.has_changed(), Ok(false)) {
                    break;
                }
            }
            if refresh == Refresh::Oversized {
                backoff(&mut delay).await;
                item.changes.mark_changed();
            } else {
                delay = RETRY_MIN;
            }
        }
    }

    async fn restart(self: &Arc<Self>, current: &Upstream, peer: &Peer) -> Option<Prepared> {
        if let Some(endpoint) = current.endpoint() {
            let Endpoint::Stdio(process) = endpoint else {
                return None;
            };
            self.upstream_lost(&current.key, current.token).await;
            process.closed().await;
        }
        let mut delay = RETRY_MIN;
        loop {
            backoff(&mut delay).await;
            if !self
                .inner
                .lock()
                .unwrap()
                .current(&current.key, current.token)
            {
                return None;
            }
            match self
                .prepare_upstream(peer, current.server.clone(), Instant::now() + SETUP_TIMEOUT)
                .await
            {
                Ok(next) => return Some(next),
                Err((error, partial)) => {
                    tracing::warn!(error, "acp: MCP restart failed");
                    if let Some(endpoint) = partial {
                        close_endpoints(vec![*endpoint]).await;
                    }
                }
            }
        }
    }

    fn replace(&self, next: &mut Upstream, token: u64) -> Refresh {
        let mut state = self.inner.lock().unwrap();
        if !state.current(&next.key, token) {
            return Refresh::Stopped;
        }
        state.filter_inputs(next);
        if next.tools.iter().any(|tool| {
            state
                .routes
                .get(&tool.spec.name)
                .is_some_and(|route| route.upstream_key != next.key)
        }) {
            tracing::warn!("acp: MCP tool name conflict");
            return Refresh::Stopped;
        }
        let others = state.upstreams.values().filter(|u| u.key != next.key);
        let oversized = !state.fits(others.chain(std::iter::once(&*next)));
        if oversized {
            tracing::warn!("{CATALOG_LIMIT} Keeping only unchanged MCP tools from this upstream.");
            // Never keep an old route whose input changed, even on a rejected refresh.
            let aliases: HashSet<_> = next.tools.iter().map(|t| &t.spec.name).collect();
            let previous = &state.upstreams[&next.key];
            next.tools = previous
                .tools
                .iter()
                .filter(|tool| aliases.contains(&tool.spec.name))
                .cloned()
                .collect();
            if next.tools.len() == previous.tools.len() && next.token == token {
                return Refresh::Oversized;
            }
        }
        state
            .routes
            .retain(|_, route| route.upstream_key != next.key);
        state.install(next);
        if oversized {
            Refresh::Oversized
        } else {
            Refresh::Installed
        }
    }

    async fn upstream_lost(&self, key: &str, token: u64) {
        {
            let mut state = self.inner.lock().unwrap();
            if !state.current(key, token) {
                return;
            }
            let upstream = state.upstreams.get_mut(key).unwrap();
            upstream.tools.clear();
            state.routes.retain(|_, route| route.upstream_key != key);
            for call in state
                .calls
                .values_mut()
                .filter(|call| call.upstream_key == key)
            {
                if let Some(stop) = call.stop.take() {
                    let _ = stop.send(CancelReason::UpstreamLost);
                }
            }
            state.generation += 1;
            state.dirty = true;
        }
        let _ = self.sync().await;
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
        for endpoint in state
            .upstreams
            .values()
            .filter_map(Upstream::endpoint)
            .chain(state.opening.values())
        {
            if let Endpoint::Stdio(process) = endpoint {
                process.stop();
            }
        }
        state.opening.clear();
        state.upstreams.clear();
        state.routes.clear();
        state.connections.clear();
        state.sessions.clear();
        state.ack_barriers.clear();
        state.dirty = false;
    }

    pub async fn shutdown(&self) {
        let (upstreams, opening, calls) = {
            let mut state = self.inner.lock().unwrap();
            let upstreams = std::mem::take(&mut state.upstreams);
            let calls = std::mem::take(&mut state.calls);
            state.routes.clear();
            state.connections.clear();
            state.sessions.clear();
            state.ack_barriers.clear();
            state.dirty = false;
            (upstreams, std::mem::take(&mut state.opening), calls)
        };
        for (_, mut call) in calls {
            if let Some(stop) = call.stop.take() {
                let _ = stop.send(CancelReason::UpstreamLost);
            }
        }
        let endpoints = upstreams
            .into_values()
            .filter_map(|upstream| upstream.connection.ok().map(|c| c.endpoint))
            .chain(opening.into_values())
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
                let message = if state.superseded {
                    SUPERSEDED
                } else if state.dirty {
                    "MCP tool unavailable. Catalog registration is pending."
                } else {
                    "MCP tool unavailable."
                };
                let reply = WsToolCallResult::error(&call.call_id, message.to_owned());
                tokio::spawn(async move {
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
                    .request_guarded("tools/call", params, || {
                        let state = host.inner.lock().unwrap();
                        let live = state.routes.get(&call.name).is_some_and(|current| {
                            current.upstream_key == route.upstream_key
                                && current.token == route.token
                        });
                        live.then_some(state).ok_or("MCP tool unavailable.")
                    })
                    .await
                    .and_then(|value| result(&id, value))
            };
            let execute = std::pin::pin!(execute);
            let outcome = tokio::select! {
                biased;
                reason = &mut cancelled => match cancelled_reply(reason) {
                    Some(message) => Err(message),
                    None => {
                        host.inner.lock().unwrap().calls.remove(&id);
                        return;
                    }
                },
                reply = execute => reply,
            };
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

async fn close_prepared(
    items: &[Prepared],
    partial: Option<Box<Endpoint>>,
) -> Option<&'static str> {
    let endpoints = items
        .iter()
        .filter_map(|item| item.opening.as_ref()?.take())
        .chain(partial.map(|p| *p))
        .collect();
    close_endpoints(endpoints).await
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

    async fn list(
        &self,
        host: &str,
        identity: &str,
        changes: &mut watch::Receiver<()>,
    ) -> Result<Vec<Arc<ListedTool>>> {
        for _ in 0..3 {
            changes.borrow_and_update();
            let page = self.pages(host, identity).await;
            if !changes.has_changed().map_err(|_| DISCONNECTED_ERROR)? {
                return page;
            }
        }
        Err(CHANGING_ERROR)
    }

    async fn pages(&self, host: &str, identity: &str) -> Result<Vec<Arc<ListedTool>>> {
        let mut cursors = HashSet::new();
        let mut params = json!({});
        let mut tools = Vec::new();
        let mut aliases = HashSet::new();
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
                let name = alias(host, identity, &self.name, original);
                if !aliases.insert(name.clone()) {
                    return Err("Duplicate MCP tool name");
                }
                let spec = RemoteToolSpec {
                    name,
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                    llm_name: None,
                    params: Vec::new(),
                    input_schema: Some(item["inputSchema"].clone()),
                };
                let tool = ListedTool::new(spec, original)?;
                bytes += tool.bytes;
                if bytes > super::FRAME_LIMIT {
                    return Err(super::TOO_LARGE);
                }
                tools.push(tool);
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(tools),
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

fn alias(host: &str, identity: &str, server: &str, name: &str) -> String {
    let hash = Sha256::digest(format!("{host}\0{identity}\0{name}"));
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
            "unit-client".into(),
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
        let (notify, _) = watch::channel(());
        let process =
            Process::spawn(&stdio_spec("/bin/true", &[]), notify).expect("spawn /bin/true");
        process.closed().await;
        Endpoint::Stdio(process)
    }

    fn upstream(key: &str, token: u64, endpoint: Endpoint) -> Upstream {
        Upstream {
            key: key.into(),
            token,
            connection: Ok(Connection {
                name: "peer".into(),
                endpoint,
            }),
            tools: Vec::new(),
            server: Arc::new(Server::Stdio(stdio_spec("/bin/true", &[]))),
        }
    }

    fn install_route(host: &Host, key: &str, token: u64, alias: &str, endpoint: Endpoint) {
        let item = upstream(key, token, endpoint.clone());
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
    async fn notifications_only_reach_their_own_connection() {
        let host = test_host();
        let (tx, rx) = watch::channel(());
        host.inner
            .lock()
            .unwrap()
            .connections
            .insert("active".into(), tx);
        host.notify(&json!({"method":"other", "connectionId":"active"}));
        host.notify(
            &json!({"method":"notifications/tools/list_changed", "connectionId":"missing"}),
        );
        assert!(!rx.has_changed().unwrap());
        host.notify(&json!({"method":"notifications/tools/list_changed", "connectionId":"active"}));
        assert!(rx.has_changed().unwrap());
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
        let shared = upstream("shared", 1, endpoint);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("shared".into(), shared);
            let endpoint = state.upstreams["shared"].endpoint().unwrap().clone();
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
        assert!(host.inner.lock().unwrap().current("shared", 1));
        let endpoint = dead_endpoint().await;
        let fresh = upstream("fresh", 2, endpoint);
        {
            let mut state = host.inner.lock().unwrap();
            state.upstreams.insert("fresh".into(), fresh);
            let endpoint = state.upstreams["fresh"].endpoint().unwrap().clone();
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
        assert!(!state.routes.contains_key("fresh-alias"));
        assert!(state.dirty);
    }

    #[tokio::test]
    async fn host_cancel_stop_and_shutdown_abort_pending_calls() {
        let host = test_host();
        let endpoint = dead_endpoint().await;
        let item = upstream("k", 7, endpoint);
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
        assert!(host.inner.lock().unwrap().current("k", 7));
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
        let item = upstream("k", 8, dead_endpoint().await);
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

    fn tool(name: &str, input: u8) -> Arc<ListedTool> {
        ListedTool::new(
            RemoteToolSpec {
                name: name.to_owned(),
                description: String::new(),
                llm_name: None,
                params: vec![],
                input_schema: Some(json!({"type":"object","const":input})),
            },
            name,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn catalog_budget_matches_the_full_encoded_registration() {
        let host = test_host();
        let mut first = upstream("one", 1, dead_endpoint().await);
        first.tools = vec![tool("first", 1)];
        let mut second = upstream("two", 2, dead_endpoint().await);
        second.tools = vec![tool("second", 2)];
        let mut request = RegisterToolsRequest {
            host_id: Some(host.host_id.clone()),
            tools: vec![first.tools[0].spec.clone(), second.tools[0].spec.clone()],
        };
        let state = host.inner.lock().unwrap();
        let used = serde_json::to_vec(&request).unwrap().len();
        let remaining = super::super::FRAME_LIMIT - used;
        assert_eq!(
            remaining,
            state.tools_budget - first.tools[0].bytes - second.tools[0].bytes
        );
        request.tools[1].description = "x".into();
        let padding = super::super::FRAME_LIMIT - serde_json::to_vec(&request).unwrap().len();
        request.tools[1].description.push_str(&"x".repeat(padding));
        for (suffix, fits) in [("", true), ("x", false)] {
            let spec = &mut request.tools[1];
            spec.description.push_str(suffix);
            second.tools[0] = ListedTool::new(spec.clone(), "second").unwrap();
            assert_eq!(state.fits([&first, &second].into_iter()), fits);
        }
    }

    #[tokio::test]
    async fn input_drift_withdraws_only_affected_alias_even_behind_ack() {
        let host = test_host();
        let (sender, mut results) = crate::gateway::client::test_request_channel();
        let (tx, _rx) = watch::channel(());
        let script = r#"count=0
            while IFS= read -r line; do
                id=${line#*'"id":"'}; id=${id%%\"*}; count=$((count+1))
                printf '{"jsonrpc":"2.0","id":"%s","result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$count"
            done"#;
        let process = Process::spawn(&stdio_spec("/bin/sh", &["-c", script]), tx).unwrap();
        let mut source = upstream("k", 8, Endpoint::Stdio(process));
        source.tools = vec![tool("echo", 1), tool("other", 1)];
        host.inner.lock().unwrap().install(&source);
        let (ack, barrier) = watch::channel(false);
        host.register_ack_barrier(barrier);
        host.dispatch(sender.clone(), request("waiting", "echo", json!({})));
        source.tools[0] = tool("echo", 2);
        assert_eq!(host.replace(&mut source, 8), Refresh::Installed);
        assert_eq!(
            host.initial_tool_refs(&["k".into()]).unwrap(),
            ["unit-host.other"]
        );
        ack.send(true).unwrap();
        let receive =
            async |results: &mut tokio::sync::mpsc::UnboundedReceiver<WsToolCallResult>| {
                timeout(Duration::from_secs(2), results.recv())
                    .await
                    .unwrap()
                    .unwrap()
            };
        let failed = receive(&mut results).await;
        assert_eq!(failed.call_id, "waiting");
        assert!(failed.is_error && failed.result.contains("unavailable"));
        host.dispatch(sender.clone(), request("late-frame", "echo", json!({})));
        let late = receive(&mut results).await;
        assert_eq!(late.call_id, "late-frame");
        assert!(late.is_error);
        host.dispatch(sender.clone(), request("healthy", "other", json!({})));
        let healthy = receive(&mut results).await;
        assert_eq!(healthy.call_id, "healthy");
        assert_eq!(healthy.result, "1");
        source.tools.push(tool("echo", 1));
        assert_eq!(host.replace(&mut source, 8), Refresh::Installed);
        host.dispatch(sender, request("restored", "echo", json!({})));
        let restored = receive(&mut results).await;
        assert_eq!(restored.call_id, "restored");
        assert_eq!(restored.result, "2");
        assert!(results.try_recv().is_err());
        host.shutdown().await;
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
