use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::provider::token_count::TokenCount;

fn start_anthropic(index: u32, id: &str, input: &str) -> String {
    format!(
        "data: {{\"type\":\"content_block_start\",\"index\":{index},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"ReadFile\",\"input\":{input}}}}}\n\n"
    )
}

fn anthropic_stop(index: u32) -> String {
    event(json!({"type":"content_block_stop", "index":index}))
}

fn anthropic_text(text: &str) -> Reply {
    Reply::sse([
        event(json!({"type":"content_block_start","content_block":{"type":"text","text":text}})),
        event(json!({"type":"message_stop"})),
    ])
}

#[tokio::test]
async fn anthropic_invalid_utf8_preserves_other_blocks_and_paired_tools() {
    let raw = r#"{"content":[{"type":"text","text":"summary"},{"type":"tool_use","id":"bad","name":"ReadFile","input":{"value":"\ud800"}},{"type":"tool_use","id":"good","name":"ReadFile","input":{"ignored":"\ud800"},"input":{"value":"\ud83d\ude00"}}],"usage":{"input_tokens":30,"output_tokens":7}}"#;
    let mut server = Server::start([
        Reply { chunks: vec![Bytes::from_static(raw.as_bytes())], ..Reply::json(Value::Null, 200) },
        Reply::sse([
            start_anthropic(0, "recovered", r#"{"value":"\udc00"}"#),
            event(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"value\":42}"}})),
            anthropic_stop(0),
            start_anthropic(1, "still-bad", r#"{"ignored":"\ud800x"}"#),
            event(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":r#"{"value":"\ud800x"}"#}})),
            anthropic_stop(1),
            event(json!({"type":"message_stop"})),
        ]),
    ]).await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_retries":2,"max_retry_delay":0}),
    ));
    let mut sync = request("sync", vec![]);
    sync.stream = false;
    let (blocks, usage, attempted, _) =
        completed(&mut start(&provider, sync, CancellationToken::new()).await).await;
    assert!(attempted);
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (30, 7));
    assert!(
        matches!(blocks.as_slice(), [ContentBlock::Text(text), ContentBlock::ToolUse(bad), ContentBlock::ToolUse(good)]
        if text == "summary" && bad.id == "bad" && bad.arguments.is_empty()
        && bad.arguments_error.as_ref().unwrap().contains("UTF-8") && good.id == "good"
        && good.arguments["value"] == "😀" && good.arguments_error.is_none())
    );
    server.seen().await;
    let mut call = start(
        &provider,
        request("stream", vec![]),
        CancellationToken::new(),
    )
    .await;
    let mut final_ids = Vec::new();
    while let Some(frame) = next(&mut call).await {
        match frame.unwrap() {
            ModelFrame::ToolDelta(delta) if delta.is_final => final_ids.push(delta.id),
            ModelFrame::Completed { blocks, .. } => {
                assert!(
                    matches!(blocks.as_slice(), [ContentBlock::ToolUse(ok), ContentBlock::ToolUse(bad)]
                    if ok.id == "recovered" && ok.arguments["value"] == 42 && ok.arguments_error.is_none()
                    && bad.id == "still-bad" && bad.arguments_error.as_ref().unwrap().contains("UTF-8"))
                );
            }
            _ => (),
        }
    }
    assert_eq!(final_ids, ["recovered"]);
    assert_eq!(call.progress.snapshot().unfinished_tool_calls, 0);
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    server.seen().await;
    assert!(server.seen.try_recv().is_err());
}

#[tokio::test]
async fn independent_tool_state_does_not_finalize_rejected_arguments() {
    let mut server = Server::start([
        Reply::sse([
            event(json!({"type":"content_block_start","content_block":{"type":"server_tool_use","id":"remote"}})),
            event(json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"useful"}})),
            event(json!({"type":"message_stop"})),
        ]),
        Reply::sse([
            delta(json!({"content":"prefix","tool_calls":[{"id":"bad-args","function":{"name":"ReadFile","arguments":"{\"n\":}"}}]})),
            stop("tool_calls"), "data: [DONE]\n\n".into(),
        ]),
        Reply::sse([delta(json!({"content":"prefix","tool_calls":[{"id":"open","function":{"name":"ReadFile","arguments":"{"}}]}))]),
    ]).await;
    let cancel = CancellationToken::new();
    let provider = managed(config(&server.url(""), Protocol::Anthropic, json!({})));
    let mut call = start(&provider, request("server-tools", vec![]), cancel.clone()).await;
    let (blocks, _, attempted, _) = completed(&mut call).await;
    assert!(
        attempted && matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "useful")
    );
    assert_eq!(call.progress.snapshot().unfinished_tool_calls, 0);
    let provider = managed(config(&server.url(""), Protocol::OpenAi, json!({})));
    let mut call = start(&provider, request("bad-tool", vec![]), cancel.clone()).await;
    loop {
        match next(&mut call).await.unwrap().unwrap() {
            ModelFrame::ToolDelta(delta) => assert!(!delta.is_final),
            ModelFrame::Completed { blocks, .. } => {
                assert!(
                    matches!(&blocks[1], ContentBlock::ToolUse(tool) if tool.id == "bad-args" && tool.arguments_error.is_some())
                );
                break;
            }
            _ => (),
        }
    }
    let mut call = start(&provider, request("unfinished-tool", vec![]), cancel).await;
    assert!(completed(&mut call).await.2);
    assert_eq!(call.progress.snapshot().unfinished_tool_calls, 1);
    for _ in 0..3 {
        server.seen().await;
    }
}

