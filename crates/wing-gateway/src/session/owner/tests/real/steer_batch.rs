use axum::{Json, Router, extract::State, routing::post};
use tokio::{net::TcpListener, sync::mpsc};

use super::super::composed::wire::{ADMIN, Gateway, frame};
use super::*;

struct Call {
    body: Value,
    reply: oneshot::Sender<String>,
}

async fn completion(
    State(calls): State<mpsc::UnboundedSender<Call>>,
    Json(body): Json<Value>,
) -> ([(&'static str, &'static str); 1], String) {
    let (reply, result) = oneshot::channel();
    calls
        .send(Call { body, reply })
        .unwrap_or_else(|_| panic!("provider observer closed"));
    (
        [("content-type", "text/event-stream")],
        result.await.unwrap(),
    )
}

fn response(delta: Value, reason: &str) -> String {
    let delta = json!({"choices":[{"index":0,"delta":delta}]});
    let end = json!({"choices":[{"index":0,"finish_reason":reason}],"usage":{"prompt_tokens":24,"completion_tokens":8,"total_tokens":32}});
    format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n")
}

#[test]
fn integrated_steer_uses_durable_receipts_past_recent_window() {
    const CHILD: &str = "WING_TEST_STEER_RECEIPT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("wing/core")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window", "--nocapture"])
            .current_dir(root)
            .env(CHILD, "1")
            .env("HOME", root.join("home"))
            .env("WING_HOME", root.join("wing"))
            .env("WING_SESSIONS_PATH", root.join("sessions"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("WING_SESSION_ID")
            .env_remove("WING_MODEL_NAME")
            .env_remove("WING_WORKSPACE")
            .status().unwrap();
        assert!(status.success());
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(90), exercise())
                .await
                .unwrap()
        });
}

async fn exercise() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (requests, mut observed) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let server = {
        let stop = stop.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(completion))
                    .with_state(requests),
            )
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
        })
    };
    let wing = PathBuf::from(std::env::var_os("WING_HOME").unwrap());
    tokio::fs::write(
        wing.join("core/config.yaml"),
        format!(
            r#"
providers:
- name: probe
  protocol: openai
  base_url: http://{addr}/v1
  api_key: offline-test
  max_retries: 0
  models:
  - name: steer-receipt
    id: probe/steer-receipt
    context_window_tokens: 128000
agents:
- name: default
  model: probe/steer-receipt
  tools: [AskUserQuestion]
"#
        ),
    )
    .await
    .unwrap();
    let boot = crate::config::boot().await.unwrap();
    assert!(
        matches!(boot.mode, crate::config::BootMode::Normal),
        "{:?}",
        boot.mode
    );
    let storage = Arc::new(
        storage::open(boot.paths.clone(), stop.child_token())
            .await
            .unwrap(),
    );
    let provider = crate::provider::new(boot.source.clone()).unwrap();
    let tools = tools::new(boot.source.clone(), storage.spills.clone()).unwrap();
    let ops = crate::services::ops::Ops::new(
        boot.source.clone(),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let agent = AgentDependencies {
        config: boot.source,
        provider: provider.port,
        tools: tools.clone(),
        cache: Arc::new(Cache),
        spills: storage.spills.clone(),
    };
    let (services, memory) = integrated_services(
        &storage,
        &agent,
        Arc::new(Wake::default()),
        ops,
        tools.clone(),
    )
    .await;
    let source = crate::config::RuntimeConfigSource::published_for_test(&boot.service);
    let owner = crate::session::new_integrated(storage.clone(), source, agent, services).unwrap();
    let gateway = Gateway::start(&owner).await;
    for count in [1024, 1025] {
        exercise_batch(&gateway, &mut observed, &boot.paths.sessions, count).await;
    }
    gateway.end().await;
    owner.shutdown().await.unwrap();
    provider.shutdown.shutdown().await.unwrap();
    tools.shutdown().await.unwrap();
    memory.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    stop.cancel();
    server.await.unwrap();
}

