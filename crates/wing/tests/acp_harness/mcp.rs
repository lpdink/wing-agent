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
    agent
        .send(
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
                "cwd":home.path(),
                "mcpServers":[{"type":"acp","name":"peer","serverId":server_id}]
            }}),
        )
        .await;
    loop {
        let frame = agent.next_frame().await;
        assert_ne!(frame["method"], "session/request_permission", "{frame}");
        if frame["id"] == 2 {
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

async fn close_session(agent: &mut RawAgent, id: u64, sid: &str, connection: Option<&str>) {
    agent
        .send(json!({"jsonrpc":"2.0","id":id,"method":"session/close","params":{"sessionId":sid}}))
        .await;
    loop {
        let frame = agent.next_frame().await;
        if frame["id"] == id {
            assert!(frame.get("result").is_some(), "{frame}");
            return;
        }
        if frame["method"] == "mcp/disconnect" {
            assert_eq!(
                frame["params"],
                json!({"connectionId":connection}),
                "{frame}"
            );
            let request_id = frame["id"].clone();
            agent
                .send(json!({"jsonrpc":"2.0","id":request_id,"result":{}}))
                .await;
        } else {
            assert_eq!(frame["method"], "session/update", "{frame}");
        }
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
    let expected_ref = format!("{}.{name}", gateway.client_id());
    let update = gateway
        .wait_request("session tool selection", |request| {
            request.path == "/api/session/update"
                && request.body.as_ref().is_some_and(|body| {
                    body["tools"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|tool| tool == expected_ref.as_str()))
                })
        })
        .await;
    assert_eq!(update.body.unwrap()["tools"], json!([expected_ref]));
    assert!(gateway.count("/api/session/info") >= 1);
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
    let cleared = wait_registered(&gateway, 0).await;
    assert!(cleared.is_empty());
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
    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_shared_host_stays_registered_until_the_last_session_closes() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let tools = json!([{"name":"ping","description":"ping","inputSchema":{"type":"object"}}]);
    let mut agent = RawAgent::spawn(&home);
    initialize(&mut agent, 2).await;
    let first = new_proxy(&mut agent, &home, "first-id", "one", tools.clone()).await;
    wait_registered(&gateway, 1).await;
    let second = new_proxy(&mut agent, &home, "second-id", "two", tools).await;
    wait_until("two session contributions", || {
        (gateway.count("/api/tools/register") >= 2).then_some(())
    })
    .await;
    close_session(&mut agent, 4, &first, Some("one")).await;
    wait_until("catalog retained for second session", || {
        gateway
            .requests_for("/api/tools/register")
            .last()
            .and_then(|request| request.body.as_ref())
            .and_then(|body| body["tools"].as_array())
            .filter(|tools| tools.len() == 1)
            .map(|_| ())
    })
    .await;
    assert!(gateway.count("/api/tools/register") >= 3);
    close_session(&mut agent, 5, &second, Some("two")).await;
    let cleared = wait_registered(&gateway, 0).await;
    assert!(cleared.is_empty());
    agent.shutdown().await;
}
