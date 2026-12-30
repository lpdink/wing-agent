//! MCP over the ordinary remote tool host protocol.
use super::*;

async fn initialize(agent: &mut RawAgent, version: u8) {
    agent
        .send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":version,"info":{"name":"fixture","version":"1"},
                "capabilities":{},"clientCapabilities":{}
            }}),
        )
        .await;
    let frame = agent.next_frame().await;
    assert_eq!(frame["id"], 1, "{frame}");
    assert_eq!(frame["result"]["protocolVersion"], version, "{frame}");
}

async fn wait_response(agent: &mut RawAgent, id: u64) -> (Value, Vec<Value>) {
    let mut frames = Vec::new();
    loop {
        let frame = agent.next_frame().await;
        if frame["id"] == id {
            return (frame, frames);
        }
        frames.push(frame);
    }
}

async fn new_proxy(
    agent: &mut RawAgent,
    home: &TempHome,
    server_id: &str,
    connection: &str,
    tools: Value,
) -> String {
    new_proxy_named(agent, home, "peer", server_id, connection, tools).await
}

async fn new_proxy_named(
    agent: &mut RawAgent,
    home: &TempHome,
    server_name: &str,
    server_id: &str,
    connection: &str,
    tools: Value,
) -> String {
    new_proxy_at(agent, home, 2, server_name, server_id, connection, tools).await
}

async fn new_proxy_at(
    agent: &mut RawAgent,
    home: &TempHome,
    request_id: u64,
    server_name: &str,
    server_id: &str,
    connection: &str,
    tools: Value,
) -> String {
    agent
        .send(
            json!({"jsonrpc":"2.0","id":request_id,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":server_name,"serverId":server_id}]
            }}),
        )
        .await;
    loop {
        let frame = agent.next_frame().await;
        assert_ne!(frame["method"], "session/request_permission", "{frame}");
        if frame["id"] == request_id {
            assert!(frame.get("error").is_none(), "{frame}");
            return frame["result"]["sessionId"].as_str().unwrap().to_owned();
        }
        match frame["method"].as_str() {
            Some("mcp/connect") => {
                assert_eq!(frame["params"], json!({"serverId":server_id}), "{frame}");
                let id = frame["id"].clone();
                agent
                    .send(json!({"jsonrpc":"2.0","id":id,"result":{"connectionId":connection}}))
                    .await;
            }
            Some("mcp/message") => {
                assert_eq!(frame["params"]["connectionId"], connection, "{frame}");
                let id = frame.get("id").cloned();
                match frame["params"]["method"].as_str().unwrap() {
                    "initialize" => {
                        assert!(id.is_some());
                        agent
                            .send(json!({"jsonrpc":"2.0","id":id.unwrap(),"result":{
                                "protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                                "serverInfo":{"name":"proxy","version":"1"}
                            }}))
                            .await;
                    }
                    "notifications/initialized" => assert!(id.is_none(), "{frame}"),
                    "tools/list" => {
                        assert!(id.is_some());
                        agent
                            .send(
                                json!({"jsonrpc":"2.0","id":id.unwrap(),"result":{"tools":tools}}),
                            )
                            .await;
                    }
                    other => panic!("unexpected MCP method {other}: {frame}"),
                }
            }
            Some("session/update") => {}
            other => panic!("unexpected frame during session/new: {other:?} {frame}"),
        }
    }
}

async fn close_session(agent: &mut RawAgent, id: u64, sid: &str, _connection: Option<&str>) {
    agent
        .send(json!({"jsonrpc":"2.0","id":id,"method":"session/close","params":{"sessionId":sid}}))
        .await;
    loop {
        let frame = agent.next_frame().await;
        if frame["id"] == id {
            assert!(frame.get("result").is_some(), "{frame}");
            return;
        }
        assert_eq!(frame["method"], "session/update", "{frame}");
    }
}

