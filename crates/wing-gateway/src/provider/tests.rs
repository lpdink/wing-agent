use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::post,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};

use crate::boundary::{
    Document,
    config::{AgentTemplate, ModelBinding},
    model::{ContentBlock, ModelContent, ModelMessage, RequestSnapshot, ToolDefinition},
    provider::{ModelFrame, Usage},
    storage::{MediaReader, MediaRef},
};

use super::{wire::Payload, *};

mod attempts;
mod base;
mod database;
mod projection;
mod repair;

const SECRET: &str = "unit-synthetic-credential";
const WAIT: Duration = Duration::from_secs(5);

struct Snap {
    config: Arc<crate::boundary::config::ProviderConfig>,
    effective: Document,
}

impl ConfigSnapshot for Snap {
    fn provider(&self, name: &str) -> Result<Arc<crate::boundary::config::ProviderConfig>> {
        if name == self.config.name {
            Ok(self.config.clone())
        } else {
            Err(GatewayError::new(ErrorKind::NotFound, "unknown provider"))
        }
    }
    fn effective(&self) -> &Document {
        &self.effective
    }
    fn model(&self, _: &str) -> Result<ModelBinding> {
        unreachable!()
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!()
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
}

struct Source(Mutex<Arc<dyn ConfigSnapshot>>);

impl ConfigSource for Source {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn document(value: Value) -> Document {
    value.as_object().unwrap().clone()
}

type Protocol = crate::boundary::config::ProviderProtocol;

fn config(url: &str, protocol: Protocol, options: Value) -> Arc<Snap> {
    Arc::new(Snap {
        config: Arc::new(crate::boundary::config::ProviderConfig {
            name: "test-provider".into(),
            protocol,
            base_url: url.into(),
            api_key: SECRET.into(),
            options: document(options),
        }),
        effective: document(json!({"providers":[{"name":"test-provider"}]})),
    })
}

fn binding(model: &str) -> ModelBinding {
    ModelBinding {
        model_id: Some("alias-selected".into()),
        model_name: model.into(),
        provider_name: "test-provider".into(),
        display_name: Some("display-model".into()),
        vision: true,
        context_window_tokens: 100_000,
        keep_recent_tokens: 5_000,
    }
}

fn user(id: &str, text: &str, media: Vec<MediaRef>) -> ModelMessage {
    ModelMessage {
        uuid: Some(id.into()),
        content: ModelContent::User {
            text: text.into(),
            media,
            origin_session_id: None,
        },
    }
}

fn request(model: &str, messages: Vec<ModelMessage>) -> ModelRequest {
    ModelRequest {
        snapshot: RequestSnapshot {
            messages: messages.into(),
            tools: Arc::new([]),
            cache_parts: Arc::new([]),
        },
        tail: None,
        model: binding(model),
        session_id: Some("affinity-sid".into()),
        media: None,
        thinking: None,
        reasoning_effort: None,
        stream: true,
        cache_probe: true,
    }
}

fn read_tool() -> ToolDefinition {
    ToolDefinition {
        name: "Read".into(),
        namespace: "default".into(),
        llm_name: Some("ReadFile".into()),
        description: "Read test file".into(),
        params: vec![document(
            json!({"name":"path", "type":"string", "description":"file path"}),
        )],
        strict_args: true,
    }
}

fn message(uuid: &str, content: ModelContent) -> ModelMessage {
    ModelMessage {
        uuid: Some(uuid.into()),
        content,
    }
}

fn managed(snapshot: Arc<Snap>) -> Managed<dyn ModelProvider> {
    new(Arc::new(Source(Mutex::new(snapshot)))).unwrap()
}

struct Reply {
    status: u16,
    content_type: &'static str,
    interrupted: bool,
    location: Option<String>,
    chunks: Vec<Bytes>,
    after_first: Option<Arc<Notify>>,
    before_headers: Option<Arc<Notify>>,
}

impl Reply {
    fn sse(chunks: impl IntoIterator<Item = String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            interrupted: false,
            location: None,
            chunks: chunks.into_iter().map(Bytes::from).collect(),
            after_first: None,
            before_headers: None,
        }
    }
    fn interrupted(chunks: impl IntoIterator<Item = String>) -> Self {
        Self {
            interrupted: true,
            ..Self::sse(chunks)
        }
    }

