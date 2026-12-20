//! ACP session-owned MCP stdio bridge.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use agent_client_protocol::schema::v1::{McpServer, McpServerStdio};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;
use wing_api_client::models::{RemoteToolSpec, ToolParam};
use wing_api_client::tool_host::ToolHost;

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_TOOLS: usize = 100;
const MCP_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(30);

type ConvertedTool = (RemoteToolSpec, String);
type ConvertedTools = (Vec<ConvertedTool>, Vec<String>);

pub struct McpSupervisor {
    servers: Vec<ServerHandle>,
    tool_refs: Vec<String>,
    tool_bindings: HashMap<String, String>,
}

struct ServerHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

struct McpFailure {
    failed: AtomicBool,
    notify: Notify,
}

impl McpFailure {
    fn new() -> Self {
        Self {
            failed: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn mark(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if self.failed.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

struct McpTransport {
    server: String,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    failure: Arc<McpFailure>,
}

impl Drop for McpSupervisor {
    fn drop(&mut self) {
        for server in &mut self.servers {
            if let Some(shutdown) = server.shutdown.take() {
                let _ = shutdown.send(());
            }
        }
    }
}

impl McpSupervisor {
    pub async fn start(
        servers: &[McpServer],
        ws_url: &str,
        api_key: Option<&str>,
    ) -> Result<Self, String> {
        let mut handles = Vec::new();
        let mut tool_refs = Vec::new();
        let mut tool_bindings = HashMap::new();
        for (server_index, server) in servers.iter().enumerate() {
            let config = match server {
                McpServer::Stdio(config) => config,
                _ => {
                    return Err(format!(
                        "MCP server at index {server_index} uses an unsupported transport, only stdio is supported"
                    ));
                }
            };
            let started = start_server(config, server_index, ws_url, api_key).await;
            match started {
                Ok((handle, refs, bindings)) => {
                    handles.push(handle);
                    tool_refs.extend(refs);
                    tool_bindings.extend(bindings);
                }
                Err(error) => {
                    Self::stop_handles(handles).await;
                    return Err(error);
                }
            }
        }
        Ok(Self {
            servers: handles,
            tool_refs,
            tool_bindings,
        })
    }

    pub fn tool_refs(&self) -> &[String] {
        &self.tool_refs
    }

    pub fn ref_for_effective_name(&self, name: &str) -> Option<&str> {
        self.tool_bindings.get(name).map(String::as_str)
    }

    pub async fn close(mut self) {
        let mut tasks = Vec::with_capacity(self.servers.len());
        for server in &mut self.servers {
            if let Some(shutdown) = server.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(task) = server.task.as_mut() {
                tasks.push(task);
            }
        }
        for task in tasks {
            let _ = tokio::time::timeout(MCP_CALL_TIMEOUT, task).await;
        }
    }

    async fn stop_handles(mut handles: Vec<ServerHandle>) {
        for server in &mut handles {
            if let Some(shutdown) = server.shutdown.take() {
                let _ = shutdown.send(());
            }
        }
        for mut server in handles {
            if let Some(task) = server.task.take() {
                let _ = tokio::time::timeout(MCP_CALL_TIMEOUT, task).await;
            }
        }
    }
}

async fn start_server(
    config: &McpServerStdio,
    server_index: usize,
    ws_url: &str,
    api_key: Option<&str>,
) -> Result<(ServerHandle, Vec<String>, HashMap<String, String>), String> {
    if !config.command.is_absolute() {
        return Err(format!(
            "MCP server '{}' command must be an absolute path: {}",
            config.name,
            config.command.display()
        ));
    }
    if config.name.trim().is_empty() {
        return Err("MCP server name must not be empty".to_owned());
    }

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    for env in &config.env {
        command.env(&env.name, &env.value);
    }
    let mut child = command.spawn().map_err(|error| {
        format!(
            "MCP server '{}' failed to start '{}': {error}",
            config.name,
            config.command.display()
        )
    })?;
    let Some(stdin) = child.stdin.take() else {
        terminate_child(&mut child).await;
        return Err(format!(
            "MCP server '{}' did not provide a writable stdin",
            config.name
        ));
    };
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child).await;
        return Err(format!(
            "MCP server '{}' did not provide a readable stdout",
            config.name
        ));
    };
    let failure = Arc::new(McpFailure::new());
    let transport = Arc::new(Mutex::new(McpTransport {
        server: config.name.clone(),
        stdin,
        stdout: BufReader::new(stdout),
        next_id: 1,
        failure: Arc::clone(&failure),
    }));

    let discovery = discover(&transport, &config.name).await;
    let (tools, refs) = match discovery {
        Ok(tools) => match build_specs(&config.name, server_index, tools) {
            Ok(result) => result,
            Err(error) => {
                terminate_child(&mut child).await;
                return Err(error);
            }
        },
        Err(error) => {
            terminate_child(&mut child).await;
            return Err(error);
        }
    };

    let client_id = format!("wing-acp-mcp-{}", Uuid::new_v4().simple());
    let bindings = tools
        .iter()
        .map(|(spec, _)| {
            (
                spec.llm_name.clone().unwrap_or_else(|| spec.name.clone()),
                format!("{client_id}.{}", spec.name),
            )
        })
        .collect();
    let mut builder = ToolHost::builder(&client_id, ws_url).api_key(api_key);
    for (spec, source_name) in tools {
        let call_transport = Arc::clone(&transport);
        let call_failure = Arc::clone(&failure);
        let server_name = config.name.clone();
        builder = builder.remote_tool(spec, move |arguments| {
            let call_transport = Arc::clone(&call_transport);
            let call_failure = Arc::clone(&call_failure);
            let server_name = server_name.clone();
            let source_name = source_name.clone();
            Box::pin(async move {
                call_tool(
                    call_transport,
                    call_failure,
                    &server_name,
                    &source_name,
                    arguments,
                )
                .await
            })
        });
    }
    let host = match tokio::time::timeout(MCP_SETUP_TIMEOUT, builder.build()).await {
        Ok(Ok(host)) => host,
        Ok(Err(error)) => {
            terminate_child(&mut child).await;
            return Err(format!(
                "MCP server '{}' tools could not be registered in Gateway: {error}",
                config.name
            ));
        }
        Err(_) => {
            terminate_child(&mut child).await;
            return Err(format!(
                "MCP server '{}' Gateway tool host setup timed out",
                config.name
            ));
        }
    };
    let refs = refs
        .into_iter()
        .map(|name| format!("{client_id}.{name}"))
        .collect();
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(run_server(
        child,
        host,
        shutdown_rx,
        failure,
        config.name.clone(),
    ));
    Ok((
        ServerHandle {
            shutdown: Some(shutdown),
            task: Some(task),
        },
        refs,
        bindings,
    ))
}

async fn run_server(
    mut child: Child,
    host: ToolHost,
    mut shutdown: oneshot::Receiver<()>,
    failure: Arc<McpFailure>,
    server: String,
) {
    let host_run = host.run();
    tokio::pin!(host_run);
    tokio::select! {
        result = &mut host_run => {
            if let Err(error) = result {
                tracing::warn!(server = %server, error = %error, "acp: MCP Gateway tool host stopped");
            }
            terminate_child(&mut child).await;
        }
        status = child.wait() => {
            match status {
                Ok(status) => tracing::warn!(server = %server, ?status, "acp: MCP child exited"),
                Err(error) => tracing::warn!(server = %server, error = %error, "acp: MCP child wait failed"),
            }
        }
        _ = &mut shutdown => {
            terminate_child(&mut child).await;
        }
        _ = failure.wait() => {
            tracing::warn!(server = %server, "acp: MCP transport failed, stopping child");
            terminate_child(&mut child).await;
        }
    }
}

async fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
}

async fn discover(
    transport: &Arc<Mutex<McpTransport>>,
    server: &str,
) -> Result<Vec<Value>, String> {
    let mut transport = transport.lock().await;
    let result = tokio::time::timeout(
        MCP_SETUP_TIMEOUT,
        transport.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "wing", "version": env!("CARGO_PKG_VERSION")}
            }),
        ),
    )
    .await
    .map_err(|_| format!("MCP server '{server}' initialize timed out"))??;
    let version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            format!("MCP server '{server}' initialize response omitted protocolVersion")
        })?;
    if version != MCP_PROTOCOL_VERSION {
        return Err(format!(
            "MCP server '{server}' negotiated unsupported protocol version '{version}', expected '{MCP_PROTOCOL_VERSION}'"
        ));
    }
    tokio::time::timeout(
        MCP_SETUP_TIMEOUT,
        transport.notification("notifications/initialized", json!({})),
    )
    .await
    .map_err(|_| format!("MCP server '{server}' initialized notification timed out"))??;
    let result = tokio::time::timeout(
        MCP_SETUP_TIMEOUT,
        transport.request("tools/list", json!({})),
    )
    .await
    .map_err(|_| format!("MCP server '{server}' tools/list timed out"))??;
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("MCP server '{server}' tools/list response omitted tools array"))?;
    if tools.len() > MAX_TOOLS {
        return Err(format!(
            "MCP server '{server}' returned {} tools, maximum is {MAX_TOOLS}",
            tools.len()
        ));
    }
    Ok(tools.clone())
}