#[tokio::test]
async fn non_object_events_retry_and_redirect_bodies_decode_without_following() {
    let cancel = CancellationToken::new();
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        let anthropic = protocol == Protocol::Anthropic;
        let normal = || {
            if anthropic {
                anthropic_text("kept")
            } else {
                final_text("kept")
            }
        };
        let first = if anthropic {
            event(
                json!({"type":"content_block_start","content_block":{"type":"text","text":"discarded"}}),
            )
        } else {
            delta(json!({"content":"discarded"}))
        };
        let terminal = if anthropic {
            event(json!({"type":"message_stop"}))
        } else {
            "data: [DONE]\n\n".into()
        };
        let invalid = || Reply::sse([first.clone(), "data: []\n\n".into(), terminal.clone()]);
        let mut redirect = normal();
        let mut target = Server::start([final_text("unexpected redirect")]).await;
        redirect.status = 302;
        redirect.location = Some(target.url("/"));
        let mut sync = Reply::json(
            if anthropic {
                json!({"content":[{"type":"text","text":"sync"}]})
            } else {
                json!({"choices":[{"message":{"content":"sync"}}]})
            },
            307,
        );
        sync.location = redirect.location.clone();
        let mut invalid_sync = Reply::json(json!([]), 302);
        invalid_sync.location = redirect.location.clone();
        let mut server = Server::start([
            invalid(),
            redirect,
            invalid(),
            invalid(),
            invalid_sync,
            sync,
        ])
        .await;
        let provider = managed(config(
            &server.url(""),
            protocol,
            json!({"max_retries":1,"max_retry_delay":0}),
        ));
        let mut call = start(&provider, request("retry", vec![]), cancel.clone()).await;
        assert!(
            matches!(completed(&mut call).await.0.as_slice(),[ContentBlock::Text(text)] if text == "kept")
        );
        assert_eq!(call.progress.snapshot().attempt, Some(2));
        let mut call = start(&provider, request("exhaust", vec![]), cancel.clone()).await;
        assert!(failure(&mut call).await.detail.contains("JSON object"));
        let mut req = request("redirect-sync", vec![]);
        req.stream = false;
        let mut call = start(&provider, req, cancel.clone()).await;
        assert!(
            matches!(completed(&mut call).await.0.as_slice(),[ContentBlock::Text(text)] if text == "sync")
        );
        assert_eq!(call.progress.snapshot().attempt, Some(2));
        for _ in 0..6 {
            server.seen().await;
        }
        assert!(server.seen.try_recv().is_err());
        assert!(target.seen.try_recv().is_err());
    }
}

#[tokio::test]
async fn openai_completion_keeps_sample_timing_across_delayed_done() {
    let gate = Arc::new(Notify::new());
    let mut reply = Reply::sse([
        delta(json!({"content":"sampled"}))
            + &event(json!({"usage":{"prompt_tokens":80,"completion_tokens":6}})),
        "data: [DONE]\n\n".into(),
    ]);
    reply.after_first = Some(gate.clone());
    let mut server = Server::start([reply]).await;
    let provider = managed(config(&server.url(""), Protocol::OpenAi, json!({})));
    let mut call = start(
        &provider,
        request("timed-usage", vec![]),
        CancellationToken::new(),
    )
    .await;
    let sample = loop {
        if let ModelFrame::Usage(sample) = next(&mut call).await.unwrap().unwrap() {
            break sample;
        }
    };
    assert!(
        timeout(Duration::from_millis(100), call.frames.next())
            .await
            .is_err()
    );
    gate.notify_one();
    let (_, terminal, _, _) = completed(&mut call).await;
    assert_eq!(terminal.tokens_per_sec, sample.tokens_per_sec);
    assert_eq!(terminal.first_chunk_rt_ms, sample.first_chunk_rt_ms);
    assert_eq!(
        (terminal.prompt_tokens, terminal.completion_tokens),
        (80, 6)
    );
    server.seen().await;
}

#[tokio::test]
async fn nested_and_dense_json_reach_protocol_decoders() {
    let deep = "[".repeat(97) + "0" + &"]".repeat(97);
    let dense = format!("[{}0]", "0,".repeat(66_000));
    let mut server = Server::start([
        Reply::sse([format!(
            "data: {{\"unknown\":{deep},\"choices\":[{{\"delta\":{{\"content\":\"deep\"}}}}]}}\n\n"
        )]),
        Reply {
            chunks: vec![Bytes::from(format!(
                "{{\"unknown\":{dense},\"choices\":[{{\"message\":{{\"content\":\"dense\"}}}}]}}"
            ))],
            ..Reply::json(Value::Null, 200)
        },
    ])
    .await;
    let provider = managed(config(
        &server.url(""),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    ));
    for (stream, expected) in [(true, "deep"), (false, "dense")] {
        let mut req = request(expected, vec![]);
        req.stream = stream;
        let mut call = start(&provider, req, CancellationToken::new()).await;
        assert!(
            matches!(completed(&mut call).await.0.as_slice(), [ContentBlock::Text(text)] if text == expected)
        );
        assert_eq!(server.seen().await.body["model"], expected);
    }
}

struct CountingMedia(AtomicUsize);

#[async_trait]
impl MediaReader for CountingMedia {
    async fn read(&self, _: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Bytes::from_static(b"png")))
    }
    async fn path(&self, _: &str, _: &CancellationToken) -> Result<Option<std::path::PathBuf>> {
        Ok(None)
    }
}

