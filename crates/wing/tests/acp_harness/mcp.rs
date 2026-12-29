//! Private MCP calls over real agent pipes and a controlled gateway.
use super::*;

async fn mcp_proxy(home: &TempHome) -> (RawAgent, String) {
    let mut agent = RawAgent::spawn_with_args(home, &["--trust-mcp-acp", "t3-code"]);
    agent
        .send(
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":2,"info":{"name":"t3-code","version":"1"},"capabilities":{}
            }}),
        )
        .await;
    let hello = agent.next_frame().await;
    assert!(hello["result"]["capabilities"]["session"]["mcp"]["acp"].is_object());
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{
        "cwd":home.path(),"mcpServers":[{"type":"acp","name":"t3-code","serverId":"t3-code"}]
    }})).await;
    for (method, result) in [
        ("mcp/connect", json!({"connectionId":"route"})),
        (
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}}),
        ),
        ("notifications/initialized", Value::Null),
        (
            "tools/list",
            json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
        ),
    ] {
        let frame = agent.next_frame().await;
        assert_eq!(
            frame["params"].get("method").unwrap_or(&frame["method"]),
            method
        );
        if !result.is_null() {
            agent
                .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":result}))
                .await;
        }
    }
    let session = agent.next_frame().await;
    (
        agent,
        session["result"]["sessionId"].as_str().unwrap().to_owned(),
    )
}

