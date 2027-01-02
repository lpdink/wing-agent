//! Replay synthesized tool deltas through the real stdio CLI over loopback.

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use e2e::{ScriptedEvents, read_request, request_path, send_connected, send_json};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;

const SESSION: &str = "20260101-000000-parallel";
const LIMIT: Duration = Duration::from_secs(5);
const FIRST: &str = "{\"file_path\":\"";

struct Gateway {
    socket: Mutex<Option<oneshot::Sender<WebSocketStream<TcpStream>>>>,
    sends: mpsc::UnboundedSender<Value>,
    subscription: Mutex<Option<Value>>,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let response = match request_path(&head) {
            "/ws" => {
                let mut ws = e2e::upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "parallel-test").await.unwrap();
                let sender = gateway.socket.lock().unwrap().take().unwrap();
                let _ = sender.send(ws);
                return;
            }
            "/api/health" => {
                json!({"service":"wing-gateway", "status":"ok", "version":"test", "uptime":1})
            }
            "/api/settings/status" => {
                json!({"valid":true, "setup_mode":false, "problems":[], "fingerprint":"test"})
            }
            "/api/session/create" => {
                json!({"session_id":SESSION, "template_name":"default", "workspace":null, "backend":"memory"})
            }
            "/api/session/subscribe" => {
                *gateway.subscription.lock().unwrap() =
                    Some(serde_json::from_slice(&body).unwrap());
                json!({"ok":true})
            }
            "/api/session/send" => {
                gateway
                    .sends
                    .send(serde_json::from_slice(&body).unwrap())
                    .unwrap();
                json!({"ok":true, "request_id":"synth"})
            }
            _ => json!({"ok":true}),
        };
        if send_json(&mut stream, &response.to_string()).await.is_err() {
            return;
        }
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Replay {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    frames: Vec<Value>,
    ws: Option<WebSocketStream<TcpStream>>,
    sends: mpsc::UnboundedReceiver<Value>,
    gateway: Arc<Gateway>,
    _home: Scratch,
}

