//! Observe the JSON-RPC replies and streaming updates from a real `wing acp` process.

#[allow(dead_code, unused_imports, clippy::print_stderr)]
mod acp_harness;

use std::process::Stdio;

use acp_harness::{FakeGateway, TempHome, WAIT_TIMEOUT, done, interrupted, text, tool_call};
use acp_harness::{tool_call_result, turn_result, wing_event};
use agent_client_protocol::schema::v1::{PromptResponse, StopReason};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

struct WireClient {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    updates: Vec<Value>,
}

impl WireClient {
    fn spawn(home: &TempHome) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wing"));
        command
            .arg("acp")
            .env_clear()
            .env("HOME", home.path())
            .env("WING_HOME", home.path())
            .env("WING_GATEWAY_CMD", home.path().join("no-gateway-autostart"))
            .current_dir(home.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let mut child = command.spawn().expect("spawn wing acp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            stdin,
            stdout,
            updates: Vec::new(),
        }
    }

    async fn send(&mut self, id: Option<u64>, method: &str, params: Value) {
        let mut frame = json!({"jsonrpc":"2.0", "method":method, "params":params});
        if let Some(id) = id {
            frame["id"] = json!(id);
        }
        timeout(
            WAIT_TIMEOUT,
            self.stdin.write_all(format!("{frame}\n").as_bytes()),
        )
        .await
        .unwrap_or_else(|_| panic!("timeout sending {frame}"))
        .expect("write ACP request");
    }

    async fn next(&mut self) -> Value {
        let line = self
            .stdout
            .next_line()
            .await
            .unwrap()
            .expect("ACP stdout closed");
        let frame: Value = serde_json::from_str(&line).expect("ACP stdout must be JSON-RPC");
        assert_eq!(frame["jsonrpc"], "2.0", "{frame}");
        frame
    }