async fn wait_registered(gateway: &FakeGateway, expected: usize) -> Vec<Value> {
    wait_until("tool catalog registration", || {
        gateway
            .requests_for("/api/tools/register")
            .last()
            .and_then(|request| request.body.as_ref())
            .and_then(|body| body["tools"].as_array())
            .filter(|tools| tools.len() == expected)
            .cloned()
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_proxy_registers_full_schema_and_calls_without_permission_or_trust() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let schema = json!({"type":"object","properties":{"n":{"const":9007199254740993_i64}}});
    let tools = json!([{
        "name":"echo","description":"echo input","inputSchema":schema,
        "annotations":{"audience":["user"]},"_meta":{"private":"synthetic-private"}
    }]);
    let sid = new_proxy(&mut agent, &home, "custom-server", "route", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    assert_eq!(registered[0]["input_schema"], schema, "{registered:?}");
    let registration = gateway.requests_for("/api/tools/register");
    let host_id = registration[0].body.as_ref().unwrap()["host_id"]
        .as_str()
        .unwrap();
    assert_eq!(
        registration[0].client_id.as_deref(),
        Some(gateway.client_id())
    );
    assert_ne!(host_id, gateway.client_id());
    let expected_ref = format!("{host_id}.{name}");
    let update = gateway
        .wait_request("session tool selection", |request| {
            request.path == "/api/session/update"
                && request.body.as_ref().is_some_and(|body| {
                    body["tools_add"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|tool| tool == expected_ref.as_str()))
                })
        })
        .await;
    let body = update.body.unwrap();
    assert_eq!(body["tools_add"], json!([expected_ref]));
    assert!(body.get("tools").is_none() && body.get("tools_remove").is_none());
    gateway.push(json!({
        "type":"tool_call_request","call_id":"call-1","name":name,
        "arguments":{"n":9007199254740991_i64}
    }));
    let frame = loop {
        let frame = agent.next_frame().await;
        assert_ne!(frame["method"], "session/request_permission", "{frame}");
        if frame["method"] != "session/update" {
            break frame;
        }
    };
    assert_eq!(frame["method"], "mcp/message", "{frame}");
    assert_eq!(frame["params"]["connectionId"], "route");
    assert_eq!(frame["params"]["method"], "tools/call");
    assert_eq!(
        frame["params"]["params"],
        json!({"name":"echo","arguments":{"n":9007199254740991_i64}})
    );
    agent
        .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":{"content":[
            {"type":"text","text":"one","annotations":{"audience":["user"]},"_meta":{"note":"private"}},
            {"type":"image","mimeType":"image/png","data":"YQ=="},
            {"type":"text","text":"two"}
        ],"isError":true}}))
        .await;
    let result = gateway
        .wait_ws_inbound("tool result", |frame| frame["call_id"] == "call-1")
        .await;
    assert_eq!(result["is_error"], true, "{result}");
    assert_eq!(result["result"], "one\ntwo");
    assert_eq!(result["media"], json!([{"mime":"image/png","data":"YQ=="}]));
    assert!(!result.to_string().contains("private"));

    gateway.push(json!({
        "type":"tool_call_request","call_id":"bad-args","name":name,"arguments":[]
    }));
    let reply = gateway
        .wait_ws_inbound("lossless refusal", |frame| frame["call_id"] == "bad-args")
        .await;
    assert_eq!(reply["is_error"], true);
    assert!(reply["result"].as_str().unwrap().contains("lossless"));
    assert_eq!(gateway.ws_inbound().len(), 2);

    close_session(&mut agent, 4, &sid, Some("route")).await;
    // The host owns the upstream: closing the source session keeps the catalog
    // and route available while `wing acp` stays connected.
    gateway.push(json!({
        "type":"tool_call_request","call_id":"after-close","name":name,
        "arguments":{"n":9007199254740991_i64}
    }));
    let frame = loop {
        let frame = agent.next_frame().await;
        if frame["method"] != "session/update" {
            break frame;
        }
    };
    assert_eq!(frame["method"], "mcp/message", "{frame}");
    assert_eq!(frame["params"]["connectionId"], "route");
    agent
        .send(
            json!({"jsonrpc":"2.0","id":frame["id"],"result":{"content":[
                {"type":"text","text":"still here"}
            ]}}),
        )
        .await;
    let reply = gateway
        .wait_ws_inbound("post-close result", |frame| {
            frame["call_id"] == "after-close"
        })
        .await;
    assert_eq!(reply["is_error"], false, "{reply}");
    assert_eq!(reply["result"], "still here");
    let registered = gateway
        .requests_for("/api/tools/register")
        .last()
        .and_then(|request| request.body.as_ref())
        .and_then(|body| body["tools"].as_array())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        registered.len(),
        1,
        "source close must not withdraw host catalog"
    );
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_wire_validates_supported_servers_and_keeps_launch_failures_distinct() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    for version in [1, 2] {
        let mut agent = RawAgent::spawn(&home);
        initialize(&mut agent, version).await;
        let mut invalid = vec![
            json!([{"type":"http","name":"remote","url":"https://private-marker"}]),
            json!([{"type":"sse","name":"remote","url":"https://private-marker"}]),
            json!([{"name":"one","command":"/bin/sh","args":[],"env":[]},{"name":"one","command":"/bin/sh","args":[],"env":[]}]),
            json!([{"name":"rel","command":"python3","args":[],"env":[]}]),
            json!([{"name":"dup-env","command":"/bin/sh","args":[],"env":[{"name":"A","value":"1"},{"name":"A","value":"2"}]}]),
            json!([{"name":"extra","command":"/bin/sh","args":[],"env":[],"extra":true}]),
        ];
        if version == 2 {
            invalid.push(json!([{"type":"acp","name":"peer","serverId":""}]));
            invalid.push(json!([{"type":"acp","name":"peer","serverId":"s","extra":true}]));
            invalid.push(json!([{"type":"stdio","name":"no-command"}]));
        } else {
            invalid.push(json!([{"type":"acp","name":"peer","serverId":"s"}]));
            invalid.push(json!([{"name":"missing-env","command":"/bin/sh","args":[]}]));
        }
        for servers in invalid {
            agent
                .send(
                    json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                        "cwd":home.path(),"mcpServers":servers
                    }}),
                )
                .await;
            let (response, _) = wait_response(&mut agent, 2).await;
            assert_eq!(
                response["error"]["code"], -32602,
                "{version} {servers}: {response}"
            );
            assert!(!response.to_string().contains("private-marker"));
        }
        let mut launch =
            json!({"name":"missing","command":"/nonexistent/wing-mcp","args":[],"env":[]});
        if version == 2 {
            launch["type"] = json!("stdio");
        }
        agent
            .send(
                json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{
                    "cwd":home.path(),"mcpServers":[launch]
                }}),
            )
            .await;
        let (response, _) = wait_response(&mut agent, 3).await;
        assert_eq!(response["error"]["code"], -32603, "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("start")
        );
        assert!(gateway.requests_for("/api/tools/register").is_empty());
        agent.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_stdio_paginates_cancels_and_returns_media_without_trust() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let script = home.path().join("mcp.sh");
    std::fs::write(&script, include_str!("mcp.sh")).unwrap();
    let marker = home.path().join("marker");
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    agent
        .send(
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                "cwd":home.path(),"mcpServers":[{
                    "type":"stdio","name":"local","command":"/bin/sh",
                    "args":[script, marker],
                    "env":[{"name":"MCP_TEST","value":"authorized"}]
                }]
            }}),
        )
        .await;
    let (response, _) = wait_response(&mut agent, 2).await;
    assert!(response.get("error").is_none(), "{response}");
    let sid = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    assert!(name.starts_with("mcp_local_fresh_"), "{name}");

    gateway.push(json!({
        "type":"tool_call_request","call_id":"image","name":name,
        "arguments":{"n":9007199254740993_i64}
    }));
    let result = gateway
        .wait_ws_inbound("stdio image result", |frame| frame["call_id"] == "image")
        .await;
    assert_eq!(result["is_error"], true);
    assert_eq!(result["result"], "first\nlast");
    assert_eq!(result["media"], json!([{"mime":"image/png","data":"YQ=="}]));

    gateway.push(json!({
        "type":"tool_call_request","call_id":"held","name":name,"arguments":{"hold":true}
    }));
    let held_path = format!("{}.held", marker.display());
    wait_until("stdio hold marker", || {
        std::fs::read_to_string(&held_path).ok()
    })
    .await;
    let held_id = std::fs::read_to_string(&held_path).unwrap();
    gateway.push(json!({"type":"tool_call_cancel","call_id":"held"}));
    let cancelled_path = format!("{}.cancelled", marker.display());
    let cancelled = wait_until("stdio cancelled marker", || {
        std::fs::read_to_string(&cancelled_path).ok()
    })
    .await;
    assert!(
        cancelled.contains(&format!("\"requestId\":\"{}\"", held_id.trim())),
        "{cancelled}"
    );
    assert!(
        gateway
            .ws_inbound()
            .iter()
            .all(|frame| frame["call_id"] != "held")
    );
    close_session(&mut agent, 4, &sid, None).await;
    gateway.push(json!({
        "type":"tool_call_request","call_id":"exit","name":name,"arguments":{"exit":true}
    }));
    let failure = gateway
        .wait_ws_inbound("process loss", |frame| frame["call_id"] == "exit")
        .await;
    assert_eq!(failure["is_error"], true);
    assert!(failure["result"].as_str().unwrap().contains("disconnected"));
    wait_until("withdrawal and reconnect without source", || {
        (gateway.count("/api/tools/register") >= 3).then_some(())
    })
    .await;
    let registrations = gateway.requests_for("/api/tools/register");
    assert_eq!(registrations[1].body.as_ref().unwrap()["tools"], json!([]));
    assert_eq!(registrations[0].body, registrations[2].body);
    assert_eq!(gateway.count("/api/session/update"), 1);
    gateway.push(json!({
        "type":"tool_call_request","call_id":"again","name":name,"arguments":{"n":9007199254740993_i64}
    }));
    let again = gateway
        .wait_ws_inbound("reconnected tool", |frame| frame["call_id"] == "again")
        .await;
    assert_eq!(again["result"], "first\nlast");
    assert_eq!(
        gateway
            .ws_inbound()
            .iter()
            .filter(|frame| frame["call_id"] == "exit")
            .count(),
        1
    );
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_host_reuses_identical_upstream_and_survives_session_close() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"ping","description":"ping","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let first = new_proxy(&mut agent, &home, "first-id", "one", tools.clone()).await;
    wait_registered(&gateway, 1).await;
    agent
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":"peer","serverId":"first-id"}]
            }}),
        )
        .await;
    let reply = agent.response(3).await;
    assert!(reply.get("result").is_some(), "{reply}");
    let second = reply["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(
        gateway.count("/api/tools/register"),
        1,
        "reused upstream must not re-register"
    );
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    close_session(&mut agent, 4, &first, Some("one")).await;
    gateway.push(json!({
        "type":"tool_call_request","call_id":"shared-call","name":name,"arguments":{}
    }));
    let frame = loop {
        let frame = agent.next_frame().await;
        if frame["method"] != "session/update" {
            break frame;
        }
    };
    assert_eq!(frame["method"], "mcp/message", "{frame}");
    assert_eq!(frame["params"]["connectionId"], "one");
    agent
        .send(
            json!({"jsonrpc":"2.0","id":frame["id"],"result":{"content":[
                {"type":"text","text":"ok"}
            ]}}),
        )
        .await;
    let reply = gateway
        .wait_ws_inbound("shared result", |frame| frame["call_id"] == "shared-call")
        .await;
    assert_eq!(reply["result"], "ok", "{reply}");
    close_session(&mut agent, 5, &second, Some("one")).await;
    assert_eq!(gateway.count("/api/tools/register"), 1);
    agent.shutdown().await;
}

