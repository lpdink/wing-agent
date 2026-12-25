use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::{
    database::{TestDb, cache_part, observation},
    *,
};

struct BaseMedia {
    id: String,
}

#[async_trait]
impl MediaReader for BaseMedia {
    async fn read(&self, id: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        assert_eq!(id, self.id);
        Ok(Some(Bytes::from_static(b"png")))
    }
    async fn path(&self, _: &str, _: &CancellationToken) -> Result<Option<PathBuf>> {
        Ok(None)
    }
}

fn load(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn fixture_request(model: &str, media: MediaRef) -> ModelRequest {
    let mut request = request(
        model,
        vec![
            message("s", ModelContent::System("系统".into())),
            message(
                "u",
                ModelContent::User {
                    text: "look 🦀".into(),
                    media: vec![media.clone()],
                    origin_session_id: Some("origin".into()),
                },
            ),
            message(
                "a",
                ModelContent::Assistant(vec![
                    ContentBlock::Thinking {
                        text: "plan ".into(),
                        signature: Some("opaque-signature".into()),
                        redacted: false,
                    },
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: Some("opaque-redacted".into()),
                        redacted: true,
                    },
                    ContentBlock::Text(" raw \n".into()),
                    ContentBlock::ToolUse(crate::boundary::model::ToolCall {
                        id: "tool-id".into(),
                        name: "ReadFile".into(),
                        arguments: document(json!({
                            "path":"file.txt", "options":{"latin":1e-5, "中文":[null, true, 1e16], "integers":[u64::MAX - 1, u64::MAX, i64::MIN]},
                        })),
                        arguments_error: None,
                    }),
                ]),
            ),
            message(
                "t",
                ModelContent::Tool {
                    tool_call_id: "tool-id".into(),
                    text: "source".into(),
                    media: vec![media.clone()],
                },
            ),
        ],
    );
    request.tail = Some(user("tail", "continue", vec![]));
    request.thinking = Some(true);
    request.media = Some(Arc::new(BaseMedia { id: media.id }));
    let mut tool = read_tool();
    tool.params.push(document(json!({"name":"options", "type":"object", "required":false, "default":{"verbose":true,"eps":1e-5}})));
    request.snapshot.tools = vec![tool].into();
    request.snapshot.cache_parts = vec![system_part()].into();
    request
}

fn system_part() -> crate::boundary::model::CachePart {
    let mut part = cache_part("system:base", "系统");
    part.chars = 2;
    part
}

fn read_request(model: &str) -> ModelRequest {
    let mut request = request(model, vec![user("u", "read file", vec![])]);
    request.snapshot.tools = vec![read_tool()].into();
    request
}

async fn assert_text(call: &mut ModelCall, expected: &str) -> Usage {
    let (blocks, usage, _, _) = completed(call).await;
    assert!(
        matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == expected),
        "{blocks:?}"
    );
    usage
}

fn replay_response(response: &Value) -> Reply {
    if let Some(body) = response["sync"].as_str() {
        return Reply {
            chunks: vec![Bytes::copy_from_slice(body.as_bytes())],
            ..Reply::json(Value::Null, 200)
        };
    }
    if let Some(before) = response["before_cancel"].as_str() {
        return Reply {
            after_first: Some(Arc::new(Notify::new())),
            ..Reply::sse([
                before.into(),
                response["after_cancel"].as_str().unwrap().into(),
            ])
        };
    }
    Reply::sse([response["sse"].as_str().unwrap().into()])
}

