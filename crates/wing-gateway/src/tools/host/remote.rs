use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    config::ConfigSource,
    model::{ToolCall, ToolDefinition},
    tools::{RemoteCall, RemoteResult, RemoteWrite, ToolHostWriter, ToolHosts, ToolOutput},
};

use super::MediaUploadCounts;

pub(crate) const MAX_TOOLS: usize = 128;
const MAX_HOSTS: usize = 128;
const MAX_SCHEMA_BYTES_PER_HOST: usize = 256 * 1024;
const MAX_CALLS: u32 = 256;
const MAX_CALLS_PER_HOST: usize = 32;
const DEFAULT_TIMEOUT: f64 = 1800.0;

/// Stores remote definitions and pending calls. `Tools` can use the same handle for HTTP and WS.
pub struct Host {
    config: Arc<dyn ConfigSource>,
    state: Mutex<State>,
    calls: Arc<Semaphore>,
    tasks: TaskTracker,
    media_uploads: Mutex<MediaUploadCounts>,
}

#[derive(Default)]
struct State {
    closed: bool,
    hosts: HashMap<String, Client>,
}

struct Client {
    generation: Uuid,
    writer: Arc<dyn ToolHostWriter>,
    life: Arc<ConnectionLife>,
    tools: BTreeMap<String, Arc<ToolDefinition>>,
    schema_bytes: usize,
    pending: HashMap<String, Pending>,
}

#[derive(Default)]
struct ConnectionLife {
    stop: CancellationToken,
    reason: OnceLock<String>,
}

struct Pending {
    deadline: Instant,
    cancel: CancellationToken,
    reply: Option<oneshot::Sender<RemoteResult>>,
    _permit: OwnedSemaphorePermit,
}

/// Owned by a WS task. Late completion and cleanup are confined to this connection generation.
pub struct HostConnection {
    host: Arc<Host>,
    client_id: String,
    generation: Uuid,
}

impl HostConnection {
    pub fn complete(&self, result: RemoteResult) -> Result<()> {
        self.host
            .complete_for(&self.client_id, Some(self.generation), result)
    }

    pub fn detach(self, reason: &str) {
        self.host
            .detach_for(&self.client_id, Some(self.generation), reason);
    }
}

impl Drop for HostConnection {
    fn drop(&mut self) {
        self.host
            .detach_for(&self.client_id, Some(self.generation), "connection closed");
    }
}

struct Call<'a> {
    host: &'a Host,
    client_id: &'a str,
    generation: Uuid,
    id: String,
    cancel_write: CancellationToken,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.cancel_write.cancel();
        if let Some(client) = self.host.state().hosts.get_mut(self.client_id)
            && client.generation == self.generation
        {
            client.pending.remove(&self.id);
        }
    }
}

impl Client {
    fn signal_close(&mut self, reason: &str) {
        let _ = self.life.reason.set(reason.to_owned());
        // Publish the reason before waking callers or losing their reply senders.
        self.life.stop.cancel();
        for pending in self.pending.drain().map(|(_, pending)| pending) {
            pending.cancel.cancel();
        }
    }
}

