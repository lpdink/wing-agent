//! Session-scoped invocations of the process-wide builtin registry.

mod ask;
mod bash;
mod files;
mod image;
mod memory;
pub(super) mod mutation_order;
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
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot};
use tokio_util::task::TaskTracker;
use tracing::Instrument;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
    config::ConfigSource,
    json::{OwnedDocument, copy_value, history_literal, logical_key},
    message::RequestContext,
    model::ToolDefinition,
    storage::SpillStore,
    tools::{ToolEvent, ToolExecutor, ToolOutput, ToolRequest},
};

const READ_SCAN_WORKERS: usize = 4;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
enum Tool {
    AskUserQuestion,
    Bash,
    Edit,
    Glob,
    Grep,
    MemoryQuery,
    MemoryWrite,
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
    bash_timing: bool,
    spills: Arc<dyn SpillStore>,
    tasks: TaskTracker,
    admission: Mutex<Option<HashMap<uuid::Uuid, CancellationToken>>>,
    read_scans: Arc<Semaphore>,
    mutation_order: mutation_order::Orders,
    #[cfg(test)]
    target_gate: Mutex<Option<files::TargetGate>>,
    #[cfg(test)]
    spawn_gate: Mutex<Option<process::SpawnGate>>,
    #[cfg(test)]
    glob_gate: Mutex<Option<(tokio::sync::mpsc::Sender<()>, CancellationToken)>>,
    cleanup: super::drain::Cleanup,
    #[cfg(test)]
    cleanup_gate: Mutex<Option<CancellationToken>>,
    files: Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
    todos: Mutex<todo::Sessions>,
}

impl Builtins {
    pub fn new(config: Arc<dyn ConfigSource>, spills: Arc<dyn SpillStore>) -> Self {
        Self::construct(config, spills, false)
    }

    /// Uses process clocks when the caller accepts `tool_execution_timing` notices.
    pub fn new_with_bash_timing(
        config: Arc<dyn ConfigSource>,
        spills: Arc<dyn SpillStore>,
    ) -> Self {
        Self::construct(config, spills, true)
    }

    fn construct(
        config: Arc<dyn ConfigSource>,
        spills: Arc<dyn SpillStore>,
        bash_timing: bool,
    ) -> Self {
        LazyLock::force(&DEFINITIONS);
        Self {
            state: Arc::new(State {
                config,
                bash_timing,
                spills,
                tasks: TaskTracker::new(),
                admission: Mutex::new(Some(HashMap::new())),
                read_scans: Arc::new(Semaphore::new(READ_SCAN_WORKERS)),
                mutation_order: mutation_order::Orders::default(),
                #[cfg(test)]
                target_gate: Mutex::default(),
                #[cfg(test)]
                spawn_gate: Mutex::default(),
                #[cfg(test)]
                glob_gate: Mutex::default(),
                cleanup: super::drain::Cleanup::default(),
                #[cfg(test)]
                cleanup_gate: Mutex::default(),
                files: Mutex::new(HashMap::new()),
                todos: Mutex::new(todo::Sessions::default()),
            }),
        }
    }

    /// Definitions in registry order, without remote tools.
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
        self.invoke(request, cancel, None).await
    }

    /// Supplies the session owner for persistent permission changes requested through Bash feedback.
    pub async fn execute_with_session_yolo(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
        session: Arc<dyn SessionYolo>,
    ) -> Result<ToolOutput> {
        self.invoke(request, cancel, Some(session)).await
    }

    async fn invoke(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
        session: Option<Arc<dyn SessionYolo>>,
    ) -> Result<ToolOutput> {
        check_cancel(&cancel)?;
        let active = cancel.child_token();
        let _cancel_on_drop = active.clone().drop_guard();
        let (deliver, receive) = oneshot::channel();
        let owner = {
            let mut admission = self.state.admission.lock().unwrap();
            let calls = admission.as_mut().ok_or_else(|| {
                GatewayError::new(ErrorKind::Unavailable, "builtin tools are shut down")
            })?;
            let id = uuid::Uuid::new_v4();
            calls.insert(id, active.clone());
            let invocation = Invocation {
                id,
                state: self.state.clone(),
            };
            let active = active.clone();
            let turn = self
                .state
                .mutation_order
                .enter(&request.context, &request.definition.name);
            self.state.tasks.spawn(
                async move {
                    let result = invocation
                        .state
                        .clone()
                        .run(request, session.as_deref(), &active, turn)
                        .await;
                    deliver_result(result, deliver, &active).await;
                }
                .in_current_span(),
            )
        };
        let result = match receive.await {
            Ok(Delivery {
                result,
                receipt: Some(receipt),
            }) => {
                if active.is_cancelled() || receipt.send(()).is_err() {
                    Err(cancelled())
                } else {
                    result
                }
            }
            Ok(Delivery {
                result,
                receipt: None,
            }) => result,
            Err(_) => Err(GatewayError::new(
                ErrorKind::Internal,
                "builtin invocation lost its result",
            )),
        };
        owner.await.map_err(|error| {
            GatewayError::new(
                ErrorKind::Internal,
                format!("builtin invocation task failed: {error}"),
            )
        })?;
        result
    }

    pub(super) fn stop(&self) {
        self.begin_shutdown_reporting();
        let mut admission = self.state.admission.lock().unwrap();
        if let Some(calls) = admission.take() {
            for active in calls.into_values() {
                active.cancel();
            }
        }
        self.state.tasks.close();
    }
}