#[tokio::test]
async fn provider_base_loopback_and_sqlite_interop() {
    let local = tempfile::tempdir().unwrap();
    let live = std::env::var_os("S5_PROVIDER_EVIDENCE").map(PathBuf::from);
    let root = live.as_deref().unwrap_or(local.path());
    // The default replay uses the actual frozen BASE encoders and SQLite dump.
    let fixture: Value = if live.is_some() {
        load(&root.join("python-fixture.json"))
    } else {
        serde_json::from_str(include_str!("base_wire.json")).unwrap()
    };
    let media: MediaRef = serde_json::from_value(fixture["media"].clone()).unwrap();
    let stop = CancellationToken::new();
    for (name, protocol) in [
        ("openai", Protocol::OpenAi),
        ("anthropic", Protocol::Anthropic),
    ] {
        let mut replay = if live.is_none() {
            Some(
                Server::start(
                    fixture["responses"][name]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, response)| {
                            if index == 3 && protocol == Protocol::OpenAi {
                                // Retain the frozen prefix and fail the HTTP body before [DONE].
                                let sse = response["sse"].as_str().unwrap();
                                let (prefix, _) = sse.split_once("data: [DONE]").unwrap();
                                Reply::interrupted([prefix.into()])
                            } else {
                                replay_response(response)
                            }
                        }),
                )
                .await,
            )
        } else {
            None
        };
        let endpoint = match &replay {
            Some(server) => server.url(""),
            None => std::fs::read_to_string(root.join("base-url")).unwrap(),
        };
        let url = if protocol == Protocol::OpenAi {
            format!("{endpoint}/v1")
        } else {
            endpoint
        };
        let model = format!("wire-{name}");
        let snap = config(
            &url,
            protocol,
            json!({"max_tokens":8192,"image_delivery":"followup","reasoning_effort":"medium","extra_body":{"temperature":0.2},"max_retries":1,"max_retry_delay":0.01}),
        );
        let admin = new_with_admin(snap.clone(), 1, None);
        let provider = admin.managed();
        let req = fixture_request(&model, media.clone());
        let transport = Transport::new(snap.config.clone(), "qwen-code", None).unwrap();
        let plan = MediaPlan::new(&req, &transport, ImagePolicy::from_config(&snap.effective));
        let slots = media::load(&req, plan, &stop).await;
        let built = wire::build(req, &snap.config, slots).unwrap();
        assert_eq!(body(&built), fixture["protocols"][name]["body"]);
        let mut call = start(
            &provider,
            fixture_request(&model, media.clone()),
            stop.clone(),
        )
        .await;
        let (blocks, _, _, parts) = completed(&mut call).await;
        assert!(matches!(&blocks[0], ContentBlock::Text(text) if text == "wire check"));
        let python = fixture["protocols"][name]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), python.len());
        for (rust, python) in parts.iter().zip(python) {
            assert_eq!(rust.label, python["label"]);
            assert_eq!(rust.sha, python["sha"], "{}", rust.label);
            assert_eq!(rust.chars, python["chars"].as_u64().unwrap() as usize);
        }

        let mut call = start(&provider, read_request(&model), stop.clone()).await;
        let mut fragments = 0;
        let tool_blocks = loop {
            match next(&mut call).await.unwrap().unwrap() {
                ModelFrame::ToolDelta(delta) if !delta.args_fragment.is_empty() => fragments += 1,
                ModelFrame::Completed {
                    blocks,
                    usage,
                    tool_attempted: true,
                    ..
                } => {
                    assert_eq!(
                        (
                            usage.prompt_tokens,
                            usage.completion_tokens,
                            usage.cached_tokens
                        ),
                        (100, 10, 30)
                    );
                    break blocks;
                }
                _ => (),
            }
        };
        assert!(fragments >= 3);
        let tool = tool_blocks
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse(tool) => Some(tool),
                _ => None,
            })
            .unwrap();
        assert_eq!(tool.id, "loop-tool");
        assert!(tool.arguments_error.is_none());
        let file = root.join(tool.arguments["path"].as_str().unwrap());
        tokio::fs::write(&file, "file contents from Rust")
            .await
            .unwrap();
        let result = tokio::fs::read_to_string(file).await.unwrap();
        let id = tool.id.clone();
        let mut req = read_request(&model);
        req.snapshot.messages = vec![
            req.snapshot.messages[0].clone(),
            message("a", ModelContent::Assistant(tool_blocks)),
            message(
                "tool",
                ModelContent::Tool {
                    tool_call_id: id,
                    text: result,
                    media: vec![],
                },
            ),
        ]
        .into();
        let mut call = start(&provider, req, stop.clone()).await;
        let usage = assert_text(&mut call, "完成 final \n").await;
        assert_eq!((usage.prompt_tokens, usage.cached_tokens), (120, 80));

        let mut call = admin
            .generate_observed(
                read_request(&model),
                Some("base-retry".into()),
                stop.clone(),
            )
            .await
            .unwrap();
        let mut sequence = Vec::new();
        while let Some(frame) = timeout(WAIT, call.frames.next()).await.unwrap() {
            match frame.unwrap() {
                ProviderFrame::Model(ModelFrame::AttemptStarted(attempt)) => sequence.push(attempt),
                ProviderFrame::Retry(delivery) => {
                    let notice = &delivery.notice;
                    sequence.push(0);
                    let python = &fixture["retry_notice"];
                    assert_eq!(python["type"], "notice");
                    assert_eq!(python["level"], "warning");
                    assert_eq!(python["attempt"], notice.attempt);
                    assert_eq!(
                        python["max_attempts"],
                        notice.max_attempts.as_u64().unwrap()
                    );
                    assert_eq!(python["retry_in_s"], notice.delay);
                    assert_eq!(
                        notice.class,
                        match protocol {
                            Protocol::OpenAi => FailureClass::Connect,
                            Protocol::Anthropic => FailureClass::StreamError,
                        }
                    );
                    delivery.acknowledge();
                }
                ProviderFrame::Model(ModelFrame::Completed { blocks, .. }) => {
                    assert!(
                        matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == "完成 final \n")
                    );
                    sequence.push(3);
                }
                _ => (),
            }
        }
        assert_eq!(sequence, [1, 0, 2, 3]);
        assert_eq!(call.progress.snapshot().attempt, Some(2));

        let interrupt = stop.child_token();
        let mut call = start(&provider, read_request(&model), interrupt.clone()).await;
        while !matches!(next(&mut call).await.unwrap().unwrap(), ModelFrame::Text(_)) {}
        interrupt.cancel();
        assert_eq!(failure(&mut call).await.kind, ErrorKind::Cancelled);
        assert!(
            matches!(&call.progress.snapshot().blocks[0], ContentBlock::Text(partial) if !partial.is_empty() && partial.len() < 50)
        );

        let mut call = start(&provider, read_request(&model), stop.clone()).await;
        if protocol == Protocol::OpenAi {
            let (blocks, _, tools, _) = completed(&mut call).await;
            assert!(
                tools
                    && !blocks
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolUse(_)))
            );
            assert_eq!(call.progress.snapshot().unfinished_tool_calls, 1);
        } else {
            let error = failure(&mut call).await;
            assert!(is_incomplete_generation(&error));
            assert_eq!(call.progress.snapshot().attempt, Some(1));
        }
        let mut call = start(&provider, read_request(&model), stop.clone()).await;
        assert_text(&mut call, "完成 final \n").await;

        let mut request = request(&model, vec![user("u", "summarize", vec![])]);
        request.stream = false;
        let mut call = start(&provider, request, stop.clone()).await;
        let usage = assert_text(&mut call, "summary").await;
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (21, 4));
        for stream in [true, false] {
            let mut request = read_request(&model);
            request.stream = stream;
            let (blocks, _, attempted, _) =
                completed(&mut start(&provider, request, stop.clone()).await).await;
            assert!(attempted);
            assert!(
                matches!(blocks.as_slice(), [ContentBlock::ToolUse(tool)] if tool.id == "wide-tool" &&
                tool.arguments_error.is_none() &&
                crate::boundary::json::history_literal(&tool.arguments["oversized"]) == Some(format!("1{}", "0".repeat(400)).as_str()))
            );
        }
        provider.shutdown.shutdown().await.unwrap();
        if let Some(server) = &mut replay {
            let mut seen = Vec::new();
            for _ in 0..11 {
                seen.push(server.seen().await);
            }
            assert!(server.seen.try_recv().is_err());
            assert_eq!(seen[0].body, fixture["protocols"][name]["body"]);
            assert!(seen[2].body.to_string().contains("file contents from Rust"));
            assert_eq!(seen[3].body, seen[4].body);
            assert_eq!(seen[6].body, seen[7].body);
            assert_eq!(
                seen[8..]
                    .iter()
                    .map(|req| req.body["stream"].as_bool().unwrap())
                    .collect::<Vec<_>>(),
                [false, true, false]
            );
        }
        println!(
            "BASE {name} request serialization, SHA segment values, streaming, tool flow, retry, cancel, and sync verified"
        );
    }

    let db_path = root.join("python-ledger.db");
    let db = if live.is_some() {
        let db = Connection::open(db_path).unwrap();
        Arc::new(TestDb(Arc::new(Mutex::new(db))))
    } else {
        let db = database::init(&db_path);
        for statement in fixture["ledger_inserts"].as_array().unwrap() {
            db.0.lock()
                .unwrap()
                .execute_batch(statement.as_str().unwrap())
                .unwrap();
        }
        db
    };
    let ledger = cache_ledger(db.clone());
    let before = ledger.report("cross", 20, &stop).await.unwrap();
    assert_eq!(
        Value::Object(before),
        if live.is_some() {
            load(&root.join("python-ledger-before.json"))
        } else {
            fixture["ledger_before"].clone()
        }
    );
    if live.is_none() {
        let now = chrono::Local::now();
        db.0.lock()
            .unwrap()
            .execute(
                "UPDATE cache_call SET ts=?1, ts_ms=?2 WHERE session_id='cross'",
                (
                    now.format("%Y-%m-%dT%H:%M:%S%.3f").to_string(),
                    now.timestamp_millis(),
                ),
            )
            .unwrap();
    }
    let parts = vec![system_part(), cache_part("history:next:user", "next")];
    let row = ledger
        .record(observation("cross", "main", parts, 1200, 1000), &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["verdict"], "hit");
    let after = ledger.report("cross", 20, &stop).await.unwrap();
    std::fs::write(
        root.join("rust-ledger-after.json"),
        serde_json::to_vec_pretty(&after).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn successful_sync_http_status_keeps_content_even_with_an_error_field() {
    let fixture: Value = serde_json::from_str(include_str!("base_wire.json")).unwrap();
    for (name, protocol) in [
        ("openai", Protocol::OpenAi),
        ("anthropic", Protocol::Anthropic),
    ] {
        let oracle = &fixture["sync_envelopes"][name];
        assert_eq!(oracle["requests"], 2);
        let mut server = Server::start(
            oracle["body"]
                .as_array()
                .unwrap()
                .iter()
                .map(|body| Reply::json(body.clone(), 200)),
        )
        .await;
        let provider = managed(config(
            &server.url("/"),
            protocol,
            json!({"max_retries":3,"max_retry_delay":0.0}),
        ));
        let sync_request = || {
            let mut req = request("sync-error-envelope", vec![]);
            req.stream = false;
            req
        };
        let mut empty = start(&provider, sync_request(), CancellationToken::new()).await;
        let (blocks, usage, attempted, _) = completed(&mut empty).await;
        assert!(blocks.is_empty());
        assert!(!attempted);
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        assert_eq!(empty.progress.snapshot().attempt, Some(1));
        server.seen().await;
        let mut text = start(&provider, sync_request(), CancellationToken::new()).await;
        let usage = assert_text(&mut text, "authoritative text").await;
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 4));
        assert_eq!(text.progress.snapshot().attempt, Some(1));
        server.seen().await;
        assert!(server.seen.try_recv().is_err());
    }
}