    fn json(data: Value, status: u16) -> Self {
        Self {
            status,
            content_type: "application/json",
            interrupted: false,
            location: None,
            chunks: vec![Bytes::from(data.to_string())],
            after_first: None,
            before_headers: None,
        }
    }
}

struct Request {
    path: String,
    body: Value,
    headers: HeaderMap,
}

#[derive(Clone)]
struct TestState {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: mpsc::Sender<Request>,
}

struct Server {
    address: SocketAddr,
    seen: mpsc::Receiver<Request>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(replies: impl IntoIterator<Item = Reply>) -> Self {
        async fn serve(
            State(state): State<TestState>,
            OriginalUri(path): OriginalUri,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let reply = state
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra provider request");
            state
                .seen
                .send(Request {
                    path: path.to_string(),
                    body,
                    headers,
                })
                .await
                .unwrap();
            if let Some(gate) = reply.before_headers {
                gate.notified().await;
            }
            let body = Body::from_stream(async_stream::stream! {
                for (index, chunk) in reply.chunks.into_iter().enumerate() {
                    if index == 1 && let Some(gate) = &reply.after_first { gate.notified().await; }
                    yield Ok::<_, std::io::Error>(chunk);
                }
                if reply.interrupted {
                    // Flush the emitted prefix before closing the chunked HTTP body.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    yield Err(std::io::Error::other("fixture interrupted response"));
                }
            });
            let mut response = Response::builder();
            if let Some(location) = reply.location {
                response = response.header("location", location);
            }
            response
                .status(StatusCode::from_u16(reply.status).unwrap())
                .header("content-type", reply.content_type)
                .header("x-request-id", "openai-req")
                .header("request-id", "anthropic-req")
                .body(body)
                .unwrap()
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (send, seen) = mpsc::channel(16);
        let state = TestState {
            replies: Arc::new(Mutex::new(replies.into_iter().collect())),
            seen: send,
        };
        let app = Router::new().fallback(post(serve)).with_state(state);
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            seen,
            task,
        }
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
    async fn seen(&mut self) -> Request {
        timeout(WAIT, self.seen.recv()).await.unwrap().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn event(data: Value) -> String {
    format!("data: {data}\n\n")
}
fn delta(data: Value) -> String {
    event(json!({"choices":[{"delta": data}]}))
}
fn stop(reason: &str) -> String {
    event(json!({"choices":[{"finish_reason":reason}]}))
}
fn final_text(text: &str) -> Reply {
    Reply::sse([
        delta(json!({"content":text})),
        stop("stop"),
        "data: [DONE]\n\n".into(),
    ])
}

async fn start(
    provider: &Managed<dyn ModelProvider>,
    request: ModelRequest,
    stop: CancellationToken,
) -> ModelCall {
    provider.port.generate(request, stop).await.unwrap()
}

async fn next(call: &mut ModelCall) -> Option<Result<ModelFrame>> {
    timeout(WAIT, call.frames.next()).await.unwrap()
}

async fn completed(
    call: &mut ModelCall,
) -> (
    Vec<ContentBlock>,
    Usage,
    bool,
    Vec<crate::boundary::model::CachePart>,
) {
    while let Some(frame) = next(call).await {
        if let ModelFrame::Completed {
            blocks,
            usage,
            tool_attempted,
            cache_parts,
        } = frame.unwrap()
        {
            assert!(next(call).await.is_none());
            return (blocks, usage, tool_attempted, cache_parts);
        }
    }
    panic!("missing final model frame");
}

async fn failure(call: &mut ModelCall) -> GatewayError {
    while let Some(frame) = next(call).await {
        match frame {
            Err(error) => {
                assert!(next(call).await.is_none());
                return error;
            }
            Ok(ModelFrame::Completed { .. }) => panic!("unexpected successful completion"),
            _ => (),
        }
    }
    panic!("missing model failure");
}

fn body(payload: &Payload) -> Value {
    serde_json::from_slice(&payload.body).unwrap()
}

#[tokio::test]
async fn openai_live_text_tool_fragments_and_result_replay() {
    let gate = Arc::new(Notify::new());
    let mut first = Reply::sse([
        [
            ": comment\r\nignored\r\n\r\n",
            "data: not-json\r\r",
            &delta(json!({"reasoning_content":"plan"})),
            "data: {\r\ndata: \"choices\":[{\"delta\":{\"content\":\"looking 🦀\"}}]}\r\n\r\n",
        ]
        .concat(),
        delta(
            json!({"tool_calls":[{"index":0,"id":"read-1","function":{"name":"ReadFile","arguments":"{\"pa"}}]}),
        ),
        delta(json!({"tool_calls":[{"index":0,"function":{"arguments":"th\":\"file.txt\"}"}}]})),
        stop("tool_calls"),
        event(
            json!({"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":20}}}),
        ),
        "data: [DONE]\n\n".into(),
    ]);
    first.after_first = Some(gate.clone());
    let mut server = Server::start([first, final_text(" real final \n")]).await;
    let provider = managed(config(
        &server.url("/prefix/v1/"),
        Protocol::OpenAi,
        json!({"max_retries":0, "reasoning_effort":"medium", "extra_body":{"enable_thinking":true,"temperature":0.2}}),
    ));
    let mut req = request("actual-model", vec![user("u", "open it", vec![])]);
    req.snapshot.tools = vec![read_tool()].into();
    req.thinking = Some(false);
    let mut call = start(&provider, req, CancellationToken::new()).await;
    let seen = server.seen().await;
    assert_eq!(seen.path, "/prefix/v1/chat/completions");
    assert_eq!(seen.headers["authorization"], format!("Bearer {SECRET}"));
    assert_eq!(seen.headers["x-dashscope-authtype"], "qwen-oauth");
    assert_eq!(seen.body["model"], "actual-model");
    assert_eq!(seen.body["prompt_cache_key"], "affinity-sid");
    assert_eq!(seen.body["enable_thinking"], false);
    assert_eq!(seen.body["reasoning_effort"], "medium");
    assert_eq!(seen.body["temperature"], 0.2);
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Reasoning(text) if text == "plan")
    );
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Text(text) if text == "looking 🦀")
    );
    assert_eq!(call.progress.snapshot().blocks.len(), 2);
    gate.notify_one();
    let mut fragments = String::new();
    let blocks = loop {
        match next(&mut call).await.unwrap().unwrap() {
            ModelFrame::ToolDelta(delta) => {
                assert_eq!(delta.id, "read-1");
                fragments.push_str(&delta.args_fragment);
            }
            ModelFrame::Usage(usage) => assert_eq!(usage.cached_tokens, 20),
            ModelFrame::Completed {
                blocks,
                usage,
                tool_attempted,
                cache_parts,
            } => {
                assert!(tool_attempted);
                assert_eq!(
                    (
                        usage.prompt_tokens,
                        usage.completion_tokens,
                        usage.cached_tokens
                    ),
                    (100, 7, 20)
                );
                assert_eq!(usage.request_id, "openai-req");
                assert_eq!(usage.stop_reason.as_deref(), Some("tool_calls"));
                assert!(usage.first_chunk_rt_ms > 0.0 && usage.tokens_per_sec > 0.0);
                assert_eq!(
                    cache_parts
                        .iter()
                        .map(|part| part.label.as_str())
                        .collect::<Vec<_>>(),
                    ["system:wire", "tools:ReadFile", "history:u:user"]
                );
                break blocks;
            }
            _ => panic!("unexpected output"),
        }
    };
    assert!(next(&mut call).await.is_none());
    assert_eq!(fragments, r#"{"path":"file.txt"}"#);
    let ContentBlock::ToolUse(tool) = &blocks[2] else {
        panic!("missing tool call")
    };
    assert_eq!(tool.arguments["path"], "file.txt");
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(tool.arguments["path"].as_str().unwrap());
    tokio::fs::write(&file, "file contents").await.unwrap();
    let text = tokio::fs::read_to_string(&file).await.unwrap();
    let id = tool.id.clone();
    let mut req = request(
        "actual-model",
        vec![
            user("u", "open it", vec![]),
            message("a", ModelContent::Assistant(blocks)),
            message(
                "t",
                ModelContent::Tool {
                    tool_call_id: id,
                    text,
                    media: vec![],
                },
            ),
        ],
    );
    req.snapshot.tools = vec![read_tool()].into();
    let mut call = start(&provider, req, CancellationToken::new()).await;
    let (blocks, _, _, _) = completed(&mut call).await;
    assert!(matches!(&blocks[0], ContentBlock::Text(text) if text == " real final \n"));
    let request = server.seen().await;
    assert_eq!(
        request.body["messages"][1]["tool_calls"][0]["function"]["arguments"],
        r#"{"path": "file.txt"}"#
    );
    assert_eq!(request.body["messages"][2]["tool_call_id"], "read-1");
    assert_eq!(
        request.body["messages"][2]["content"][0]["text"],
        "file contents"
    );
    provider.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn anthropic_interleaved_fragments_signature_and_sync_usage() {
    let first = Reply::sse([
        event(
            json!({"type":"message_start","message":{"usage":{"input_tokens":11,"cache_creation_input_tokens":9,"cache_read_input_tokens":20}}}),
        ),
        event(
            json!({"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"one","name":"ReadFile"}}),
        ),
        event(
            json!({"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"[]"}}),
        ),
        event(json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking"}})),
        event(
            json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"thinking "}}),
        ),
        event(
            json!({"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"opaque"}}),
        ),
        event(
            json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":"leading "}}),
        ),
        event(
            json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"ab"}}),
        ),
        event(
            json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"trailing"}}),
        ),
        event(json!({"type":"content_block_stop","index":4})),
        event(
            json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"cd"}}),
        ),
        event(
            json!({"type":"content_block_start","index":5,"content_block":{"type":"tool_use","id":"two","name":"ReadFile","input":{"path":"already-here"}}}),
        ),
        event(json!({"type":"content_block_stop","index":5})),
        event(
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":12,"output_tokens":8}}),
        ),
        event(json!({"type":"message_stop"})),
    ]);
    let second = Reply::json(
        json!({"content":[{"type":"thinking","thinking":"   "},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":" summary "},{"type":"server_tool_use"},{"type":"tool_use","input":{"a":true}}],"stop_reason":"end_turn","usage":{"input_tokens":17,"cache_read_input_tokens":40,"cache_creation_input_tokens":2,"output_tokens":5}}),
        200,
    );
    let mut server = Server::start([first, second]).await;
    let config = config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"extra_body":{"thinking":{"type":"enabled","budget_tokens":3210}},"max_tokens":8192}),
    );
    let provider = managed(config);
    let mut req = request(
        "anthropic",
        vec![
            message("s", ModelContent::System("policy".into())),
            user("u", "go", vec![]),
        ],
    );
    req.snapshot.tools = vec![read_tool()].into();
    let mut call = start(&provider, req, CancellationToken::new()).await;
    let (blocks, usage, tools, _) = completed(&mut call).await;
    assert!(tools);
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.cached_tokens
        ),
        (41, 8, 20)
    );
    assert_eq!(usage.request_id, "anthropic-req");
    assert_eq!(usage.stop_reason.as_deref(), Some("tool_use"));
    assert!(
        matches!(&blocks[0], ContentBlock::Thinking { text, signature:Some(signature), redacted:false } if text == "thinking " && signature == "abcd")
    );
    assert!(
        matches!(&blocks[1], ContentBlock::Thinking { signature:Some(signature), redacted:true, .. } if signature == "opaque")
    );
    assert!(matches!(&blocks[2], ContentBlock::Text(text) if text == "leading trailing"));
    assert!(
        matches!(&blocks[3], ContentBlock::ToolUse(tool) if tool.id == "one" && tool.arguments_error.as_ref().unwrap().contains("JSON object"))
    );
    assert!(
        matches!(&blocks[4], ContentBlock::ToolUse(tool) if tool.arguments["path"] == "already-here")
    );
    let seen = server.seen().await;
    assert_eq!(seen.path, "/v1/messages");
    assert_eq!(seen.headers["x-api-key"], SECRET);
    assert_eq!(
        seen.headers["anthropic-beta"],
        "interleaved-thinking-2025-05-14"
    );
    assert_eq!(seen.body["system"][0]["text"], "policy");
    assert_eq!(seen.body["thinking"]["budget_tokens"], 3210);
    assert_eq!(seen.body["max_tokens"], 8192);
    let mut req = request(
        "anthropic",
        vec![
            user("u", "go", vec![]),
            message("a", ModelContent::Assistant(blocks)),
        ],
    );
    req.thinking = Some(false);
    req.stream = false;
    req.tail = Some(user("tail", "summarize", vec![]));
    let mut call = start(&provider, req, CancellationToken::new()).await;
    let (blocks, usage, tools, _) = completed(&mut call).await;
    assert_eq!(blocks.len(), 3);
    assert!(tools);
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.cached_tokens
        ),
        (59, 5, 40)
    );
    assert!(usage.first_chunk_rt_ms > 0.0);
    let second = server.seen().await;
    assert!(!second.headers.contains_key("anthropic-beta"));
    assert_eq!(second.body["thinking"], json!({"type":"disabled"}));
    assert_eq!(
        second.body["messages"][1]["content"][0]["signature"],
        "abcd"
    );
    assert_eq!(second.body["messages"][1]["content"][1]["data"], "opaque");
    assert_eq!(
        second.body["messages"][2]["content"][0]["text"],
        "summarize"
    );
    assert!(second.body.get("prompt_cache_key").is_none());
    provider.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn midstream_cancellation_preserves_snapshot_and_releases_connection() {
    let first = [
        delta(json!({"content":"keep"})),
        delta(
            json!({"tool_calls":[{"id":"call","function":{"name":"ReadFile","arguments":"{\"p"}}]}),
        ),
    ]
    .concat();
    let mut stalled = Reply::sse([first, "data: [DONE]\n\n".into()]);
    stalled.after_first = Some(Arc::new(Notify::new()));
    let mut server = Server::start([stalled, final_text("next")]).await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1, "max_retries":0}),
    ));
    let cancel = CancellationToken::new();
    let mut call = start(&provider, request("cancel", vec![]), cancel.clone()).await;
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Text(text) if text == "keep")
    );
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::ToolDelta(delta) if !delta.is_final)
    );
    let mut queued = start(
        &provider,
        request("queued", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(server.seen().await.body["model"], "cancel");
    assert!(server.seen.try_recv().is_err());
    cancel.cancel();
    assert_eq!(failure(&mut call).await.kind, ErrorKind::Cancelled);
    let snap = call.progress.snapshot();
    assert_eq!(snap.unfinished_tool_calls, 1);
    assert_eq!(snap.pending_tools[0].args_fragment, r#"{"p"#);
    assert!(matches!(&snap.blocks[0], ContentBlock::Text(text) if text == "keep"));
    assert_eq!(server.seen().await.body["model"], "queued");
    assert!(
        matches!(&completed(&mut queued).await.0[0], ContentBlock::Text(text) if text == "next")
    );
    assert_eq!(
        provider
            .port
            .generate(request("cancelled", vec![]), cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
    provider.shutdown.shutdown().await.unwrap();
    assert_eq!(
        provider
            .port
            .generate(request("closed", vec![]), CancellationToken::new())
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn retry_resets_progress_after_partial_stream_and_reports_terminal_errors() {
    let mut broken = Reply::interrupted([
        delta(json!({"content":"discarded"})),
        ": interrupted after first delta\n\n".into(),
    ]);
    let broken_gate = Arc::new(Notify::new());
    broken.after_first = Some(broken_gate.clone());
    let second_gate = Arc::new(Notify::new());
    let mut good = final_text("recovered");
    good.before_headers = Some(second_gate.clone());
    let mut server = Server::start([
        broken,
        good,
        Reply::json(
            json!({"error":{"message":format!("model not found {SECRET}")}}),
            400,
        ),
    ])
    .await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":1,"max_retry_delay":0.01}),
    ));
    let mut call = start(
        &provider,
        request("retry", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Text(text) if text == "discarded")
    );
    assert_eq!(call.progress.snapshot().blocks.len(), 1);
    broken_gate.notify_one();
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(2)
    ));
    let progress = call.progress.snapshot();
    assert_eq!(progress.attempt, Some(2));
    assert!(progress.blocks.is_empty());
    second_gate.notify_one();
    assert!(
        matches!(&completed(&mut call).await.0[0], ContentBlock::Text(text) if text == "recovered")
    );
    let first = server.seen().await;
    let second = server.seen().await;
    assert_eq!(first.body, second.body);
    let mut call = start(
        &provider,
        request("unknown", vec![]),
        CancellationToken::new(),
    )
    .await;
    let error = failure(&mut call).await;
    assert!(
        error.detail.contains("400")
            && error.detail.contains("model not found")
            && !error.detail.contains(SECRET)
    );
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    assert_eq!(server.seen().await.body["model"], "unknown");
    assert!(server.seen.try_recv().is_err());
}

#[tokio::test]
async fn reload_isolates_live_transports_and_shutdown_joins_unread_calls() {
    let gate = Arc::new(Notify::new());
    let mut waiting = final_text("old");
    waiting.before_headers = Some(gate.clone());
    let mut old = Server::start([waiting]).await;
    let mut stuck = final_text("stalled");
    stuck.before_headers = Some(Arc::new(Notify::new()));
    let mut latest = Server::start([final_text("new"), stuck]).await;
    let source = Arc::new(Source(Mutex::new(config(
        &old.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1}),
    ))));
    let provider = new(source.clone()).unwrap();
    let mut old_call = start(&provider, request("old", vec![]), CancellationToken::new()).await;
    assert_eq!(old.seen().await.body["model"], "old");
    *source.0.lock().unwrap() = config(
        &latest.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1}),
    );
    let mut new_call = start(&provider, request("new", vec![]), CancellationToken::new()).await;
    assert!(
        matches!(&completed(&mut new_call).await.0[0], ContentBlock::Text(text) if text == "new")
    );
    assert_eq!(latest.seen().await.body["model"], "new");
    gate.notify_one();
    assert!(
        matches!(&completed(&mut old_call).await.0[0], ContentBlock::Text(text) if text == "old")
    );
    let mut hanging = start(
        &provider,
        request("shutdown", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(latest.seen().await.body["model"], "shutdown");
    timeout(WAIT, provider.shutdown.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failure(&mut hanging).await.kind, ErrorKind::Cancelled);
    provider.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn timeout_and_missing_terminal_stream_failure() {
    let mut header = final_text("past deadline");
    header.before_headers = Some(Arc::new(Notify::new()));
    let mut sync = Reply::json(json!({"choices":[{"message":{"content":"never"}}]}), 200);
    sync.before_headers = Some(Arc::new(Notify::new()));
    let mut server = Server::start([
        header,
        sync,
        Reply::sse([event(
            json!({"type":"content_block_start","content_block":{"type":"text"}}),
        )]),
    ])
    .await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":0,"timeout_first_chunk":0.1,"timeout_total":0.1}),
    ));
    let mut call = start(
        &provider,
        request("header", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(failure(&mut call).await.kind, ErrorKind::TimedOut);
    server.seen().await;
    let mut req = request("sync", vec![]);
    req.stream = false;
    let mut call = start(&provider, req, CancellationToken::new()).await;
    assert!(failure(&mut call).await.detail.contains("total timeout"));
    server.seen().await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_retries":0}),
    ));
    let mut call = start(
        &provider,
        request("truncated", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(failure(&mut call).await.detail.contains("terminal event"));
    server.seen().await;
}

#[tokio::test]
async fn openai_sync_and_stream_argument_failures_keep_the_tool_result_path() {
    let sync = Reply::json(
        json!({
            "choices":[{"finish_reason":"length","message":{"content":"raw ","reasoning_content":"r","function_call":{},"tool_calls":[
                {"id":"empty","function":{"name":"ReadFile","arguments":" "}},
                {"id":"broken","function":{"name":"ReadFile","arguments":"{\"x\":}"}},
                {"id":"utf8","function":{"name":"ReadFile","arguments":r#"{"x":"\udc00"}"#}}
            ]}}], "usage":{"prompt_tokens":22,"completion_tokens":3,"prompt_tokens_details":null}
        }),
        200,
    );
    let streaming = Reply::sse([
        "\u{feff}: preface\r\n\r\n".into(),
        delta(
            json!({"tool_calls":[{"index":0,"function":{"name":"ReadFile","arguments":"{}"}},{"index":2,"id":"no-args","function":{"name":"ReadFile"}}]}),
        ),
        stop("tool_calls"),
    ]);
    let mut server = Server::start([sync, streaming]).await;
    let mut first = config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":null,"max_retries":0}),
    );
    Arc::get_mut(&mut first).unwrap().effective =
        document(json!({"user_agent":{"preset":"opencode"}}));
    let managed = managed(first);
    let mut req = request("sync", vec![]);
    req.stream = false;
    let mut call = start(&managed, req, CancellationToken::new()).await;
    let (blocks, usage, tools, _) = completed(&mut call).await;
    assert!(tools);
    assert_eq!(usage.stop_reason.as_deref(), Some("length"));
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.cached_tokens
        ),
        (22, 3, 0)
    );
    assert!(
        server.seen().await.headers["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("opencode/")
    );
    assert!(matches!(&blocks[2], ContentBlock::ToolUse(tool) if tool.arguments_error.is_none()));
    assert!(
        matches!(&blocks[3], ContentBlock::ToolUse(tool) if tool.arguments_error.as_ref().unwrap().contains("Invalid JSON"))
    );
    assert!(
        matches!(&blocks[4], ContentBlock::ToolUse(tool) if tool.arguments_error.as_ref().unwrap().contains("valid UTF-8"))
    );
    let mut call = start(
        &managed,
        request("stream", vec![]),
        CancellationToken::new(),
    )
    .await;
    let (blocks, _, tools, _) = completed(&mut call).await;
    assert!(tools);
    assert!(
        matches!(blocks.as_slice(), [ContentBlock::ToolUse(tool)] if tool.id == "no-args" && tool.arguments_error.is_none())
    );
    assert_eq!(call.progress.snapshot().unfinished_tool_calls, 0);
}

#[tokio::test]
async fn decoding_limits_and_upstream_failures_are_visible_without_raw_credentials() {
    let invalid_sync = Reply {
        chunks: vec![Bytes::from_static(b"not-json")],
        ..Reply::json(json!(null), 200)
    };
    let giant = "x".repeat(4 << 20);
    let mut reply = final_text("unused");
    reply.chunks = vec![format!("data: {giant}\n").into()];
    let event_limit = Reply::sse([format!(
        "data: {}\ndata: {}\n\n",
        &giant[..(3 << 20)],
        &giant[..(2 << 20)]
    )]);
    let mut server = Server::start([
        Reply::json(json!({"error":{"message":SECRET}}), 500),
        Reply::json(json!({"error":{"message":SECRET}}), 408),
        invalid_sync,
        Reply::json(json!([]), 200),
        Reply::sse(["event: error\ndata: invalid\n\n".into()]),
        reply,
        event_limit,
    ])
    .await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    ));
    for (stream, needle, kind) in [
        (true, "500", ErrorKind::Unavailable),
        (true, "408", ErrorKind::TimedOut),
        (false, "invalid upstream JSON", ErrorKind::Unavailable),
        (false, "invalid upstream JSON", ErrorKind::Unavailable),
        (true, "model error event", ErrorKind::Unavailable),
        (true, "line exceeds", ErrorKind::Unavailable),
        (true, "event exceeds", ErrorKind::Unavailable),
    ] {
        let mut req = request("case", vec![]);
        req.stream = stream;
        let mut call = start(&provider, req, CancellationToken::new()).await;
        let error = failure(&mut call).await;
        assert!(
            error.detail.contains(needle) && !error.detail.contains(SECRET),
            "{error}"
        );
        assert_eq!(error.kind, kind);
        assert_eq!(call.progress.snapshot().attempt, Some(1));
        server.seen().await;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let provider = managed(config(
        &format!("http://{address}/v1?secret={SECRET}"),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    ));
    let mut call = start(
        &provider,
        request("connection", vec![]),
        CancellationToken::new(),
    )
    .await;
    let error = failure(&mut call).await;
    assert!(error.detail.contains("connect") && !error.detail.contains(SECRET));
}

#[tokio::test]
async fn invalid_transport_and_pool_saturation_fail_at_admission() {
    let options = json!({"max_connections":1,"max_retries":0,"timeout_first_chunk":0.15});
    for (address, options, field) in [
        ("file:///tmp/invalid", options.clone(), "base_url"),
        ("http://user:private@127.0.0.1", options.clone(), "base_url"),
        (
            "http://127.0.0.1",
            json!({"max_connections":0}),
            "max_connections",
        ),
        (
            "http://127.0.0.1",
            json!({"timeout_total":1e15}),
            "timeout_total",
        ),
        (
            "http://127.0.0.1",
            json!({"max_retries":100_000_000_000i64}),
            "max_retries",
        ),
    ] {
        let provider = managed(config(address, Protocol::OpenAi, options));
        let err = provider
            .port
            .generate(request("invalid", vec![]), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.detail.contains(field) && !err.detail.contains("private"));
    }
    let mut stalled = final_text("past deadline");
    stalled.after_first = Some(Arc::new(Notify::new()));
    let mut server = Server::start([stalled]).await;
    let provider = managed(config(&server.url("/v1"), Protocol::OpenAi, options));
    let intr = CancellationToken::new();
    let mut first = start(&provider, request("first", vec![]), intr.clone()).await;
    assert!(matches!(
        next(&mut first).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(matches!(
        next(&mut first).await.unwrap().unwrap(),
        ModelFrame::Text(_)
    ));
    server.seen().await;
    let mut second = start(
        &provider,
        request("second", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(failure(&mut second).await.kind, ErrorKind::TimedOut);
    assert!(server.seen.try_recv().is_err());
    intr.cancel();
    assert_eq!(failure(&mut first).await.kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn provider_rejects_type_confusion_and_out_of_range_integers_at_tool_finality() {
    let large = "18446744073709551617";
    let open_call = |index, id: &str, arguments: Value| json!({"index":index,"id":id,"function":{"name":"OptionalTool","arguments":arguments}});
    let large_json = format!(r#"{{"nested":[{large}]}}"#);
    let valid_json = r#"{"integer":18446744073709551615,"string":"\"18446744073709551617","float":1.8446744e19}"#;
    let openai = Reply::sse([
        delta(json!({"tool_calls":[
            open_call(0,"type",json!([])), open_call(1,"large",json!(large_json)),
            open_call(2,"empty",Value::Null), open_call(3,"precise",json!(valid_json))
        ]})),
        delta(json!({"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]})),
        stop("tool_calls"),
        "data: [DONE]\n\n".into(),
    ]);
    let openai_sync = Reply::json(
        json!({"choices":[{"message":{"tool_calls":[open_call(0,"type",json!({})),open_call(1,"large",json!(r#"{"x":-9223372036854775809}"#))]}}]}),
        200,
    );
    let anthropic_start = |index, id, input: Value| {
        event(
            json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":"OptionalTool","input":input}}),
        )
    };
    let anthropic_stop = |index| event(json!({"type":"content_block_stop","index":index}));
    let anthropic = Reply::sse([
        anthropic_start(0, "type", json!([1])),
        event(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        ),
        anthropic_stop(0),
        format!(
            "data: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"large\",\"name\":\"OptionalTool\",\"input\":{{\"nested\":[{large}]}}}}}}\n\n"
        ),
        anthropic_stop(1),
        anthropic_start(2, "empty", Value::Null),
        anthropic_stop(2),
        anthropic_start(
            3,
            "precise",
            json!({"integer":u64::MAX,"float":1.8446744e19}),
        ),
        anthropic_stop(3),
        anthropic_start(4, "fragment", json!({})),
        event(
            json!({"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":true}}),
        ),
        anthropic_stop(4),
        event(json!({"type":"message_stop"})),
    ]);
    let anthropic_sync = Reply {
        chunks: vec![Bytes::from(format!(
            r#"{{"content":[{{"type":"tool_use","id":"type","name":"OptionalTool","input":true}},{{"type":"tool_use","id":"large","name":"OptionalTool","input":{{"integer":{large}}}}}]}}"#
        ))],
        ..Reply::json(json!(null), 200)
    };
    let mut server = Server::start([openai, openai_sync, anthropic, anthropic_sync]).await;
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        let provider = managed(config(&server.url(""), protocol, json!({"max_retries":0})));
        for stream in [true, false] {
            let mut req = request("types", vec![]);
            req.stream = stream;
            let mut call = start(&provider, req, CancellationToken::new()).await;
            let (blocks, _, _, _) = completed(&mut call).await;
            let tools: Vec<_> = blocks
                .iter()
                .map(|block| match block {
                    ContentBlock::ToolUse(tool) => tool,
                    _ => panic!("unexpected block"),
                })
                .collect();
            assert_eq!(tools[0].id, "type");
            assert!(tools[0].arguments.is_empty() && tools[0].arguments_error.is_some());
            assert_eq!(tools[1].id, "large");
            assert!(
                tools[1].arguments.is_empty()
                    && tools[1]
                        .arguments_error
                        .as_ref()
                        .unwrap()
                        .contains("64-bit")
            );
            if stream {
                assert!(tools[2].arguments.is_empty() && tools[2].arguments_error.is_none());
                assert_eq!(tools[3].arguments["integer"].as_u64(), Some(u64::MAX));
                assert_eq!(tools[3].arguments["float"].as_f64(), Some(1.8446744e19));
                assert!(tools[3].arguments_error.is_none());
                if protocol == Protocol::Anthropic {
                    assert!(
                        tools[4]
                            .arguments_error
                            .as_ref()
                            .unwrap()
                            .contains("JSON string")
                    );
                }
            }
            assert_eq!(call.progress.snapshot().unfinished_tool_calls, 0);
            server.seen().await;
        }
    }
}

#[tokio::test]
async fn provider_uses_generation_eof_class_and_preserves_nonempty_usage() {
    let broken = Reply::sse([
        event(
            json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"not-authoritative","name":"ReadFile"}}),
        ),
        event(json!({"type":"content_block_stop"})),
    ]);
    let sync = Reply::json(
        json!({"error":{"type":"authentication_error","message":SECRET}}),
        401,
    );
    let mut discarded = delta(json!({"content":"prior attempt"}));
    discarded += &event(json!({"usage":{"prompt_tokens":100}}));
    let usage = Reply::sse([
        delta(json!({"content":"kept"})),
        event(
            json!({"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":60}}}),
        ),
        event(json!({"usage":{}})),
        event(json!({"usage":{"completion_tokens":8}})),
        stop("length"),
        "data: [DONE]\n\n".into(),
    ]);
    let mut server = Server::start([
        broken,
        sync,
        usage,
        Reply::interrupted([discarded]),
        final_text("new"),
    ])
    .await;
    let stop = CancellationToken::new();
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_retries":10, "max_retry_delay":0}),
    ));
    let mut call = start(&provider, request("generation", vec![]), stop.clone()).await;
    assert!(is_incomplete_generation(&failure(&mut call).await));
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    server.seen().await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":10, "max_retry_delay":0}),
    ));
    let mut req = request("sync", vec![]);
    req.stream = false;
    let mut call = start(&provider, req, stop.clone()).await;
    let error = failure(&mut call).await;
    assert!(error.detail.contains("authentication rejected") && !error.detail.contains(SECRET));
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    server.seen().await;
    let mut call = start(&provider, request("usage", vec![]), stop.clone()).await;
    let mut usage_frames = Vec::new();
    while let Some(frame) = next(&mut call).await {
        match frame.unwrap() {
            ModelFrame::Usage(usage) => usage_frames.push(usage),
            ModelFrame::Completed { usage, .. } => {
                assert_eq!(
                    (
                        usage.prompt_tokens,
                        usage.completion_tokens,
                        usage.cached_tokens
                    ),
                    (100, 8, 60)
                );
                assert_eq!(usage.stop_reason.as_deref(), Some("length"));
            }
            _ => (),
        }
    }
    assert_eq!(usage_frames.len(), 2);
    server.seen().await;
    let mut call = start(&provider, request("retry", vec![]), stop).await;
    let (_, usage, _, _) = completed(&mut call).await;
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.cached_tokens
        ),
        (0, 0, 0)
    );
    assert_eq!(call.progress.snapshot().attempt, Some(2));
}

fn bounded_test_provider(
    snap: Arc<Snap>,
    call_slots: usize,
    request_units: usize,
    response_units: usize,
) -> Managed<dyn ModelProvider> {
    let mut provider = Provider::make(
        Some(Arc::new(Source(Mutex::new(snap)))),
        Registry::default(),
        None,
    );
    provider.admission = Arc::new(Semaphore::new(call_slots));
    provider.preparation = Arc::new(Semaphore::new(2));
    provider.media_load = Arc::new(Semaphore::new(2));
    provider.outgoing_bytes = Arc::new(Semaphore::new(request_units));
    provider.incoming_bytes = Arc::new(Semaphore::new(response_units));
    Arc::new(provider).managed()
}

#[tokio::test]
async fn provider_response_budget_rejects_parallel_large_bodies_and_releases_on_cancel() {
    let hold = Arc::new(Notify::new());
    let mut stalled = final_text(&"s".repeat(9000));
    stalled.after_first = Some(hold);
    let full = || {
        Reply::json(
            json!({"choices":[{"message":{"content":"u".repeat(9000)}}]}),
            200,
        )
    };
    let mut server = Server::start([
        stalled,
        full(),
        final_text("independent"),
        full(),
        final_text(&"v".repeat(9000)),
        final_text("after drop"),
    ])
    .await;
    let provider = bounded_test_provider(
        config(
            &server.url("/v1"),
            Protocol::OpenAi,
            json!({"max_retries":0}),
        ),
        16,
        16,
        3,
    );
    let token = CancellationToken::new();
    let stop = token.child_token();
    let mut active = start(&provider, request("stream", vec![]), stop.clone()).await;
    assert!(matches!(
        next(&mut active).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut active).await.unwrap().unwrap(), ModelFrame::Text(text) if text.len() == 9000)
    );
    server.seen().await;
    let sync = || {
        let mut request = request("sync", vec![]);
        request.stream = false;
        request
    };
    let mut other = start(&provider, sync(), token.clone()).await;
    assert_eq!(failure(&mut other).await.kind, ErrorKind::Overloaded);
    server.seen().await;
    drop(other);
    let mut probe = start(&provider, request("small", vec![]), token.clone()).await;
    assert!(
        matches!(&completed(&mut probe).await.0[0], ContentBlock::Text(text) if text == "independent")
    );
    server.seen().await;
    drop(probe);
    let snap = interrupt_snapshot(&mut active, &stop).await.unwrap();
    assert!(matches!(&snap.blocks[0], ContentBlock::Text(text) if text.len() == 9000));
    drop(active);
    let mut other = start(&provider, sync(), token.clone()).await;
    assert!(
        matches!(&completed(&mut other).await.0[0], ContentBlock::Text(text) if text.len() == 9000)
    );
    server.seen().await;
    let mut blocked = start(&provider, request("large-stream", vec![]), token.clone()).await;
    assert_eq!(failure(&mut blocked).await.kind, ErrorKind::Overloaded);
    server.seen().await;
    drop((other, blocked));
    let mut last = start(&provider, request("after drop", vec![]), token).await;
    assert!(
        matches!(&completed(&mut last).await.0[0], ContentBlock::Text(text) if text == "after drop")
    );
}

#[tokio::test]
async fn provider_consumer_cut_and_cancellation_settle_a_full_frame_queue() {
    let gate = Arc::new(Notify::new());
    let first = delta(json!({"reasoning_content":"R","content":"first"}));
    let mut chunks = vec![first];
    chunks.extend((0..20).map(|index| delta(json!({"content":format!("|{index}|" )}))));
    chunks.push(stop("stop"));
    let mut reply = Reply::sse(chunks);
    reply.after_first = Some(gate.clone());
    let mut server = Server::start([reply, final_text("after-cancel")]).await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1,"max_retries":0}),
    ));
    let stop = CancellationToken::new();
    let mut call = start(&provider, request("backlog", vec![]), stop.clone()).await;
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Reasoning(reasoning) if reasoning == "R")
    );
    assert!(
        matches!(&call.progress.snapshot().blocks[1], ContentBlock::Text(text) if text == "first")
    );
    // A subscriber at the owner's consumed cut has seen reasoning only.
    let mut owner_text = String::new();
    if let ModelFrame::Text(delta) = next(&mut call).await.unwrap().unwrap() {
        owner_text.push_str(&delta);
    }
    assert_eq!(owner_text, "first");
    gate.notify_one();
    timeout(WAIT, async {
        loop {
            if matches!(&call.progress.snapshot().blocks[1], ContentBlock::Text(text) if text.contains("|8|")) { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    let stable = timeout(WAIT, interrupt_snapshot(&mut call, &stop))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stable.attempt, Some(1));
    assert!(
        matches!(&stable.blocks[1], ContentBlock::Text(text) if text.contains("|8|") && !text.contains("|19|"))
    );
    assert_eq!(
        format!("{:?}", stable.blocks),
        format!("{:?}", call.progress.snapshot().blocks)
    );
    assert!(next(&mut call).await.is_none());
    assert_eq!(server.seen().await.body["model"], "backlog");
    let mut call = start(
        &provider,
        request("light", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(&completed(&mut call).await.0[0], ContentBlock::Text(text) if text == "after-cancel")
    );
}

#[tokio::test]
async fn provider_cancel_during_retry_backoff_and_after_large_tool_finality() {
    let gate = Arc::new(Notify::new());
    let arm = Reply::interrupted([delta(json!({"content":"partial"}))]);
    let tool_json = json!({"payload":"x".repeat(50_000)}).to_string();
    let mut eventual = Reply::sse([
        [delta(json!({"tool_calls":[{"id":"tool","function":{"name":"ReadFile","arguments":tool_json}}]})), stop("tool_calls")].concat(),
        "data: [DONE]\n\n".into(),
    ]);
    eventual.after_first = Some(gate);
    let mut server = Server::start([arm, eventual]).await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1,"max_retries":2,"max_retry_delay":3}),
    ));
    let stop = CancellationToken::new();
    let mut call = start(&provider, request("backoff", vec![]), stop.clone()).await;
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(matches!(
        next(&mut call).await.unwrap().unwrap(),
        ModelFrame::Text(_)
    ));
    assert!(
        timeout(Duration::from_millis(30), call.frames.next())
            .await
            .is_err()
    );
    let settled = interrupt_snapshot(&mut call, &stop).await.unwrap();
    assert_eq!(settled.attempt, Some(1));
    assert!(matches!(&settled.blocks[0], ContentBlock::Text(text) if text == "partial"));
    server.seen().await;
    assert!(server.seen.try_recv().is_err());

    let stop = CancellationToken::new();
    let mut call = start(&provider, request("large tool", vec![]), stop.clone()).await;
    loop {
        if let ModelFrame::ToolDelta(frame) = next(&mut call).await.unwrap().unwrap()
            && frame.is_final
        {
            break;
        }
    }
    let stable = interrupt_snapshot(&mut call, &stop).await.unwrap();
    assert_eq!(stable.unfinished_tool_calls, 0);
    assert!(
        matches!(stable.blocks.as_slice(), [ContentBlock::ToolUse(tool)] if tool.arguments["payload"].as_str().unwrap().len() == 50_000)
    );
    assert!(next(&mut call).await.is_none());
    server.seen().await;
}