#[tokio::test]
async fn media_reads_shared_bytes_once_and_verifies_each_reference() {
    let mut server = Server::start([final_text("usable")]).await;
    let config = config(&server.url(""), Protocol::OpenAi, json!({}));
    let media = Arc::new(CountingMedia(AtomicUsize::new(0)));
    let reference = |size| MediaRef {
        id: "same".into(),
        mime: "image/png".into(),
        bytes: size,
        width: 1,
        height: 1,
        name: None,
    };
    let make = |text: &str| {
        let mut req = request(
            "media",
            vec![user(
                "u",
                text,
                vec![reference(2), reference(3), reference(4)],
            )],
        );
        req.media = Some(media.clone());
        req
    };
    let provider = managed(config);
    let mut usable = start(&provider, make("good media"), CancellationToken::new()).await;
    completed(&mut usable).await;
    let sent = server.seen().await;
    let parts = sent.body["messages"][0]["content"].as_array().unwrap();
    assert!(parts[1]["text"].as_str().unwrap().contains("unavailable"));
    assert_eq!(parts[2]["type"], "image_url");
    assert!(parts[3]["text"].as_str().unwrap().contains("unavailable"));
    assert_eq!(media.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retained_slow_consumer_resumes_the_stream_and_releases_its_connection() {
    let mut server = Server::start([
        Reply::sse((0..24).map(|_| delta(json!({"content":"slow"})))),
        final_text("light"),
    ])
    .await;
    let provider = managed(config(
        &server.url(""),
        Protocol::OpenAi,
        json!({"max_connections":1,"max_retries":0,"timeout_first_chunk":12}),
    ));
    let token = CancellationToken::new();
    let mut stalled = start(&provider, request("slow", vec![]), token.clone()).await;
    assert!(matches!(
        next(&mut stalled).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut stalled).await.unwrap().unwrap(), ModelFrame::Text(text) if text == "slow")
    );
    assert_eq!(server.seen().await.body["model"], "slow");
    let mut light = start(&provider, request("light", vec![]), token).await;
    assert!(matches!(
        next(&mut light).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(server.seen.try_recv().is_err());
    assert!(
        matches!(stalled.progress.snapshot().blocks.as_slice(), [ContentBlock::Text(text)] if text == "slow")
    );
    let mut deltas = vec!["slow".to_owned()];
    while let Some(frame) = next(&mut stalled).await {
        match frame.unwrap() {
            ModelFrame::Text(text) => deltas.push(text),
            ModelFrame::Completed { blocks, .. } => assert!(
                matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == &"slow".repeat(24))
            ),
            _ => (),
        }
    }
    assert_eq!(deltas, vec!["slow"; 24]);
    assert_eq!(server.seen().await.body["model"], "light");
    assert!(
        matches!(completed(&mut light).await.0.as_slice(), [ContentBlock::Text(text)] if text == "light")
    );
    provider.shutdown.shutdown().await.unwrap();
}

async fn raw_sync_error(linger: bool, anthropic: bool) -> (SocketAddr, JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for index in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut bytes = [0; 2048];
                let read = socket.read(&mut bytes).await.unwrap();
                assert_ne!(read, 0);
                request.extend_from_slice(&bytes[..read]);
                let Some(header) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..header]);
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                if request.len() >= header + 4 + length {
                    break;
                }
            }
            if index == 0 {
                socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 9000\r\nConnection: close\r\n\r\n").await.unwrap();
                // A complete diagnostic prefix must not settle a synchronous response early.
                socket.write_all(&[b'x'; 4096]).await.unwrap();
                if linger {
                    assert_eq!(
                        timeout(WAIT, socket.read(&mut [0])).await.unwrap().unwrap(),
                        0
                    );
                }
            } else {
                let body = if anthropic {
                    r#"{"content":[{"type":"text","text":"second"}]}"#
                } else {
                    r#"{"choices":[{"message":{"content":"second"}}]}"#
                };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            socket.shutdown().await.unwrap();
        }
    });
    (addr, task)
}

#[tokio::test]
async fn sync_error_body_deadline_and_disconnect_retry_before_status_classification() {
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        for (linger, class) in [
            (true, FailureClass::TotalTimeout),
            (false, FailureClass::Connect),
        ] {
            let (address, task) = raw_sync_error(linger, protocol == Protocol::Anthropic).await;
            let provider = new_with_admin(
                config(
                    &format!("http://{address}"),
                    protocol,
                    json!({"max_retries":1,"max_retry_delay":0,"timeout_total":0.25}),
                ),
                1,
                None,
            );
            let mut req = request("sync-error", vec![]);
            req.stream = false;
            let (call, evidence) = crate::provider::observe::observe_generation(
                provider.generate_observed(req, Some("slow-body".into()), CancellationToken::new()),
            )
            .await;
            let mut call = call.unwrap();
            let mut retries = Vec::new();
            let mut completed = false;
            while let Some(frame) = timeout(WAIT, call.frames.next()).await.unwrap() {
                match frame.unwrap() {
                    ProviderFrame::Retry(delivery) => {
                        retries.push((delivery.notice.attempt, delivery.notice.class));
                        delivery.acknowledge();
                    }
                    ProviderFrame::Model(ModelFrame::Completed { blocks, .. }) => {
                        assert!(
                            matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "second")
                        );
                        completed = true;
                    }
                    _ => (),
                }
            }
            assert!(completed);
            assert_eq!(retries, [(1, class)]);
            let evidence = evidence.get().unwrap();
            assert!(!evidence.verified);
            assert!(!evidence.tool_attempted);
            task.await.unwrap();
        }
    }
}

