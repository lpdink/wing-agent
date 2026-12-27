//! Real ACP process with a scripted loopback gateway and raw stdio replies.

#[allow(dead_code, unused_imports, clippy::print_stderr)] // Shared ACP test harness.
mod acp_harness;

use std::process::Stdio;
use std::time::Duration;

use acp_harness::{FakeGateway, TempHome, done, models_catalog, questions_ask, tool_call};
use acp_harness::{turn_result, wing_event};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

struct Round {
    name: &'static str,
    questions: Value,
    reply: Value,
    expected: String,
}

fn notes_round(name: &'static str, content: Value, expected: impl Into<String>) -> Round {
    Round {
        name,
        questions: json!([
            {"id": "q1", "header": "Notes", "question": "Any notes?"},
            {"id": "q2", "header": "Color", "question": "Which color?",
             "options": [{"label": "blue"}, {"label": "green"}]},
            {"id": "q3", "header": "Owner", "question": "Who owns it?"},
        ]),
        reply: json!({"action": "accept", "content": content}),
        expected: expected.into(),
    }
}

fn rounds() -> Vec<Round> {
    let mut rounds = Vec::new();
    for (name, separator, expected_separator) in [
        ("LF", "\n", " "),
        ("CRLF", "\r\n", " "),
        ("CR", "\r", " "),
        ("VT", "\u{b}", " "),
        ("FF", "\u{c}", " "),
        ("FS", "\u{1c}", " "),
        ("GS", "\u{1d}", " "),
        ("RS", "\u{1e}", " "),
        ("NEL", "\u{85}", " "),
        ("LS", "\u{2028}", " "),
        ("PS", "\u{2029}", " "),
        ("space", " ", " "),
        ("literal backslash-n", "\\n", "\\n"),
        ("tab", "\t", "\t"),
    ] {
        rounds.push(notes_round(
            name,
            json!({"q1": format!("alpha{separator}beta"), "q2": "blue", "q3": "Li"}),
            format!("Notes: alpha{expected_separator}beta\nColor: blue\nOwner: Li"),
        ));
    }
    rounds.extend([
        notes_round(
            "next question prefix",
            json!({"q1": "alpha\nColor: green", "q2": "blue", "q3": "Li"}),
            "Notes: alpha Color: green\nColor: blue\nOwner: Li",
        ),
        notes_round(
            "consecutive breaks and missing final answer",
            json!({"q1": "alpha\n\nbeta", "q2": "blue"}),
            "Notes: alpha  beta\nColor: blue\nOwner: (user did not answer)",
        ),
        notes_round(
            "break in final answer",
            json!({"q1": "alpha", "q2": "blue", "q3": "Li\nMing"}),
            "Notes: alpha\nColor: blue\nOwner: Li Ming",
        ),
        notes_round(
            "indent and missing middle answer",
            json!({"q1": "alpha\n beta", "q3": "Li"}),
            "Notes: alpha  beta\nColor: (user did not answer)\nOwner: Li",
        ),
    ]);
    let mut multi = notes_round(
        "multiselect and missing answer",
        json!({"q1": "alpha", "q2": ["green\r\nlight", "blue, deep"]}),
        "Notes: alpha\nColor: green light, blue, deep\nOwner: (user did not answer)",
    );
    multi.questions[1]["multiSelect"] = json!(true);
    multi.questions[1]["options"] = json!([{"label": "green\r\nlight"}, {"label": "blue, deep"}]);
    rounds.push(multi);
    let mut slash = notes_round(
        "unprefixed slash answers",
        json!({"q1": "/review", "q2": "/next", "q3": "Li"}),
        " /review\n/next\nOwner: Li",
    );
    slash.questions[0]["header"] = json!("Line\nNotes");
    slash.questions[1]["header"] = json!("Line\nColor");
    slash.questions[1]["options"] = json!([]);
    rounds.push(slash);
    let mut blank = notes_round(
        "unprefixed blank edges",
        json!({"q1": "\u{1f} \u{1f}", "q2": "blue", "q3": "\u{1f}"}),
        "(user did not answer)\nColor: blue\n(user did not answer)",
    );
    blank.questions[0]["header"] = json!("Line\nNotes");
    blank.questions[2]["header"] = json!("Line\nOwner");
    rounds.push(blank);
    let mut cancel = notes_round("cancel", json!({}), "__wing_ask_cancelled__");
    cancel.reply = json!({"action": "cancel"});
    rounds.push(cancel);
    rounds.push(Round {
        name: "single multiline answer after cancel",
        questions: json!([{"id": "q1", "header": "Notes", "question": "Any notes?"}]),
        reply: json!({"action": "accept", "content": {"q1": "alpha\r\n beta"}}),
        expected: "Notes: alpha\r\n beta".to_string(),
    });
    rounds
}