async fn call_tool(
    transport: Arc<Mutex<McpTransport>>,
    failure: Arc<McpFailure>,
    server: &str,
    tool: &str,
    arguments: HashMap<String, Value>,
) -> Result<String, String> {
    let mut transport = match tokio::time::timeout(MCP_CALL_TIMEOUT, transport.lock()).await {
        Ok(transport) => transport,
        Err(_) => {
            return Err(format!(
                "MCP server '{server}' tool '{tool}' call timed out before dispatch"
            ));
        }
    };
    let result = match tokio::time::timeout(
        MCP_CALL_TIMEOUT,
        transport.request(
            "tools/call",
            json!({"name": tool, "arguments": Value::Object(arguments.into_iter().collect())}),
        ),
    )
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            if let Some(error) = error.strip_prefix("MCP_APPLICATION_ERROR: ") {
                return Err(error.to_owned());
            }
            failure.mark();
            return Err(error);
        }
        Err(_) => {
            failure.mark();
            return Err(format!(
                "MCP server '{server}' tool '{tool}' call timed out"
            ));
        }
    };
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("MCP server '{server}' tool '{tool}' returned no content array"))?;
    let mut text = String::new();
    for block in content {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if block_type != "text" {
            return Err(format!(
                "MCP server '{server}' tool '{tool}' returned unsupported content type '{block_type}'"
            ));
        }
        let value = block.get("text").and_then(Value::as_str).ok_or_else(|| {
            format!("MCP server '{server}' tool '{tool}' returned non-text content")
        })?;
        text.push_str(value);
    }
    if is_error {
        Err(format!(
            "MCP server '{server}' tool '{tool}' failed: {text}"
        ))
    } else {
        Ok(text)
    }
}