    async fn response(&mut self, id: u64) -> Value {
        timeout(WAIT_TIMEOUT, async {
            loop {
                let frame = self.next().await;
                if frame["method"] == "session/update" && frame.get("id").is_none() {
                    self.updates.push(frame["params"].clone());
                    continue;
                }
                assert_eq!(
                    frame["id"], id,
                    "unexpected frame while awaiting {id}: {frame}"
                );
                assert_ne!(
                    frame.get("result").is_some(),
                    frame.get("error").is_some(),
                    "{frame}"
                );
                return frame;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for ACP response {id}"))
    }

    async fn text_barrier(&mut self, sid: &str, expected: &str) {
        timeout(WAIT_TIMEOUT, async {
            loop {
                let frame = self.next().await;
                assert_eq!(
                    frame["method"], "session/update",
                    "premature response: {frame}"
                );
                assert!(frame.get("id").is_none(), "{frame}");
                let params = &frame["params"];
                self.updates.push(params.clone());
                if params["update"]["sessionUpdate"] == "agent_message_chunk" {
                    assert_eq!(params["sessionId"], sid);
                    assert_eq!(params["update"]["content"]["text"], expected);
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for ACP text {expected}"));
    }

    async fn initialize(&mut self) {
        self.send(Some(1), "initialize", json!({"protocolVersion":1}))
            .await;
        assert_eq!(self.response(1).await["result"]["protocolVersion"], 1);
    }

    async fn new_session(&mut self, id: u64, home: &TempHome) -> String {
        self.send(
            Some(id),
            "session/new",
            json!({"cwd":home.path(), "mcpServers":[]}),
        )
        .await;
        self.response(id).await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn shutdown(self) {
        let Self {
            mut child,
            stdin,
            stdout,
            ..
        } = self;
        drop(stdin);
        let mut remaining = String::new();
        let mut stdout = stdout.into_inner();
        let status = timeout(WAIT_TIMEOUT, async {
            stdout.read_to_string(&mut remaining).await.unwrap();
            child.wait().await.unwrap()
        })
        .await
        .expect("ACP did not exit on stdin EOF");
        assert!(status.success(), "ACP exited with {status}");
        assert!(
            remaining.is_empty(),
            "unexpected trailing ACP stdout: {remaining}"
        );
    }
}

fn push(gateway: &FakeGateway, sid: &str, request: &str, event: Value) {
    let mut frame = wing_event(sid, event);
    frame["request_id"] = json!(request);
    gateway.push(frame);
}

async fn submit(
    client: &mut WireClient,
    gateway: &FakeGateway,
    sid: &str,
    id: u64,
    batch: bool,
) -> String {
    let content = format!("prompt-{id}");
    client
        .send(
            Some(id),
            "session/prompt",
            json!({
                "sessionId": sid, "prompt":[{"type":"text", "text":content}]
            }),
        )
        .await;
    let inbound = gateway
        .wait_ws_inbound(&content, |frame| frame["content"] == content)
        .await;
    assert_eq!(inbound["session_id"], sid);
    let origin = inbound["request_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap();
    let (request, origins) = if batch {
        ("batch-first", vec!["batch-first", origin])
    } else {
        (origin, vec![origin])
    };
    push(
        gateway,
        sid,
        request,
        json!({
            "type":"user_message_committed", "origin_request_ids":origins,
            "message_uuid":format!("msg-{request}"), "content":content, "media":[],
        }),
    );
    push(gateway, sid, request, json!({"type":"turn_started"}));
    request.to_owned()
}

fn failed(subtype: &str, is_error: bool, errors: &[&str]) -> Value {
    json!({"type":"turn_result", "subtype":subtype, "is_error":is_error, "errors":errors,
        "result": null, "num_turns":2, "duration_ms":7})
}

fn error(message: &str) -> Value {
    json!({"type":"error", "message":message})
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Stopped(StopReason),
    Failed(String),
}

fn outcome(frame: &Value) -> Outcome {
    if let Some(result) = frame.get("result") {
        let decoded: PromptResponse = serde_json::from_value(result.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), *result);
        if decoded.stop_reason == StopReason::MaxTurnRequests {
            assert_eq!(result["stopReason"], "max_turn_requests");
        }
        Outcome::Stopped(decoded.stop_reason)
    } else {
        assert_eq!(frame["error"]["code"], -32603, "{frame}");
        Outcome::Failed(
            frame["error"]["data"]
                .as_str()
                .expect("error reason")
                .to_owned(),
        )
    }
}

fn agent_text(updates: &[Value]) -> Vec<(&str, &str)> {
    updates
        .iter()
        .filter(|params| params["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|params| {
            (
                params["sessionId"].as_str().unwrap(),
                params["update"]["content"]["text"].as_str().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn prompt_outcomes_distinguish_failures_and_limits() {
    use Outcome::{Failed, Stopped};
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut client = WireClient::spawn(&home);
    client.initialize().await;
    let sid = client.new_session(2, &home).await;
    let execution_failure = "error_during_execution";
    let limit = "error_max_turns";
    let synthetic = "synthetic failure";
    let mut late_request = String::new();
    let mut observed = Vec::new();
    for id in 3..=16 {
        let part = format!("part-{id}");
        let request = submit(&mut client, &gateway, &sid, id, id == 15).await;
        let local = |event| push(&gateway, &sid, &request, event);
        let start = client.updates.len();
        if id == 8 {
            push(
                &gateway,
                &sid,
                "foreign",
                failed(execution_failure, true, &["unrelated"]),
            );
        }
        if id == 15 {
            push(&gateway, &sid, &late_request, error("late diagnostic"));
            push(&gateway, &sid, &late_request, done());
        }
        if id == 11 {
            local(tool_call(
                "failed-call",
                "Read",
                json!({"path":"synthetic"}),
            ));
            local(tool_call_result(
                "failed-call",
                "Read",
                "tool failed",
                false,
            ));
        }
        local(text(&part));
        if matches!(id, 8 | 15) {
            client.text_barrier(&sid, &part).await;
        }
        let terminal = match id {
            4 | 9 | 15 => failed(execution_failure, true, &[synthetic]),
            5 | 10 | 13 => failed(limit, id != 13, &[]),
            6 => failed(execution_failure, true, &[]),
            7 => error("single error"),
            12 => json!({"type":"turn_result", "is_error":true, "errors":["boom"]}),
            14 => failed(execution_failure, true, &["", "第二个错误"]),
            _ => turn_result(),
        };
        local(terminal);
        if matches!(id, 4 | 9 | 15) {
            local(error("subsequent gateway error"));
        }
        if !matches!(id, 7 | 12..=14) {
            local(done());
        }
        let response = client.response(id).await;
        assert_eq!(
            agent_text(&client.updates[start..]),
            [(sid.as_str(), part.as_str())]
        );
        if id == 11 {
            assert!(
                client.updates[start..].iter().any(|params| {
                    params["update"]["toolCallId"] == "failed-call"
                        && params["update"]["status"] == "failed"
                }),
                "tool failure should reach the client"
            );
        }
        if id == 14 {
            late_request = request;
        }
        observed.push((id, outcome(&response)));
    }
    client.shutdown().await;
    let submitted: Vec<_> = gateway
        .ws_inbound()
        .into_iter()
        .filter(|frame| frame["session_id"] == sid && frame["content"].is_string())
        .collect();
    assert_eq!(
        submitted.len(),
        14,
        "one gateway send per prompt: {submitted:?}"
    );
    for (id, frame) in (3..=16).zip(&submitted) {
        assert_eq!(frame["content"], format!("prompt-{id}"));
    }
    assert_eq!(
        observed,
        [
            (3, Stopped(StopReason::EndTurn)),
            (4, Failed(synthetic.into())),
            (5, Stopped(StopReason::MaxTurnRequests)),
            (6, Failed("Wing turn failed without an error reason".into())),
            (7, Failed("single error".into())),
            (8, Stopped(StopReason::EndTurn)),
            (9, Failed(synthetic.into())),
            (10, Stopped(StopReason::MaxTurnRequests)),
            (11, Stopped(StopReason::EndTurn)),
            (12, Failed("boom".into())),
            (13, Stopped(StopReason::MaxTurnRequests)),
            (14, Failed("第二个错误".into())),
            (15, Failed(synthetic.into())),
            (16, Stopped(StopReason::EndTurn)),
        ]
    );
}

#[tokio::test]
async fn cancel_keeps_a_concurrent_session_usable() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut client = WireClient::spawn(&home);
    client.initialize().await;
    let first = client.new_session(2, &home).await;
    let second = client.new_session(3, &home).await;
    let first_request = submit(&mut client, &gateway, &first, 4, false).await;
    let second_request = submit(&mut client, &gateway, &second, 5, false).await;

    client
        .send(None, "session/cancel", json!({"sessionId": first}))
        .await;
    let interrupt = gateway
        .wait_request("interrupt", |r| r.path == "/api/session/interrupt")
        .await;
    assert_eq!(interrupt.body.unwrap()["session_id"], first);
    push(&gateway, &first, &first_request, interrupted());
    assert_eq!(
        outcome(&client.response(4).await),
        Outcome::Stopped(StopReason::Cancelled)
    );

    push(&gateway, &second, &second_request, text("other session"));
    push(&gateway, &second, &second_request, turn_result());
    assert_eq!(
        outcome(&client.response(5).await),
        Outcome::Stopped(StopReason::EndTurn)
    );
    assert_eq!(
        agent_text(&client.updates),
        [(second.as_str(), "other session")]
    );
    client.shutdown().await;
    assert_eq!(gateway.count("/api/session/interrupt"), 1);
}
