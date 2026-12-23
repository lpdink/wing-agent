//! Session-scoped invocations of the process-wide builtin registry.

mod ask;
mod bash;
mod files;
mod image;
mod process;
mod search;
mod todo;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
    config::ConfigSource,
    model::ToolDefinition,
    storage::SpillStore,
    tools::{ToolEvent, ToolExecutor, ToolOutput, ToolRequest},
};

const MAX_CALLS: usize = 32;
const MAX_BLOCKING: usize = 4;
const MAX_PROCESSES: usize = 8;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
enum Tool {
    AskUserQuestion,
    Bash,
    Edit,
    Glob,
    Grep,
    Read,
    ReadImage,
    TodoWrite,
    Write,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    namespace: String,
    llm_name: Option<String>,
    description: String,
    params: Vec<Document>,
    strict_args: bool,
}

static DEFINITIONS: LazyLock<Vec<(Tool, ToolDefinition)>> = LazyLock::new(|| {
    let raw: Vec<Entry> = serde_json::from_str(include_str!("definitions.json"))
        .expect("definitions serialized by the BASE tool registry");
    raw.into_iter()
        .map(|entry| {
            (
                serde_json::from_value(Value::String(entry.name.clone()))
                    .expect("implemented builtin name"),
                ToolDefinition {
                    name: entry.name,
                    namespace: entry.namespace,
                    llm_name: entry.llm_name,
                    description: entry.description,
                    params: entry.params,
                    strict_args: entry.strict_args,
                },
            )
        })
        .collect()
});

/// Builtin component owned by the composite tools service.
pub struct Builtins {
    state: Arc<State>,
}

struct State {
    config: Arc<dyn ConfigSource>,
    spills: Arc<dyn SpillStore>,
    stop: CancellationToken,
    tasks: TaskTracker,
    admission: Mutex<bool>,
    calls: Arc<Semaphore>,
    blocking: Semaphore,
    processes: Semaphore,
    files: Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>,
    todos: Mutex<todo::Sessions>,
}

impl Builtins {
    pub fn new(config: Arc<dyn ConfigSource>, spills: Arc<dyn SpillStore>) -> Self {
        LazyLock::force(&DEFINITIONS);
        Self {
            state: Arc::new(State {
                config,
                spills,
                stop: CancellationToken::new(),
                tasks: TaskTracker::new(),
                admission: Mutex::new(true),
                calls: Arc::new(Semaphore::new(MAX_CALLS)),
                blocking: Semaphore::new(MAX_BLOCKING),
                processes: Semaphore::new(MAX_PROCESSES),
                files: Mutex::new(HashMap::new()),
                todos: Mutex::new(todo::Sessions::default()),
            }),
        }
    }

    /// Definitions in registry order, without the remote or deferred tools.
    pub fn definitions(&self) -> impl ExactSizeIterator<Item = &'static ToolDefinition> {
        DEFINITIONS.iter().map(|(_, definition)| definition)
    }

    pub fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        resolve(reference)
            .map(|(_, definition)| definition.clone())
            .ok_or_else(|| {
                GatewayError::new(
                    ErrorKind::NotFound,
                    format!("cannot resolve tool reference: '{reference}'"),
                )
            })
    }

    /// Runs a definition enabled by the caller for this invocation.
    pub async fn execute(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        check_cancel(&cancel)?;
        let invocation = cancel.child_token();
        let _cancel_on_drop = invocation.clone().drop_guard();
        let owner = {
            let admission = self.state.admission.lock().unwrap();
            if !*admission {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "builtin tools are shut down",
                ));
            }
            let state = self.state.clone();
            let active = invocation.clone();
            let permit = self
                .state
                .calls
                .clone()
                .try_acquire_owned()
                .map_err(|_| overloaded("builtin calls"))?;
            self.state.tasks.spawn(async move {
                let _permit = permit;
                let stop = state.stop.clone();
                let work = state.run(request, &active);
                tokio::pin!(work);
                let result = tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        active.cancel();
                        work.await
                    }
                    result = &mut work => result,
                };
                match result {
                    Ok(value) => Ok(value),
                    Err(Failure::Tool(content)) => Ok(output(content, false)),
                    Err(Failure::Infrastructure(error)) => Err(error),
                }
            })
        };
        owner.await.map_err(|error| {
            GatewayError::new(
                ErrorKind::Internal,
                format!("builtin invocation task failed: {error}"),
            )
        })?
    }

    fn stop(&self) {
        let mut admission = self.state.admission.lock().unwrap();
        *admission = false;
        self.state.stop.cancel();
        self.state.tasks.close();
    }
}

impl Drop for Builtins {
    fn drop(&mut self) {
        self.stop();
    }
}

#[async_trait]
impl ToolExecutor for Builtins {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        Self::resolve(self, reference)
    }

    async fn execute(&self, request: ToolRequest, cancel: CancellationToken) -> Result<ToolOutput> {
        Self::execute(self, request, cancel).await
    }
}

#[async_trait]
impl Shutdown for Builtins {
    async fn shutdown(&self) -> Result<()> {
        self.stop();
        self.state.tasks.wait().await;
        self.state.todos.lock().unwrap().clear();
        Ok(())
    }
}