impl McpTransport {
    async fn notification(&mut self, method: &str, params: Value) -> Result<(), String> {
        write_frame(
            &mut self.stdin,
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
        )
        .await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        if self.failure.failed.load(Ordering::SeqCst) {
            return Err(format!(
                "MCP server '{}' transport is unavailable after a previous failure",
                self.server
            ));
        }
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or_else(|| {
            format!(
                "MCP server '{}' exhausted JSON-RPC request ids",
                self.server
            )
        })?;
        write_frame(
            &mut self.stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await?;
        loop {
            let value = read_frame(&mut self.stdout, &self.server).await?;
            if value.get("id").is_none() {
                continue;
            }
            if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                return Err(format!(
                    "MCP server '{}' returned a response without JSON-RPC 2.0",
                    self.server
                ));
            }
            let response_id = value.get("id").and_then(Value::as_u64).ok_or_else(|| {
                format!(
                    "MCP server '{}' returned a non-numeric response id",
                    self.server
                )
            })?;
            if response_id != id {
                return Err(format!(
                    "MCP server '{}' returned response id {response_id} for request id {id}",
                    self.server
                ));
            }
            if value.get("error").is_some() && value.get("result").is_some() {
                return Err(format!(
                    "MCP server '{}' returned both result and error",
                    self.server
                ));
            }
            if let Some(error) = value.get("error") {
                return Err(format!(
                    "MCP_APPLICATION_ERROR: MCP server '{}' returned JSON-RPC error: {error}",
                    self.server
                ));
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| format!("MCP server '{}' response omitted result", self.server));
        }
    }
}

