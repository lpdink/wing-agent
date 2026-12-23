//! Shared registration, execution, and HTTP routes for gateway tools.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    config::ConfigSource,
    model::ToolDefinition,
    session::SessionAccess,
    storage::SpillStore,
    tools::{RemoteResult, ToolExecutor, ToolHostWriter, ToolHosts, ToolOutput, ToolRequest},
};

pub mod builtin;
pub mod host;
pub mod terminal;

pub use builtin::SessionYolo;
pub use host::{HostConnection, MediaUploadCounts, validate_selection};

#[cfg(test)]
mod tests;

pub struct Tools {
    builtins: builtin::Builtins,
    builtin_definitions: Arc<[ToolDefinition]>,
    host: Arc<host::Host>,
    terminals: Arc<terminal::Terminals>,
    config: Arc<dyn ConfigSource>,
    closed: AtomicBool,
}

pub fn new(config: Arc<dyn ConfigSource>, spills: Arc<dyn SpillStore>) -> Result<Arc<Tools>> {
    let builtins = builtin::Builtins::new(config.clone(), spills);
    Ok(assemble(config, builtins))
}

/// Install when the agent forwards `tool_execution_timing` from `ToolEvents`
/// and delegates Bash timing to the process owner.
pub fn new_with_bash_timing(
    config: Arc<dyn ConfigSource>,
    spills: Arc<dyn SpillStore>,
) -> Result<Arc<Tools>> {
    let builtins = builtin::Builtins::new_with_bash_timing(config.clone(), spills);
    Ok(assemble(config, builtins))
}

fn assemble(config: Arc<dyn ConfigSource>, builtins: builtin::Builtins) -> Arc<Tools> {
    let builtin_definitions = builtins.definitions().cloned().collect();
    Arc::new(Tools {
        builtins,
        builtin_definitions,
        host: host::Host::new(config.clone()),
        terminals: terminal::Terminals::new(),
        config,
        closed: AtomicBool::new(false),
    })
}

/// Mount under the gateway's authentication, setup-mode and connection-role middleware.
pub fn routes(tools: Arc<Tools>, sessions: Arc<dyn SessionAccess>) -> Router {
    host::routes(
        tools.host.clone(),
        tools.builtin_definitions.clone(),
        sessions.clone(),
        tools.config.clone(),
    )
    .merge(terminal::http_routes(tools.terminals.clone(), sessions))
    .layer(middleware::from_fn_with_state(tools, admit_http))
}

/// Mount under S0 with its real WS policy and per-request `terminal::UpgradeOwner` capability.
pub fn terminal_websocket(
    tools: Arc<Tools>,
    authorize: crate::platform::ws::HandshakeAuth,
) -> Router {
    terminal::ws_routes(tools.terminals.clone(), authorize)
}

async fn admit_http(State(tools): State<Arc<Tools>>, request: Request, next: Next) -> Response {
    match tools.check_open() {
        Ok(()) => next.run(request).await,
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "service_unavailable", "detail": error.detail})),
        )
            .into_response(),
    }
}

impl Tools {
    pub fn terminals(&self) -> Arc<terminal::Terminals> {
        self.terminals.clone()
    }

    pub fn remote_tool_host_count(&self) -> usize {
        self.host.count()
    }

    pub fn media_upload_counts(&self) -> MediaUploadCounts {
        self.host.media_upload_counts()
    }

    /// The WS connection owner retains this lease for generation-bound completion and cleanup.
    pub fn attach_connection(
        &self,
        client_id: &str,
        writer: Arc<dyn ToolHostWriter>,
    ) -> Result<HostConnection> {
        self.check_open()?;
        self.host.attach_connection(client_id, writer)
    }

    /// Passes a session owner's permission grant through the same selection checks as `execute`.
    pub async fn execute_with_session_yolo(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
        session: Arc<dyn SessionYolo>,
    ) -> Result<ToolOutput> {
        self.execute_selected(request, cancel, Some(session)).await
    }

    async fn execute_selected(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
        session: Option<Arc<dyn SessionYolo>>,
    ) -> Result<ToolOutput> {
        if cancel.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "tool invocation cancelled",
            ));
        }
        self.check_open()?;
        let call = &request.call;
        if let Some(detail) = &call.arguments_error {
            return Ok(failed(format!(
                "Error: tool call '{}' was NOT executed — the arguments you generated are invalid.\n{detail}\nPlease re-issue the tool call with corrected arguments.",
                call.name,
            )));
        }
        let definition = &request.definition;
        if call.name != definition.effective_llm_name()
            || definition.name.is_empty()
            || definition.name.contains('.')
            || definition.namespace.is_empty()
        {
            return Ok(unknown_tool(&call.name));
        }
        if definition.namespace != "default" {
            return self.host.execute(definition, request.call, cancel).await;
        }
        if !self.builtin_definitions.iter().any(|canonical| {
            canonical.name == definition.name
                && canonical.llm_name == definition.llm_name
                && canonical.description == definition.description
                && canonical.params == definition.params
                && canonical.strict_args == definition.strict_args
        }) {
            return Ok(unknown_tool(&call.name));
        }
        match session {
            Some(session) => {
                self.builtins
                    .execute_with_session_yolo(request, cancel, session)
                    .await
            }
            None => self.builtins.execute(request, cancel).await,
        }
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "tools are shutting down",
            ));
        }
        Ok(())
    }
}

fn failed(content: String) -> ToolOutput {
    ToolOutput {
        content,
        media: Vec::new(),
        success: false,
    }
}

fn unknown_tool(name: &str) -> ToolOutput {
    failed(format!(
        "Error: unknown tool: {name}, or you don't have permission to use it."
    ))
}

#[async_trait]
impl ToolExecutor for Tools {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        match reference.rsplit_once('.') {
            Some((namespace, _)) if namespace != "default" => self.host.resolve(reference),
            _ => self.builtins.resolve(reference),
        }
    }

    async fn execute(&self, request: ToolRequest, cancel: CancellationToken) -> Result<ToolOutput> {
        self.execute_selected(request, cancel, None).await
    }
}

impl ToolHosts for Tools {
    fn attach(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<()> {
        self.check_open()?;
        self.host.attach(client_id, writer)
    }

    fn complete(&self, client_id: &str, result: RemoteResult) -> Result<()> {
        self.host.complete(client_id, result)
    }

    fn detach(&self, client_id: &str, reason: &str) {
        self.host.detach(client_id, reason);
    }
}

#[async_trait]
impl Shutdown for Tools {
    async fn shutdown(&self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        let (builtins, hosts, terminals) = tokio::join!(
            self.builtins.shutdown(),
            self.host.shutdown(),
            self.terminals.shutdown()
        );
        builtins.and(hosts).and(terminals)
    }
}
