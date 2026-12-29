//! Exercises committed user media over the real ACP process and an isolated fake gateway.

#[allow(clippy::print_stderr, dead_code, unused_imports)]
mod acp_harness;

use std::process::Stdio;
use std::time::Duration;

use acp_harness::wing_event;
use acp_harness::{FakeGateway, TempHome, commands_catalog, models_catalog, sync_session, text};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);
const SESSION: &str = "20260102-030405-a1b2c3d4";

struct RawAgent {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl RawAgent {
    fn spawn(home: &TempHome) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wing"))
            .kill_on_drop(true)
            .arg("acp")
            .env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("WING_HOME", home.path())
            .env("WING_GATEWAY_CMD", home.path().join("autostart-disabled"))
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wing acp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut updates = Vec::new();
        loop {
            let frame = self.frame().await;
            if frame["id"] == id {
                let result = frame
                    .get("result")
                    .unwrap_or_else(|| panic!("{method} failed: {frame}"));
                return (result.clone(), updates);
            }
            updates.push(session_update(&frame));
        }
    }

    async fn frame(&mut self) -> Value {
        let line = timeout(WAIT, self.stdout.next_line())
            .await
            .expect("ACP frame timeout")
            .expect("read ACP stdout")
            .expect("ACP stdout closed early");
        let frame: Value = serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("non-JSON stdout {line:?}: {err}"));
        assert_eq!(frame["jsonrpc"], "2.0");
        frame
    }

    async fn live_updates(&mut self, gateway: &FakeGateway) -> Vec<Value> {
        gateway.push(wing_event(SESSION, text("barrier")));
        let mut updates = Vec::new();
        loop {
            let update = session_update(&self.frame().await);
            if update == chunk("agent_message_chunk", "barrier") {
                return updates;
            }
            updates.push(update);
        }
    }

    async fn shutdown(mut self, gateway: &FakeGateway) {
        drop(self.stdin);
        let trailing = timeout(WAIT, self.stdout.next_line())
            .await
            .expect("ACP stdout stayed open after EOF")
            .expect("read ACP stdout through EOF");
        assert_eq!(trailing, None, "ACP emitted stdout after the barrier");
        let result = timeout(WAIT, self.child.wait_with_output())
            .await
            .expect("ACP did not exit on EOF")
            .unwrap();
        assert!(
            result.status.success(),
            "{}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            gateway.ws_inbound().is_empty(),
            "unexpected WS writes: {:?}",
            gateway.ws_inbound()
        );
        for request in gateway.requests() {
            assert!(
                matches!(
                    (request.method.as_str(), request.path.as_str()),
                    (
                        "GET",
                        "/api/health"
                            | "/api/settings/status"
                            | "/api/models"
                            | "/api/commands"
                            | "/api/session/get"
                            | "/api/session/info"
                    ) | (
                        "POST",
                        "/api/session/resume"
                            | "/api/session/subscribe"
                            | "/api/session/unsubscribe"
                            | "/api/session/release"
                    )
                ),
                "unexpected HTTP request: {request:?}"
            );
        }
    }
}

fn session_update(frame: &Value) -> Value {
    assert_eq!(frame["method"], "session/update", "{frame}");
    assert_eq!(frame["params"]["sessionId"], SESSION, "{frame}");
    frame["params"]["update"].clone()
}

fn chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