/// A capability bound to the current session owner and permission generation.
#[async_trait]
pub trait SessionYolo: Send + Sync {
    /// Acknowledges the effective permission change for subsequent invocations.
    async fn enable(&self, context: &RequestContext, cancel: &CancellationToken) -> Result<()>;
}

struct Invocation {
    id: uuid::Uuid,
    state: Arc<State>,
}

impl Drop for Invocation {
    fn drop(&mut self) {
        if let Some(calls) = self.state.admission.lock().unwrap().as_mut() {
            calls.remove(&self.id);
        }
    }
}

struct Delivery {
    result: Result<ToolOutput>,
    receipt: Option<oneshot::Sender<()>>,
}

struct Completion {
    output: ToolOutput,
    spills: Vec<PathBuf>,
}

impl From<ToolOutput> for Completion {
    fn from(output: ToolOutput) -> Self {
        Self {
            output,
            spills: Vec::new(),
        }
    }
}

async fn deliver_result(
    result: ToolResult<Completion>,
    deliver: oneshot::Sender<Delivery>,
    active: &CancellationToken,
) {
    let (result, spills) = match result {
        Ok(Completion { output, spills }) => (Ok(output), spills),
        Err(Failure::Tool(content)) => (Ok(output(content, false)), Vec::new()),
        Err(Failure::Infrastructure(error)) => (Err(error), Vec::new()),
    };
    if spills.is_empty() {
        let _ = deliver.send(Delivery {
            result,
            receipt: None,
        });
        return;
    }
    if !active.is_cancelled() {
        let (receipt, accepted) = oneshot::channel();
        if deliver
            .send(Delivery {
                result,
                receipt: Some(receipt),
            })
            .is_ok()
        {
            let published = tokio::select! {
                biased;
                answer = accepted => answer.is_ok(),
                _ = active.cancelled() => false,
            };
            if published {
                return;
            }
        }
        remove_spills(spills).await;
    } else {
        remove_spills(spills).await;
        let _ = deliver.send(Delivery {
            result: Err(cancelled()),
            receipt: None,
        });
    }
}