#[tokio::test]
async fn prepared_transport_preflight_and_reload_share_the_same_validation() {
    let token = CancellationToken::new();
    let old = config("http://127.0.0.1:7/v1", Protocol::OpenAi, json!({}));
    let provider = new_with_admin(old.clone(), 1, None);
    for (url, options, key, preset, field) in [
        (
            "file:///fixture",
            json!({}),
            SECRET,
            "qwen-code",
            "base_url",
        ),
        (
            "http://127.0.0.1",
            json!({}),
            "bad\nkey",
            "qwen-code",
            "api_key",
        ),
        (
            "http://127.0.0.1",
            json!({"max_connections":0}),
            SECRET,
            "qwen-code",
            "max_connections",
        ),
        (
            "http://127.0.0.1",
            json!({"timeout_total":1e28}),
            SECRET,
            "qwen-code",
            "timeout_total",
        ),
        (
            "http://127.0.0.1",
            json!({}),
            SECRET,
            "bad-preset",
            "user_agent.preset",
        ),
    ] {
        let mut cfg = config(url, Protocol::OpenAi, options);
        let snapshot = Arc::get_mut(&mut cfg).unwrap();
        Arc::get_mut(&mut snapshot.config).unwrap().api_key = key.into();
        snapshot
            .effective
            .insert("user_agent".into(), json!({"preset":preset}));
        let direct = validate_transport(cfg.config.clone(), preset)
            .await
            .unwrap_err();
        let prepared = provider
            .prepare_reload(1, 2, cfg, &token)
            .await
            .err()
            .unwrap();
        assert_eq!(direct.kind, ErrorKind::InvalidInput);
        assert_eq!(direct.detail, prepared.detail);
        assert!(direct.detail.contains(field) && !direct.detail.contains("bad\nkey"));
    }
    validate_transport(old.config.clone(), "qwen-code")
        .await
        .unwrap();
    assert_eq!(
        provider
            .prepare_reload(1, 2, old, &token)
            .await
            .unwrap()
            .commit()
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn provider_lease_pins_metadata_and_real_transport_across_reload() {
    let mut old = Server::start([final_text("old lease")]).await;
    let mut new = Server::start([final_text("new lease")]).await;
    let initial = config(
        &old.url("/old/v1?route=private#ignored"),
        Protocol::OpenAi,
        json!({"max_retries":2,"reasoning_effort":"medium"}),
    );
    let replacement = config(
        &new.url("/new/v1?route=next"),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    );
    let provider = new_with_admin(initial, 10, None);
    let cancel = CancellationToken::new();
    let mut bound = binding("installed");
    bound.model_id = None;
    let current = provider.provider_view("test-provider").unwrap();
    assert!(current.base_url.ends_with("/old/v1"));
    assert_eq!(current.protocol, Protocol::OpenAi);
    assert_eq!(current.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(current.generation, Some(10));
    assert!(provider.inflight().is_empty());
    assert!(provider.provider_view("unknown").is_err());
    let mismatch = provider.lease_model(&bound, &cancel).await.unwrap();
    let wrong = request("mismatched", vec![]);
    assert_eq!(
        mismatch
            .generate_observed(wrong, None, cancel.clone())
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    let lease = provider.lease_model(&bound, &cancel).await.unwrap();
    assert_eq!(lease.view().generation, Some(10));
    assert_eq!(lease.view().retry_policy.max_retries.as_u64().unwrap(), 2);
    assert_eq!(lease.model().model_name, "installed");
    provider
        .prepare_reload(10, 11, replacement, &cancel)
        .await
        .unwrap()
        .commit()
        .unwrap();
    let fresh = provider.lease_model(&bound, &cancel).await.unwrap();
    assert_eq!(fresh.view().generation, Some(11));
    assert_eq!(fresh.view().retry_policy.max_retries.as_u64().unwrap(), 0);
    let make = || {
        let mut req = request("installed", vec![]);
        req.model = bound.clone();
        req
    };
    for (lease, text, server, path) in [
        (
            lease,
            "old lease",
            &mut old,
            "/old/v1/chat/completions?route=private",
        ),
        (
            fresh,
            "new lease",
            &mut new,
            "/new/v1/chat/completions?route=next",
        ),
    ] {
        let mut call = lease
            .generate_observed(make(), Some("actual-rid".into()), cancel.clone())
            .await
            .unwrap();
        let mut completed = false;
        while let Some(frame) = timeout(WAIT, call.frames.next()).await.unwrap() {
            if let ProviderFrame::Model(ModelFrame::Completed { blocks, .. }) = frame.unwrap() {
                assert!(matches!(blocks.as_slice(), [ContentBlock::Text(block)] if block == text));
                completed = true;
            }
        }
        assert!(completed);
        assert_eq!(server.seen().await.path, path);
    }
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert_eq!(
        provider
            .lease_model(&bound, &stopped)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
    provider.shutdown().await.unwrap();
    assert_eq!(
        provider.provider_view("test-provider").unwrap_err().kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn large_and_nested_tool_arguments_retain_the_paired_call() {
    for stream in [false, true] {
        let hold = Arc::new(Notify::new());
        let mut active = final_text("hold one response permit");
        active.after_first = Some(hold);
        let reply = |arguments: &str| {
            let tool = json!({"id":"paired","type":"function","function":{"name":"Demo","arguments":arguments}});
            if stream {
                Reply::sse([
                    delta(json!({"tool_calls":[tool]})),
                    stop("tool_calls"),
                    "data: [DONE]\n\n".into(),
                ])
            } else {
                Reply::json(json!({"choices":[{"message":{"tool_calls":[tool]}}]}), 200)
            }
        };
        let valid = json!({"items": ["x".repeat((1 << 20) + 1)]}).to_string();
        let deep = format!("{{\"items\":{}0{}}}", "[".repeat(97), "]".repeat(97));
        let mut server = Server::start([active, reply(&valid), reply(&valid), reply(&deep)]).await;
        let cfg = config(&server.url(""), Protocol::OpenAi, json!({"max_retries":0}));
        let provider = managed(cfg);
        let hold_stop = CancellationToken::new();
        let mut holder = start(&provider, request("hold", vec![]), hold_stop.clone()).await;
        assert!(matches!(
            next(&mut holder).await.unwrap().unwrap(),
            ModelFrame::AttemptStarted(1)
        ));
        assert!(matches!(
            next(&mut holder).await.unwrap().unwrap(),
            ModelFrame::Text(_)
        ));
        assert_eq!(server.seen().await.body["model"], "hold");
        let make = || {
            let mut req = request("arguments", vec![]);
            req.stream = stream;
            req
        };
        let token = CancellationToken::new();
        let mut parallel = start(&provider, make(), token.clone()).await;
        let (blocks, _, _, _) = completed(&mut parallel).await;
        assert!(matches!(blocks.as_slice(), [ContentBlock::ToolUse(call)]
            if call.id == "paired" && call.arguments_error.is_none()
            && call.arguments["items"][0].as_str().unwrap().len() == (1 << 20) + 1));
        server.seen().await;
        hold_stop.cancel();
        assert_eq!(failure(&mut holder).await.kind, ErrorKind::Cancelled);
        drop(holder);
        let mut recovered = start(&provider, make(), token.clone()).await;
        let (blocks, _, _, _) = completed(&mut recovered).await;
        assert!(matches!(blocks.as_slice(), [ContentBlock::ToolUse(call)]
            if call.id == "paired" && call.arguments_error.is_none()
            && call.arguments["items"][0].as_str().unwrap().len() == (1 << 20) + 1));
        assert!(next(&mut recovered).await.is_none());
        server.seen().await;
        drop(recovered);
        let (blocks, _, _, _) = completed(&mut start(&provider, make(), token).await).await;
        assert!(matches!(blocks.as_slice(), [ContentBlock::ToolUse(call)]
            if call.id == "paired" && call.arguments["items"].is_array() && call.arguments_error.is_none()));
        server.seen().await;
        assert!(server.seen.try_recv().is_err());
        provider.shutdown.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn projection_loads_only_retained_images() {
    let mut server = Server::start([
        final_text("text only"),
        final_text("size limit"),
        final_text("eviction"),
    ])
    .await;
    for (vision, per_image_cap, count, placeholder, expected_reads) in [
        (false, None, 0, "does not accept image input", 0),
        (true, Some(2), 0, "per-image size limit", 0),
        (true, None, 1, "context image budget", 1),
    ] {
        let options = per_image_cap.map_or_else(|| json!({}), |cap| json!({"image_max_bytes":cap}));
        let mut cfg = config(&server.url(""), Protocol::OpenAi, options);
        Arc::get_mut(&mut cfg).unwrap().effective.insert(
            "images".into(),
            json!({
                "request_budget_bytes": 128 << 20,
                "max_images": count,
                "count_quantum": 1,
            }),
        );
        let reader = Arc::new(CountingMedia(AtomicUsize::new(0)));
        let references = (0..80)
            .map(|i| MediaRef {
                id: format!("image-{i}"),
                mime: "image/png".into(),
                bytes: if i == 79 { 3 } else { 1 << 20 },
                width: 1,
                height: 1,
                name: None,
            })
            .collect();
        let mut req = request("media", vec![user("u", "keep the text", references)]);
        req.model.vision = vision;
        req.media = Some(reader.clone());
        let provider = managed(cfg);
        let mut call = start(&provider, req, CancellationToken::new()).await;
        completed(&mut call).await;
        let sent = server.seen().await;
        let content = sent.body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "keep the text");
        assert_eq!(content.len(), 81);
        assert!(
            content[1..81 - expected_reads]
                .iter()
                .all(|part| { part["text"].as_str().unwrap().contains(placeholder) })
        );
        if expected_reads == 1 {
            assert_eq!(
                content[80]["image_url"]["url"],
                "data:image/png;base64,cG5n"
            );
        }
        assert_eq!(reader.0.load(Ordering::SeqCst), expected_reads);
        provider.shutdown.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn read_only_retry_retains_tool_attempt_without_a_local_delta() {
    for (protocol, attempted, done) in [
        (
            Protocol::Anthropic,
            event(
                json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use"}}),
            ),
            anthropic_text("retried text"),
        ),
        (
            Protocol::OpenAi,
            delta(json!({"function_call":{"name":"old-function","arguments":"{"}})),
            final_text("retried text"),
        ),
    ] {
        let interrupted = if protocol == Protocol::Anthropic {
            Reply::sse([
                attempted,
                event(json!({"type":"error","error":{"type":"overloaded_error"}})),
            ])
        } else {
            Reply::interrupted([attempted])
        };
        let mut server = Server::start([interrupted, done]).await;
        let provider = managed(config(
            &server.url(""),
            protocol,
            json!({"max_retries":1,"max_retry_delay":0}),
        ));
        let mut call = provider
            .port
            .generate_for_request(
                request("dream", vec![]),
                Some("dream-rid"),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut completion = false;
        while let Some(frame) = next(&mut call).await {
            match frame.unwrap() {
                ModelFrame::ToolDelta(_) => panic!("fixture emitted a tool delta"),
                ModelFrame::Completed {
                    blocks,
                    tool_attempted,
                    ..
                } => {
                    assert!(
                        matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "retried text")
                    );
                    assert!(tool_attempted);
                    completion = true;
                }
                _ => {}
            }
        }
        assert!(completion);
        assert_eq!(call.progress.snapshot().unfinished_tool_calls, 0);
        assert_eq!(server.seen().await.body, server.seen().await.body);
    }
}

#[tokio::test]
async fn terminal_diagnostic_keeps_short_provider_reason_and_hides_transport_secrets() {
    let mut server = Server::start([
        Reply {
            chunks: vec![Bytes::from_static(b"upstream rejected this input")],
            ..Reply::json(Value::Null, 400)
        },
        Reply::json(
            json!({"error":{"message":"structured upstream reason"}}),
            422,
        ),
        Reply::json(json!({"error":{"message":SECRET}}), 400),
        Reply::json(json!({"error":{"message":"private query key"}}), 422),
        Reply::json(json!({"error":{"message":"decoded fragment"}}), 422),
        Reply::json(json!({"error":{"message":"decoded query value"}}), 422),
    ])
    .await;
    for (route, allowed) in [
        ("/v1", Some("upstream rejected this input")),
        ("/v1", Some("structured upstream reason")),
        ("/v1", None),
        ("/v1?private%20query%20key", None),
        ("/v1#decoded%20fragment", None),
        ("/v1?q=decoded+query+value", None),
    ] {
        let provider = managed(config(
            &server.url(route),
            Protocol::OpenAi,
            json!({"max_retries":2}),
        ));
        let mut call = start(
            &provider,
            request("diagnostic", vec![]),
            CancellationToken::new(),
        )
        .await;
        let detail = failure(&mut call).await.detail;
        if let Some(allowed) = allowed {
            assert!(detail.ends_with(allowed), "{detail}");
        }
        for secret in [
            SECRET,
            "private query key",
            "decoded fragment",
            "decoded query value",
        ] {
            assert!(!detail.contains(secret), "{detail}");
        }
        let query = route
            .split_once('?')
            .map_or("".to_owned(), |(_, query)| format!("?{query}"));
        assert_eq!(
            server.seen().await.path,
            format!("/v1/chat/completions{query}")
        );
    }
    assert!(server.seen.try_recv().is_err());
}

#[tokio::test]
async fn token_counts_preserve_both_protocols_and_replace_only_reported_fields() {
    let wide = format!("1{}", "0".repeat(309));
    for anthropic in [false, true] {
        let extra = if anthropic { 12 } else { 0 };
        let exact = TokenCount::from_provider(
            &serde_json::value::RawValue::from_string(wide.clone()).unwrap(),
        )
        .unwrap();
        let expected = exact.add(&TokenCount::from_unsigned(extra), &TokenCount::default());
        let (sync, stream) = if anthropic {
            (
                format!(
                    r#"{{"content":[{{"type":"text","text":"body"}}],"usage":{{"input_tokens":{wide},"output_tokens":7,"cache_creation_input_tokens":5,"cache_read_input_tokens":7}}}}"#
                ),
                Reply::sse([
                    format!(
                        "data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":{wide},\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7}}}}}}\n\n"
                    ),
                    event(
                        json!({"type":"content_block_start","content_block":{"type":"text","text":"body"}}),
                    ),
                    event(json!({"type":"message_delta","usage":{"output_tokens":7}})),
                    event(json!({"type":"message_stop"})),
                ]),
            )
        } else {
            (
                format!(
                    r#"{{"choices":[{{"message":{{"content":"body"}}}}],"usage":{{"prompt_tokens":{wide},"completion_tokens":7}}}}"#
                ),
                Reply::sse([
                    delta(json!({"content":"body"})),
                    format!(
                        "data: {{\"usage\":{{\"prompt_tokens\":{wide},\"completion_tokens\":7}}}}\n\n"
                    ),
                    event(json!({"usage":{"prompt_tokens_details":{"cached_tokens":0}}})),
                    stop("stop"),
                    "data: [DONE]\n\n".into(),
                ]),
            )
        };
        let sync = Reply {
            chunks: vec![Bytes::from(sync)],
            ..Reply::json(Value::Null, 200)
        };
        let mut server = Server::start([sync, stream]).await;
        let protocol = if anthropic {
            Protocol::Anthropic
        } else {
            Protocol::OpenAi
        };
        let provider = managed(config(&server.url(""), protocol, json!({"max_retries":0})));
        for streaming in [false, true] {
            let mut request = request("wide", vec![]);
            request.stream = streaming;
            let mut call = start(&provider, request, CancellationToken::new()).await;
            let mut updates = 0;
            loop {
                match next(&mut call).await.unwrap().unwrap() {
                    ModelFrame::Usage(usage) => {
                        assert_eq!(usage.token_count(0), expected);
                        assert_eq!(usage.token_count(1).as_u64(), Some(7));
                        updates += 1;
                    }
                    ModelFrame::Completed { blocks, usage, .. } => {
                        assert_eq!(usage.token_count(0), expected);
                        assert_eq!(usage.token_count(1).as_u64(), Some(7));
                        assert_eq!(
                            usage.token_count(2).as_u64(),
                            Some(if anthropic { 7 } else { 0 })
                        );
                        assert!(
                            matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "body")
                        );
                        break;
                    }
                    _ => (),
                }
            }
            assert_eq!(
                updates,
                if !streaming {
                    0
                } else if anthropic {
                    1
                } else {
                    2
                }
            );
            server.seen().await;
        }
        provider.shutdown.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn media_policy_accepts_configured_budget_above_128_mib() {
    let mut server = Server::start([final_text("retained")]).await;
    let mut cfg = config(&server.url(""), Protocol::OpenAi, json!({}));
    Arc::get_mut(&mut cfg)
        .unwrap()
        .effective
        .insert("images".into(), json!({"request_budget_bytes":256 << 20}));
    let media = Arc::new(CountingMedia(AtomicUsize::new(0)));
    let refs = (0..2)
        .map(|i| MediaRef {
            id: format!("fixture-{i}"),
            mime: "image/png".into(),
            bytes: 50 << 20,
            width: 1,
            height: 1,
            name: None,
        })
        .collect();
    let mut req = request("media", vec![user("u", "text", refs)]);
    req.media = Some(media.clone());
    let provider = managed(cfg);
    let mut call = start(&provider, req, CancellationToken::new()).await;
    completed(&mut call).await;
    let sent = server.seen().await;
    let parts = sent.body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(media.0.load(Ordering::SeqCst), 2);
    assert!(parts[1..].iter().all(|part| {
        part["text"]
            .as_str()
            .unwrap()
            .contains("stored image bytes could not be read")
    }));
}

#[tokio::test]
async fn sync_http_connection_reuses_then_expires_and_closes_on_shutdown() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    async fn respond(stream: &mut BufReader<TcpStream>, text: &str) {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("POST "));
        let mut size = None;
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length:") {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut request = vec![0; size.unwrap()];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&request).unwrap()["model"],
            text
        );
        let body = json!({"choices":[{"message":{"content":text}}]}).to_string();
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (expired, mut expiry) = oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        respond(&mut stream, "first").await;
        respond(&mut stream, "second").await;
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        expired.send(()).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        respond(&mut stream, "after expiry").await;
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    });
    let provider = managed(config(
        &format!("http://{address}"),
        Protocol::OpenAi,
        json!({"max_connections":1}),
    ));
    for expected in ["first", "second", "after expiry"] {
        if expected == "after expiry" {
            assert!(timeout(Duration::from_secs(6), &mut expiry).await.is_err());
        }
        let mut req = request(expected, vec![]);
        req.stream = false;
        let mut call = start(&provider, req, CancellationToken::new()).await;
        assert!(
            matches!(completed(&mut call).await.0.as_slice(), [ContentBlock::Text(text)] if text == expected)
        );
    }
    expiry
        .try_recv()
        .expect("checkout closes the expired socket");
    provider.shutdown.shutdown().await.unwrap();
    timeout(WAIT, upstream).await.unwrap().unwrap();
}

#[tokio::test]
async fn anthropic_message_stop_holds_the_pool_until_the_http_body_finishes() {
    let final_events = [
        event(json!({"type":"content_block_start","content_block":{"type":"text","text":"first"}})),
        event(json!({"type":"message_stop"})),
    ]
    .concat();
    let release = Arc::new(Notify::new());
    let mut reply = Reply::sse([final_events, ": after message_stop\n\n".into()]);
    reply.before_last = Some(release.clone());
    let mut server = Server::start([reply, anthropic_text("second")]).await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_connections":1,"max_retries":0}),
    ));
    let mut first = start(
        &provider,
        request("first", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        next(&mut first).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        matches!(next(&mut first).await.unwrap().unwrap(), ModelFrame::Text(text) if text == "first")
    );
    assert_eq!(server.seen().await.body["model"], "first");
    let mut second = start(
        &provider,
        request("second", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        next(&mut second).await.unwrap().unwrap(),
        ModelFrame::AttemptStarted(1)
    ));
    assert!(
        timeout(Duration::from_millis(100), first.frames.next())
            .await
            .is_err()
    );
    assert!(server.seen.try_recv().is_err());
    release.notify_one();
    assert!(
        matches!(completed(&mut first).await.0.as_slice(), [ContentBlock::Text(text)] if text == "first")
    );
    assert_eq!(server.seen().await.body["model"], "second");
    assert!(
        matches!(completed(&mut second).await.0.as_slice(), [ContentBlock::Text(text)] if text == "second")
    );
}

