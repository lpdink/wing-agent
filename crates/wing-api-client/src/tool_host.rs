//! [`ToolHost`] — 远程工具宿主客户端。
//!
//! 通过 builder 模式声明工具，`build()` 建立 WS 连接并注册，
//! `run()` 进入调用服务循环。
//!
//! # Example
//!
//! ```no_run
//! use wing_api_client::tool_host::{ToolHost, ToolSpec};
//! use std::collections::HashMap;
//!
//! # async fn example() -> Result<(), wing_api_client::ApiClientError> {
//! let host = ToolHost::builder("my-host", "ws://127.0.0.1:32523/ws")
//!     .api_key(Some("secret"))
//!     .tool(
//!         ToolSpec::new("Bash", "Execute a shell command")
//!             .param("command", "string", "The command to execute.")
//!             .param_optional("timeout", "integer", "Max seconds.", 30),
//!         |args| Box::pin(async move {
//!             let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
//!             Ok(format!("executed: {cmd}"))
//!         }),
//!     )
//!     .build()
//!     .await?;
//!
//! host.run().await?;
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::client::GatewayClient;
use crate::error::ApiClientError;
use crate::models::{RemoteToolSpec, ToolImage, ToolParam, WsToolCallRequest, WsToolCallResult};

/// WS sink 类型别名（避免重复书写长泛型）。
type WsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

/// WS stream 类型别名。
type WsStream = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// query 值编码集：字母数字与 `-_.~` 不编码（与 Python `quote(safe="")` 一致）。
const QUERY_VALUE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// 构造 WS 连接 URL——client_id 百分号编码，裸 `& = # 空格` 等会破坏 URI。
fn ws_url_with_client_id(ws_url: &str, client_id: &str) -> String {
    format!(
        "{}?client_id={}",
        ws_url,
        utf8_percent_encode(client_id, QUERY_VALUE_SET)
    )
}

/// 工具调用 handler 类型——可捕获环境的闭包（Arc 共享，Send+Sync）。
pub type ToolHandler<T = Result<String, String>> =
    Arc<dyn Fn(HashMap<String, Value>) -> Pin<Box<dyn Future<Output = T> + Send>> + Send + Sync>;

/// A host handler can return diagnostic images on either success or failure.
#[derive(Debug, Default)]
pub struct ToolOutput {
    pub result: String,
    pub is_error: bool,
    pub media: Vec<ToolImage>,
}

impl ToolOutput {
    fn into_frame(self, call_id: &str) -> WsToolCallResult {
        let frame = if self.is_error {
            WsToolCallResult::error(call_id, self.result)
        } else {
            WsToolCallResult::success(call_id, self.result)
        };
        frame.with_media(self.media)
    }
}

/// 工具规格 builder。
#[derive(Debug, Clone)]
pub struct ToolSpec {
    name: String,
    description: String,
    llm_name: Option<String>,
    params: Vec<ToolParam>,
    input_schema: Option<Value>,
}

impl ToolSpec {
    /// 创建工具规格。
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            llm_name: None,
            params: Vec::new(),
            input_schema: None,
        }
    }

    /// 设置 LLM 可见名（可选）。
    pub fn llm_name(mut self, name: impl Into<String>) -> Self {
        self.llm_name = Some(name.into());
        self
    }

    /// Supply a full JSON Schema root object (must declare `type: object`).
    pub fn input_schema(mut self, schema: Value) -> Self {
        self.input_schema = Some(schema);
        self
    }

    /// 添加必填参数。
    pub fn param(
        mut self,
        name: impl Into<String>,
        param_type: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.params.push(ToolParam {
            name: name.into(),
            param_type: param_type.into(),
            description: description.into(),
            default: None,
            required: None,
            items: None,
        });
        self
    }

    /// 添加可选参数（带默认值）。
    pub fn param_optional(
        mut self,
        name: impl Into<String>,
        param_type: impl Into<String>,
        description: impl Into<String>,
        default: impl Into<Value>,
    ) -> Self {
        self.params.push(ToolParam {
            name: name.into(),
            param_type: param_type.into(),
            description: description.into(),
            default: Some(default.into()),
            required: None,
            items: None,
        });
        self
    }

    /// 添加数组参数。
    pub fn param_array(
        mut self,
        name: impl Into<String>,
        items_type: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.params.push(ToolParam {
            name: name.into(),
            param_type: "array".to_owned(),
            description: description.into(),
            default: None,
            required: None,
            items: Some(Value::String(items_type.into())),
        });
        self
    }

    /// 转换为协议模型。
    pub fn to_remote_spec(&self) -> RemoteToolSpec {
        RemoteToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            llm_name: self.llm_name.clone(),
            params: self.params.clone(),
            input_schema: self.input_schema.clone(),
        }
    }
}