async fn remove_spills(spills: Vec<PathBuf>) {
    let work = crate::platform::blocking::spawn((), move || {
        for path in spills {
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %path.display(), %error, "could not remove unpublished Bash spill");
            }
        }
    });
    if let Err(error) = work.await {
        tracing::warn!(%error, "could not remove unpublished Bash spills");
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

impl Builtins {
    pub(super) fn begin_shutdown_reporting(&self) {
        self.state.cleanup.begin_shutdown();
    }

    pub(super) async fn wait_for_pending_cleanup(&self) -> GatewayError {
        self.state.cleanup.wait_for_pending().await
    }

    pub(super) async fn drain(&self) -> Result<Option<GatewayError>> {
        self.stop();
        let result = self.state.cleanup.drain(&self.state.tasks).await?;
        self.state.todos.lock().unwrap().clear();
        Ok(result)
    }
}

#[async_trait]
impl Shutdown for Builtins {
    async fn shutdown(&self) -> Result<()> {
        self.drain().await?.map_or(Ok(()), Err)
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
        session: Option<&dyn SessionYolo>,
        cancel: &CancellationToken,
        turn: Option<mutation_order::Turn>,
    ) -> ToolResult<Completion> {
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
        validate_strict(&request.call.arguments, definition)?;
        if matches!(tool, Tool::MemoryQuery | Tool::MemoryWrite) {
            return memory::execute(*tool, &request, cancel)
                .await
                .map(Into::into);
        }
        let args = Arguments::parse(&request.call.arguments, definition)?;
        if *tool == Tool::Bash {
            return bash::execute(&self, &request, &args, session, cancel).await;
        }
        let result = match tool {
            Tool::AskUserQuestion => ask::execute(&request, &args, cancel).await,
            Tool::Bash | Tool::MemoryQuery | Tool::MemoryWrite => {
                unreachable!("handled before argument normalization")
            }
            Tool::Edit | Tool::Read | Tool::Write => {
                files::execute(self, *tool, request, args, cancel, turn).await
            }
            Tool::Glob | Tool::Grep => search::execute(&self, *tool, &request, &args, cancel).await,
            Tool::ReadImage => image::execute(self, &request, &args, cancel).await,
            Tool::TodoWrite => {
                let turn = turn.expect("TodoWrite reserves a mutation turn on admission");
                turn.wait(cancel).await?;
                todo::execute(&self, &request, &args, cancel)
            }
        };
        result.map(Into::into)
    }

    async fn native_io<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        work: impl FnOnce() -> ToolResult<T> + Send + 'static,
    ) -> ToolResult<T> {
        check_cancel(cancel)?;
        let cancel = cancel.clone();
        let span = tracing::Span::current();
        crate::platform::blocking::spawn(self.tasks.token(), move || {
            span.in_scope(|| {
                check_cancel(&cancel)?;
                work()
            })
        })
        .await
        .map_err(blocking_failure)?
    }

    async fn shared_blocking<F, T>(
        self: &Arc<Self>,
        cancel: &CancellationToken,
        work: F,
    ) -> ToolResult<T>
    where
        F: FnOnce() -> ToolResult<T> + Send + 'static,
        T: Send + 'static,
    {
        check_cancel(cancel)?;
        let span = tracing::Span::current();
        let active = cancel.clone();
        let mut job = self.tasks.spawn_blocking(move || {
            span.in_scope(|| {
                check_cancel(&active)?;
                work()
            })
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                job.abort();
                Err(cancelled().into())
            }
            result = &mut job => result.map_err(blocking_failure)?,
        }
    }
}

fn blocking_failure(error: impl std::fmt::Display) -> GatewayError {
    GatewayError::new(
        ErrorKind::Internal,
        format!("builtin blocking task failed: {error}"),
    )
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

fn path_for(workspace: Option<&Path>, path: &str) -> ToolResult<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return Err(rejected("path must be nonempty and contain no NUL bytes"));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.into());
    }
    if let Some(workspace) = workspace {
        return Ok(workspace.join(path).components().collect());
    }
    let base = std::env::current_dir().map_err(|error| {
        GatewayError::new(
            ErrorKind::Unavailable,
            format!("cannot resolve the gateway working directory: {error}"),
        )
    })?;
    let mut absolute = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            std::path::Component::ParentDir => {
                absolute.pop();
            }
            part => absolute.push(part),
        }
    }
    Ok(absolute)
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

fn python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn line_end(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\u{000b}' | '\u{000c}' | '\u{001c}'
            ..='\u{001e}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

fn python_lines(text: &str) -> impl Iterator<Item = &str> + Clone {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        if cursor == text.len() {
            return None;
        }
        let tail = &text[cursor..];
        if let Some((end, ch)) = tail.char_indices().find(|(_, ch)| line_end(*ch)) {
            cursor += end + ch.len_utf8();
            if ch == '\r' && text[cursor..].starts_with('\n') {
                cursor += 1;
            }
            Some(&tail[..end])
        } else {
            cursor = text.len();
            Some(tail)
        }
    })
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn python_text(value: &Value) -> std::borrow::Cow<'_, str> {
    if let Some(text) = value.as_str() {
        text.into()
    } else {
        python_repr(value).into()
    }
}

fn python_string(text: &str) -> String {
    use std::fmt::Write;
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::with_capacity(text.len() + 2);
    repr.push(quote);
    for ch in text.chars() {
        match ch {
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            '\\' => repr.push_str("\\\\"),
            ch if ch == quote => {
                repr.push('\\');
                repr.push(ch);
            }
            ch if ch.is_control() || (ch != ' ' && ch.is_whitespace()) => {
                let code = ch as u32;
                if code <= 0xff {
                    write!(repr, "\\x{code:02x}").unwrap();
                } else {
                    write!(repr, "\\u{code:04x}").unwrap();
                }
            }
            ch => repr.push(ch),
        }
    }
    repr.push(quote);
    repr
}