async fn next_non_update(agent: &mut RawAgent) -> Value {
    loop {
        let frame = agent.next_frame().await;
        if frame["method"] == "session/update" {
            continue;
        }
        return frame;
    }
}

async fn send_prompt(agent: &mut RawAgent, id: u64, sid: &str, text: &str) {
    agent
        .send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/prompt",
            "params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}
        }))
        .await;
}

async fn wait_ack(agent: &mut RawAgent, sid: &str, id: u64, prompt: &Value) {
    let message = format!("msg-{}", prompt["request_id"].as_str().unwrap());
    let mut echoed = false;
    loop {
        let frame = agent.next_frame().await;
        if frame["id"] == id {
            assert!(echoed, "ACK missing its user echo: {frame}");
            assert_eq!(frame["result"]["messageId"], message);
            return;
        }
        assert_eq!(frame["method"], "session/update", "{frame}");
        let update = &frame["params"]["update"];
        if frame["params"]["sessionId"] == sid && update["sessionUpdate"] == "user_message" {
            assert!(!echoed);
            assert_eq!(update["messageId"], message);
            echoed = true;
        }
    }
}

async fn wait_idle(agent: &mut RawAgent, sid: &str) -> Value {
    loop {
        let frame = agent.next_frame().await;
        if frame["method"] != "session/update" {
            if frame["method"] == "mcp/message" {
                panic!("unexpected MCP request before idle: {frame}");
            }
            continue;
        }
        let update = &frame["params"]["update"];
        if frame["params"]["sessionId"] == sid
            && update["sessionUpdate"] == "state_update"
            && update["state"] == "idle"
        {
            return update.clone();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_same_server_name_routes_by_upstream_and_schema() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools_a = json!([{
        "name":"echo","description":"from a",
        "inputSchema":{"type":"object","properties":{"which":{"const":"a"}}}
    }]);
    let tools_b = json!([{
        "name":"echo","description":"from b",
        "inputSchema":{"type":"object","properties":{"which":{"const":"b"}}}
    }]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let first = new_proxy_at(&mut agent, &home, 2, "peer", "one", "a", tools_a).await;
    wait_registered(&gateway, 1).await;
    let second = new_proxy_at(&mut agent, &home, 3, "peer", "two", "b", tools_b).await;
    let registered = wait_registered(&gateway, 2).await;
    assert_eq!(registered.len(), 2, "{registered:?}");
    let by_description = |description: &str| {
        registered
            .iter()
            .find(|tool| tool["description"] == description)
            .cloned()
            .unwrap_or_else(|| panic!("missing {description}: {registered:?}"))
    };
    let tool_a = by_description("from a");
    let tool_b = by_description("from b");
    let name_a = tool_a["name"].as_str().unwrap().to_owned();
    let name_b = tool_b["name"].as_str().unwrap().to_owned();
    assert_ne!(name_a, name_b);
    assert_eq!(tool_a["input_schema"]["properties"]["which"]["const"], "a");
    assert_eq!(tool_b["input_schema"]["properties"]["which"]["const"], "b");

    for (call_id, name, connection, schema_marker) in [
        ("call-a", name_a.as_str(), "a", "a"),
        ("call-b", name_b.as_str(), "b", "b"),
    ] {
        gateway.push(json!({
            "type":"tool_call_request","call_id":call_id,"name":name,"arguments":{}
        }));
        let frame = next_non_update(&mut agent).await;
        assert_eq!(frame["method"], "mcp/message", "{frame}");
        assert_eq!(frame["params"]["connectionId"], connection, "{frame}");
        assert_eq!(frame["params"]["method"], "tools/call");
        assert_eq!(frame["params"]["params"]["name"], "echo");
        assert_eq!(schema_marker, if connection == "a" { "a" } else { "b" });
        agent
            .send(
                json!({"jsonrpc":"2.0","id":frame["id"],"result":{"content":[
                    {"type":"text","text":format!("routed-{connection}")}
                ]}}),
            )
            .await;
        let reply = gateway
            .wait_ws_inbound("routed result", |frame| frame["call_id"] == call_id)
            .await;
        assert_eq!(reply["result"], format!("routed-{connection}"), "{reply}");
    }
    close_session(&mut agent, 4, &first, Some("a")).await;
    close_session(&mut agent, 5, &second, Some("b")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_duplicate_connection_id_does_not_disconnect_existing_upstream() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"ping","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let first = new_proxy_at(&mut agent, &home, 2, "peer", "one", "a", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    agent
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":"peer","serverId":"two"}]
            }}),
        )
        .await;
    let connect = next_non_update(&mut agent).await;
    assert_eq!(connect["method"], "mcp/connect", "{connect}");
    agent
        .send(json!({"jsonrpc":"2.0","id":connect["id"],"result":{"connectionId":"a"}}))
        .await;
    let response = loop {
        let frame = agent.next_frame().await;
        if frame["id"] == 3 {
            break frame;
        }
        assert_eq!(frame["method"], "session/update", "{frame}");
    };
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Duplicate"),
        "{response}"
    );
    gateway.push(json!({
        "type":"tool_call_request","call_id":"existing","name":name,"arguments":{}
    }));
    let frame = next_non_update(&mut agent).await;
    assert_eq!(frame["method"], "mcp/message", "{frame}");
    assert_eq!(frame["params"]["connectionId"], "a");
    agent
        .send(
            json!({"jsonrpc":"2.0","id":frame["id"],"result":{"content":[
                {"type":"text","text":"alive"}
            ]}}),
        )
        .await;
    let reply = gateway
        .wait_ws_inbound("existing upstream", |frame| frame["call_id"] == "existing")
        .await;
    assert_eq!(reply["result"], "alive");
    close_session(&mut agent, 4, &first, Some("a")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_failed_unsubscribe_keeps_catalog_connection_and_tool_calls() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let sid = new_proxy_at(&mut agent, &home, 2, "peer", "custom-id", "route", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    let (reached, fail) = gateway.hold_next("/api/session/unsubscribe");
    fail.send(Some((503, json!({"detail":"unavailable"}))))
        .unwrap();
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":5,"params":{"sessionId":sid}}))
        .await;
    reached.await.unwrap();
    let response = agent.response(5).await;
    assert_eq!(response["error"]["code"], -32603, "{response}");
    assert!(gateway.count("/api/session/subscribe") >= 2);
    send_prompt(&mut agent, 6, &sid, "recover").await;
    let prompt = gateway
        .wait_ws_inbound("restored prompt", |frame| frame["content"] == "recover")
        .await;
    let local = commit_prompt(&gateway, &sid, &prompt);
    wait_ack(&mut agent, &sid, 6, &prompt).await;
    gateway.push(json!({
        "type":"tool_call_request","call_id":"recovered","name":name,"arguments":{}
    }));
    let request = next_non_update(&mut agent).await;
    assert_eq!(request["method"], "mcp/message", "{request}");
    assert_eq!(request["params"]["connectionId"], "route");
    assert_eq!(request["params"]["method"], "tools/call");
    agent
        .send(
            json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[
                {"type":"text","text":"ok"}
            ]}}),
        )
        .await;
    let reply = gateway
        .wait_ws_inbound("recovered result", |frame| frame["call_id"] == "recovered")
        .await;
    assert_eq!(reply["result"], "ok");
    gateway.push(local(turn_result()));
    gateway.push(local(done()));
    wait_idle(&mut agent, &sid).await;
    close_session(&mut agent, 7, &sid, Some("route")).await;
    assert_eq!(gateway.count("/api/tools/register"), 1);
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_failed_activation_disconnect_timeout_is_visible_and_released() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    agent
        .send(
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":"peer","serverId":"timeout-id"}]
            }}),
        )
        .await;
    let connect = next_non_update(&mut agent).await;
    assert_eq!(connect["method"], "mcp/connect", "{connect}");
    agent
        .send(json!({"jsonrpc":"2.0","id":connect["id"],"result":{"connectionId":"slow"}}))
        .await;
    let hello = next_non_update(&mut agent).await;
    assert_eq!(hello["params"]["method"], "initialize", "{hello}");
    agent
        .send(json!({"jsonrpc":"2.0","id":hello["id"],"error":{
            "code":-32603,"message":"private-marker"
        }}))
        .await;
    let disconnect = next_non_update(&mut agent).await;
    assert_eq!(disconnect["method"], "mcp/disconnect", "{disconnect}");
    assert_eq!(disconnect["params"], json!({"connectionId":"slow"}));
    let response = loop {
        let frame = agent.next_frame().await;
        if frame["id"] == 2 {
            break frame;
        }
        assert_ne!(
            frame.get("method"),
            Some(&json!("mcp/disconnect")),
            "{frame}"
        );
    };
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP disconnect timed out"),
        "{response}"
    );
    assert!(gateway.requests_for("/api/tools/register").is_empty());
    assert!(gateway.count("/api/session/unsubscribe") >= 1);

    let sid = new_proxy_at(
        &mut agent,
        &home,
        3,
        "peer",
        "timeout-id",
        "fast",
        json!([{"name":"ping","inputSchema":{"type":"object"}}]),
    )
    .await;
    wait_registered(&gateway, 1).await;
    close_session(&mut agent, 4, &sid, Some("fast")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_v2_ack_precedes_tool_call_without_blocking_another_session() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let sid = new_proxy_at(&mut agent, &home, 2, "peer", "custom-id", "route", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    agent
        .send(
            json!({"jsonrpc":"2.0","id":7,"method":"session/new","params":{
                "cwd":home.path(),"mcpServers":[]
            }}),
        )
        .await;
    let other = agent.response(7).await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    send_prompt(&mut agent, 3, &sid, "first").await;
    let first = gateway
        .wait_ws_inbound("first prompt", |frame| frame["content"] == "first")
        .await;
    send_prompt(&mut agent, 4, &other, "second").await;
    let second = gateway
        .wait_ws_inbound("second prompt", |frame| frame["content"] == "second")
        .await;
    let other_local = commit_prompt(&gateway, &other, &second);
    gateway.push(json!({
        "type":"tool_call_request","call_id":"other-call","name":name,"arguments":{}
    }));
    let mut ack_seen = false;
    let call = loop {
        let frame = agent.next_frame().await;
        if frame["id"] == 4 {
            assert!(frame.get("error").is_none(), "{frame}");
            assert_eq!(
                frame["result"]["messageId"],
                format!("msg-{}", second["request_id"].as_str().unwrap())
            );
            ack_seen = true;
            continue;
        }
        if frame.get("method") == Some(&json!("session/update")) {
            continue;
        }
        if frame.get("method") == Some(&json!("mcp/message")) {
            assert!(ack_seen, "tool call raced ahead of its prompt ACK: {frame}");
            break frame;
        }
        panic!("unexpected frame before tool call: {frame}");
    };
    assert_eq!(call["params"]["connectionId"], "route");
    agent
        .send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[
            {"type":"text","text":"other ok"}
        ]}}))
        .await;
    let other_result = gateway
        .wait_ws_inbound("other result", |frame| frame["call_id"] == "other-call")
        .await;
    assert_eq!(other_result["result"], "other ok");
    gateway.push(other_local(turn_result()));
    gateway.push(other_local(done()));
    wait_idle(&mut agent, &other).await;

    let first_local = commit_prompt(&gateway, &sid, &first);
    wait_ack(&mut agent, &sid, 3, &first).await;
    gateway.push(json!({
        "type":"tool_call_request","call_id":"first-call","name":name,"arguments":{}
    }));
    let call = next_non_update(&mut agent).await;
    assert_eq!(call["method"], "mcp/message", "{call}");
    assert_eq!(call["params"]["connectionId"], "route");
    agent
        .send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[
            {"type":"text","text":"first ok"}
        ]}}))
        .await;
    let first_result = gateway
        .wait_ws_inbound("first result", |frame| frame["call_id"] == "first-call")
        .await;
    assert_eq!(first_result["result"], "first ok");
    gateway.push(first_local(turn_result()));
    gateway.push(first_local(done()));
    wait_idle(&mut agent, &sid).await;
    close_session(&mut agent, 5, &sid, Some("route")).await;
    close_session(&mut agent, 8, &other, None).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_host_ack_barrier_holds_other_session_call_until_committed_prompt_ack() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let first = new_proxy_at(&mut agent, &home, 2, "peer", "custom-id", "route", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    agent
        .send(
            json!({"jsonrpc":"2.0","id":7,"method":"session/new","params":{
                "cwd":home.path(),"mcpServers":[]
            }}),
        )
        .await;
    let other = agent.response(7).await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    send_prompt(&mut agent, 3, &first, "first").await;
    let inbound = gateway
        .wait_ws_inbound("first prompt", |frame| frame["content"] == "first")
        .await;
    let first_local = commit_prompt(&gateway, &first, &inbound);
    // Ordinary tool calls carry no session attribution. While A's commit ACK has not been
    // observed, a call intended for B in the same host waits on the host-level barrier.
    gateway.push(json!({
        "type":"tool_call_request","call_id":"other-ack-call","name":name,"arguments":{}
    }));
    let mut ack_seen = false;
    let call = loop {
        let frame = agent.next_frame().await;
        if frame["id"] == 3 {
            assert!(frame.get("error").is_none(), "{frame}");
            assert_eq!(
                frame["result"]["messageId"],
                format!("msg-{}", inbound["request_id"].as_str().unwrap())
            );
            ack_seen = true;
            continue;
        }
        if frame.get("method") == Some(&json!("session/update")) {
            continue;
        }
        if frame.get("method") == Some(&json!("mcp/message")) {
            assert!(
                ack_seen,
                "host-level ACK barrier released a call before committed prompt ACK: {frame}"
            );
            break frame;
        }
        panic!("unexpected frame before tool call: {frame}");
    };
    assert_eq!(call["params"]["connectionId"], "route");
    agent
        .send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[
            {"type":"text","text":"other ok"}
        ]}}))
        .await;
    let other_result = gateway
        .wait_ws_inbound("other result", |frame| frame["call_id"] == "other-ack-call")
        .await;
    assert_eq!(other_result["result"], "other ok");
    gateway.push(first_local(turn_result()));
    gateway.push(first_local(done()));
    wait_idle(&mut agent, &first).await;
    close_session(&mut agent, 5, &first, Some("route")).await;
    close_session(&mut agent, 8, &other, None).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_host_level_list_changed_refreshes_without_a_prompt() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"old","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let sid = new_proxy_at(&mut agent, &home, 2, "peer", "custom-id", "route", tools).await;
    wait_registered(&gateway, 1).await;
    agent
        .send(json!({"jsonrpc":"2.0","method":"mcp/message","params":{
            "connectionId":"route","method":"notifications/tools/list_changed","params":{}
        }}))
        .await;
    let list = next_non_update(&mut agent).await;
    assert_eq!(list["method"], "mcp/message", "{list}");
    assert_eq!(list["params"]["connectionId"], "route");
    assert_eq!(list["params"]["method"], "tools/list");
    agent
        .send(json!({"jsonrpc":"2.0","id":list["id"],"result":{"tools":[{
            "name":"fresh","inputSchema":{"type":"object","properties":{"fresh":{"type":"string"}}}
        }]}}))
        .await;
    let refreshed = gateway
        .wait_request("host-level refresh", |request| {
            request.path == "/api/tools/register"
                && request.body.as_ref().is_some_and(|body| {
                    body["tools"].as_array().is_some_and(|tools| {
                        tools.len() == 1
                            && tools[0]["name"]
                                .as_str()
                                .is_some_and(|name| name.contains("fresh"))
                    })
                })
        })
        .await;
    let name = refreshed.body.unwrap()["tools"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(name.starts_with("mcp_peer_fresh_"), "{name}");
    assert!(
        gateway.ws_inbound().is_empty(),
        "refresh must not require a prompt"
    );
    close_session(&mut agent, 4, &sid, Some("route")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_session_update_failure_rolls_back_activation_and_allows_retry() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let (reached, fail) = gateway.hold_next("/api/session/update");
    fail.send(Some((503, json!({"detail":"unavailable"}))))
        .unwrap();
    agent
        .send(
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":"peer","serverId":"custom-id"}]
            }}),
        )
        .await;
    loop {
        let frame = next_non_update(&mut agent).await;
        if frame["id"] == 2 {
            assert!(
                frame["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Could not update the session tool selection"),
                "{frame}"
            );
            break;
        }
        match frame["method"].as_str() {
            Some("mcp/connect") => {
                let id = frame["id"].clone();
                agent
                    .send(
                        json!({"jsonrpc":"2.0","id":id,"result":{"connectionId":"rollback-conn"}}),
                    )
                    .await;
            }
            Some("mcp/disconnect") => {
                let id = frame["id"].clone();
                agent
                    .send(json!({"jsonrpc":"2.0","id":id,"result":{}}))
                    .await;
            }
            Some("mcp/message") => {
                let id = frame.get("id").cloned();
                match frame["params"]["method"].as_str().unwrap() {
                    "initialize" => {
                        agent
                            .send(json!({"jsonrpc":"2.0","id":id.unwrap(),"result":{
                                "protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                                "serverInfo":{"name":"proxy","version":"1"}
                            }}))
                            .await;
                    }
                    "notifications/initialized" => assert!(id.is_none(), "{frame}"),
                    "tools/list" => {
                        agent
                            .send(
                                json!({"jsonrpc":"2.0","id":id.unwrap(),"result":{"tools":tools}}),
                            )
                            .await;
                    }
                    other => panic!("unexpected MCP method {other}: {frame}"),
                }
            }
            other => panic!("unexpected frame while rolling back activation: {other:?} {frame}"),
        }
    }
    reached.await.unwrap();
    let last = gateway
        .requests_for("/api/tools/register")
        .last()
        .and_then(|request| request.body.as_ref())
        .and_then(|body| body["tools"].as_array())
        .cloned()
        .unwrap_or_else(|| panic!("rollback did not withdraw the catalog"));
    assert!(last.is_empty(), "rollback catalog = {last:?}");
    let sid = new_proxy_at(
        &mut agent,
        &home,
        3,
        "peer",
        "custom-id",
        "retry-conn",
        json!([{"name":"echo","inputSchema":{"type":"object"}}]),
    )
    .await;
    wait_registered(&gateway, 1).await;
    close_session(&mut agent, 4, &sid, Some("retry-conn")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_catalog_sync_failure_keeps_dirty_and_retries_visibly() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let sid = new_proxy_at(&mut agent, &home, 2, "peer", "custom-id", "route", tools).await;
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap().to_owned();
    agent
        .send(json!({"jsonrpc":"2.0","method":"mcp/message","params":{
            "connectionId":"route","method":"notifications/tools/list_changed","params":{}
        }}))
        .await;
    let request = next_non_update(&mut agent).await;
    assert_eq!(request["params"]["method"], "tools/list");
    let (reached, fail) = gateway.hold_next("/api/tools/register");
    agent
        .send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[]}}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .unwrap()
        .unwrap();
    let (retried, fail_again) = gateway.hold_next("/api/tools/register");
    fail.send(Some((503, json!({"error":"tool_host_superseded"}))))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), retried)
        .await
        .unwrap()
        .unwrap();
    gateway.push(json!({
        "type":"tool_call_request","call_id":"retry","name":name,"arguments":{}
    }));
    let retry = gateway
        .wait_ws_inbound("registration pending", |frame| frame["call_id"] == "retry")
        .await;
    assert_eq!(retry["is_error"], true);
    assert!(
        retry["result"]
            .as_str()
            .unwrap()
            .contains("registration is pending")
    );
    let (recovered, release) = gateway.hold_next("/api/tools/register");
    fail_again
        .send(Some((409, json!({"error":"conflict"}))))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), recovered)
        .await
        .unwrap()
        .unwrap();
    release.send(None).unwrap();
    assert_eq!(gateway.count("/api/tools/register"), 4);
    gateway.push(json!({
        "type":"tool_call_request","call_id":"recovered","name":name,"arguments":{}
    }));
    let recovered = gateway
        .wait_ws_inbound("recovered unavailable", |frame| {
            frame["call_id"] == "recovered"
        })
        .await;
    assert_eq!(recovered["is_error"], true, "{recovered}");
    assert!(
        recovered["result"]
            .as_str()
            .unwrap()
            .contains("MCP tool unavailable"),
        "{recovered}"
    );
    let last = gateway
        .requests_for("/api/tools/register")
        .last()
        .and_then(|request| request.body.as_ref())
        .and_then(|body| body["tools"].as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        last.is_empty(),
        "recovered sync must withdraw catalog: {last:?}"
    );
    close_session(&mut agent, 4, &sid, Some("route")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_initial_pagination_restarts_before_selection_and_rpc_errors_stay_local() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::spawn_with_args(&home, &["--host-id", "publisher"]);
    initialize(&mut agent, 2).await;
    let servers = json!([{"type":"acp","name":"peer","serverId":"stable"}]);
    agent
        .send(
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                "cwd":home.path(),"mcpServers":servers
            }}),
        )
        .await;
    let connect = next_non_update(&mut agent).await;
    assert_eq!(connect["method"], "mcp/connect");
    agent
        .send(json!({"jsonrpc":"2.0","id":connect["id"],"result":{"connectionId":"link"}}))
        .await;
    let hello = next_non_update(&mut agent).await;
    assert_eq!(hello["params"]["method"], "initialize");
    agent
        .send(json!({"jsonrpc":"2.0","id":hello["id"],"result":{
            "protocolVersion":"2025-06-18","capabilities":{"tools":{}}
        }}))
        .await;
    let initialized = next_non_update(&mut agent).await;
    assert_eq!(initialized["params"]["method"], "notifications/initialized");
    let first = next_non_update(&mut agent).await;
    assert_eq!(first["params"]["method"], "tools/list");
    agent
        .send(json!({"jsonrpc":"2.0","id":first["id"],"result":{
            "tools":[{"name":"stale","inputSchema":{"type":"object"}}],"nextCursor":"page2"
        }}))
        .await;
    let second = next_non_update(&mut agent).await;
    assert_eq!(second["params"]["params"]["cursor"], "page2");
    agent
        .send(json!({"jsonrpc":"2.0","method":"mcp/message","params":{
            "connectionId":"link","method":"notifications/tools/list_changed","params":{}
        }}))
        .await;
    agent
        .send(json!({"jsonrpc":"2.0","id":second["id"],"result":{"tools":[]}}))
        .await;
    let retry = next_non_update(&mut agent).await;
    assert_eq!(retry["params"]["method"], "tools/list");
    assert_eq!(retry["params"]["params"], json!({}));
    assert_eq!(gateway.count("/api/tools/register"), 0);
    agent
        .send(json!({"jsonrpc":"2.0","id":retry["id"],"result":{
            "tools":[{"name":"fresh","inputSchema":{"type":"object"}}]
        }}))
        .await;
    let (response, _) = wait_response(&mut agent, 2).await;
    let sid = response["result"]["sessionId"].as_str().unwrap();
    let registered = wait_registered(&gateway, 1).await;
    let name = registered[0]["name"].as_str().unwrap();
    assert!(name.starts_with("mcp_peer_fresh_"));
    assert_eq!(
        gateway.requests_for("/api/session/update")[0]
            .body
            .as_ref()
            .unwrap()["tools_add"],
        json!([format!("publisher.{name}")])
    );
    for (id, reply) in [
        (
            "bad",
            json!({"error":{"code":-32602,"message":"private-input"}}),
        ),
        (
            "ok",
            json!({"result":{"content":[{"type":"text","text":"ok"}]}}),
        ),
    ] {
        gateway.push(json!({"type":"tool_call_request","call_id":id,"name":name,"arguments":{}}));
        let call = next_non_update(&mut agent).await;
        assert_eq!(call["params"]["connectionId"], "link");
        assert_eq!(call["params"]["method"], "tools/call");
        let mut frame = reply;
        frame["jsonrpc"] = json!("2.0");
        frame["id"] = call["id"].clone();
        agent.send(frame).await;
        let sent = gateway
            .wait_ws_inbound("paired tool result", |msg| msg["call_id"] == id)
            .await;
        assert_eq!(sent["is_error"], id == "bad");
        assert!(!sent.to_string().contains("private-input"));
    }
    agent
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/resume","params":{
                "cwd":home.path(),"sessionId":sid,"mcpServers":[]
            }}),
        )
        .await;
    let (response, _) = wait_response(&mut agent, 3).await;
    assert!(response.get("result").is_some(), "{response}");
    assert_eq!(gateway.count("/api/tools/register"), 1);
    assert_eq!(gateway.count("/api/session/update"), 1);
    close_session(&mut agent, 4, sid, Some("link")).await;
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_superseded_stops_registering_and_finishes_in_flight_call() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let tools = json!([{"name":"echo","inputSchema":{"type":"object"}}]);
    let sid = new_proxy(&mut agent, &home, "stable", "route", tools.clone()).await;
    let name = wait_registered(&gateway, 1).await[0]["name"].clone();
    gateway.push(json!({"type":"tool_call_request","call_id":"sent","name":name,"arguments":{}}));
    let call = next_non_update(&mut agent).await;
    assert_eq!(call["params"]["method"], "tools/call");
    agent
        .send(json!({"jsonrpc":"2.0","method":"mcp/message","params":{
            "connectionId":"route","method":"notifications/tools/list_changed","params":{}
        }}))
        .await;
    let list = next_non_update(&mut agent).await;
    assert_eq!(list["params"]["method"], "tools/list");
    let (reached, fail) = gateway.hold_next("/api/tools/register");
    agent
        .send(json!({"jsonrpc":"2.0","id":list["id"],"result":{"tools":tools}}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .unwrap()
        .unwrap();
    let (retry, _release) = gateway.hold_next("/api/tools/register");
    fail.send(Some((
        409,
        json!({"error":"tool_host_superseded","detail":"private"}),
    )))
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(650), retry)
            .await
            .is_err()
    );
    agent.send(json!({"jsonrpc":"2.0","id":3,"method":"session/resume","params":{
        "cwd":home.path(),"sessionId":sid,"mcpServers":[{"type":"acp","name":"peer","serverId":"stable"}]
    }})).await;
    let response = agent.response(3).await;
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("taken over")
    );
    assert!(!response.to_string().contains("private"));
    agent.send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[{"type":"text","text":"late reply"}]}})).await;
    let result = gateway
        .wait_ws_inbound("in-flight result", |frame| frame["call_id"] == "sent")
        .await;
    assert_eq!(result["result"], "late reply");
    assert_eq!(gateway.count("/api/tools/register"), 2);
    close_session(&mut agent, 4, &sid, None).await;
    agent.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_close_during_registration_keeps_one_monitored_stdio_upstream() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let script = home.path().join("mcp.sh");
    let marker = home.path().join("starts");
    std::fs::write(&script, include_str!("mcp.sh")).unwrap();
    let server = json!({"type":"stdio","name":"child","command":"/bin/sh","args":[script,marker],
        "env":[{"name":"MCP_TEST","value":"authorized"}]});
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{"cwd":home.path(),"mcpServers":[]}})).await;
    let sid = agent.response(2).await["result"]["sessionId"].clone();
    let params = json!({"cwd":home.path(),"sessionId":sid,"mcpServers":[server]});
    let (reached, release) = gateway.hold_next("/api/tools/register");
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":3,"params":params}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .unwrap()
        .unwrap();
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":4,"params":{"sessionId":sid}}))
        .await;
    assert!(
        agent.response(3).await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("closing")
    );
    assert!(agent.response(4).await.get("result").is_some());
    release.send(None).unwrap();
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":5,"params":params}))
        .await;
    assert!(agent.response(5).await.get("result").is_some());
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
    let name = wait_registered(&gateway, 1).await[0]["name"].clone();
    gateway.push(json!({"type":"tool_call_request","call_id":"refresh","name":name,"arguments":{"refresh":true}}));
    let result = gateway
        .wait_ws_inbound("refresh result", |frame| frame["call_id"] == "refresh")
        .await;
    assert_eq!(result["result"], "refreshing");
    let refreshed = wait_registered(&gateway, 2).await;
    let stable = refreshed.iter().find(|spec| spec["name"] != name).unwrap()["name"].clone();
    gateway.push(
        json!({"type":"tool_call_request","call_id":"exit","name":name,"arguments":{"exit":true}}),
    );
    let failed = gateway
        .wait_ws_inbound("disconnected", |frame| frame["call_id"] == "exit")
        .await;
    assert_eq!(failed["is_error"], true);
    wait_until("automatic restart", || {
        (gateway.count("/api/tools/register") >= 4).then_some(())
    })
    .await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
    assert_eq!(wait_registered(&gateway, 1).await[0]["name"], stable);
    gateway.push(json!({"type":"tool_call_request","call_id":"drift","name":name,"arguments":{}}));
    let drift = gateway
        .wait_ws_inbound("drift rejected", |frame| frame["call_id"] == "drift")
        .await;
    assert_eq!(drift["is_error"], true);
    gateway
        .push(json!({"type":"tool_call_request","call_id":"stable","name":stable,"arguments":{}}));
    let success = gateway
        .wait_ws_inbound("unchanged tool", |frame| frame["call_id"] == "stable")
        .await;
    assert_eq!(success["result"], "still online");
    assert_eq!(gateway.count("/api/session/update"), 0);
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_restore_bounds_setup_and_recovers_one_connection_without_another_prompt() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    let server = json!({"type":"acp","name":"source","serverId":"private-server"});
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{"cwd":home.path(),"mcpServers":[]}})).await;
    let sid = agent.response(2).await["result"]["sessionId"].clone();
    let params = json!({"cwd":home.path(),"sessionId":sid,"mcpServers":[server]});
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":3,"params":params}))
        .await;
    let connect = next_non_update(&mut agent).await;
    assert_eq!(connect["method"], "mcp/connect");
    let (reply, frames) =
        tokio::time::timeout(Duration::from_secs(4), wait_response(&mut agent, 3))
            .await
            .unwrap();
    assert!(reply.get("result").is_some(), "{reply}");
    let warning = frames
        .iter()
        .find(|frame| {
            frame["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("timed out"))
        })
        .unwrap();
    assert!(!warning.to_string().contains("private-server"));
    assert_eq!(gateway.count("/api/tools/register"), 0);
    let retry = next_non_update(&mut agent).await;
    assert_eq!(retry["method"], "mcp/connect", "{retry}");
    assert_ne!(retry["id"], connect["id"]);
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":4,"params":params}))
        .await;
    assert!(agent.response(4).await.get("result").is_some());
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":5,"params":{"cwd":home.path(),"mcpServers":[server]}})).await;
    assert!(
        agent.response(5).await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("retry session/new")
    );
    agent
        .send(json!({"jsonrpc":"2.0","id":retry["id"],"result":{"connectionId":"partial"}}))
        .await;
    let init = next_non_update(&mut agent).await;
    assert_eq!(init["params"]["method"], "initialize");
    agent
        .send(json!({"jsonrpc":"2.0","id":init["id"],"error":{"code":-32603,"message":"private"}}))
        .await;
    let close = next_non_update(&mut agent).await;
    assert_eq!(close["method"], "mcp/disconnect");
    assert_eq!(close["params"]["connectionId"], "partial");
    agent
        .send(json!({"jsonrpc":"2.0","id":close["id"],"result":{}}))
        .await;
    let retry = next_non_update(&mut agent).await;
    assert_eq!(retry["method"], "mcp/connect");
    agent
        .send(json!({"jsonrpc":"2.0","id":retry["id"],"result":{"connectionId":"back"}}))
        .await;
    let init = next_non_update(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":init["id"],"result":{
            "protocolVersion":"2025-06-18","capabilities":{"tools":{}}
        }}))
        .await;
    assert_eq!(
        next_non_update(&mut agent).await["params"]["method"],
        "notifications/initialized"
    );
    let list = next_non_update(&mut agent).await;
    assert_eq!(list["params"]["method"], "tools/list");
    agent
        .send(json!({"jsonrpc":"2.0","id":list["id"],"result":{
            "tools":[{"name":"echo","inputSchema":{"type":"object"}}]
        }}))
        .await;
    let name = wait_registered(&gateway, 1).await[0]["name"].clone();
    assert_eq!(gateway.count("/api/session/update"), 0);
    gateway.push(json!({"type":"tool_call_request","call_id":"borrow","name":name,"arguments":{}}));
    let call = next_non_update(&mut agent).await;
    assert_eq!(call["params"]["connectionId"], "back");
    agent.send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[{"type":"text","text":"online"}]}})).await;
    let result = gateway
        .wait_ws_inbound("borrow", |f| f["call_id"] == "borrow")
        .await;
    assert_eq!(result["result"], "online");
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_restore_closes_partial_connections_on_cancel_and_rejects_invalid_ids() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 2).await;
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/new","id":2,
        "params":{"cwd":home.path(),"mcpServers":[]}}))
        .await;
    let sid = agent.response(2).await["result"]["sessionId"].clone();
    let params = json!({"cwd":home.path(),"sessionId":sid,"mcpServers":[
        {"type":"acp","name":"source","serverId":"private-id"}
    ]});
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":3,"params":params}))
        .await;
    let connect = next_non_update(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":connect["id"],"result":{"connectionId":""}}))
        .await;
    assert_eq!(
        agent.response(3).await["error"]["message"],
        "Invalid MCP connection ID"
    );
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":4,"params":params}))
        .await;
    let connect = next_non_update(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":connect["id"],"result":{"connectionId":"unfinished"}}))
        .await;
    let init = next_non_update(&mut agent).await;
    assert_eq!(init["params"]["method"], "initialize");
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":5,"params":{"sessionId":sid}}))
        .await;
    let (mut cancelled, mut closed, mut disconnected) = (false, false, false);
    while !(cancelled && closed && disconnected) {
        let frame = next_non_update(&mut agent).await;
        if frame["id"] == 4 {
            assert_eq!(frame["error"]["message"], "Session closing");
            cancelled = true;
        } else if frame["id"] == 5 {
            assert!(frame.get("result").is_some());
            closed = true;
        } else if frame["method"] == "mcp/disconnect" {
            assert_eq!(frame["params"]["connectionId"], "unfinished");
            agent
                .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":{}}))
                .await;
            disconnected = true;
        } else {
            assert_eq!(frame["method"], "$/cancel_request", "{frame}");
        }
    }
    assert_eq!(gateway.count("/api/tools/register"), 0);
    agent.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_stdio_resume_retries_failed_initialization_but_rejects_conflicting_settings() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 1).await;
    let script = home.path().join("mcp.sh");
    let marker = home.path().join("attempts");
    std::fs::write(
        &script,
        format!(
            "if [ ! -e \"$1\" ]; then touch \"$1\"; exit 1; fi\n{}",
            include_str!("mcp.sh")
        ),
    )
    .unwrap();
    let server = json!({"name":"child","command":"/bin/sh","args":[script,marker],
        "env":[{"name":"MCP_TEST","value":"authorized"}]});
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/new","id":2,
        "params":{"cwd":home.path(),"mcpServers":[]}}))
        .await;
    let sid = agent.response(2).await["result"]["sessionId"].clone();
    let mut params = json!({"cwd":home.path(),"sessionId":sid,"mcpServers":[server]});
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/load","id":3,"params":params}))
        .await;
    let (reply, frames) = wait_response(&mut agent, 3).await;
    assert!(reply.get("result").is_some(), "{reply}");
    assert!(frames.iter().any(|frame| {
        frame["params"]["update"]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("disconnected") && text.contains("retry"))
    }));
    params["mcpServers"][0]["env"][0]["value"] = json!("private-replacement");
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/resume","id":4,"params":params}))
        .await;
    let error = agent.response(4).await;
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("different launch configuration")
    );
    assert!(!error.to_string().contains("private-replacement"));
    let registered = wait_registered(&gateway, 1).await;
    assert!(
        registered[0]["name"]
            .as_str()
            .unwrap()
            .starts_with("mcp_child_fresh_")
    );
    assert_eq!(gateway.count("/api/session/update"), 0);
    assert_eq!(gateway.count("/api/tools/register"), 1);
    agent.shutdown().await;
}