#[tokio::test]
async fn anthropic_reads_and_classifies_a_transport_failure_after_message_stop() {
    let prefix = [
        event(
            json!({"type":"content_block_start","content_block":{"type":"text","text":"prefix"}}),
        ),
        event(json!({"type":"message_stop"})),
    ]
    .concat();
    let mut server = Server::start([Reply::interrupted([prefix]), anthropic_text("next")]).await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_connections":1,"max_retries":0}),
    ));
    let mut first = start(
        &provider,
        request("incomplete body", vec![]),
        CancellationToken::new(),
    )
    .await;
    let error = failure(&mut first).await;
    assert_eq!(transport::failure_class(&error), FailureClass::Connect);
    assert!(
        matches!(first.progress.snapshot().blocks.as_slice(), [ContentBlock::Text(text)] if text == "prefix")
    );
    assert_eq!(server.seen().await.body["model"], "incomplete body");
    let mut second = start(&provider, request("next", vec![]), CancellationToken::new()).await;
    assert!(
        matches!(completed(&mut second).await.0.as_slice(), [ContentBlock::Text(text)] if text == "next")
    );
}

#[tokio::test]
async fn superseded_automatic_build_follows_latest_before_leasing() {
    struct BlockedSnapshot {
        inner: Arc<Snap>,
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl ConfigSnapshot for BlockedSnapshot {
        fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                entered.send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            self.inner.provider(name)
        }
        fn effective(&self) -> &Document {
            self.inner.effective()
        }
        fn model(&self, id: &str) -> Result<ModelBinding> {
            self.inner.model(id)
        }
        fn template(&self, id: Option<&str>) -> Result<AgentTemplate> {
            self.inner.template(id)
        }
        fn expand_prompt(&self, name: &str, arguments: &str) -> Option<String> {
            self.inner.expand_prompt(name, arguments)
        }
    }

    let mut newest = Server::start([final_text("current snapshot")]).await;
    let original = config("http://127.0.0.1:9", Protocol::OpenAi, json!({}));
    let source = Arc::new(Source(Mutex::new(original.clone())));
    let provider = new(source.clone()).unwrap();
    let (entered, built) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *source.0.lock().unwrap() = Arc::new(BlockedSnapshot {
        inner: original,
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(wait),
    });
    let starting = tokio::spawn({
        let port = provider.port.clone();
        async move {
            port.generate(request("current", vec![]), CancellationToken::new())
                .await
        }
    });
    timeout(WAIT, built).await.unwrap().unwrap();
    *source.0.lock().unwrap() = config(&newest.url(""), Protocol::OpenAi, json!({}));
    release.send(()).unwrap();
    let mut call = timeout(WAIT, starting).await.unwrap().unwrap().unwrap();
    assert_eq!(newest.seen().await.body["model"], "current");
    assert!(
        matches!(completed(&mut call).await.0.as_slice(), [ContentBlock::Text(text)] if text == "current snapshot")
    );
}