/// ToolHost builder。
pub struct ToolHostBuilder {
    host_id: Option<String>,
    client_id: String,
    ws_url: String,
    api_key: Option<String>,
    tools: Vec<(ToolSpec, ToolHandler<ToolOutput>)>,
}

impl ToolHostBuilder {
    /// Publish under a stable namespace across different WS client IDs.
    pub fn host_id(mut self, host_id: impl Into<String>) -> Self {
        self.host_id = Some(host_id.into());
        self
    }

    /// 注册一个工具及其 handler。
    pub fn tool(
        self,
        spec: ToolSpec,
        handler: impl Fn(
            HashMap<String, Value>,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.tool_output(spec, move |args| {
            let task = handler(args);
            async move {
                let result = task.await;
                ToolOutput {
                    is_error: result.is_err(),
                    result: result.unwrap_or_else(|err| err),
                    media: Vec::new(),
                }
            }
        })
    }

    /// Register an asynchronous text and image handler. The host owns the RPC call ID.
    pub fn tool_output<F>(
        mut self,
        spec: ToolSpec,
        handler: impl Fn(HashMap<String, Value>) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = ToolOutput> + Send + 'static,
    {
        self.tools
            .push((spec, Arc::new(move |args| Box::pin(handler(args)))));
        self
    }

    /// 设置 API key。
    pub fn api_key(mut self, key: Option<&str>) -> Self {
        self.api_key = key.map(|k| k.to_owned());
        self
    }

    /// 构建 ToolHost：WS 连接 → 注册工具。失败时断连并返回错误。
    pub async fn build(self) -> Result<ToolHost, ApiClientError> {
        // 1. WS connect with client_id
        let url = ws_url_with_client_id(&self.ws_url, &self.client_id);
        let mut request = url
            .into_client_request()
            .map_err(|e| ApiClientError::Connection(format!("invalid WS URL: {e}")))?;

        if let Some(key) = &self.api_key
            && !key.is_empty()
        {
            request.headers_mut().insert(
                "Authorization",
                format!("Bearer {key}")
                    .parse()
                    .map_err(|_| ApiClientError::Connection("invalid API key chars".into()))?,
            );
        }

        let (ws_stream, _resp) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| ApiClientError::Connection(format!("WS connect failed: {e}")))?;

        let (ws_sink, mut ws_stream_rx) = ws_stream.split();

        // 2. Read ConnectResponse (first frame)
        let first_msg = ws_stream_rx
            .next()
            .await
            .ok_or_else(|| {
                ApiClientError::Connection("gateway closed before ConnectResponse".into())
            })?
            .map_err(|e| ApiClientError::Connection(format!("WS read error: {e}")))?;

        match first_msg {
            Message::Text(text) => {
                // Validate it's a ConnectResponse (has "type": "connected")
                let val: Value = serde_json::from_str(&text)
                    .map_err(|e| ApiClientError::Connection(format!("bad ConnectResponse: {e}")))?;
                if val.get("type").and_then(|t| t.as_str()) != Some("connected") {
                    return Err(ApiClientError::Connection(format!(
                        "unexpected first frame: {text}"
                    )));
                }
            }
            other => {
                return Err(ApiClientError::Connection(format!(
                    "expected ConnectResponse, got: {other:?}"
                )));
            }
        }

        // 3. HTTP register tools
        let http_base = self
            .ws_url
            .replace("ws://", "http://")
            .replace("wss://", "https://");
        // Strip /ws path suffix for HTTP base
        let http_base = http_base.trim_end_matches("/ws");
        let http_client = GatewayClient::new(http_base, self.api_key.as_deref())?;

        let specs: Vec<RemoteToolSpec> =
            self.tools.iter().map(|(s, _)| s.to_remote_spec()).collect();
        if let Err(e) = http_client
            .register_tools(&self.client_id, self.host_id.as_deref(), specs)
            .await
        {
            // Rollback: close WS
            drop(ws_stream_rx);
            return Err(e);
        }

        // 4. Build handler map
        let mut handlers: HashMap<String, ToolHandler<ToolOutput>> = HashMap::new();
        for (spec, handler) in &self.tools {
            handlers.insert(spec.name.clone(), handler.clone());
        }

        tracing::info!(
            client_id = %self.client_id,
            tools = ?handlers.keys().collect::<Vec<_>>(),
            "tool host built and registered"
        );

        Ok(ToolHost {
            client_id: self.client_id,
            ws_sink: Arc::new(Mutex::new(ws_sink)),
            ws_stream: ws_stream_rx,
            handlers,
        })
    }
}

/// 远程工具宿主——持有 WS 连接，服务工具调用。
pub struct ToolHost {
    client_id: String,
    ws_sink: Arc<Mutex<WsSink>>,
    ws_stream: WsStream,
    handlers: HashMap<String, ToolHandler<ToolOutput>>,
}

// Decode only the diagnostic fields. Do not retain or log request arguments.
#[derive(serde::Deserialize)]
struct GatewayNotice {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

impl ToolHost {
    /// 创建 builder。
    pub fn builder(client_id: impl Into<String>, ws_url: impl Into<String>) -> ToolHostBuilder {
        ToolHostBuilder {
            host_id: None,
            client_id: client_id.into(),
            ws_url: ws_url.into(),
            api_key: None,
            tools: Vec::new(),
        }
    }