impl Host {
    pub fn new(config: Arc<dyn ConfigSource>) -> Arc<Self> {
        Arc::new(Self {
            config,
            state: Mutex::new(State::default()),
            calls: Arc::new(Semaphore::new(MAX_CALLS as usize)),
            tasks: TaskTracker::new(),
            media_uploads: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("tool host registry poisoned")
    }

    pub fn attach_connection(
        self: &Arc<Self>,
        client_id: &str,
        writer: Arc<dyn ToolHostWriter>,
    ) -> Result<HostConnection> {
        let generation = self.attach_client(client_id, writer)?;
        Ok(HostConnection {
            host: self.clone(),
            client_id: client_id.into(),
            generation,
        })
    }

    fn attach_client(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<Uuid> {
        if client_id.is_empty() || client_id == "default" || client_id.len() > 256 {
            return Err(error(
                ErrorKind::InvalidInput,
                format!("invalid tool host client_id '{client_id}'"),
            ));
        }
        let mut state = self.state();
        if state.closed {
            return Err(error(
                ErrorKind::Unavailable,
                "tool hosts are shutting down",
            ));
        }
        if state.hosts.contains_key(client_id) {
            return Err(error(
                ErrorKind::Conflict,
                format!("client_id '{client_id}' already in use"),
            ));
        }
        if state.hosts.len() >= MAX_HOSTS {
            return Err(error(
                ErrorKind::Overloaded,
                "tool host connection limit reached",
            ));
        }
        let generation = Uuid::new_v4();
        state.hosts.insert(
            client_id.into(),
            Client {
                generation,
                writer,
                life: Arc::new(ConnectionLife::default()),
                tools: BTreeMap::new(),
                schema_bytes: 0,
                pending: HashMap::new(),
            },
        );
        Ok(generation)
    }

    pub(crate) fn registration_generation(&self, client_id: &str) -> Option<Uuid> {
        self.state()
            .hosts
            .get(client_id)
            .map(|client| client.generation)
    }

    pub(crate) fn register(
        &self,
        client_id: &str,
        generation: Uuid,
        definitions: Vec<ToolDefinition>,
        payload_bytes: usize,
    ) -> Result<Vec<String>> {
        let mut state = self.state();
        let client = state
            .hosts
            .get_mut(client_id)
            .filter(|client| client.generation == generation)
            .ok_or_else(|| {
                error(
                    ErrorKind::InvalidInput,
                    format!("client '{client_id}' has no active WebSocket connection"),
                )
            })?;
        let mut names = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for definition in &definitions {
            if !names.insert(&definition.name) {
                duplicates.insert(&definition.name);
            }
        }
        if !duplicates.is_empty() {
            let names: Vec<_> = duplicates
                .into_iter()
                .map(|name| super::routes::quoted(name))
                .collect();
            return Err(error(
                ErrorKind::InvalidInput,
                format!("duplicate tool names in request: [{}]", names.join(", ")),
            ));
        }
        for definition in &definitions {
            let name = &definition.name;
            if client.tools.contains_key(name) {
                return Err(error(
                    ErrorKind::InvalidInput,
                    format!("Tool '{name}' already registered in namespace '{client_id}'"),
                ));
            }
        }
        let schema_bytes = client.schema_bytes
            + if definitions.is_empty() {
                0
            } else {
                payload_bytes
            };
        if client.tools.len() + definitions.len() > MAX_TOOLS
            || schema_bytes > MAX_SCHEMA_BYTES_PER_HOST
        {
            return Err(error(
                ErrorKind::Overloaded,
                "tool host registration limit reached",
            ));
        }
        let mut registered = Vec::with_capacity(definitions.len());
        for definition in definitions {
            registered.push(format!("{client_id}.{}", definition.name));
            client
                .tools
                .insert(definition.name.clone(), Arc::new(definition));
        }
        client.schema_bytes = schema_bytes;
        Ok(registered)
    }

    pub fn media_upload_counts(&self) -> MediaUploadCounts {
        *self.media_uploads.lock().unwrap()
    }

    pub(super) fn record_media_upload(&self, bytes: usize) {
        let mut counts = self.media_uploads.lock().unwrap();
        counts.uploads = counts.uploads.saturating_add(1);
        counts.bytes = counts.bytes.saturating_add(bytes as u64);
    }

    pub fn count(&self) -> usize {
        self.state().hosts.len()
    }

    pub fn remote_definitions(&self) -> Vec<ToolDefinition> {
        self.definition_handles()
            .into_iter()
            .map(|definition| (*definition).clone())
            .collect()
    }

    pub(super) fn definition_handles(&self) -> Vec<Arc<ToolDefinition>> {
        let state = self.state();
        let mut clients: Vec<_> = state.hosts.iter().collect();
        clients.sort_unstable_by_key(|(id, _)| *id);
        clients
            .into_iter()
            .flat_map(|(_, client)| client.tools.values().cloned())
            .collect()
    }

    pub fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        let missing = || {
            error(
                ErrorKind::NotFound,
                format!("cannot resolve tool reference: '{reference}'"),
            )
        };
        let (namespace, name) = reference.rsplit_once('.').ok_or_else(missing)?;
        self.state()
            .hosts
            .get(namespace)
            .and_then(|client| client.tools.get(name))
            .map(|definition| (**definition).clone())
            .ok_or_else(missing)
    }

    fn complete_for(
        &self,
        client_id: &str,
        generation: Option<Uuid>,
        result: RemoteResult,
    ) -> Result<()> {
        let mut state = self.state();
        let missing = || {
            error(
                ErrorKind::NotFound,
                "remote tool call is no longer pending on this connection",
            )
        };
        let client = state
            .hosts
            .get_mut(client_id)
            .filter(|client| generation.is_none_or(|id| client.generation == id))
            .ok_or_else(missing)?;
        let pending = client
            .pending
            .get_mut(&result.call_id)
            .ok_or_else(missing)?;
        if pending.cancel.is_cancelled() || Instant::now() >= pending.deadline {
            return Err(missing());
        }
        pending
            .reply
            .take()
            .ok_or_else(missing)?
            .send(result)
            .map_err(|_| missing())
    }

    fn detach_for(&self, client_id: &str, generation: Option<Uuid>, reason: &str) {
        let client = {
            let mut state = self.state();
            let Some(client) = state.hosts.get_mut(client_id) else {
                return;
            };
            if generation.is_some_and(|id| client.generation != id) {
                return;
            }
            client.signal_close(reason);
            state.hosts.remove(client_id)
        };
        drop(client);
    }

    /// Execute a previously resolved definition. Transport failures are visible as BASE tool errors.
    pub async fn execute(
        &self,
        definition: &ToolDefinition,
        call: ToolCall,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        if let Some(detail) = call.arguments_error {
            return Ok(output(detail, false));
        }
        let config = self.config.snapshot()?;
        let timeout = config
            .effective()
            .get("gateway")
            .and_then(|gateway| gateway.get("remote_tool_timeout"))
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(DEFAULT_TIMEOUT);
        let budget = Duration::try_from_secs_f64(timeout.max(0.0))
            .map_err(|_| error(ErrorKind::Internal, "invalid gateway.remote_tool_timeout"))?;
        match self.dispatch(definition, call, cancel, budget).await {
            Ok(result) if result.is_error && result.result.is_empty() => {
                Ok(output("remote tool error".into(), false))
            }
            Ok(result) => Ok(output(result.result, !result.is_error)),
            Err(err)
                if matches!(
                    err.kind,
                    ErrorKind::Unavailable | ErrorKind::TimedOut | ErrorKind::Overloaded
                ) =>
            {
                Ok(output(err.detail, false))
            }
            Err(err) => Err(err),
        }
    }

    async fn dispatch(
        &self,
        definition: &ToolDefinition,
        call: ToolCall,
        cancel: CancellationToken,
        budget: Duration,
    ) -> Result<RemoteResult> {
        let ToolDefinition {
            name, namespace, ..
        } = definition;
        let timeout = || {
            error(
                ErrorKind::TimedOut,
                format!(
                    "remote tool '{name}' timed out after {:.0}s",
                    budget.as_secs_f64()
                ),
            )
        };
        let dispatch_error = |detail: &str| {
            error(
                ErrorKind::Unavailable,
                format!("remote tool '{name}' failed to dispatch: {detail}"),
            )
        };
        let cancelled = || error(ErrorKind::Cancelled, "remote tool call cancelled");
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if budget.is_zero() {
            return Err(timeout());
        }
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or_else(|| error(ErrorKind::Internal, "invalid remote tool deadline"))?;
        let id = Uuid::new_v4().simple().to_string();
        let cancel_write = cancel.child_token();
        let (reply, mut result) = oneshot::channel();
        let (writer, life, pending, sending) = {
            let mut state = self.state();
            if state.closed {
                return Err(error(
                    ErrorKind::Unavailable,
                    "tool hosts are shutting down",
                ));
            }
            let client = state.hosts.get_mut(namespace).ok_or_else(|| {
                error(
                    ErrorKind::Unavailable,
                    format!(
                        "remote tool '{name}' unavailable: client '{namespace}' is not connected"
                    ),
                )
            })?;
            if !client
                .tools
                .get(name)
                .is_some_and(|current| same_definition(definition, current))
            {
                return Err(error(
                    ErrorKind::Unavailable,
                    format!(
                        "remote tool '{name}' unavailable: definition is no longer registered on '{namespace}'"
                    ),
                ));
            }
            let overloaded = || {
                error(
                    ErrorKind::Overloaded,
                    "remote tool pending call limit reached",
                )
            };
            if client.pending.len() >= MAX_CALLS_PER_HOST {
                return Err(overloaded());
            }
            let permit = self
                .calls
                .clone()
                .try_acquire_owned()
                .map_err(|_| overloaded())?;
            client.pending.insert(
                id.clone(),
                Pending {
                    deadline,
                    cancel: cancel_write.clone(),
                    reply: Some(reply),
                    _permit: permit,
                },
            );
            (
                client.writer.clone(),
                client.life.clone(),
                Call {
                    host: self,
                    client_id: namespace,
                    generation: client.generation,
                    id: id.clone(),
                    cancel_write: cancel_write.clone(),
                },
                self.tasks.token(),
            )
        };
        let disconnected = || {
            error(
                ErrorKind::Unavailable,
                format!(
                    "remote tool call aborted: {}",
                    life.reason
                        .get()
                        .map_or("connection closed", String::as_str)
                ),
            )
        };
        let write = RemoteWrite {
            call: RemoteCall {
                call_id: id,
                name: name.clone(),
                arguments: call.arguments,
            },
            deadline,
            cancel: cancel_write,
        };
        let send_error = |err: GatewayError| {
            if life.stop.is_cancelled() {
                disconnected()
            } else if cancel.is_cancelled() {
                cancelled()
            } else if err.kind == ErrorKind::TimedOut {
                timeout()
            } else {
                dispatch_error(&err.detail)
            }
        };
        write.check_active().map_err(send_error)?;
        let receipt = writer.try_send(write).map_err(send_error)?;
        drop(writer);
        drop(sending);
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled()),
            receipt = receipt => receipt.map_err(|_| {
                if life.stop.is_cancelled() { disconnected() } else { dispatch_error("socket write receipt lost") }
            })?.map_err(send_error)?,
            () = life.stop.cancelled() => return Err(disconnected()),
            () = tokio::time::sleep_until(deadline) => return Err(timeout()),
        }
        // Completion checks the deadline on receipt, independently of this caller’s poll time.
        let settled = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled()),
            result = &mut result => result.map_err(|_| disconnected()),
            () = life.stop.cancelled() => Err(disconnected()),
            () = tokio::time::sleep_until(deadline) => Err(timeout()),
        };
        drop(pending);
        settled
    }
}