impl Replay {
    async fn start(tag: &str, resident: bool, partial: bool) -> Self {
        let (socket, ws) = oneshot::channel();
        let (send, sends) = mpsc::unbounded_channel();
        let gateway = Arc::new(Gateway {
            socket: Mutex::new(Some(socket)),
            sends: send,
            subscription: Mutex::default(),
        });
        let (home, _) =
            e2e::start_fake_gateway("wing-parallel", tag, gateway.clone(), handle_connection).await;
        let home = Scratch(home);
        let mut args = vec!["--output-format", "stream-json"];
        if partial {
            args.push("--include-partial-messages");
        }
        args.extend(if resident {
            ["--input-format", "stream-json"]
        } else {
            ["-p", "probe"]
        });
        let mut command = e2e::wing_command(&args, &home.0);
        command
            .env_clear()
            .env("HOME", &home.0)
            .env("WING_HOME", &home.0)
            .env("WING_GATEWAY_CMD", home.0.join("nonexistent"))
            .current_dir(&home.0);
        if resident {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut replay = Self {
            child,
            stdin,
            stdout,
            frames: Vec::new(),
            ws: None,
            sends,
            gateway,
            _home: home,
        };
        if resident {
            replay.prompt().await;
        }
        replay.ws = Some(timeout(LIMIT, ws).await.expect("WS handshake").unwrap());
        replay.expect_send().await;
        replay
    }

    async fn prompt(&mut self) {
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(
                b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"probe\"}}\n",
            )
            .await
            .unwrap();
    }

    async fn expect_send(&mut self) {
        let sent = timeout(LIMIT, self.sends.recv())
            .await
            .expect("CLI send")
            .unwrap();
        assert_eq!(sent["content"], "probe");
    }

    async fn emit(&mut self, mut event: Value) {
        event["session_id"] = json!(SESSION);
        event["created_at"] = json!("2026-01-01T00:00:00Z");
        event["request_id"] = json!("synth");
        let subscription = self
            .gateway
            .subscription
            .lock()
            .unwrap()
            .clone()
            .expect("live subscription");
        let mut output = ScriptedEvents {
            ws: self.ws.as_mut().unwrap(),
            subscription: Some(&subscription),
        };
        timeout(LIMIT, output.send(event))
            .await
            .expect("gateway send")
            .unwrap();
    }

    async fn read_until(&mut self, mut matches: impl FnMut(&Value) -> bool) {
        timeout(LIMIT, async {
            loop {
                let line = self
                    .stdout
                    .next_line()
                    .await
                    .unwrap()
                    .expect("stdout closed");
                let frame: Value = serde_json::from_str(&line).unwrap();
                let done = matches(&frame);
                self.frames.push(frame);
                if done {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stdout timeout after {:?}", self.frames));
    }

    async fn finish(mut self) -> (Vec<Value>, i32, String) {
        self.stdin.take();
        let mut stderr = self.child.stderr.take().unwrap();
        let frames = &mut self.frames;
        let output = async {
            while let Some(line) = self.stdout.next_line().await.unwrap() {
                frames.push(serde_json::from_str(&line).unwrap());
            }
        };
        let mut error_text = String::new();
        let (status, _, error_read) = timeout(LIMIT, async {
            tokio::join!(
                self.child.wait(),
                output,
                stderr.read_to_string(&mut error_text)
            )
        })
        .await
        .expect("CLI exit");
        error_read.unwrap();
        assert!(
            self.sends.try_recv().is_err(),
            "unexpected additional prompt"
        );
        (self.frames, status.unwrap().code().unwrap(), error_text)
    }
}

fn tool(id: &str, fragment: &str, final_part: bool) -> Value {
    json!({"type":"tool_call_stream", "tool_call_id":id, "tool_name":"Read", "args_fragment":fragment, "is_final":final_part})
}

fn tail(id: &str) -> String {
    format!("{id}界.txt\"}}")
}

fn block(id: &str) -> Value {
    json!({"type":"tool_use", "id":id, "name":"Read", "input":{"file_path":format!("{id}界.txt")}})
}

fn result(is_error: bool) -> Value {
    json!({"type":"turn_result", "uuid":"result-test", "subtype":if is_error {"error_during_execution"} else {"success"},
        "is_error":is_error, "result":"complete", "errors":["synthetic failure"], "num_turns":1, "duration_ms":5})
}

async fn snapshot(replay: &mut Replay, content: &[Value]) {
    replay
        .emit(
            json!({"type":"assistant_turn", "uuid":"assistant-test", "content_blocks":content,
        "model":"test-model", "stop_reason":"tool_use"}),
        )
        .await;
    for block in content.iter().filter(|b| b["type"] == "tool_use") {
        replay
            .emit(
                json!({"type":"tool_result_turn", "uuid":format!("tool-{}", block["id"]),
            "tool_use_id":block["id"], "tool_name":"Read", "content":"ok", "is_error":false}),
            )
            .await;
    }
    replay.emit(result(false)).await;
    replay.emit(json!({"type":"done"})).await;
}

fn events(frames: &[Value]) -> impl Iterator<Item = &Value> {
    frames
        .iter()
        .filter(|f| f["type"] == "stream_event")
        .map(|f| &f["event"])
}

#[derive(Debug)]
struct Block {
    start: Value,
    fragments: Vec<String>,
}

fn read_blocks(frames: &[Value], serial: bool) -> (String, Vec<Block>) {
    let mut slots = BTreeMap::<_, Block>::new();
    let mut closed = Vec::new();
    let mut next_index = 0;
    let mut last = "";
    let mut message_id = String::new();
    for event in events(frames) {
        let kind = event["type"].as_str().unwrap();
        match kind {
            "message_start" => {
                assert!(last.is_empty());
                message_id = event["message"]["id"].as_str().unwrap().into();
            }
            "content_block_start" => {
                assert!(
                    !serial || slots.is_empty(),
                    "a second block opened before stop"
                );
                assert_eq!(event["index"], next_index);
                slots.insert(
                    next_index,
                    Block {
                        start: event["content_block"].clone(),
                        fragments: Vec::new(),
                    },
                );
                next_index += 1;
            }
            "content_block_delta" => {
                let slot = slots.get_mut(&event["index"].as_u64().unwrap()).unwrap();
                let (kind, key) = match slot.start["type"].as_str().unwrap() {
                    "tool_use" => ("input_json_delta", "partial_json"),
                    "text" => ("text_delta", "text"),
                    "thinking" => ("thinking_delta", "thinking"),
                    other => panic!("unexpected block {other}"),
                };
                assert_eq!(event["delta"]["type"], kind);
                slot.fragments
                    .push(event["delta"][key].as_str().unwrap().into());
            }
            "content_block_stop" => {
                closed.push(slots.remove(&event["index"].as_u64().unwrap()).unwrap())
            }
            "message_delta" => assert!(slots.is_empty()),
            "message_stop" => assert_eq!(last, "message_delta"),
            other => panic!("unexpected event {other}"),
        }
        last = kind;
    }
    assert_eq!(last, "message_stop");
    (message_id, closed)
}

fn assert_snapshot(
    frames: &[Value],
    snapshot_content: &[Value],
    preview_content: &[Value],
    expected_fragments: &[Vec<String>],
    partial: bool,
) {
    let snapshot_index = frames
        .iter()
        .position(|f| f["type"] == "assistant")
        .unwrap();
    let snapshot = &frames[snapshot_index]["message"];
    assert_eq!(snapshot["content"], json!(snapshot_content));
    assert_eq!(
        frames.iter().filter(|f| f["type"] == "assistant").count(),
        1
    );
    assert_eq!(frames.iter().filter(|f| f["type"] == "result").count(), 1);
    assert_eq!(frames.last().unwrap()["type"], "result");
    assert_eq!(frames.last().unwrap()["is_error"], false);
    assert_eq!(
        frames[snapshot_index + 1..]
            .iter()
            .filter(|f| f["type"] == "user")
            .count(),
        snapshot_content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .count()
    );
    if !partial {
        assert_eq!(events(frames).count(), 0);
        return;
    }
    assert_eq!(events(&frames[snapshot_index..]).count(), 0);
    for serial in [true, false] {
        let (id, blocks) = read_blocks(&frames[..snapshot_index], serial);
        assert_eq!(snapshot["id"], id);
        assert_eq!(blocks.len(), preview_content.len(), "{blocks:?}");
        let mut preview = Vec::new();
        for ((actual, expected), fragments) in
            blocks.iter().zip(preview_content).zip(expected_fragments)
        {
            assert_eq!(&actual.fragments, fragments);
            let mut decoded = actual.start.clone();
            let raw = actual.fragments.concat();
            match actual.start["type"].as_str().unwrap() {
                "tool_use" if !raw.trim().is_empty() => {
                    decoded["input"] = serde_json::from_str(&raw).unwrap()
                }
                "text" => decoded["text"] = json!(raw),
                "thinking" => decoded["thinking"] = json!(raw),
                _ => {}
            }
            assert_eq!(&decoded, expected);
            preview.push(decoded);
        }
        let mut messages = BTreeMap::from([(id, json!(preview))]);
        let replaced = messages.insert(
            snapshot["id"].as_str().unwrap().into(),
            snapshot["content"].clone(),
        );
        assert!(replaced.is_some());
        assert_eq!(
            messages.into_values().collect::<Vec<_>>(),
            [json!(snapshot_content)]
        );
    }
}

#[derive(Clone, Copy, Default)]
enum Ending {
    #[default]
    Snapshot,
    OnTail,
    AfterEach,
    Forward,
    Reverse,
}

#[derive(Default)]
struct Case {
    interleaved: bool,
    ending: Ending,
    resident: bool,
    no_partial: bool,
    whole: bool,
    prose: bool,
}

impl Case {
    fn script(&self, ids: &[String]) -> (Vec<Value>, Vec<Value>, Vec<Vec<String>>) {
        let mut script = Vec::new();
        let mut content = Vec::new();
        let mut fragments = Vec::new();
        for (idx, id) in ids.iter().enumerate() {
            let mut pieces = vec![FIRST.to_owned(), tail(id)];
            if self.whole {
                pieces = vec![pieces.concat()];
            }
            script.push(tool(id, &pieces[0], false));
            if !self.whole && !self.interleaved {
                script.push(tool(id, &pieces[1], matches!(self.ending, Ending::OnTail)));
            }
            if matches!(self.ending, Ending::AfterEach) {
                script.push(tool(id, "", true));
            }
            content.push(block(id));
            fragments.push(pieces);
            if idx == 0 && self.prose {
                script.push(json!({"type":"text", "content":"中"}));
                content.push(json!({"type":"text", "text":"中"}));
                fragments.push(vec!["中".into()]);
            }
        }
        if self.interleaved {
            for id in ids {
                script.push(tool(id, &tail(id), matches!(self.ending, Ending::OnTail)));
            }
        }
        match self.ending {
            Ending::Forward => script.extend(ids.iter().map(|id| tool(id, "", true))),
            Ending::Reverse => script.extend(ids.iter().rev().map(|id| tool(id, "", true))),
            _ => {}
        }
        (script, content, fragments)
    }
}

#[tokio::test]
async fn replay_parallel_tool_arguments() {
    let mut cases = Vec::new();
    for count in [1, 2, 4, 8] {
        for interleaved in [false, true] {
            cases.push((
                format!("{count}-{}", if interleaved { "mixed" } else { "ordered" }),
                count,
                Case {
                    interleaved,
                    ..Case::default()
                },
            ));
        }
    }
    for (name, interleaved, ending) in [
        ("mixed-final-tail", true, Ending::OnTail),
        ("ordered-final-each", false, Ending::AfterEach),
        ("ordered-final-reverse", false, Ending::Reverse),
        ("ordered-final-forward", false, Ending::Forward),
        ("mixed-final-reverse", true, Ending::Reverse),
        ("mixed-final-forward", true, Ending::Forward),
    ] {
        cases.push((
            name.into(),
            2,
            Case {
                interleaved,
                ending,
                ..Case::default()
            },
        ));
    }
    cases.extend([
        (
            "resident-mixed".into(),
            2,
            Case {
                resident: true,
                interleaved: true,
                ..Case::default()
            },
        ),
        (
            "resident-final-reverse".into(),
            2,
            Case {
                resident: true,
                interleaved: true,
                ending: Ending::Reverse,
                ..Case::default()
            },
        ),
        (
            "partial-disabled".into(),
            2,
            Case {
                no_partial: true,
                interleaved: true,
                ..Case::default()
            },
        ),
        (
            "ordered-whole-fragments".into(),
            2,
            Case {
                whole: true,
                ..Case::default()
            },
        ),
        (
            "interleaved-with-text".into(),
            2,
            Case {
                interleaved: true,
                prose: true,
                ..Case::default()
            },
        ),
    ]);
    for (name, count, case) in cases {
        let ids: Vec<String> = (b'A'..).take(count).map(|c| char::from(c).into()).collect();
        let (script, content, fragments) = case.script(&ids);
        let mut replay = Replay::start(&name, case.resident, !case.no_partial).await;
        replay.emit(json!({"type":"turn_started"})).await;
        for event in script {
            replay.emit(event).await;
        }
        let mut snapshot_content = content.clone();
        if case.prose {
            snapshot_content.swap(0, 1);
        }
        snapshot(&mut replay, &snapshot_content).await;
        let (frames, exit, stderr) = replay.finish().await;
        assert_eq!(exit, 0, "{name}: {stderr}");
        assert!(!stderr.contains("preview"), "{name}: {stderr}");
        assert_snapshot(
            &frames,
            &snapshot_content,
            &content,
            &fragments,
            !case.no_partial,
        );
    }
}

#[tokio::test]
async fn first_tool_is_live_and_later_tools_wait_in_both_entry_points() {
    for (tag, resident) in [("staged-once", false), ("staged-resident", true)] {
        let mut replay = Replay::start(tag, resident, true).await;
        replay.emit(json!({"type":"turn_started"})).await;
        replay.emit(tool("A", FIRST, false)).await;
        replay
            .read_until(|f| f["event"]["delta"]["partial_json"] == FIRST)
            .await;
        assert_eq!(events(&replay.frames).count(), 3);
        replay.emit(tool("B", FIRST, false)).await;
        replay.emit(tool("A", &tail("A"), false)).await;
        replay
            .read_until(|f| f["event"]["delta"]["partial_json"] == FIRST)
            .await;
        let newly_visible: Vec<_> = events(&replay.frames).skip(3).collect();
        assert_eq!(newly_visible.len(), 4);
        assert_eq!(newly_visible[0]["index"], 0);
        assert_eq!(newly_visible[0]["delta"]["partial_json"], tail("A"));
        assert_eq!(
            *newly_visible[1],
            json!({"type":"content_block_stop", "index":0})
        );
        assert_eq!(newly_visible[2]["index"], 1);
        assert_eq!(newly_visible[2]["content_block"]["id"], "B");
        assert_eq!(newly_visible[3]["index"], 1);
        replay.emit(tool("B", &tail("B"), false)).await;
        replay
            .read_until(|f| f["event"]["delta"]["partial_json"] == tail("B"))
            .await;
        replay.emit(tool("B", "", true)).await;
        replay
            .read_until(|f| f["event"]["type"] == "content_block_stop")
            .await;
        assert_eq!(replay.frames.last().unwrap()["event"]["index"], 1);
        replay.emit(tool("A", "", true)).await;
        snapshot(&mut replay, &[block("A"), block("B")]).await;
        let (frames, exit, stderr) = replay.finish().await;
        assert_eq!(exit, 0, "{stderr}");
        assert_snapshot(
            &frames,
            &[block("A"), block("B")],
            &[block("A"), block("B")],
            &[vec![FIRST.into(), tail("A")], vec![FIRST.into(), tail("B")]],
            true,
        );
    }
}

async fn pending_tools(replay: &mut Replay) {
    replay.emit(json!({"type":"turn_started"})).await;
    replay.emit(tool("A", FIRST, false)).await;
    replay
        .read_until(|f| f["event"]["delta"]["partial_json"] == FIRST)
        .await;
    replay.emit(tool("B", FIRST, false)).await;
}

fn assert_partial_close(frames: &[Value]) -> String {
    for serial in [true, false] {
        let (_, blocks) = read_blocks(frames, serial);
        assert_eq!(blocks.len(), 2);
        for (block, id) in blocks.iter().zip(["A", "B"]) {
            assert_eq!(block.start["id"], id);
            assert_eq!(block.fragments, [FIRST]);
        }
    }
    events(frames).next().unwrap()["message"]["id"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn abnormal_terminal_events_flush_received_fragments() {
    let cases = [
        ("error", result(true), 1, Value::Null),
        (
            "interrupted",
            json!({"type":"interrupted", "dropped_request_ids":[]}),
            0,
            json!("aborted_streaming"),
        ),
        ("missing-result", json!({"type":"done"}), 1, Value::Null),
    ];
    for (tag, terminal, exit, terminal_reason) in cases {
        let mut replay = Replay::start(tag, false, true).await;
        pending_tools(&mut replay).await;
        replay.emit(terminal).await;
        let (frames, actual_exit, stderr) = replay.finish().await;
        assert_eq!(actual_exit, exit, "{tag}: {stderr}");
        assert_eq!(frames.iter().filter(|f| f["type"] == "result").count(), 1);
        assert_eq!(
            frames.iter().filter(|f| f["type"] == "assistant").count(),
            0
        );
        let result = frames.last().unwrap();
        assert_eq!(result["type"], "result");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["terminal_reason"], terminal_reason);
        assert_partial_close(&frames[..frames.len() - 1]);
    }
}

#[tokio::test]
async fn resident_new_turn_closes_a_pending_message_and_can_reuse_its_id() {
    let mut replay = Replay::start("new-turn", true, true).await;
    pending_tools(&mut replay).await;
    replay.prompt().await;
    replay.expect_send().await;
    replay.emit(json!({"type":"turn_started"})).await;
    let whole = format!("{FIRST}{}", tail("A"));
    replay.emit(tool("A", &whole, true)).await;
    snapshot(&mut replay, &[block("A")]).await;
    let (frames, exit, stderr) = replay.finish().await;
    assert_eq!(exit, 0, "{stderr}");
    assert!(!stderr.contains("preview may be split"), "{stderr}");
    let first_end = frames
        .iter()
        .position(|f| f["event"]["type"] == "message_stop")
        .unwrap();
    let (first, second) = frames.split_at(first_end + 1);
    let first_id = assert_partial_close(first);
    let (second_id, _) = read_blocks(second, true);
    assert_ne!(first_id, second_id);
    assert_snapshot(second, &[block("A")], &[block("A")], &[vec![whole]], true);
}

#[tokio::test]
async fn disconnect_before_terminal_fails_with_pending_tool_fragments() {
    let mut replay = Replay::start("disconnect", false, true).await;
    pending_tools(&mut replay).await;
    replay.ws.take().unwrap().close(None).await.unwrap();
    let (frames, exit, stderr) = replay.finish().await;
    assert_eq!(exit, 1, "{stderr}");
    // 裸断流当前可能不收口，只约束失败退出与不伪造终态。
    assert!(
        frames
            .iter()
            .all(|f| f["type"] != "result" && f["type"] != "assistant")
    );
}

#[tokio::test]
async fn overflow_warns_once_preserves_fragments_and_resets_after_snapshot() {
    let mut replay = Replay::start("overflow", true, true).await;
    replay.emit(json!({"type":"turn_started"})).await;
    replay.emit(tool("A", FIRST, false)).await;
    let large = "q".repeat(1024 * 1024 - "ABRead".len());
    replay.emit(tool("B", &large, false)).await;
    replay.emit(tool("B", "trigger", false)).await;
    replay
        .emit(json!({"type":"reasoning", "content":"thinking"}))
        .await;
    replay.emit(tool("A", &tail("A"), true)).await;
    let long_id = "x".repeat(1024 * 1024 + 1);
    replay.emit(tool(&long_id, "long ID fragment", false)).await;
    replay
        .read_until(|f| f["event"]["index"] == 5 && f["event"]["type"] == "content_block_stop")
        .await;
    snapshot(&mut replay, &[block("A"), block("B")]).await;
    replay.read_until(|f| f["type"] == "result").await;
    let first_len = replay.frames.len();
    replay.prompt().await;
    replay.expect_send().await;
    replay.emit(json!({"type":"turn_started"})).await;
    let whole = format!("{FIRST}{}", tail("B"));
    replay.emit(tool("B", &whole, true)).await;
    snapshot(&mut replay, &[block("B")]).await;
    let (frames, exit, stderr) = replay.finish().await;
    assert_eq!(exit, 0, "{stderr}");
    assert_eq!(
        stderr.matches("stream-json preview may be split").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("use the final snapshot"));
    assert!(!stderr.contains("trigger"));
    let (first, second) = frames.split_at(first_len);
    let (first_id, blocks) = read_blocks(first, true);
    assert_eq!(blocks.len(), 6);
    assert_eq!(blocks[0].fragments, [FIRST]);
    assert!(blocks[1].fragments == [large]);
    assert_eq!(blocks[2].fragments, ["trigger"]);
    assert_eq!(blocks[3].fragments, ["thinking"]);
    assert_eq!(blocks[4].fragments, [tail("A")]);
    assert_eq!(blocks[5].start["id"], long_id.as_str());
    assert_eq!(blocks[5].fragments, ["long ID fragment"]);
    assert!(stderr.contains(&format!("for {first_id} (preview buffer limit exceeded)")));
    let first_snapshot = first.iter().find(|f| f["type"] == "assistant").unwrap();
    assert_eq!(first_snapshot["message"]["id"], first_id);
    assert_eq!(
        first_snapshot["message"]["content"],
        json!([block("A"), block("B")])
    );
    let (second_id, _) = read_blocks(second, true);
    assert_ne!(first_id, second_id);
    assert_snapshot(second, &[block("B")], &[block("B")], &[vec![whole]], true);
}

#[tokio::test]
async fn repeated_tool_arguments_warn_with_the_message_id() {
    let mut replay = Replay::start("reused-tool", false, true).await;
    replay.emit(json!({"type":"turn_started"})).await;
    let whole = format!("{FIRST}{}", tail("A"));
    replay.emit(tool("A", &whole, true)).await;
    replay.emit(tool("A", &whole, true)).await;
    replay.emit(tool("A", &whole, true)).await;
    snapshot(&mut replay, &[block("A")]).await;
    let (frames, exit, stderr) = replay.finish().await;
    assert_eq!(exit, 0, "{stderr}");
    let (id, previews) = read_blocks(&frames, true);
    assert_eq!(previews.len(), 3);
    for preview in previews {
        assert_eq!(preview.start["id"], "A");
        assert_eq!(preview.fragments, [whole.as_str()]);
    }
    assert_eq!(
        stderr.matches("stream-json preview may be split").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains(&format!(
        "for {id} (additional arguments after the tool call ended)"
    )));
    assert!(!stderr.contains(&whole));
    assert_eq!(frames.iter().filter(|f| f["type"] == "result").count(), 1);
}