    /// 返回 client_id。
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Dispatch calls until disconnect. Cancelled handlers are dropped, so they
    /// should release resources even when their future is not polled to completion.
    pub async fn run(mut self) -> Result<(), ApiClientError> {
        let sink = self.ws_sink.clone();
        let handlers = Arc::new(self.handlers);
        let mut tasks = tokio::task::JoinSet::<String>::new();
        let mut pending = HashMap::<String, tokio::task::AbortHandle>::new();

        let outcome = loop {
            let msg_result = tokio::select! {
                Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                    match done {
                        Ok(id) => { pending.remove(&id); }
                        Err(err) => pending.retain(|_, task| task.id() != err.id()),
                    }
                    continue;
                }
                frame = self.ws_stream.next() => match frame {
                    Some(frame) => frame,
                    None => break Ok(()),
                },
            };
            match msg_result {
                Ok(Message::Text(text)) => {
                    if tracing::enabled!(tracing::Level::WARN)
                        && let Ok(notice) = serde_json::from_str::<GatewayNotice>(&text)
                        && notice.kind == "error"
                    {
                        tracing::warn!(detail = ?notice.message, "tool host received gateway error");
                        continue;
                    }
                    // 轻量过滤：先检查 type 字段，避免对事件帧做完整反序列化
                    // 取消帧只含通用 RPC 头。即使参数失真，仍可按原 call_id 回复。
                    let Ok(header) = serde_json::from_str::<crate::models::WsToolCallCancel>(&text)
                    else {
                        continue;
                    };
                    let call_id = header.call_id;
                    if header.frame_type == "tool_call_cancel" {
                        if let Some(task) = pending.remove(&call_id) {
                            task.abort();
                        }
                        continue;
                    }
                    if header.frame_type != "tool_call_request"
                        || call_id.is_empty()
                        || pending.contains_key(&call_id)
                    {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<WsToolCallRequest>(&text) else {
                        let failure = WsToolCallResult::error(
                            &call_id,
                            "Cannot decode tool arguments losslessly. Check object and number precision.".into(),
                        );
                        let frame = Message::Text(serde_json::to_string(&failure)?.into());
                        if let Err(err) = sink.lock().await.send(frame).await {
                            break Err(ApiClientError::Connection(format!(
                                "WS write error: {err}"
                            )));
                        }
                        continue;
                    };
                    let tool_name = request.name;
                    let arguments = request.arguments;
                    let sink = sink.clone();
                    let handlers = handlers.clone();

                    let task = tasks.spawn(async move {
                        let result = if let Some(handler) = handlers.get(&tool_name) {
                            let args = match arguments {
                                Value::Object(map) => map.into_iter().collect(),
                                _ => HashMap::new(),
                            };
                            handler(args).await.into_frame(&call_id)
                        } else {
                            WsToolCallResult::error(&call_id, format!("unknown tool: {tool_name}"))
                        };

                        let json = match result.to_ws_text() {
                            Ok(j) => j,
                            Err(e) => {
                                tracing::error!("failed to serialize tool result: {e}");
                                return call_id;
                            }
                        };
                        let mut sink_guard = sink.lock().await;
                        if let Err(e) = sink_guard.send(Message::Text(json.into())).await {
                            tracing::error!("failed to send tool result: {e}");
                        }
                        call_id
                    });
                    pending.insert(request.call_id, task);
                }
                Ok(Message::Close(frame)) => {
                    tracing::info!("gateway sent close frame: {frame:?}");
                    break Ok(());
                }
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {
                    // tungstenite 内部处理
                }
                Ok(_) => {}
                Err(e) => break Err(ApiClientError::Connection(format!("WS read error: {e}"))),
            }
        };

        // A detached connection aborts every in-flight handler; the gateway
        // already rejected their late replies.
        for task in pending.into_values() {
            task.abort();
        }
        while tasks.join_next().await.is_some() {}
        tracing::info!(client_id = %self.client_id, "tool host disconnected");
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{Duration, timeout};
    use tokio_tungstenite::{WebSocketStream, accept_async, connect_async};

    async fn loopback(builder: ToolHostBuilder) -> (ToolHost, WebSocketStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, gateway) = tokio::join!(connect_async(format!("ws://{address}")), async {
            let (socket, _) = listener.accept().await.unwrap();
            accept_async(socket).await.unwrap()
        });
        let (sink, ws_stream) = client.unwrap().0.split();
        let host = ToolHost {
            client_id: builder.client_id,
            ws_sink: Arc::new(Mutex::new(sink)),
            ws_stream,
            handlers: builder
                .tools
                .into_iter()
                .map(|(spec, f)| (spec.name, f))
                .collect(),
        };
        (host, gateway)
    }