#[tokio::test]
async fn image_max_bytes_preserves_wide_values_and_controls_real_request_media() {
    let cases = [
        (json!({}), None, true),
        (json!({"image_max_bytes":null}), None, true),
        (json!({"image_max_bytes":2}), Some(2), false),
        (json!({"image_max_bytes":3}), Some(3), true),
        (
            json!({"image_max_bytes":1u64 << 63}),
            Some(1u64 << 63),
            true,
        ),
        (json!({"image_max_bytes":u64::MAX}), Some(u64::MAX), true),
    ];
    let mut server = Server::start(cases.iter().map(|_| final_text("image projection"))).await;
    let reader = Arc::new(CountingMedia(AtomicUsize::new(0)));
    let mut expected_reads = 0;
    for (mut options, cap, sent_image) in cases {
        options["image_delivery"] = json!("inline");
        let config = config(&server.url(""), Protocol::OpenAi, options);
        let transport = Transport::new(config.config.clone(), "qwen-code", None).unwrap();
        assert_eq!(transport.image_max_bytes, cap);
        let provider = managed(config);
        let mut req = request(
            "vision",
            vec![user(
                "image",
                "probe",
                vec![MediaRef {
                    id: "picture".into(),
                    mime: "image/png".into(),
                    bytes: 3,
                    width: 1,
                    height: 1,
                    name: None,
                }],
            )],
        );
        req.media = Some(reader.clone());
        let mut call = start(&provider, req, CancellationToken::new()).await;
        assert!(
            matches!(completed(&mut call).await.0.as_slice(), [ContentBlock::Text(text)] if text == "image projection")
        );
        let body = server.seen().await.body;
        let parts = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "user")
            .unwrap()["content"]
            .as_array()
            .unwrap();
        assert_eq!(parts[0]["text"], "probe");
        if sent_image {
            expected_reads += 1;
            assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,cG5n");
        } else {
            assert!(
                parts[1]["text"]
                    .as_str()
                    .unwrap()
                    .contains("per-image size limit")
            );
        }
        assert_eq!(reader.0.load(Ordering::SeqCst), expected_reads);
    }
    for invalid in [json!(-1), json!(0), json!("3"), json!(1.5)] {
        let cfg = config(
            &server.url(""),
            Protocol::OpenAi,
            json!({"image_max_bytes":invalid}),
        );
        let error = validate_transport(cfg.config.clone(), "qwen-code")
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(error.detail.contains("image_max_bytes"));
    }
    assert!(server.seen.try_recv().is_err());
}