struct StdioClient {
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl StdioClient {
    async fn send(&mut self, frame: Value) {
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write ACP frame");
    }

    async fn receive(&mut self, session: Option<&Value>) -> Value {
        timeout(WAIT, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("ACP stdout closed");
                let frame: Value = serde_json::from_str(&line).expect("ACP JSON frame");
                if frame["method"] != "session/update" {
                    return frame;
                }
                assert_eq!(Some(&frame["params"]["sessionId"]), session, "{frame}");
            }
        })
        .await
        .expect("timed out waiting for ACP response or request")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::print_stdout)] // With --nocapture, expose exact synthetic WS payloads for replay.
async fn form_answers_stay_with_their_questions() {
    let gateway = FakeGateway::start();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    let home = TempHome::new(gateway.port());
    let mut child = Command::new(env!("CARGO_BIN_EXE_wing"))
        .kill_on_drop(true)
        .arg("acp")
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("WING_HOME", home.path())
        .env(
            "WING_GATEWAY_CMD",
            home.path().join("unexpected-gateway-start"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wing acp");
    let mut client = StdioClient {
        stdin: child.stdin.take().unwrap(),
        lines: BufReader::new(child.stdout.take().unwrap()).lines(),
    };
    client
        .send(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": 1, "clientCapabilities": {"elicitation": {"form": {}}}
            }}),
        )
        .await;
    let initialized = client.receive(None).await;
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    client
        .send(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
                "cwd": home.path(), "mcpServers": []
            }}),
        )
        .await;
    let new = client.receive(None).await;
    assert_eq!(new["id"], 2);
    let session = &new["result"]["sessionId"];
    let sid = session.as_str().expect("new ACP session id");
    let mut mismatches = Vec::new();
    let mut expected_inbound = Vec::new();

    for (index, round) in rounds().into_iter().enumerate() {
        let id = index + 3;
        let tool_id = format!("ask-{id}");
        client
            .send(
                json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": {
                    "sessionId": session, "prompt": [{"type": "text", "text": round.name}]
                }}),
            )
            .await;
        let prompt = gateway
            .wait_ws_inbound(round.name, |frame| {
                frame["session_id"] == *session && frame["content"] == round.name
            })
            .await;
        assert!(prompt["tool_call_id"].is_null(), "{prompt}");
        let request = prompt["request_id"].as_str().expect("prompt request id");
        let local = |event| {
            let mut frame = wing_event(sid, event);
            frame["request_id"] = json!(request);
            frame
        };
        gateway.push(local(
            json!({"type": "user_message_committed", "origin_request_ids": [request],
            "message_uuid": format!("msg-{request}"), "content": round.name, "media": []}),
        ));
        gateway.push(local(tool_call(&tool_id, "AskUserQuestion", json!({}))));
        gateway.push(local(questions_ask(&tool_id, round.questions.clone())));
        let form = client.receive(Some(session)).await;
        assert_eq!(form["method"], "elicitation/create", "{form}");
        assert!(!form["id"].is_null(), "{form}");
        assert_eq!(form["params"]["mode"], "form");
        assert_eq!(form["params"]["sessionId"], *session);
        assert_eq!(form["params"]["toolCallId"], tool_id);
        let properties = form["params"]["requestedSchema"]["properties"]
            .as_object()
            .unwrap();
        let questions = round.questions.as_array().unwrap();
        assert_eq!(properties.len(), questions.len());
        for question in questions {
            let key = question["id"].as_str().unwrap();
            let kind = if question["multiSelect"] == true {
                "array"
            } else {
                "string"
            };
            assert_eq!(properties[key]["type"], kind);
        }
        client
            .send(json!({"jsonrpc": "2.0", "id": form["id"], "result": round.reply}))
            .await;
        let answer = gateway
            .wait_ws_inbound(&tool_id, |frame| frame["tool_call_id"] == tool_id)
            .await;
        assert_eq!(answer["session_id"], *session, "{answer}");
        let actual = answer["content"].as_str().expect("WS answer text");
        println!(
            "ACP matrix {}",
            json!({"case": round.name, "questions": round.questions,
            "actual": actual, "expected": round.expected})
        );
        if actual != round.expected {
            mismatches.push((round.name, actual.to_string(), round.expected));
        }
        gateway.push(local(turn_result()));
        gateway.push(local(done()));
        expected_inbound.extend([prompt, answer]);
        let response = client.receive(Some(session)).await;
        assert_eq!(response["id"], id, "{response}");
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }

    drop(client.stdin);
    let output = timeout(WAIT, child.wait_with_output())
        .await
        .expect("ACP did not exit")
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stderr.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    while let Some(line) = timeout(WAIT, client.lines.next_line())
        .await
        .expect("ACP stdout did not close")
        .unwrap()
    {
        let frame: Value =
            serde_json::from_str(&line).expect("ACP JSON frame after final response");
        assert_eq!(frame["method"], "session/update", "{frame}");
        assert_eq!(frame["params"]["sessionId"], *session);
    }
    assert_eq!(gateway.count("/api/session/create"), 1);
    assert_eq!(gateway.ws_inbound(), expected_inbound);
    assert!(
        mismatches.is_empty(),
        "WS answer mismatches (case, actual, expected): {mismatches:?}"
    );
}
