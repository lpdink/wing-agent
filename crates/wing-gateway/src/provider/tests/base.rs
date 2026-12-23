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

#[tokio::test]
#[ignore = "run with the isolated BASE wing_probe evidence driver"]
async fn provider_base_loopback_and_sqlite_interop() {
    let root = PathBuf::from(std::env::var_os("S5_PROVIDER_EVIDENCE").unwrap());
    let endpoint = std::fs::read_to_string(root.join("base-url")).unwrap();
    let fixture = load(&root.join("python-fixture.json"));
    let media: MediaRef = serde_json::from_value(fixture["media"].clone()).unwrap();
    let stop = CancellationToken::new();
    for (name, protocol) in [
        ("openai", Protocol::OpenAi),
        ("anthropic", Protocol::Anthropic),
    ] {
        let url = if protocol == Protocol::OpenAi {
            format!("{endpoint}/v1")
        } else {
            endpoint.clone()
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
        let slots = media::load(
            &req,
            &snap.config,
            ImagePolicy::from_config(&snap.effective),
            &stop,
        )
        .await;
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
                    assert_eq!(python["max_attempts"], notice.max_attempts);
                    assert_eq!(python["retry_in_s"], notice.delay.as_secs_f64());
                    assert_eq!(notice.class, FailureClass::StreamError);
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
                tool.arguments.is_empty() && tool.arguments_error.as_ref().unwrap().contains("64-bit"))
            );
        }
        provider.shutdown.shutdown().await.unwrap();
        println!(
            "BASE {name} request serialization, SHA segment values, streaming, tool flow, retry, cancel, and sync verified"
        );
    }

    let db = Connection::open(root.join("python-ledger.db")).unwrap();
    let ledger = cache_ledger(Arc::new(TestDb(Arc::new(Mutex::new(db)))));
    let before = ledger.report("cross", 20, &stop).await.unwrap();
    assert_eq!(
        Value::Object(before),
        load(&root.join("python-ledger-before.json"))
    );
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