/// An ordinary RPC, a foreign prompt and a duplicate must never consume a private approval.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_calls_need_both_prompt_ids_and_a_fresh_private_call_id() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, session) = mcp_proxy(&home).await;
    let sid = session.as_str();
    agent
        .send(
            json!({"jsonrpc":"2.0","method":"session/prompt","id":3,"params":{
                "sessionId":sid,"prompt":[{"type":"text","text":"test"}]
            }}),
        )
        .await;
    let prompt = gateway
        .wait_ws_inbound("scoped prompt", |f| f["content"] == "test")
        .await;
    let event = commit_prompt(&gateway, sid, &prompt);
    agent.until_response(3).await;
    let valid = json!({"type":"tool_call_request","call_id":"once","name":prompt["scoped_tools"][0]["name"],
        "session_id":sid,"request_id":prompt["request_id"],"arguments":{"actual":true}});
    for (key, value) in [
        ("session_id", "other"),
        ("request_id", "other"),
        ("name", "other"),
    ] {
        let mut foreign = valid.clone();
        foreign[key] = json!(value);
        foreign["arguments"] = json!({"foreign":true});
        gateway.push(foreign);
    }
    gateway.push(json!({"type":"tool_call_request","call_id":"ordinary","name":valid["name"],"arguments":{}}));
    gateway.push(valid.clone());
    gateway.push(valid.clone());
    let permission = agent.next_frame().await;
    assert_eq!(permission["method"], "session/request_permission");
    assert_ne!(
        permission["params"]["subject"]["toolCall"]["toolCallId"],
        valid["call_id"]
    );
    assert_eq!(
        permission["params"]["subject"]["toolCall"]["rawInput"]["arguments"],
        valid["arguments"]
    );
    agent.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    let call = agent.next_frame().await;
    assert_eq!(call["params"]["method"], "tools/call");
    agent.send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[{"type":"text","text":"accepted"}]}})).await;
    let reply = gateway
        .wait_ws_inbound("private tool result", |f| f["type"] == "tool_call_result")
        .await;
    assert_eq!(reply["call_id"], "once");
    assert_eq!(reply["result"], "accepted");
    gateway.push(valid.clone());
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    loop {
        let update = agent.next_update().await;
        if update["state"] == "idle" {
            break;
        }
    }
    gateway.push(valid);
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":4,"params":{"sessionId":sid}}))
        .await;
    let disconnect = agent.next_frame().await;
    assert_eq!(disconnect["method"], "mcp/disconnect");
    agent
        .send(json!({"jsonrpc":"2.0","id":disconnect["id"],"result":{}}))
        .await;
    agent.until_response(4).await;
    assert_eq!(gateway.ws_inbound().len(), 2);
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_proxy_retries_dirty_pages_and_rejects_lossy_calls_before_approval() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    let changed = json!({"jsonrpc":"2.0","method":"mcp/message","params":{
        "connectionId":"route","method":"notifications/tools/list_changed","params":{}
    }});
    let prompt = json!({"jsonrpc":"2.0","method":"session/prompt","id":5,"params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"test"}]
    }});
    let page = |name: &str| json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}]});
    agent.send(changed.clone()).await;
    agent.send(prompt.clone()).await;
    for n in 0..3 {
        let request = next_list(&mut agent).await;
        agent.send(changed.clone()).await;
        agent
            .send(json!({"jsonrpc":"2.0","id":request["id"],"result":page(&format!("stale-{n}"))}))
            .await;
    }
    let error = agent.response(5).await;
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("kept changing")
    );
    assert!(gateway.ws_inbound().is_empty());
    agent.send(prompt).await;
    let list = next_list(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":list["id"],"result":page("fresh`tool`")}))
        .await;
    let inbound = gateway
        .wait_ws_inbound("recovered prompt", |f| f["content"] == "test")
        .await;
    let specs = inbound["scoped_tools"].as_array().unwrap();
    assert_eq!(specs.len(), 1);
    let name = specs[0]["name"].as_str().unwrap();
    assert!(name.starts_with("mcp_t3-code_fresh_tool__"));
    let event = commit_prompt(&gateway, &sid, &inbound);
    agent.until_response(5).await;
    let call = |id: &str, arguments: Value| {
        json!({"type":"tool_call_request","session_id":sid,
        "request_id":inbound["request_id"],"call_id":id,"name":name,"arguments":arguments})
    };
    for (id, args, message) in [
        (
            "lossy",
            json!({"items":[{"id":9007199254740993_u64}]}),
            "JavaScript",
        ),
        ("signed", json!({"value":-0.0}), "JavaScript"),
        ("malformed", json!([]), "lossless"),
    ] {
        gateway.push(call(id, args));
        let reply = gateway
            .wait_ws_inbound("refusal without permission", |f| f["call_id"] == id)
            .await;
        assert_eq!(reply["is_error"], true);
        assert!(reply["result"].as_str().unwrap().contains(message));
    }
    let exact =
        json!({"bounds":[-9007199254740991_i64,9007199254740991_u64],"note":"see `README`"});
    gateway.push(call("exact", exact.clone()));
    let card = agent.next_frame().await;
    assert_eq!(card["method"], "session/request_permission");
    let title = card["params"]["title"].as_str().unwrap();
    assert!(!title.contains('`'));
    let description: Value = serde_json::from_str(title.split_once('\n').unwrap().1).unwrap();
    assert_eq!(
        description,
        json!({"server":"t3-code","tool":"fresh`tool`","arguments":exact})
    );
    assert_eq!(
        description,
        card["params"]["subject"]["toolCall"]["rawInput"]
    );
    agent.send(json!({"jsonrpc":"2.0","id":card["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    let rpc = agent.next_frame().await;
    assert_eq!(
        rpc["params"]["params"],
        json!({"name":"fresh`tool`","arguments":exact})
    );
    agent
        .send(json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"secret"}}))
        .await;
    let reply = gateway
        .wait_ws_inbound("failed call", |f| f["call_id"] == "exact")
        .await;
    assert_eq!(reply["result"], "MCP client request failed");
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    while agent.next_update().await["state"] != "idle" {}
    agent.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_stdio_grant_pagination_cancellation_and_failed_media() {
    use std::os::unix::fs::PermissionsExt;

    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let script = home.path().join("mcp.sh");
    std::fs::write(&script, include_str!("mcp.sh")).unwrap();
    let marker = home.path().join("marker");
    let mut entry = json!({"name":"local","command":"/bin/sh","args":[script, marker],
        "env":[{"name":"MCP_TEST","value":"authorized"}]});
    let manifest = home.path().join("manifest.json");
    std::fs::write(&manifest, json!([entry]).to_string()).unwrap();
    std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut agent =
        RawAgent::spawn_with_args(&home, &["--trust-mcp-stdio", manifest.to_str().unwrap()]);
    agent
        .send(
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":2,"info":{"name":"fixture","version":"1"},"capabilities":{}
            }}),
        )
        .await;
    assert_eq!(agent.response(1).await["result"]["protocolVersion"], 2);
    entry["type"] = json!("stdio");
    let mut edited = entry.clone();
    edited["env"][0]["value"] = json!("untrusted");
    for denied in [
        json!([edited]),
        json!([entry, entry]),
        json!([{"type":"http","name":"local"}]),
        json!([{"type":"acp","name":"t3-code","serverId":"t3-code"}]),
    ] {
        agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{"cwd":home.path(),"mcpServers":denied}})).await;
        let error = agent.response(2).await;
        assert_eq!(error["error"]["code"], -32602, "{error}");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("mcpServers")
        );
        assert!(!error.to_string().contains("untrusted"));
    }
    assert_eq!(gateway.count("/api/session/create"), 0);
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{"cwd":home.path(),"mcpServers":[entry]}})).await;
    let session = agent.response(2).await;
    let sid = session["result"]["sessionId"]
        .as_str()
        .expect("authorized server");
    let prompt = json!({"jsonrpc":"2.0","method":"session/prompt","id":3,"params":{"sessionId":sid,"prompt":[{"type":"text","text":"private"}]}});
    agent.send(prompt.clone()).await;
    let inbound = gateway
        .wait_ws_inbound("private prompt", |f| f["content"] == "private")
        .await;
    let tools = inbound["scoped_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    let alias = tools[0]["name"].as_str().unwrap();
    assert!(alias.starts_with("mcp_local_fresh_"));
    let event = commit_prompt(&gateway, sid, &inbound);
    agent.until_response(3).await;
    for (id, arguments, answer) in [
        ("deny", json!({}), "reject"),
        ("cancel", json!({"hold":true}), "allow"),
        (
            "media",
            json!({"n":9007199254740993_u64,"note":"see `README`"}),
            "allow",
        ),
    ] {
        gateway.push(json!({"type":"tool_call_request","call_id":id,"name":alias,"session_id":sid,"request_id":inbound["request_id"],"arguments":arguments}));
        let card = agent.next_frame().await;
        assert_eq!(card["method"], "session/request_permission");
        let title = card["params"]["title"].as_str().unwrap();
        assert!(!title.contains('`') && !card.to_string().contains("MCP_TEST"));
        assert_eq!(
            serde_json::from_str::<Value>(title.split_once('\n').unwrap().1).unwrap(),
            json!({"server":"local","tool":"fresh","arguments":arguments})
        );
        agent.send(json!({"jsonrpc":"2.0","id":card["id"],"result":{"outcome":{"outcome":"selected","optionId":answer}}})).await;
        if id == "cancel" {
            let read = |ext| {
                std::fs::read_to_string(marker.with_extension(ext))
                    .ok()
                    .filter(|s| s.ends_with('\n'))
            };
            let held = wait_until("held call", || read("held")).await;
            gateway.push(json!({"type":"tool_call_cancel","call_id":id}));
            let cancelled = wait_until("cancellation", || read("cancelled")).await;
            assert_eq!(
                serde_json::from_str::<Value>(&cancelled).unwrap()["params"]["requestId"],
                held.trim()
            );
            continue;
        }
        let reply = gateway
            .wait_ws_inbound("private result", |f| f["call_id"] == id)
            .await;
        assert_eq!(reply["is_error"], true);
        if id == "deny" {
            assert_eq!(reply["result"], "MCP tool permission denied");
        } else {
            assert_eq!(reply["result"], "first\nlast");
            assert_eq!(reply["media"], json!([{"mime":"image/png","data":"YQ=="}]));
        }
    }
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    while agent.next_update().await["state"] != "idle" {}
    agent.send(prompt).await;
    let failure = agent.response(3).await;
    assert!(
        failure["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lossless")
    );
    assert_eq!(gateway.ws_inbound().len(), 3);
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_refresh_is_distinct_from_a_bad_page() {
    use tokio::io::AsyncWriteExt;

    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    let prompt = json!({"jsonrpc":"2.0","method":"session/prompt","id":5,"params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"not submitted"}]
    }});
    agent
        .send(json!({"jsonrpc":"2.0","method":"mcp/message","params":{
            "connectionId":"route","method":"notifications/tools/list_changed","params":{}
        }}))
        .await;
    agent.send(prompt.clone()).await;
    let waiting = next_list(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    let cancel = agent.next_frame().await;
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], waiting["id"]);
    assert_eq!(agent.response(5).await["error"]["code"], -32800);
    for (page, detail) in [
        (
            r#"{"tools":[{"name":"overflow","inputSchema":{"type":"object","const":1e500}}]}"#,
            "lossless",
        ),
        (
            r#"{"tools":[{"name":"bad","inputSchema":{"type":"array"}}]}"#,
            "inputSchema",
        ),
        (
            r#"{"tools":[{"name":"dup","inputSchema":{"type":"object"}},{"name":"dup","inputSchema":{"type":"object"}}]}"#,
            "Duplicate",
        ),
        (r#"{"tools":[],"nextCursor":""}"#, "cursor"),
    ] {
        agent.send(prompt.clone()).await;
        let id = &next_list(&mut agent).await["id"];
        let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{page}}}\n");
        agent.stdin.write_all(line.as_bytes()).await.unwrap();
        let failure = agent.response(5).await;
        assert_eq!(failure["error"]["code"], -32603);
        assert!(
            failure["error"]["message"]
                .as_str()
                .unwrap()
                .contains(detail),
            "{failure}"
        );
    }
    assert!(gateway.ws_inbound().is_empty());
    agent.shutdown().await;
}