async fn exercise_batch(
    gateway: &Gateway,
    calls: &mut mpsc::UnboundedReceiver<Call>,
    sessions: &Path,
    count: usize,
) {
    let sid = format!("steer-{count}");
    let client = sid.as_str();
    let (status, value) = gateway
        .post("create", json!({"session_id":sid}), client)
        .await;
    assert!(status.is_success(), "{value}");
    let mut peer = gateway.connect(client, ADMIN).await.unwrap();
    frame(&mut peer, "connected").await;
    gateway
        .bind(
            client,
            &sid,
            false,
            json!([
                "delivered",
                "user_message_queued",
                "user_message_committed",
                "ask",
                "ask_settled",
                "turn_result",
                "done"
            ]),
        )
        .await;
    frame(&mut peer, "session_init").await;
    frame(&mut peer, "context_stats").await;
    let send = |rid: &str, content: &str| {
        gateway.post(
            "send",
            json!({"session_id":sid, "request_id":rid,"content":content}),
            client,
        )
    };
    assert!(send("turn", "hold first tool").await.0.is_success());
    frame(&mut peer, "delivered").await;
    frame(&mut peer, "user_message_queued").await;
    frame(&mut peer, "user_message_committed").await;
    let first = bounded(calls.recv()).await.unwrap();
    assert_eq!(first.body["model"], "steer-receipt");
    first.reply.send(response(json!({"tool_calls":[{"index":0,"id":"held-tool","type":"function","function":{"name":"AskUserQuestion","arguments":r#"{"questions":[{"id":"q1","question":"Continue?"}]}"#}}]}), "tool_calls")).unwrap();
    assert_eq!(frame(&mut peer, "ask").await["tool_call_id"], "held-tool");
    let mut ids = Vec::new();
    let mut content = Vec::new();
    for n in 0..count {
        let rid = format!("steered-{n}");
        let text = format!("input-{n:04} ✓");
        let (status, accepted) = send(&rid, &text).await;
        assert!(status.is_success(), "{n}: {accepted}");
        assert_eq!(accepted["request_id"], rid);
        assert_eq!(frame(&mut peer, "delivered").await["request_id"], rid);
        let queued = frame(&mut peer, "user_message_queued").await;
        assert_eq!(queued["request_id"], rid);
        assert_eq!(queued["content"], text);
        ids.push(rid);
        content.push(text);
    }
    assert_eq!(
        send(&ids[0], "must never be appended").await.0.as_u16(),
        400
    );
    assert!(matches!(
        calls.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    println!("{count} public ACKs before first tool release");
    let answer = gateway.post("send", json!({"session_id":sid,"request_id":"answer","tool_call_id":"held-tool","content":"continue"}), client).await;
    assert!(answer.0.is_success(), "{}", answer.1);
    assert_eq!(frame(&mut peer, "delivered").await["request_id"], "answer");
    assert_eq!(frame(&mut peer, "ask_settled").await["state"], "answered");
    let merged = content.join("\n");
    let committed = frame(&mut peer, "user_message_committed").await;
    assert_eq!(committed["origin_request_ids"], json!(ids));
    assert_eq!(committed["content"], merged);
    let raw = tokio::fs::read_to_string(sessions.join(&sid).join("history.jsonl"))
        .await
        .unwrap();
    let rows: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let accepted: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "user_message_accepted")
        .skip(1)
        .collect();
    assert_eq!(accepted.len(), count);
    for ((row, id), body) in accepted.iter().zip(&ids).zip(&content) {
        assert_eq!(row["origin_request_id"], *id);
        assert_eq!(row["content"], *body);
    }
    assert_eq!(
        rows.iter()
            .filter(|row| row["role"] == "user" && row["content"] == merged)
            .count(),
        1
    );
    println!("{count} accepted facts and one merged message verified on disk");
    let second = tokio::select! {
        call = bounded(calls.recv()) => call.unwrap(),
        terminal = frame(&mut peer, "turn_result") => panic!("{count} committed inputs did not reach the second Provider: {terminal}"),
    };
    let upstream = second.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(upstream["role"], "user");
    assert!(upstream["content"][0]["text"].as_str() == Some(merged.as_str()));
    assert_eq!(upstream["content"].as_array().unwrap().len(), 1);
    second
        .reply
        .send(response(json!({"content":"steer complete"}), "stop"))
        .unwrap();
    let result = frame(&mut peer, "turn_result").await;
    assert_eq!(result["request_id"], "turn");
    assert_eq!(result["result"], "steer complete");
    assert_eq!(result["is_error"], false);
    assert_eq!(frame(&mut peer, "done").await["request_id"], "turn");
    assert_eq!(
        send(ids.last().unwrap(), "must remain recent")
            .await
            .0
            .as_u16(),
        400
    );
    let follow = if count == 1024 {
        assert_eq!(send(&ids[0], "must remain recent").await.0.as_u16(), 400);
        "follow"
    } else {
        &ids[0]
    };
    assert!(send(follow, "follow-up").await.0.is_success());
    assert_eq!(frame(&mut peer, "delivered").await["request_id"], follow);
    assert_eq!(
        frame(&mut peer, "user_message_queued").await["content"],
        "follow-up"
    );
    frame(&mut peer, "user_message_committed").await;
    let last = bounded(calls.recv()).await.unwrap();
    assert_eq!(
        last.body["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        "follow-up"
    );
    last.reply
        .send(response(json!({"content":"follow-up complete"}), "stop"))
        .unwrap();
    assert_eq!(
        frame(&mut peer, "turn_result").await["result"],
        "follow-up complete"
    );
    assert_eq!(frame(&mut peer, "done").await["request_id"], follow);
    println!("{count} durable inputs reconciled, Provider and follow-up done");
    peer.close(None).await.unwrap();
}