    async fn receive(ws: &mut WebSocketStream<TcpStream>) -> Value {
        let reply = timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("missing tool result")
            .unwrap()
            .unwrap();
        serde_json::from_str(&reply.into_text().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn host_reports_lossy_frames_then_serves_the_next_call() {
        let (host, mut ws) = loopback(
            ToolHost::builder("ordinary", "").tool(ToolSpec::new("enqueue", "enqueue"), |args| {
                Box::pin(async move { Ok(args["bounds"][0].to_string()) })
            }),
        )
        .await;
        let running = tokio::spawn(host.run());
        for frame in [
            "{",
            r#"{"type":"notice","message":"ready"}"#,
            r#"{"type":"tool_call_request"}"#,
        ] {
            ws.send(Message::Text(frame.into())).await.unwrap();
        }
        let calls = include_str!("../../wing/tests/fixtures/wire_remote_numbers.jsonl").lines();
        for (index, frame) in calls.enumerate() {
            ws.send(Message::Text(frame.into())).await.unwrap();
            let reply = receive(&mut ws).await;
            assert_eq!(reply["type"], "tool_call_result");
            assert_eq!(reply["call_id"], "c0de0000000000000000000000000011");
            if index < 2 {
                assert_eq!(reply["is_error"], true);
                assert!(reply["result"].as_str().unwrap().contains("lossless"));
                assert!(!reply.to_string().contains("bounds"));
            } else {
                assert_eq!(reply["is_error"], false);
                assert_eq!(reply["result"], "90.33333333333333");
            }
        }
        ws.send(Message::Text(
            r#"{"type":"tool_call_request","name":"unknown","call_id":"ordinary"}"#.into(),
        ))
        .await
        .unwrap();
        let reply = receive(&mut ws).await;
        assert_eq!(reply["call_id"], "ordinary");
        assert_eq!(reply["is_error"], true);
        assert_eq!(reply["result"], "unknown tool: unknown");
        ws.close(None).await.unwrap();
        running.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn host_checks_registered_arguments_before_dispatch() {
        let (host, mut ws) = loopback(
            ToolHost::builder("ordinary", "").tool(ToolSpec::new("echo", "echo"), |args| {
                Box::pin(async move { Ok(args["x"].to_string()) })
            }),
        )
        .await;
        let running = tokio::spawn(host.run());
        for frame in [
            r#"{"type":"notice","call_id":"other"}"#,
            r#"{"type":"tool_call_request","call_id":"","name":"echo"}"#,
            r#"{"type":"tool_call_request","call_id":"bad","name":"echo","arguments":[]}"#,
        ] {
            ws.send(Message::Text(frame.into())).await.unwrap();
        }
        let reply = receive(&mut ws).await;
        assert_eq!(reply["call_id"], "bad");
        assert_eq!(reply["is_error"], true);
        for (id, number, valid) in [
            ("big", "18446744073709551617", false),
            ("small", "1e-500", false),
            ("overflow", "1e500", false),
            ("max", "18446744073709551615", true),
            ("exact", "90.33333333333333", true),
        ] {
            let frame = format!(
                r#"{{"type":"tool_call_request","name":"echo","call_id":"{id}","arguments":{{"x":{number}}}}}"#
            );
            ws.send(Message::Text(frame.into())).await.unwrap();
            let reply = receive(&mut ws).await;
            assert_eq!(reply["call_id"], id);
            assert_eq!(reply["is_error"], !valid);
            if valid {
                assert_eq!(reply["result"], number);
            } else {
                assert!(reply["result"].as_str().unwrap().contains("lossless"));
            }
        }
        ws.close(None).await.unwrap();
        running.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn host_cancels_only_the_target_and_aborts_remaining_calls_on_close() {
        use tokio::sync::{mpsc, oneshot};
        let (tx, mut started) = mpsc::unbounded_channel();
        let (host, mut ws) = loopback(ToolHost::builder("owner", "").tool(
            ToolSpec::new("hold", "hold"),
            move |_| {
                let (release, wait) = oneshot::channel::<()>();
                tx.send(release).unwrap();
                Box::pin(async move {
                    wait.await.unwrap();
                    Ok("finished".to_owned())
                })
            },
        ))
        .await;
        let running = tokio::spawn(host.run());
        timeout(Duration::from_secs(5), async {
            let mut calls = Vec::new();
            for id in ["cancel", "keep", "disconnect"] {
                let frame = serde_json::json!({
                    "type": "tool_call_request", "name": "hold", "call_id": id, "arguments": {},
                });
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
                calls.push(started.recv().await.unwrap());
            }
            for id in ["missing", "cancel", "cancel"] {
                let frame = serde_json::json!({"type":"tool_call_cancel","call_id":id});
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
            calls[0].closed().await;
            calls.remove(1).send(()).unwrap();
            let reply = receive(&mut ws).await;
            assert_eq!(reply["call_id"], "keep");
            assert_eq!(reply["result"], "finished");
            ws.close(None).await.unwrap();
            running.await.unwrap().unwrap();
            assert!(calls[1].is_closed());
        })
        .await
        .expect("cancel or disconnect left a handler running");
    }

    #[test]
    fn tool_spec_builder_serialization() {
        let spec = ToolSpec::new("Bash", "Execute a shell command")
            .param("command", "string", "The command to execute.")
            .param_optional("timeout", "integer", "Max seconds.", 30);

        let remote = spec.to_remote_spec();
        assert_eq!(remote.name, "Bash");
        assert_eq!(remote.description, "Execute a shell command");
        assert_eq!(remote.params.len(), 2);
        assert_eq!(remote.params[0].name, "command");
        assert_eq!(remote.params[0].param_type, "string");
        assert!(remote.params[0].default.is_none());
        assert_eq!(remote.params[1].name, "timeout");
        assert_eq!(remote.params[1].default, Some(serde_json::json!(30)));
        assert!(remote.input_schema.is_none());

        // JSON round-trip
        let json = serde_json::to_string(&remote).unwrap();
        assert!(json.contains("\"name\":\"Bash\""));
        assert!(json.contains("\"type\":\"string\""));
        // llm_name omitted when None
        assert!(!json.contains("llm_name"));
    }

    #[test]
    fn tool_spec_with_llm_name() {
        let spec = ToolSpec::new("exec", "Run stuff").llm_name("Bash");
        let remote = spec.to_remote_spec();
        assert_eq!(remote.llm_name, Some("Bash".to_owned()));
        let json = serde_json::to_string(&remote).unwrap();
        assert!(json.contains("\"llm_name\":\"Bash\""));
    }

    #[test]
    fn tool_spec_with_full_input_schema_preserves_nested_values() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"limit": {"const": 9007199254740993_u64}},
            "required": ["limit"]
        });
        let remote = ToolSpec::new("queue", "Queue")
            .input_schema(schema.clone())
            .to_remote_spec();
        assert!(remote.params.is_empty());
        assert_eq!(remote.input_schema.as_ref(), Some(&schema));
        let json = serde_json::to_string(&remote).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded["input_schema"], schema);
        assert!(json.contains("9007199254740993"));
    }