async fn next_list(agent: &mut RawAgent) -> Value {
    loop {
        let frame = agent.next_frame().await;
        if frame["method"] == "session/update" {
            continue;
        }
        assert_eq!(frame["params"]["method"], "tools/list");
        assert_eq!(frame["params"]["params"], json!({}));
        return frame;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_rejects_untrusted_manifests_before_connecting() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let file = home.path().join("trust.json");
    let link = home.path().join("link");
    let marker = home.path().join("started");
    let env = json!({"name":"TOKEN", "value":"private-marker"});
    let entry = json!({"name":"local", "command":"/usr/bin/touch", "args":[marker], "env":[env]});
    let check = async |path: &std::path::Path, detail: &str| {
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_wing"))
                .kill_on_drop(true)
                .current_dir(home.path())
                .env("WING_HOME", home.path())
                .args(["acp", "--trust-mcp-stdio"])
                .arg(path)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(
            error.contains(detail) && !error.contains("private-marker"),
            "{error}"
        );
        assert!(!marker.exists());
        assert!(gateway.requests().is_empty());
    };
    std::fs::write(&file, json!([entry]).to_string()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    check(&file, "chmod 600").await;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    check(file.file_name().unwrap().as_ref(), "absolute path").await;
    symlink(&file, &link).unwrap();
    check(&link, "wing error").await;
    check(home.path(), "regular MCP trust file").await;
    let fifo = home.path().join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    check(&fifo, "regular MCP trust file").await;
    std::fs::write(&file, "[private-marker").unwrap();
    check(&file, "Invalid MCP trust file").await;
    let mut repeated = entry.clone();
    repeated["env"] = json!([env, env]);
    let mut relative = entry.clone();
    relative["command"] = json!("touch");
    for invalid in [json!([entry, entry]), json!([repeated]), json!([relative])] {
        std::fs::write(&file, invalid.to_string()).unwrap();
        check(&file, "Expected unique MCP").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_failed_unsubscribe_keeps_the_existing_catalog_and_connection() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    let (reached, fail) = gateway.hold_next("/api/session/unsubscribe");
    fail.send(Some((503, json!({"detail":"unavailable"}))))
        .unwrap();
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":5,"params":{"sessionId":sid}}))
        .await;
    let response = agent.response(5).await;
    assert_eq!(response["error"]["code"], -32603, "{response}");
    reached.await.unwrap();
    assert_eq!(gateway.count("/api/session/subscribe"), 2);
    agent.send(json!({"jsonrpc":"2.0","method":"session/prompt","id":6,"params":{"sessionId":sid,"prompt":[{"type":"text","text":"recover"}]}})).await;
    let prompt = gateway
        .wait_ws_inbound("restored prompt", |f| f["content"] == "recover")
        .await;
    assert_eq!(prompt["scoped_tools"].as_array().unwrap().len(), 1);
    let event = commit_prompt(&gateway, &sid, &prompt);
    agent.until_response(6).await;
    gateway.push(json!({"type":"tool_call_request","call_id":"recovered","name":prompt["scoped_tools"][0]["name"],"session_id":sid,"request_id":prompt["request_id"],"arguments":{}}));
    let permission = agent.next_frame().await;
    assert_eq!(permission["method"], "session/request_permission");
    agent.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    let request = agent.next_frame().await;
    assert_eq!(request["params"]["connectionId"], "route");
    assert_eq!(request["params"]["method"], "tools/call");
    agent.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[{"type":"text","text":"ok"}]}})).await;
    let reply = gateway
        .wait_ws_inbound("restored RPC", |f| f["call_id"] == "recovered")
        .await;
    assert_eq!(reply["result"], "ok");
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    while agent.next_update().await["state"] != "idle" {}
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":7,"params":{"sessionId":sid}}))
        .await;
    let disconnect = agent.next_frame().await;
    assert_eq!(disconnect["method"], "mcp/disconnect");
    assert_eq!(gateway.count("/api/session/unsubscribe"), 2);
    agent
        .send(json!({"jsonrpc":"2.0","id":disconnect["id"],"result":{}}))
        .await;
    assert!(agent.response(7).await.get("result").is_some());
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_disconnect_timeout_is_visible_on_close_and_entry_is_released() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    let close = json!({"jsonrpc":"2.0","method":"session/close","id":8,"params":{"sessionId":sid}});
    agent.send(close.clone()).await;
    let disconnect = loop {
        let frame = agent.next_frame().await;
        if frame["method"] != "session/update" {
            break frame;
        }
    };
    assert_eq!(disconnect["method"], "mcp/disconnect");
    let cancel = agent.next_frame().await;
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], disconnect["id"]);
    let response = agent.response(8).await;
    assert_eq!(response["error"]["message"], "MCP disconnect timed out");
    agent.send(close).await;
    assert!(agent.response(8).await.get("result").is_some());
    assert_eq!(gateway.count("/api/session/unsubscribe"), 1);
    agent.shutdown().await;
}

