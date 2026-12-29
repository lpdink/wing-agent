//! Exercise historical and live diff updates over the real ACP stdio transport.

#[allow(dead_code, unused_imports, clippy::print_stderr)]
mod acp_harness;

use std::process::Stdio;
use std::time::Duration;

use acp_harness::{FakeGateway, TempHome, commands_catalog, diff_content, models_catalog};
use acp_harness::{sync_session, text, wing_event};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const SESSION: &str = "s-old";
const PATH: &str = "/demo/a.rs";
const CALL: &str = "tc-a";
const RESULT: &str = "applied";
const AFTER_SNAPSHOT: &str = "after snapshot";
const DEADLINE: Duration = Duration::from_secs(8);

struct RawAgent {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl RawAgent {
    async fn start(home: &TempHome) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wing"));
        command
            .arg("acp")
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("WING_HOME", home.path())
            .env("WING_GATEWAY_CMD", home.path().join("no-gateway"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let mut child = command.spawn().expect("spawn wing acp");
        let mut agent = Self {
            stdin: child.stdin.take().expect("stdin piped"),
            stdout: BufReader::new(child.stdout.take().expect("stdout piped")),
            child,
        };
        let (updates, _) = agent
            .request(
                1,
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": {}}),
            )
            .await;
        assert!(
            updates.is_empty(),
            "initialize must not emit session updates"
        );
        agent
    }

    async fn next_frame(&mut self) -> (Value, usize) {
        let mut line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut line)
            .await
            .expect("read ACP stdout");
        assert!(
            line.ends_with('\n'),
            "expected a complete ACP line: {line:?}"
        );
        (serde_json::from_str(&line).expect("decode ACP line"), bytes)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> (Vec<Value>, usize) {
        timeout(DEADLINE, async {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            self.stdin
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            self.stdin.flush().await.unwrap();
            let mut updates = Vec::new();
            let mut bytes = 0;
            loop {
                let (frame, len) = self.next_frame().await;
                bytes += len;
                if frame["id"] == id {
                    assert!(frame.get("result").is_some(), "{method} failed: {frame}");
                    // Keep the original #545 byte budget for every byte except the new effort option.
                    if method == "session/load" {
                        let options = frame["result"]["configOptions"].as_array().unwrap();
                        assert_eq!(options.len(), 2);
                        assert_eq!(options[1]["id"], "effort");
                        assert_eq!(options[1]["category"], "thought_level");
                        assert_eq!(options[1]["options"].as_array().unwrap().len(), 6);
                        bytes -= serde_json::to_vec(&options[1]).unwrap().len() + 1;
                    }
                    return (updates, bytes);
                }
                updates.push(session_update(&frame).clone());
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {method} response"))
    }

    async fn next_update(&mut self) -> Value {
        let (frame, _) = timeout(DEADLINE, self.next_frame())
            .await
            .expect("next live ACP update");
        session_update(&frame).clone()
    }

    async fn shutdown(self) {
        let Self {
            mut child,
            stdin,
            stdout: _,
        } = self;
        drop(stdin);
        let status = timeout(DEADLINE, child.wait())
            .await
            .expect("ACP exits after stdin EOF")
            .unwrap();
        assert!(status.success(), "ACP exited with {status}");
    }
}

fn session_update(frame: &Value) -> &Value {
    assert_eq!(frame["method"], "session/update", "{frame}");
    assert_eq!(frame["params"]["sessionId"], SESSION, "{frame}");
    &frame["params"]["update"]
}

fn window_text(index: usize, changed: &str) -> String {
    (0..7)
        .map(|line| {
            let mut text = format!("{index:03}-{line}-");
            text.push_str(&"x".repeat(72 - text.len()));
            if line == 3 {
                text.replace_range(..3, changed);
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn window(index: usize) -> Value {
    let mut event = diff_content(
        CALL,
        PATH,
        Some(&window_text(index, "OLD")),
        &window_text(index, "NEW"),
    );
    event["old_start_line"] = json!(7 * index + 1);
    event["new_start_line"] = event["old_start_line"].clone();
    wing_event(SESSION, event)
}

fn fixture(windows: usize, handoff: bool) -> (FakeGateway, TempHome) {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    gateway.set_commands(commands_catalog(&[]));
    gateway.add_resumable(SESSION, home.path().to_str());
    gateway.set_session_state(SESSION, Some("echo-1"), "fake", "echo-1", Some("Echo One"));
    gateway.set_session_info(SESSION, Some("test"), 321, 262_144);
    let messages = json!([
        {"role": "assistant", "content": "", "tool_calls": [{"id": CALL, "name": "Edit", "arguments": {
            "path": PATH, "replace_all": true, "old_string": "OLD", "new_string": "NEW"
        }}]},
        {"role": "tool", "content": RESULT, "tool_call_id": CALL, "tool_success": true},
    ]);
    let mut frames = vec![sync_session(
        SESSION,
        messages,
        Value::Array((0..windows).map(window).collect()),
    )];
    if handoff {
        frames.push(text(AFTER_SNAPSHOT));
    }
    gateway.set_subscription_frames(SESSION, frames);
    (gateway, home)
}

fn attach_params(home: &TempHome) -> Value {
    json!({"sessionId": SESSION, "cwd": home.path(), "mcpServers": []})
}

fn is_diff(update: &Value) -> bool {
    update["sessionUpdate"] == "tool_call_update" && update["content"][0]["type"] == "diff"
}

fn assert_diff(update: &Value, windows: usize) {
    assert_eq!(update["toolCallId"], CALL);
    assert!(update.get("status").is_none());
    assert!(update.get("rawOutput").is_none());
    let content = update["content"].as_array().expect("full content list");
    assert_eq!(content.len(), windows + 1);
    for (index, diff) in content[..windows].iter().enumerate() {
        assert_eq!(diff["type"], "diff");
        assert_eq!(diff["path"], PATH);
        assert_eq!(diff["oldText"], window_text(index, "OLD"));
        assert_eq!(diff["newText"], window_text(index, "NEW"));
    }
    assert_eq!(content[windows]["type"], "content");
    assert_eq!(content[windows]["content"]["text"], RESULT);
}

#[tokio::test]
#[allow(clippy::print_stdout)]
async fn load_history_sends_one_complete_diff_per_run() {
    let mut results = Vec::new();
    // Byte ceilings include LF and the original load response, independent of new config options.
    for (windows, max_bytes) in [
        (0, 1259),
        (1, 2568),
        (8, 10226),
        (16, 18978),
        (32, 58577),
        (64, 114526),
        (80, 114526),
    ] {
        let (_gateway, home) = fixture(windows, false);
        let mut agent = RawAgent::start(&home).await;
        let (updates, bytes) = agent.request(2, "session/load", attach_params(&home)).await;
        agent.shutdown().await;
        let diffs: Vec<_> = updates.iter().filter(|update| is_diff(update)).collect();
        let items: usize = diffs
            .iter()
            .map(|diff| diff["content"].as_array().unwrap().len() - 1)
            .sum();
        println!(
            "windows={windows} diff_frames={} diff_items={items} load_bytes_excluding_effort={bytes}",
            diffs.len()
        );
        if let Some(last) = diffs.last() {
            assert_diff(last, windows.min(64));
        }
        results.push((windows, diffs.len(), items, bytes, max_bytes));
    }
    for (windows, frames, items, bytes, max_bytes) in results {
        assert_eq!(frames, usize::from(windows > 0), "windows={windows}");
        assert_eq!(items, windows.min(64), "windows={windows}");
        assert!(
            bytes <= max_bytes,
            "windows={windows}: {bytes} bytes exceeds {max_bytes}"
        );
    }
}

#[tokio::test]
async fn load_hands_off_to_live_diffs_and_resume_skips_history() {
    let (gateway, home) = fixture(2, true);
    let mut agent = RawAgent::start(&home).await;
    let (before_response, _) = agent.request(2, "session/load", attach_params(&home)).await;
    let (live, history): (Vec<_>, Vec<_>) = before_response
        .iter()
        .partition(|update| update["sessionUpdate"] == "agent_message_chunk");
    let kinds: Vec<_> = history
        .iter()
        .map(|update| update["sessionUpdate"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "tool_call",
            "tool_call_update",
            "tool_call_update",
            "session_info_update",
            "usage_update",
            "available_commands_update"
        ]
    );
    assert_eq!(history[0]["toolCallId"], CALL);
    assert_eq!(history[0]["status"], "in_progress");
    assert_eq!(history[1]["status"], "completed");
    assert_eq!(history[1]["rawOutput"], RESULT);
    assert_eq!(history[3]["title"], "test");
    assert_eq!(history[4]["used"], 321);
    assert_eq!(history[5]["availableCommands"], json!([]));
    assert_diff(history[2], 2);

    let after_snapshot = match live.as_slice() {
        [] => agent.next_update().await,
        [update] => {
            let diff_index = before_response.iter().position(is_diff).unwrap();
            let live_index = before_response
                .iter()
                .position(|frame| frame == *update)
                .unwrap();
            assert!(
                diff_index < live_index,
                "history must precede its live handoff"
            );
            (*update).clone()
        }
        _ => panic!("expected one post-snapshot update, got {live:?}"),
    };
    assert_eq!(after_snapshot["content"]["text"], AFTER_SNAPSHOT);

    for index in 2..4 {
        gateway.push(window(index));
        assert_diff(&agent.next_update().await, index + 1);
    }
    agent.shutdown().await;

    let (gateway, home) = fixture(2, false);
    let mut agent = RawAgent::start(&home).await;
    let (updates, _) = agent
        .request(2, "session/resume", attach_params(&home))
        .await;
    let kinds: Vec<_> = updates
        .iter()
        .map(|update| update["sessionUpdate"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "session_info_update",
            "usage_update",
            "available_commands_update"
        ]
    );
    gateway.push(wing_event(SESSION, text("resume live")));
    assert_eq!(agent.next_update().await["content"]["text"], "resume live");
    agent.shutdown().await;
}
