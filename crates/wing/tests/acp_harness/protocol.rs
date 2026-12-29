//! Exercise the negotiated wire format with real stdio framing and ordered gateway events.
use super::*;

impl RawAgent {
    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0", "id":20, "method":method, "params":params}))
            .await;
        self.response(20).await
    }

    async fn new_session(&mut self, home: &TempHome) -> String {
        let response = self
            .rpc("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
            .await;
        response["result"]["sessionId"].as_str().unwrap().to_owned()
    }

    async fn prompt(&mut self, gw: &FakeGateway, sid: &str, text: &str) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}})).await;
        gw.wait_ws_inbound("submitted prompt", |frame| {
            frame["content"] == text && frame["session_id"] == sid
        })
        .await
    }

    async fn idle(&mut self) -> Value {
        loop {
            let update = self.next_update().await;
            if update["sessionUpdate"] == "state_update" && update["state"] == "idle" {
                return update;
            }
        }
    }
}

#[test]
fn top_level_stdio_flags_cannot_change_acp_defaults() {
    for args in [
        vec!["--yolo", "acp"],
        vec!["--model", "private-marker", "acp"],
        vec!["--tools", "Read", "acp"],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_wing"))
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("wing acp --help") && !err.contains("private-marker"),
            "{err}"
        );
    }
}