fn resolve(reference: &str) -> Option<&'static (Tool, ToolDefinition)> {
    let (namespace, name) = reference.rsplit_once('.').unwrap_or(("default", reference));
    DEFINITIONS
        .iter()
        .find(|(_, entry)| entry.namespace == namespace && entry.name == name)
}

impl State {
    async fn run(
        self: Arc<Self>,
        request: ToolRequest,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolOutput> {
        check_cancel(cancel)?;
        if let Some(error) = &request.call.arguments_error {
            return Err(rejected(format!(
                "Error: tool call '{}' was NOT executed — the arguments you generated are invalid.\n{error}\nPlease re-issue the tool call with corrected arguments.",
                request.call.name,
            )));
        }
        let (tool, definition) = resolve(&request.definition.name)
            .filter(|(_, builtin)| {
                builtin.namespace == request.definition.namespace
                    && builtin.llm_name == request.definition.llm_name
                    && builtin.effective_llm_name() == request.call.name
            })
            .ok_or_else(|| {
                rejected(format!(
                    "Error: unknown tool: {}, or you don't have permission to use it.",
                    request.call.name
                ))
            })?;
        let args = Arguments::parse(&request.call.arguments, definition)?;
        match tool {
            Tool::AskUserQuestion => ask::execute(&request, &args, cancel).await,
            Tool::Bash => bash::execute(&self, &request, &args, cancel).await,
            Tool::Edit | Tool::Read | Tool::Write => {
                files::execute(self, *tool, request, args, cancel).await
            }
            Tool::Glob | Tool::Grep => search::execute(&self, *tool, &request, &args, cancel).await,
            Tool::ReadImage => image::execute(self, &request, &args, cancel).await,
            Tool::TodoWrite => todo::execute(&self, &request, &args, cancel),
        }
    }

    async fn blocking<F, T>(self: &Arc<Self>, work: F) -> ToolResult<T>
    where
        F: FnOnce() -> ToolResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .blocking
            .try_acquire()
            .map_err(|_| overloaded("builtin file jobs"))?;
        let result = tokio::task::spawn_blocking(work).await;
        drop(permit);
        result.map_err(|error| {
            GatewayError::new(
                ErrorKind::Internal,
                format!("builtin blocking task failed: {error}"),
            )
        })?
    }
}

enum Failure {
    Tool(String),
    Infrastructure(GatewayError),
}

impl From<GatewayError> for Failure {
    fn from(error: GatewayError) -> Self {
        Self::Infrastructure(error)
    }
}

type ToolResult<T> = std::result::Result<T, Failure>;

fn rejected(message: impl Into<String>) -> Failure {
    Failure::Tool(message.into())
}

fn output(content: impl Into<String>, success: bool) -> ToolOutput {
    ToolOutput {
        content: content.into(),
        media: Vec::new(),
        success,
    }
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "builtin tool invocation cancelled")
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn overloaded(resource: &str) -> GatewayError {
    GatewayError::new(ErrorKind::Overloaded, format!("{resource} are at capacity"))
}

fn path_for(workspace: Option<&Path>, path: &str) -> ToolResult<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return Err(rejected("path must be nonempty and contain no NUL bytes"));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.into());
    }
    let base = match workspace {
        Some(workspace) => workspace.to_path_buf(),
        None => std::env::current_dir().map_err(|error| {
            GatewayError::new(
                ErrorKind::Unavailable,
                format!("cannot resolve the gateway working directory: {error}"),
            )
        })?,
    };
    Ok(base.join(path))
}

async fn warning(request: &ToolRequest, message: &str) -> Result<()> {
    request
        .events
        .emit(ToolEvent::Notice {
            kind: "notice".into(),
            fields: json!({"level": "warning", "message": message})
                .as_object()
                .unwrap()
                .clone(),
        })
        .await
}

struct Arguments(Document);

impl Arguments {
    fn parse(arguments: &Document, definition: &ToolDefinition) -> ToolResult<Self> {
        let mut normal = Document::new();
        for parameter in &definition.params {
            let name = parameter["name"].as_str().unwrap();
            // Bash's description only labels the invocation in clients.
            if definition.name == "Bash" && name == "description" {
                continue;
            }
            let value = arguments.get(name).unwrap_or(&parameter["default"]);
            let kind = parameter["type"].as_str().unwrap();
            let valid = match kind {
                "string" => value.is_string(),
                "integer" => value.as_i64().is_some(),
                "boolean" => value.is_boolean(),
                "array" => value.is_array(),
                _ => false,
            };
            if !valid {
                return Err(rejected(format!(
                    "Error executing tool '{}': argument '{name}' must be {kind}",
                    definition.name
                )));
            }
            normal.insert(name.into(), value.clone());
        }
        Ok(Self(normal))
    }

    fn text(&self, name: &str) -> &str {
        self.0[name].as_str().unwrap()
    }
    fn integer(&self, name: &str) -> i64 {
        self.0[name].as_i64().unwrap()
    }
    fn flag(&self, name: &str) -> bool {
        self.0[name].as_bool().unwrap()
    }
    fn array(&self, name: &str) -> &[Value] {
        self.0[name].as_array().unwrap()
    }
}