async fn write_frame(stdin: &mut tokio::process::ChildStdin, value: &Value) -> Result<(), String> {
    let mut body = serde_json::to_vec(value)
        .map_err(|error| format!("MCP request encoding failed: {error}"))?;
    if body.len() >= MAX_FRAME_BYTES {
        return Err(format!("MCP request exceeds {MAX_FRAME_BYTES} byte limit"));
    }
    body.push(b'\n');
    stdin
        .write_all(&body)
        .await
        .map_err(|error| format!("MCP stdio write failed: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("MCP stdio flush failed: {error}"))
}

async fn read_frame(stdout: &mut BufReader<ChildStdout>, server: &str) -> Result<Value, String> {
    let mut line = Vec::new();
    let bytes = stdout
        .read_until(b'\n', &mut line)
        .await
        .map_err(|error| format!("MCP server '{server}' framing read failed: {error}"))?;
    if bytes == 0 {
        return Err(format!(
            "MCP server '{server}' exited before returning a response"
        ));
    }
    if line.len() > MAX_FRAME_BYTES {
        return Err(format!(
            "MCP server '{server}' sent an oversized JSON-RPC line"
        ));
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    if line.is_empty() {
        return Err(format!("MCP server '{server}' sent an empty JSON-RPC line"));
    }
    serde_json::from_slice(&line)
        .map_err(|error| format!("MCP server '{server}' returned invalid JSON: {error}"))
}

fn build_specs(
    server: &str,
    server_index: usize,
    tools: Vec<Value>,
) -> Result<ConvertedTools, String> {
    let mut specs = Vec::with_capacity(tools.len());
    let mut refs = Vec::with_capacity(tools.len());
    let mut names = HashSet::new();
    for tool in tools {
        let source_name = tool
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("MCP server '{server}' returned a tool without a name"))?;
        let input_schema = tool.get("inputSchema").ok_or_else(|| {
            format!("MCP server '{server}' tool '{source_name}' omitted inputSchema")
        })?;
        let params = convert_input_schema(server, source_name, input_schema)?;
        let name = safe_name(server, server_index, source_name);
        if !names.insert(name.clone()) {
            return Err(reason(
                server,
                source_name,
                "tool name collides after provider-name conversion",
            ));
        }
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        refs.push(name.clone());
        specs.push((
            RemoteToolSpec {
                name,
                description,
                llm_name: Some(safe_llm_name(server, server_index, source_name)),
                params,
            },
            source_name.to_owned(),
        ));
    }
    Ok((specs, refs))
}

fn convert_input_schema(
    server: &str,
    tool: &str,
    schema: &Value,
) -> Result<Vec<ToolParam>, String> {
    let object = schema
        .as_object()
        .ok_or_else(|| reason(server, tool, "inputSchema must be an object"))?;
    validate_keys(
        object,
        &[
            "type",
            "properties",
            "required",
            "$schema",
            "title",
            "description",
            "additionalProperties",
            "examples",
        ],
        server,
        tool,
    )?;
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return Err(reason(server, tool, "inputSchema.type must be object"));
    }
    let properties = match object.get("properties") {
        None => None,
        Some(value) => Some(
            value
                .as_object()
                .ok_or_else(|| reason(server, tool, "inputSchema.properties must be an object"))?,
        ),
    };
    let required = required_names(object.get("required"), server, tool)?;
    let mut params = Vec::with_capacity(properties.map_or(0, |properties| properties.len()));
    if let Some(properties) = properties {
        for (name, property) in properties {
            params.push(convert_param(
                server,
                tool,
                name,
                property,
                required.contains(name),
            )?);
        }
    }
    Ok(params)
}

fn convert_param(
    server: &str,
    tool: &str,
    name: &str,
    schema: &Value,
    required: bool,
) -> Result<ToolParam, String> {
    let object = schema.as_object().ok_or_else(|| {
        reason(
            server,
            tool,
            &format!("parameter '{name}' schema must be an object"),
        )
    })?;
    validate_keys(
        object,
        &[
            "type",
            "description",
            "default",
            "enum",
            "items",
            "$schema",
            "title",
            "format",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "minLength",
            "maxLength",
            "pattern",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minItems",
            "maxItems",
            "uniqueItems",
            "additionalProperties",
        ],
        server,
        tool,
    )?;
    let param_type = object.get("type").and_then(Value::as_str).ok_or_else(|| {
        reason(
            server,
            tool,
            &format!("parameter '{name}' must declare type"),
        )
    })?;
    if !matches!(
        param_type,
        "string" | "integer" | "number" | "boolean" | "array" | "object"
    ) {
        return Err(reason(
            server,
            tool,
            &format!("parameter '{name}' has unsupported type '{param_type}'"),
        ));
    }
    let items = if param_type == "array" {
        Some(convert_items(server, tool, name, object.get("items"))?)
    } else if object.contains_key("items") {
        return Err(reason(
            server,
            tool,
            &format!("parameter '{name}' uses items without array type"),
        ));
    } else {
        None
    };
    let enum_values = match object.get("enum") {
        None => None,
        Some(Value::Array(values)) => Some(
            values
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        reason(
                            server,
                            tool,
                            &format!("parameter '{name}' enum values must be strings"),
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => {
            return Err(reason(
                server,
                tool,
                &format!("parameter '{name}' enum must be an array"),
            ));
        }
    };
    Ok(ToolParam {
        name: name.to_owned(),
        param_type: param_type.to_owned(),
        description: object
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        default: object.get("default").cloned(),
        required: Some(required),
        enum_values,
        items,
    })
}

fn convert_items(
    server: &str,
    tool: &str,
    name: &str,
    items: Option<&Value>,
) -> Result<Value, String> {
    let items = items.ok_or_else(|| {
        reason(
            server,
            tool,
            &format!("array parameter '{name}' omitted items"),
        )
    })?;
    if let Some(item_type) = items.as_str()
        && matches!(
            item_type,
            "string" | "integer" | "number" | "boolean" | "array" | "object"
        )
    {
        return Ok(Value::String(item_type.to_owned()));
    }
    let object = items.as_object().ok_or_else(|| {
        reason(
            server,
            tool,
            &format!("array parameter '{name}' items must be a supported type"),
        )
    })?;
    validate_keys(
        object,
        &[
            "type",
            "description",
            "default",
            "enum",
            "items",
            "$schema",
            "title",
            "format",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "minLength",
            "maxLength",
            "pattern",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minItems",
            "maxItems",
            "uniqueItems",
            "additionalProperties",
        ],
        server,
        tool,
    )?;
    let item_type = object.get("type").and_then(Value::as_str).ok_or_else(|| {
        reason(
            server,
            tool,
            &format!("array parameter '{name}' items must declare type"),
        )
    })?;
    if !matches!(
        item_type,
        "string" | "integer" | "number" | "boolean" | "array" | "object"
    ) {
        return Err(reason(
            server,
            tool,
            &format!("array parameter '{name}' has unsupported item type '{item_type}'"),
        ));
    }
    Ok(items.clone())
}

fn required_names(
    value: Option<&Value>,
    server: &str,
    tool: &str,
) -> Result<HashSet<String>, String> {
    match value {
        None => Ok(HashSet::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    reason(
                        server,
                        tool,
                        "inputSchema.required must contain only strings",
                    )
                })
            })
            .collect(),
        Some(_) => Err(reason(
            server,
            tool,
            "inputSchema.required must be an array",
        )),
    }
}