#[tokio::test]
async fn rejected_parameters_cannot_open_or_mutate_a_session() {
    for version in [1, 2] {
        let gw = FakeGateway::start();
        let home = TempHome::new(gw.port());
        let mut agent = RawAgent::spawn(&home);
        assert_eq!(
            agent.rpc("session/list", json!({})).await["error"]["code"],
            -32600
        );
        let init = |v| json!({"protocolVersion":v,"clientCapabilities":{},"capabilities":{},"info":{"name":"test","version":"1"}});
        assert_eq!(
            agent.rpc("initialize", init(version)).await["result"]["protocolVersion"],
            version
        );
        assert_eq!(
            agent.rpc("initialize", init(3 - version)).await["error"]["code"],
            -32602
        );
        for (method, params) in [
            (
                "session/new",
                json!({"cwd":home.path(),"mcpServers":[{"env":"private-marker"}]}),
            ),
            (
                "session/new",
                json!({"cwd":home.path(),"additionalDirectories":["/private-marker"]}),
            ),
            (
                "session/new",
                json!({"cwd":home.path(),"private-marker":true}),
            ),
            (
                "session/resume",
                json!({"cwd":home.path(),"sessionId":"old","mcpServers":[],"replayFrom":{"type":"private-marker"}}),
            ),
            ("session/list", json!({"cwd":"private-marker"})),
            (
                "session/prompt",
                json!({"sessionId":"s","prompt":[{"type":"audio","data":"private-marker"}]}),
            ),
            ("session/prompt", json!({"sessionId":"s","prompt":[]})),
            (
                "session/prompt",
                json!({"sessionId":"s","prompt":"private-marker"}),
            ),
            (
                "session/set_config_option",
                json!({"sessionId":"s","configId":"model","type":"boolean","value":true}),
            ),
        ] {
            let error = agent.rpc(method, params).await;
            assert_eq!(error["error"]["code"], -32602, "{method}: {error}");
            assert!(!error.to_string().contains("private-marker"));
        }
        assert!(
            gw.requests_for("/api/session/create").is_empty()
                && gw.requests_for("/api/session/resume").is_empty()
        );
        assert!(gw.requests_for("/api/session/update").is_empty() && gw.ws_inbound().is_empty());
        let page = agent.rpc("session/list", json!({"cwd":home.path()})).await;
        assert!(page["result"]["sessions"].is_array(), "{page}");
        assert!(!agent.new_session(&home).await.is_empty());
        assert_eq!(gw.requests_for("/api/session/create").len(), 1);
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn config_errors_are_actionable_and_a_committed_write_survives_a_failed_refresh() {
    for version in [1, 2] {
        let gw = FakeGateway::start();
        gw.set_models(models_catalog(&[("fake", &[("echo", "echo", "Echo")])]));
        let home = TempHome::new(gw.port());
        let mut agent = RawAgent::initialized(&home, version).await;
        let sid = agent.new_session(&home).await;
        let setting = |key: &str, value: &str| json!({"sessionId":sid,"type":"id","configId":key,"value":value});
        let method = "session/set_config_option";
        for path in ["/api/models", "/api/session/info", "/api/session/update"] {
            let (reached, release) = gw.hold_next(path);
            release
                .send(Some((
                    503,
                    json!({"detail":"Authorization: Bearer private-marker"}),
                )))
                .unwrap();
            let error = agent.rpc(method, setting("model", "echo")).await;
            reached.await.unwrap();
            assert_eq!(error["error"]["code"], -32603, "{error}");
            assert!(error["error"]["message"].as_str().unwrap().contains("503"));
            assert!(!error.to_string().contains("private-marker"));
        }
        let invalid = agent
            .rpc(method, setting("effort", "outside-catalog"))
            .await;
        assert_eq!(invalid["error"]["code"], -32602);
        let (updating, resume) = gw.hold_next("/api/session/update");
        agent
            .send(json!({"jsonrpc":"2.0","id":4,"method":method,"params":setting("effort","high")}))
            .await;
        updating.await.unwrap();
        let (refresh, fail) = gw.hold_next("/api/session/info");
        fail.send(Some((503, json!({"detail":"private-marker"}))))
            .unwrap();
        resume.send(None).unwrap();
        let response = agent.response(4).await;
        refresh.await.unwrap();
        let key = if version == 1 { "id" } else { "configId" };
        let options = response["result"]["configOptions"].as_array().unwrap();
        assert!(
            options
                .iter()
                .any(|opt| opt[key] == "effort" && opt["currentValue"] == "high"),
            "{response}"
        );
        assert!(!response.to_string().contains("private-marker"));
        let updated = agent.rpc(method, setting("model", "echo")).await;
        let options = updated["result"]["configOptions"].as_array().unwrap();
        let model = options.iter().find(|opt| opt[key] == "model").unwrap();
        assert_eq!(model["currentValue"], "echo");
        let group = if version == 1 { "group" } else { "groupId" };
        assert_eq!(model["options"][0][group], "fake", "{model}");
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn v2_approval_is_bound_to_the_command_and_never_grants_session_permission() {
    let gw = FakeGateway::start();
    let home = TempHome::new(gw.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let sid = agent.new_session(&home).await;
    for (choice, answer) in [
        ("allow", "Dangerous command: y"),
        ("reject", "Dangerous command: n"),
        ("yolo", "__wing_ask_cancelled__"),
        ("cancel", "__wing_ask_cancelled__"),
    ] {
        let inbound = agent.prompt(&gw, &sid, choice).await;
        let local = commit_prompt(&gw, &sid, &inbound);
        let command = "touch requested";
        gw.push(local(tool_call(choice, "Bash", json!({"command":command}))));
        gw.push(local(command_confirmation(choice, command)));
        let ack = agent.response(3).await;
        assert_eq!(
            ack["result"]["messageId"],
            format!("msg-{}", inbound["request_id"].as_str().unwrap())
        );
        let mut needs_action = false;
        let request = loop {
            let frame = agent.next_frame().await;
            if frame["method"] == "session/request_permission" {
                break frame;
            }
            assert_eq!(frame["method"], "session/update");
            needs_action |= frame["params"]["update"]["state"] == "requires_action";
        };
        assert!(needs_action);
        let params = &request["params"];
        let call = &params["subject"]["toolCall"];
        assert_eq!(call["rawInput"]["command"], command);
        assert_eq!(call["toolCallId"], choice);
        let kinds: Vec<_> = params["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
        let outcome = if choice == "cancel" {
            json!({"outcome":"cancelled"})
        } else {
            json!({"outcome":"selected","optionId":choice})
        };
        agent
            .send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":outcome}}))
            .await;
        let sent = gw
            .wait_ws_inbound("approval reply", |v| v["tool_call_id"] == choice)
            .await;
        assert_eq!(sent["content"], answer);
        assert_eq!(sent["session_id"], sid);
        gw.push(local(tool_call_result(
            choice,
            "Bash",
            "result",
            choice == "allow",
        )));
        gw.push(local(turn_result()));
        assert_eq!(agent.idle().await["stopReason"], "end_turn");
    }
    agent.shutdown().await;
}

#[tokio::test]
async fn v2_idle_tracks_the_visible_external_request_and_its_usage() {
    let gw = FakeGateway::start();
    let home = TempHome::new(gw.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let sid = agent.new_session(&home).await;
    for (stop, expected) in [
        ("max_tokens", "max_tokens"),
        ("refusal", "error"),
        ("end_turn", "end_turn"),
    ] {
        let external = |frame| request_event(&sid, stop, frame);
        gw.push(external(committed(&[stop], "from elsewhere")));
        gw.push(external(reasoning("thought")));
        gw.push(external(text("chunk")));
        gw.push(external(text("again")));
        gw.push(external(
            json!({"type":"assistant_turn","stop_reason":stop,"content_blocks":[]}),
        ));
        gw.push(request_event(&sid, "unrelated", turn_result()));
        let mut result = turn_result();
        result["usage"] = json!({"input_tokens":51,"output_tokens":4,"cached_tokens":3});
        gw.push(external(result));
        let mut ids = Vec::new();
        let idle = loop {
            let update = agent.next_update().await;
            if update["state"] == "idle" {
                break update;
            }
            if matches!(
                update["sessionUpdate"].as_str(),
                Some("agent_message_chunk" | "agent_thought_chunk")
            ) {
                ids.push(update["messageId"].as_str().unwrap().to_owned());
            }
        };
        assert_eq!(ids.len(), 3);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[1], ids[2]);
        assert_eq!(idle["stopReason"], expected, "{idle}");
        assert_eq!(
            idle["usage"],
            json!({"inputTokens":51,"outputTokens":4,"totalTokens":55,"cachedReadTokens":3})
        );
        if stop == "refusal" {
            assert!(
                idle["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("retained")
            );
        }
    }
    agent.shutdown().await;
}

#[tokio::test]
async fn preview_requires_matching_length_digest_and_mime() {
    let gw = FakeGateway::start();
    let home = TempHome::new(gw.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let sid = agent.new_session(&home).await;
    let inbound = agent.prompt(&gw, &sid, "image").await;
    let local = commit_prompt(&gw, &sid, &inbound);
    assert!(agent.response(3).await["result"]["messageId"].is_string());
    let id = "4258699ba0181027db1c32e7d9360339ccf87658015a24cd1424a0a5bd1b329c";
    let wrong = "a".repeat(64);
    for key in [id, &wrong] {
        gw.set_image(&sid, key, PNG);
    }
    let image = |key: &str, len: usize, mime: &str| json!({"id":key,"mime":mime,"bytes":len,"width":1,"height":1});
    let size = PNG.len();
    gw.push(local(tool_call("pic", "Read", json!({"path":"pic.png"}))));
    let mut receipt = tool_call_result("pic", "Read", "visible text", true);
    receipt["tool_media"] = json!([
        image(id, size + 1, "image/png"),
        image(&wrong, size, "image/png"),
        image(id, size, "image/jpeg"),
        image(id, 0, "image/png"),
        image(id, 17 * 1024 * 1024, "image/png"),
        image(id, size, "image/png")
    ]);
    gw.push(local(receipt));
    gw.push(local(turn_result()));
    let mut preview = None;
    loop {
        let update = agent.next_update().await;
        if update["state"] == "idle" {
            assert_eq!(update["stopReason"], "end_turn");
            break;
        }
        if update["toolCallId"] == "pic" && update["content"].is_array() {
            preview = Some(update);
        }
    }
    let card = preview.unwrap();
    let blocks = card["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 13, "{card}");
    assert_eq!(blocks[0]["content"]["text"], "visible text");
    for (index, block) in blocks[1..7].iter().enumerate() {
        let text = block["content"]["text"].as_str().unwrap();
        assert!(text.starts_with(&format!("[Image #{} ", index + 1)) && text.ends_with(']'));
    }
    for (index, block) in blocks[7..12].iter().enumerate() {
        let label = block["content"]["text"].as_str().unwrap();
        assert!(
            label.contains(&format!("Image #{}", index + 1)) && label.contains("unavailable"),
            "{label}"
        );
    }
    assert_eq!(blocks[12]["content"]["mimeType"], "image/png");
    assert_eq!(blocks[12]["content"]["data"], ENCODED);
    assert_eq!(gw.requests_for("/api/session/media").len(), 4);
    agent.shutdown().await;
}