    #[test]
    fn ws_tool_call_result_success() {
        let result = WsToolCallResult::success("call_1", "hello world".into());
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], "tool_call_result");
        assert_eq!(json["call_id"], "call_1");
        assert_eq!(json["result"], "hello world");
        assert_eq!(json["is_error"], false);
        assert!(json.get("media").is_none());
    }

    #[test]
    fn ws_tool_call_result_error() {
        let result = WsToolCallResult::error("call_2", "not found".into());
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["is_error"], true);
        assert_eq!(json["result"], "not found");
    }

    #[test]
    fn ws_tool_call_result_media() {
        use crate::models::ToolImage;
        let result =
            WsToolCallResult::error("call_3", "partial".into()).with_media(vec![ToolImage {
                mime: "image/png".into(),
                data: "AQI=".into(),
            }]);
        let wire: Value = serde_json::from_str(&result.to_ws_text().unwrap()).unwrap();
        assert_eq!(wire["call_id"], "call_3");
        assert_eq!(wire["is_error"], true);
        assert_eq!(wire["media"][0]["data"], "AQI=");
        assert_eq!(wire["media"][0]["mime"], "image/png");
    }

    #[test]
    fn ws_tool_call_result_caps_the_serialized_frame() {
        let result = WsToolCallResult::success("call_4", "\n".repeat(8 * 1024 * 1024));
        let text = result.to_ws_text().unwrap();
        assert!(text.len() < 1024);
        let wire: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(wire["call_id"], "call_4");
        assert_eq!(
            wire["result"],
            "remote tool result exceeds the 16777216 byte WebSocket limit"
        );
        assert_eq!(wire["is_error"], true);
        assert!(wire.get("media").is_none());
    }

    #[test]
    fn ws_tool_call_result_preflights_both_media_limits() {
        let image = |data: String| ToolImage {
            mime: "image/png".into(),
            data,
        };
        let send = |media| {
            let frame = WsToolCallResult::success("images", "ok".into()).with_media(media);
            serde_json::from_str::<Value>(&frame.to_ws_text().unwrap()).unwrap()
        };
        let small = image("AA==".into());
        let accepted = send(vec![small.clone(); 8]);
        assert_eq!(accepted["media"].as_array().unwrap().len(), 8);
        let rejected = send(vec![small; 9]);
        assert_eq!(rejected["call_id"], "images");
        assert_eq!(rejected["is_error"], true);
        assert!(rejected.get("media").is_none());
        assert_eq!(
            rejected["result"],
            "invalid remote tool output (expected text and up to 8 images, 8 MiB total)"
        );

        // Two padded blocks total exactly 8 MiB. One extra byte fits the same encoded length.
        let mut block = "AAAA".repeat((4 * 1024 * 1024) / 3);
        block.push_str("AA==");
        let at_limit = send(vec![image(block.clone()); 2]);
        assert_eq!(at_limit["is_error"], false);
        assert_eq!(at_limit["media"].as_array().unwrap().len(), 2);
        let first = image(block.clone());
        block.replace_range(block.len() - 2.., "A=");
        assert_eq!(send(vec![first, image(block)]), rejected);
    }

    #[test]
    fn ws_tool_call_request_deserialization() {
        let json = r#"{"type":"tool_call_request","call_id":"abc","name":"Bash","arguments":{"command":"ls"}}"#;
        let req: WsToolCallRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.frame_type, "tool_call_request");
        assert_eq!(req.call_id, "abc");
        assert_eq!(req.name, "Bash");
        assert_eq!(req.arguments["command"], "ls");
    }

    #[test]
    fn register_tools_request_serialization() {
        let spec = ToolSpec::new("Read", "Read a file").param("path", "string", "File path");
        let mut req = crate::models::RegisterToolsRequest {
            host_id: None,
            tools: vec![spec.to_remote_spec()],
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("host_id").is_none());
        let builder = ToolHost::builder("connection", "ws://localhost/ws").host_id("stable");
        req.host_id = builder.host_id;
        assert_eq!(serde_json::to_value(&req).unwrap()["host_id"], "stable");
        assert_eq!(builder.client_id, "connection");
        assert_eq!(json["tools"][0]["name"], "Read");
        assert_eq!(json["tools"][0]["params"][0]["name"], "path");
    }

    #[test]
    fn ws_url_encodes_client_id() {
        // 安全字符（字母数字 - _ . ~）保持原样
        assert_eq!(
            ws_url_with_client_id("ws://127.0.0.1:32523/ws", "orchestrator-abcd1234"),
            "ws://127.0.0.1:32523/ws?client_id=orchestrator-abcd1234"
        );
        // URI 特殊字符被百分号编码
        assert_eq!(
            ws_url_with_client_id("ws://h/ws", "my host&x=1"),
            "ws://h/ws?client_id=my%20host%26x%3D1"
        );
    }
}