fn validate_keys(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
    server: &str,
    tool: &str,
) -> Result<(), String> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(reason(
            server,
            tool,
            &format!("unsupported schema keyword '{key}'"),
        ));
    }
    Ok(())
}

fn reason(server: &str, tool: &str, detail: &str) -> String {
    format!("MCP server '{server}' tool '{tool}' schema cannot be converted: {detail}")
}

fn safe_name(server: &str, server_index: usize, tool: &str) -> String {
    let prefix = format!(
        "mcp_{}_{}_{}",
        digest(&format!("{server}:{server_index}")),
        digest(tool),
        sanitize(tool)
    );
    prefix.chars().take(63).collect()
}

fn safe_llm_name(server: &str, server_index: usize, tool: &str) -> String {
    let prefix = format!(
        "mcp_{}_{}_{}_{}",
        digest(&format!("{server}:{server_index}")),
        digest(server),
        digest(tool),
        sanitize(tool)
    );
    prefix.chars().take(64).collect()
}

fn sanitize(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() || char == '_' || char == '-' {
                char
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "tool".to_owned()
    } else {
        sanitized
    }
}

fn digest(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(5)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_supported_schema_and_required_values() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "file", "enum": ["a", "b"]},
                "count": {"type": "integer", "default": 2},
                "tags": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["path"]
        });
        let params = convert_input_schema("server", "read", &schema).unwrap();
        assert_eq!(params[0].required, Some(true));
        assert_eq!(
            params[0].enum_values,
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(params[1].required, Some(false));
        assert_eq!(params[2].items, Some(json!({"type": "string"})));
    }

    #[test]
    fn accepts_metadata_and_provider_constraints_that_do_not_change_tool_shape() {
        let schema = json!({
            "type": "object",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "additionalProperties": false,
            "properties": {
                "value": {
                    "type": "string",
                    "title": "Value",
                    "format": "date-time",
                    "minLength": 1
                }
            }
        });
        assert!(convert_input_schema("server", "tool", &schema).is_ok());
    }

    #[test]
    fn rejects_unrepresentable_schema_with_source() {
        let schema = json!({
            "type": "object",
            "properties": {"value": {"oneOf": [{"type": "string"}]}}
        });
        let error = convert_input_schema("server-a", "tool-b", &schema).unwrap_err();
        assert!(error.contains("server-a"));
        assert!(error.contains("tool-b"));
        assert!(error.contains("oneOf"));
    }

    #[test]
    fn safe_names_fit_provider_limit() {
        let name = safe_llm_name("server", 0, &"x".repeat(200));
        assert!(name.len() <= 64);
        assert!(
            name.chars()
                .all(|char| char.is_ascii_alphanumeric() || char == '_' || char == '-')
        );
        assert_ne!(
            safe_llm_name("server", 0, "read"),
            safe_llm_name("server", 1, "read")
        );
    }
}