#[tokio::test]
async fn provider_admission_bounds_calls_and_outgoing_bodies() {
    let mut waiting = final_text("held");
    waiting.before_headers = Some(Arc::new(Notify::new()));
    let mut server = Server::start([waiting, final_text("available")]).await;
    let provider = bounded_test_provider(
        config(
            &server.url("/v1"),
            Protocol::OpenAi,
            json!({"max_retries":0}),
        ),
        1,
        1,
        16,
    );
    let token = CancellationToken::new();
    let mut large = start(
        &provider,
        request(
            "oversize",
            vec![user("u", &"a".repeat(budget::UNIT), vec![])],
        ),
        token.clone(),
    )
    .await;
    let error = failure(&mut large).await;
    assert_eq!(error.kind, ErrorKind::Overloaded);
    assert!(error.detail.contains("request byte budget"));
    assert!(server.seen.try_recv().is_err());
    let cancel = token.child_token();
    let mut waiting = start(&provider, request("hold", vec![]), cancel.clone()).await;
    server.seen().await;
    let error = provider
        .port
        .generate(request("saturated", vec![]), token.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Overloaded);
    assert!(error.detail.contains("admission"));
    interrupt_snapshot(&mut waiting, &cancel).await.unwrap();
    let mut next = start(&provider, request("resumed", vec![]), token).await;
    assert!(
        matches!(&completed(&mut next).await.0[0], ContentBlock::Text(text) if text == "available")
    );
}