impl ToolHosts for Host {
    fn attach(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<()> {
        self.attach_client(client_id, writer).map(|_| ())
    }

    fn complete(&self, client_id: &str, result: RemoteResult) -> Result<()> {
        self.complete_for(client_id, None, result)
    }

    fn detach(&self, client_id: &str, reason: &str) {
        self.detach_for(client_id, None, reason);
    }
}

impl Host {
    pub(in crate::tools) fn admit(&self) -> Result<TaskTrackerToken> {
        let state = self.state();
        if state.closed {
            return Err(error(
                ErrorKind::Unavailable,
                "tool hosts are shutting down",
            ));
        }
        Ok(self.tasks.token())
    }

    pub(super) fn spawn_io<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<JoinHandle<T>> {
        let task = self.admit()?;
        Ok(tokio::task::spawn_blocking(move || {
            let _task = task;
            work()
        }))
    }

    pub(in crate::tools) fn begin_shutdown(&self) {
        let (clients, _closing) = {
            let mut state = self.state();
            if state.closed {
                return;
            }
            state.closed = true;
            for client in state.hosts.values_mut() {
                client.signal_close("gateway shutting down");
            }
            let closing = self.tasks.token();
            self.tasks.close();
            (std::mem::take(&mut state.hosts), closing)
        };
        drop(clients);
    }
}

#[async_trait::async_trait]
impl Shutdown for Host {
    async fn shutdown(&self) -> Result<()> {
        self.begin_shutdown();
        self.tasks.wait().await;
        Ok(())
    }
}

/// BASE permits globally duplicated LLM names, but each agent's selected set must be unambiguous.
pub fn validate_selection(tools: &[ToolDefinition]) -> Result<()> {
    let mut names = HashMap::new();
    for tool in tools {
        let name = tool.effective_llm_name();
        if let Some(previous) = names.insert(name, tool) {
            return Err(error(
                ErrorKind::InvalidInput,
                format!(
                    "LLM name collision: '{name}' is claimed by both {} and {}",
                    reference(previous),
                    reference(tool)
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn reference(tool: &ToolDefinition) -> String {
    if tool.namespace == "default" {
        tool.name.clone()
    } else {
        format!("{}.{}", tool.namespace, tool.name)
    }
}

fn same_definition(left: &ToolDefinition, right: &ToolDefinition) -> bool {
    left.llm_name == right.llm_name
        && left.description == right.description
        && left.params == right.params
        && left.strict_args == right.strict_args
}

fn output(content: String, success: bool) -> ToolOutput {
    ToolOutput {
        content,
        media: Vec::new(),
        success,
    }
}

fn error(kind: ErrorKind, detail: impl Into<String>) -> GatewayError {
    GatewayError::new(kind, detail)
}