async fn load(gateway: &FakeGateway, home: &TempHome, messages: Value) -> (RawAgent, Vec<Value>) {
    let cwd = home
        .path()
        .to_str()
        .expect("UTF-8 temporary work directory");
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    gateway.set_commands(commands_catalog(&[("model", "Switch the model", "")]));
    gateway.add_resumable(SESSION, Some(cwd));
    gateway.set_session_state(SESSION, Some("echo-1"), "fake", "echo-1", Some("Echo One"));
    gateway.set_session_info(SESSION, Some("Media test"), 321, 262_144);
    gateway.set_subscription_frames(SESSION, vec![sync_session(SESSION, messages, json!([]))]);
    let mut agent = RawAgent::spawn(home);
    let (result, notifications) = agent
        .request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert!(notifications.is_empty(), "{notifications:?}");
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["image"],
        false
    );
    let (_, mut updates) = agent
        .request(
            2,
            "session/load",
            json!({"sessionId": SESSION, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    let facts = updates.split_off(updates.len().checked_sub(3).expect("load facts"));
    assert_eq!(facts[0]["sessionUpdate"], "session_info_update");
    assert_eq!(facts[0]["title"], "Media test");
    assert_eq!(facts[1]["sessionUpdate"], "usage_update");
    assert_eq!(facts[2]["sessionUpdate"], "available_commands_update");
    assert_eq!(facts[2]["availableCommands"][0]["name"], "model");
    (agent, updates)
}

fn committed(index: usize, content: &str, media: &Value) -> Value {
    let origin = format!("external-{index}");
    let mut frame = wing_event(
        SESSION,
        json!({
            "type": "user_message_committed", "origin_request_ids": [origin],
            "message_uuid": format!("{index:032x}"), "content": content, "media": media,
        }),
    );
    frame["request_id"] = json!(origin);
    frame
}

#[tokio::test]
async fn history_and_live_keep_one_text_frame_per_user_message() {
    timeout(WAIT, async {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let a = json!({"id": "a".repeat(64), "mime": "image/png", "name": "sample.png", "width": 640, "height": 480, "bytes": 512});
        let b = json!({"id": "b".repeat(64), "mime": "image/png", "name": "sample.png", "width": 320, "height": 200, "bytes": 2048});
        let media = [json!([a]), json!([a, b]), json!([])];
        let mut history = Vec::new();
        for (index, user) in ["", "H-caption\n", "H-plain"].into_iter().enumerate() {
            history.push(json!({"role": "user", "content": user, "media": media[index]}));
            history.push(json!({"role": "assistant", "content": format!("H-reply{index}")}));
        }
        let (mut agent, before) = load(&gateway, &home, json!(history)).await;
        for (index, user) in ["", "L-caption\n", "L-plain"].into_iter().enumerate() {
            gateway.push(committed(index, user, &media[index]));
            gateway.push(wing_event(SESSION, text(&format!("L-reply{index}"))));
        }
        let after = agent.live_updates(&gateway).await;
        agent.shutdown(&gateway).await;
        let expected = |prefix| [
            chunk("user_message_chunk", "[Image #1 640×480 512B]"),
            chunk("agent_message_chunk", &format!("{prefix}-reply0")),
            chunk("user_message_chunk", &format!("{prefix}-caption\n[Image #1 640×480 512B]\n[Image #2 320×200 2KB]")),
            chunk("agent_message_chunk", &format!("{prefix}-reply1")),
            chunk("user_message_chunk", &format!("{prefix}-plain")),
            chunk("agent_message_chunk", &format!("{prefix}-reply2")),
        ];
        assert_eq!((before.as_slice(), after.as_slice()), (expected("H").as_slice(), expected("L").as_slice()));
    }).await.expect("ACP media scenario timed out");
}

#[tokio::test]
async fn empty_user_messages_stay_silent() {
    timeout(WAIT, async {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let (mut agent, before) = load(
            &gateway,
            &home,
            json!([{"role": "user", "content": "", "media": []}]),
        )
        .await;
        gateway.push(committed(0, "", &json!([])));
        let after = agent.live_updates(&gateway).await;
        agent.shutdown(&gateway).await;
        assert!(
            before.is_empty() && after.is_empty(),
            "history: {before:?}, live: {after:?}"
        );
    })
    .await
    .expect("ACP empty media scenario timed out");
}

#[tokio::test]
async fn generated_commit_fixture_keeps_its_media_label() {
    timeout(WAIT, async {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let (mut agent, before) = load(&gateway, &home, json!([])).await;
        assert!(before.is_empty(), "{before:?}");
        let fixture = include_str!("fixtures/wire_events.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("generated event fixture"))
            .find(|frame| frame["type"] == "user_message_committed")
            .expect("committed fixture");
        assert_eq!(fixture["session_id"], SESSION);
        gateway.push(fixture);
        let updates = agent.live_updates(&gateway).await;
        agent.shutdown(&gateway).await;
        assert_eq!(
            updates,
            [chunk(
                "user_message_chunk",
                "hello from the gateway\n[Image #1 640×480 4KB]"
            )]
        );
    })
    .await
    .expect("ACP fixture scenario timed out");
}