#[tokio::test]
async fn structured_overflow_is_terminal_and_does_not_expose_upstream_details() {
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        let overflow = match protocol {
            Protocol::OpenAi => json!({"code":"context_length_exceeded","message":SECRET}),
            Protocol::Anthropic => {
                json!({"type":"invalid_request_error","message":format!("prompt is too long: {SECRET}")})
            }
        };
        let long = match protocol {
            Protocol::OpenAi => {
                json!({"code":"context_length_exceeded","message":SECRET.repeat(500)})
            }
            Protocol::Anthropic => {
                json!({"type":"invalid_request_error","message":format!("prompt is too long: {}", SECRET.repeat(500))})
            }
        };
        let streaming_overflow = if protocol == Protocol::Anthropic {
            Reply::sse([event(json!({"type":"error","error":overflow}))])
        } else {
            Reply::json(json!({"error":overflow}), 400)
        };
        let mut server = Server::start([
            Reply::json(json!({"type":"error","error":overflow}), 400),
            streaming_overflow,
            Reply::json(json!({"type":"error","error":long}), 400),
            Reply::json(json!({"error":{"type":"authentication_error","message":SECRET},"info":"context_length_exceeded"}), 400),
        ]).await;
        let managed = managed(config(
            &server.url(""),
            protocol,
            json!({"max_retries":1,"max_retry_delay":0}),
        ));
        for (is_streaming, expected) in [(false, true), (true, true), (false, true), (false, false)]
        {
            let mut outbound = request("overflow", vec![]);
            outbound.stream = is_streaming;
            let mut call = managed
                .port
                .generate_observed(
                    outbound,
                    Some("overflow-request".into()),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(matches!(
                call.frames.next().await.unwrap().unwrap(),
                ProviderFrame::Model(ModelFrame::AttemptStarted(1))
            ));
            let error = match call.frames.next().await.unwrap() {
                Ok(_) => panic!("overflow or terminal 400 re-entered the transport retry stack"),
                Err(error) => error,
            };
            assert_eq!(is_context_overflow(&error), expected);
            assert!(!error.to_string().contains(SECRET));
            assert_eq!(error.detail.contains("context length exceeded"), expected);
            assert!(call.frames.next().await.is_none());
            assert_eq!(server.seen().await.body["stream"], is_streaming);
        }
        managed.shutdown.shutdown().await.unwrap();
    }
}

mod reload;
mod seam;