fn private_call(sid: &str, prompt: &Value, id: &str) -> Value {
    json!({"type":"tool_call_request", "session_id":sid, "request_id":prompt["request_id"],
        "call_id":id, "name":prompt["scoped_tools"][0]["name"], "arguments":{"key":id}})
}

async fn wait_ack(agent: &mut RawAgent, sid: &str, id: u64, prompt: &Value) {
    let message = format!("msg-{}", prompt["request_id"].as_str().unwrap());
    let mut echoed = false;
    loop {
        let frame = agent.next_frame().await;
        if frame["id"] == id {
            assert!(echoed, "ACK missing its user echo: {frame}");
            assert_eq!(frame["result"]["messageId"], message);
            break;
        }
        assert_eq!(
            frame["method"], "session/update",
            "interaction before ACK: {frame}"
        );
        let update = &frame["params"]["update"];
        if frame["params"]["sessionId"] == sid && update["sessionUpdate"] == "user_message" {
            assert!(!echoed);
            assert_eq!(update["messageId"], message);
            assert_eq!(update["content"][0]["text"], prompt["content"]);
            echoed = true;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_early_rpc_waits_for_its_own_ack_without_blocking_other_sessions() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":7,"params":{"cwd":home.path(),"mcpServers":[]}})).await;
    let other = agent.response(7).await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let send = |n, s: &str| json!({"jsonrpc":"2.0","method":"session/prompt","id":n,"params":{"sessionId":s,"prompt":[{"type":"text","text":s}]}});
    agent.send(send(3, &sid)).await;
    let first = gateway
        .wait_ws_inbound("first prompt", |f| f["content"] == sid)
        .await;
    // Force the private RPC ahead of its ACK by withholding the commit until the other session is idle.
    gateway.push(private_call(&sid, &first, "withdrawn"));
    gateway.push(json!({"type":"tool_call_cancel","call_id":"withdrawn"}));
    gateway.push(private_call(&sid, &first, "pending"));
    gateway.push(private_call(&sid, &first, "pending"));
    agent.send(send(4, &other)).await;
    let second = gateway
        .wait_ws_inbound("second prompt", |f| f["content"] == other)
        .await;
    let event = commit_prompt(&gateway, &other, &second);
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    wait_ack(&mut agent, &other, 4, &second).await;
    assert_eq!(agent.next_update().await["state"], "idle");
    let event = commit_prompt(&gateway, &sid, &first);
    wait_ack(&mut agent, &sid, 3, &first).await;
    let card = agent.next_frame().await;
    assert_eq!(card["method"], "session/request_permission");
    assert_eq!(card["params"]["sessionId"], sid);
    assert_eq!(
        card["params"]["subject"]["toolCall"]["rawInput"]["arguments"]["key"],
        "pending"
    );
    agent.send(json!({"jsonrpc":"2.0","id":card["id"],"result":{"outcome":{"outcome":"selected","optionId":"reject"}}})).await;
    let reply = gateway
        .wait_ws_inbound("denied", |f| f["call_id"] == "pending")
        .await;
    assert_eq!(reply["is_error"], true);
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    assert_eq!(agent.next_update().await["state"], "idle");
    assert_eq!(gateway.ws_inbound().len(), 3);
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_before_commit_still_acks_and_cannot_release_an_approval() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let (mut agent, sid) = mcp_proxy(&home).await;
    let prompt = |id, text: &str| {
        json!({"jsonrpc":"2.0","method":"session/prompt","id":id,
        "params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}})
    };
    agent.send(prompt(3, "cancel")).await;
    let first = gateway
        .wait_ws_inbound("submitted", |f| f["content"] == "cancel")
        .await;
    gateway.push(private_call(&sid, &first, "cancelled"));
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    // The next inbound request is a dispatch barrier for the cancel notification.
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/list","id":8,"params":{}}))
        .await;
    assert!(agent.response(8).await["result"]["sessions"].is_array());
    let (reached, release) = gateway.hold_next("/api/session/interrupt");
    let event = commit_prompt(&gateway, &sid, &first);
    wait_ack(&mut agent, &sid, 3, &first).await;
    reached.await.unwrap();
    release
        .send(Some((503, json!({"detail":"unavailable"}))))
        .unwrap();
    let idle = agent.next_update().await;
    assert_eq!(idle["state"], "idle");
    assert_eq!(idle["stopReason"], "error");
    gateway.push(event(done()));
    agent.send(prompt(4, "failed")).await;
    let second = gateway
        .wait_ws_inbound("failed submission", |f| f["content"] == "failed")
        .await;
    gateway.push(private_call(&sid, &second, "doomed"));
    gateway.push(request_event(
        &sid,
        second["request_id"].as_str().unwrap(),
        json!({"type":"error","message":"not committed"}),
    ));
    assert!(agent.response(4).await.get("error").is_some());
    agent.send(prompt(5, "next")).await;
    let last = gateway
        .wait_ws_inbound("next prompt", |f| f["content"] == "next")
        .await;
    let event = commit_prompt(&gateway, &sid, &last);
    wait_ack(&mut agent, &sid, 5, &last).await;
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    assert_eq!(agent.next_update().await["state"], "idle");
    assert_eq!(gateway.ws_inbound().len(), 3);
    agent.shutdown().await;
}