fn python_repr(value: &Value) -> String {
    enum Part<'a> {
        Value(&'a Value),
        Key(&'a str),
        Text(&'static str),
    }
    let mut text = String::new();
    let mut pending = vec![Part::Value(value)];
    while let Some(part) = pending.pop() {
        match part {
            Part::Key(key) => text.push_str(&python_string(logical_key(key))),
            Part::Text(literal) => text.push_str(literal),
            Part::Value(value) => {
                if let Some(raw) = history_literal(value) {
                    text.push_str(match raw {
                        "NaN" => "nan",
                        "Infinity" => "inf",
                        "-Infinity" => "-inf",
                        _ => raw,
                    });
                    continue;
                }
                match value {
                    Value::Null => text.push_str("None"),
                    Value::Bool(true) => text.push_str("True"),
                    Value::Bool(false) => text.push_str("False"),
                    Value::String(value) => text.push_str(&python_string(value)),
                    Value::Number(value) => text.push_str(&value.to_string()),
                    Value::Array(items) => {
                        text.push('[');
                        pending.push(Part::Text("]"));
                        for (index, value) in items.iter().enumerate().rev() {
                            pending.push(Part::Value(value));
                            if index != 0 {
                                pending.push(Part::Text(", "));
                            }
                        }
                    }
                    Value::Object(items) => {
                        text.push('{');
                        pending.push(Part::Text("}"));
                        for (index, (key, value)) in items.iter().enumerate().rev() {
                            pending.push(Part::Value(value));
                            pending.push(Part::Text(": "));
                            pending.push(Part::Key(key));
                            if index != 0 {
                                pending.push(Part::Text(", "));
                            }
                        }
                    }
                }
            }
        }
    }
    text
}

fn validate_strict(arguments: &Document, definition: &ToolDefinition) -> ToolResult<()> {
    if !definition.strict_args {
        return Ok(());
    }
    let allowed: Vec<_> = definition
        .params
        .iter()
        .map(|param| param["name"].as_str().unwrap())
        .collect();
    if let Some(key) = arguments
        .keys()
        .map(|key| logical_key(key))
        .filter(|key| !allowed.contains(key))
        .min()
    {
        return Err(rejected(format!(
            "Unknown argument {} for {}. Use only {}.",
            python_string(key),
            definition.effective_llm_name(),
            allowed.join(", ")
        )));
    }
    Ok(())
}

struct Arguments(OwnedDocument);

impl Arguments {
    fn parse(arguments: &Document, definition: &ToolDefinition) -> ToolResult<Self> {
        let mut normal = OwnedDocument::default();
        for parameter in &definition.params {
            let name = parameter["name"].as_str().unwrap();
            // Bash's description only labels the invocation in clients.
            if definition.name == "Bash" && name == "description" {
                continue;
            }
            let value = arguments.get(name).unwrap_or(&parameter["default"]);
            if definition.name == "Grep" && name == "head_limit" {
                let limit = match value {
                    Value::Bool(flag) => Some(usize::from(*flag)),
                    Value::Number(number) if number.is_i64() || number.is_u64() => {
                        usize::try_from(number.as_u64().unwrap_or_default()).ok()
                    }
                    value
                        if let Some(raw) = history_literal(value)
                            && raw
                                .trim_start_matches('-')
                                .bytes()
                                .all(|byte| byte.is_ascii_digit()) =>
                    {
                        if raw.starts_with('-') {
                            Some(0)
                        } else {
                            raw.parse::<usize>().ok()
                        }
                    }
                    _ => {
                        return Err(rejected(format!(
                            "grep: head_limit must be an integer, got {}",
                            python_repr(value)
                        )));
                    }
                };
                normal.insert(name.into(), limit.map_or(Value::Null, Value::from));
                continue;
            }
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
            normal.insert(name.into(), copy_value(value));
        }
        Ok(Self(normal))
    }

    fn text(&self, name: &str) -> &str {
        self.0[name].as_str().unwrap()
    }
    fn integer(&self, name: &str) -> i64 {
        self.0[name].as_i64().unwrap()
    }
    fn head_limit(&self) -> Option<usize> {
        self.0["head_limit"]
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
    }
    fn flag(&self, name: &str) -> bool {
        self.0[name].as_bool().unwrap()
    }
    fn array(&self, name: &str) -> &[Value] {
        self.0[name].as_array().unwrap()
    }
}