#[tokio::test]
async fn deep_unknown_response_metadata_does_not_hide_consumed_fields_or_accept_bad_json() {
    let depth = 512;
    let deep = "[".repeat(depth) + "0" + &"]".repeat(depth);
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        let sync = if protocol == Protocol::Anthropic {
            format!(
                r#"{{"metadata":{deep},"content":[{{"type":"text","text":"sync"}}],"usage":{{"input_tokens":19}}}}"#
            )
        } else {
            format!(
                r#"{{"metadata":{deep},"choices":[{{"message":{{"content":"sync"}}}}],"usage":{{"prompt_tokens":19}}}}"#
            )
        };
        let stream = if protocol == Protocol::Anthropic {
            vec![
                format!(
                    "data: {{\"type\":\"message_start\",\"message\":{{\"metadata\":{deep},\"usage\":{{\"input_tokens\":19}}}}}}\n\n"
                ),
                format!(
                    "data: {{\"type\":\"content_block_start\",\"content_block\":{{\"type\":\"text\",\"text\":\"stream\"}},\"metadata\":{deep}}}\n\n"
                ),
                event(json!({"type":"message_stop"})),
            ]
        } else {
            vec![
                format!(
                    "data: {{\"metadata\":{deep},\"choices\":[{{\"delta\":{{\"content\":\"stream\"}}}}],\"usage\":{{\"prompt_tokens\":19}}}}\n\n"
                ),
                "data: [DONE]\n\n".into(),
            ]
        };
        let invalid = sync.replacen(&deep, &deep.replacen('0', "invalid", 1), 1);
        let wide_int = sync.replacen(&deep, &"9".repeat(4300), 1);
        let excessive_int = wide_int.replacen(&"9".repeat(4300), &"9".repeat(4301), 1);
        let as_sync = |text: String| Reply {
            chunks: vec![text.into()],
            ..Reply::json(Value::Null, 200)
        };
        let mut server = Server::start([
            as_sync(sync),
            Reply::sse(stream),
            as_sync(wide_int),
            as_sync(invalid),
            as_sync(excessive_int),
        ])
        .await;
        let provider = managed(config(&server.url(""), protocol, json!({"max_retries":0})));
        for (stream, expected) in [(false, "sync"), (true, "stream"), (false, "sync")] {
            let mut req = request(expected, vec![]);
            req.stream = stream;
            let mut call = start(&provider, req, CancellationToken::new()).await;
            let (blocks, usage, _, _) = completed(&mut call).await;
            assert!(matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == expected));
            assert_eq!(usage.prompt_tokens, 19);
            assert_eq!(server.seen().await.body["model"], expected);
        }
        for model in ["invalid", "oversized integer"] {
            let mut req = request(model, vec![]);
            req.stream = false;
            let mut call = start(&provider, req, CancellationToken::new()).await;
            assert!(
                failure(&mut call)
                    .await
                    .detail
                    .contains("invalid upstream JSON")
            );
            assert_eq!(server.seen().await.body["model"], model);
        }
    }
}
