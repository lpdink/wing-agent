use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

#[derive(Default)]
struct TestMedia {
    reads: AtomicUsize,
    paths: AtomicUsize,
}

#[async_trait]
impl MediaReader for TestMedia {
    async fn read(&self, id: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        match id {
            "missing" => Ok(None),
            "failure" => Err(GatewayError::new(
                ErrorKind::Internal,
                "stored image read failure",
            )),
            _ => Ok(Some(Bytes::from_static(b"png"))),
        }
    }
    async fn path(&self, id: &str, _: &CancellationToken) -> Result<Option<PathBuf>> {
        self.paths.fetch_add(1, Ordering::Relaxed);
        match id {
            "missing" => Ok(None),
            "failure" => Err(GatewayError::new(
                ErrorKind::Internal,
                "stored image path failure",
            )),
            _ => Ok(Some(PathBuf::from("/isolated/fixture/image.png"))),
        }
    }
}

fn image(id: &str, bytes: i64) -> MediaRef {
    MediaRef {
        id: id.into(),
        mime: "image/png".into(),
        bytes,
        width: 1,
        height: 1,
        name: None,
    }
}

fn tool(id: &str, text: &str, media: Vec<MediaRef>) -> ModelMessage {
    message(
        id,
        ModelContent::Tool {
            tool_call_id: id.into(),
            text: text.into(),
            media,
        },
    )
}

async fn payload(req: ModelRequest, snap: &Snap) -> Payload {
    let transport = Transport::new(snap.config.clone(), "qwen-code", None).unwrap();
    let plan = MediaPlan::new(&req, &transport, ImagePolicy::from_config(&snap.effective));
    let slots = media::load(&req, plan, &CancellationToken::new()).await;
    wire::build(req, &snap.config, slots).unwrap()
}

#[tokio::test]
async fn projection_is_identical_with_probe_enabled_and_follows_protocol() {
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        for delivery in ["inline", "followup"] {
            let snap = config(
                "http://127.0.0.1",
                protocol,
                json!({"image_delivery":delivery,"image_max_bytes":4}),
            );
            let storage = Arc::new(TestMedia::default());
            let image1 = image("same", 3);
            let req = || {
                let mut request = request(
                    "wire",
                    vec![
                        message("s1", ModelContent::System("system".into())),
                        message("s2", ModelContent::System("second".into())),
                        message(
                            "u1",
                            ModelContent::User {
                                text: "question".into(),
                                media: vec![image1.clone()],
                                origin_session_id: Some("source\u{2028}\r".into()),
                            },
                        ),
                        message(
                            "a",
                            ModelContent::Assistant(vec![
                                ContentBlock::Thinking {
                                    text: " ".into(),
                                    signature: None,
                                    redacted: false,
                                },
                                ContentBlock::Thinking {
                                    text: "reasoning".into(),
                                    signature: None,
                                    redacted: false,
                                },
                                ContentBlock::ToolUse(crate::boundary::model::ToolCall {
                                    id: "t1".into(),
                                    name: "ReadFile".into(),
                                    arguments: Document::new(),
                                    arguments_error: None,
                                }),
                            ]),
                        ),
                        tool("t1", "read", vec![image1.clone(), image("too-big", 5)]),
                        tool("t2", "more", vec![image("missing", 3), image("failure", 3)]),
                        user("u2", "", vec![image1.clone()]),
                    ],
                );
                request.media = Some(storage.clone());
                request.snapshot.tools = vec![ToolDefinition {
                    params: vec![document(json!({"name":"paths", "type":"array", "items":{"type":"object"}, "required":false, "default":[], "enum":[]})),
                        document(json!({"name":"flags", "type":"array", "items":"boolean", "enum":["a"]}))], ..read_tool()
                }].into();
                request.thinking = Some(true);
                request
            };
            let on = payload(req(), &snap).await;
            let mut off = req();
            off.cache_probe = false;
            let off = payload(off, &snap).await;
            assert_eq!(on.body, off.body);
            assert!(off.parts.is_empty());
            assert_eq!(storage.reads.load(Ordering::Relaxed), 6);
            assert_eq!(storage.paths.load(Ordering::Relaxed), 0);
            let wire = body(&on);
            let body_text = wire.to_string();
            assert!(body_text.contains("exceeds this provider's per-image size limit"));
            assert!(body_text.contains("image unavailable"));
            assert!(body_text.contains(r"source\\u2028\\r"));
            assert_eq!(
                body_text.matches(media::FOLLOWUP_GUIDE).count(),
                usize::from(delivery == "followup")
            );
            if protocol == Protocol::Anthropic {
                assert!(on.thinking_beta);
                assert_eq!(wire["thinking"]["budget_tokens"], 4096);
                assert_eq!(wire["system"][0]["text"], "system\n\nsecond");
                let array = wire["messages"][2]["content"].as_array().unwrap();
                assert_eq!(array[0]["type"], "tool_result");
                assert_eq!(array[1]["type"], "tool_result");
                assert_eq!(array.last().unwrap()["type"], "image");
                assert!(array.last().unwrap().get("cache_control").is_none());
                assert_eq!(
                    wire["tools"][0]["input_schema"]["properties"]["flags"]["items"]["type"],
                    "boolean"
                );
            } else {
                let images = wire["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_array()
                    .unwrap();
                assert_eq!(images[0]["type"], "image_url");
                assert!(images[0].get("cache_control").is_none());
                let schema = &wire["tools"][0]["function"]["parameters"];
                assert_eq!(schema["required"], json!(["flags"]));
                assert_eq!(schema["additionalProperties"], false);
                assert_eq!(schema["properties"]["paths"]["default"], json!([]));
            }
        }
    }
}

#[tokio::test]
async fn projection_evicts_oldest_by_quantum_and_reports_no_vision_paths() {
    let mut config = config(
        "http://127.0.0.1",
        Protocol::OpenAi,
        json!({"explicit_cache_mode":false}),
    );
    let storage = Arc::new(TestMedia::default());
    let make_request = || {
        let mut request = request(
            "vision",
            vec![
                user(
                    "1",
                    "attachment list",
                    vec![image("a", 3), image("b", 3), image("c", 3), image("d", 3)],
                ),
                tool("t", "read", vec![image("missing", 3)]),
            ],
        );
        request.media = Some(storage.clone());
        request
    };
    Arc::get_mut(&mut config).unwrap().effective = document(
        json!({"images":{"max_images":4,"count_quantum":2,"request_budget_bytes":16,"evict_quantum_bytes":12}}),
    );
    let wire = body(&payload(make_request(), &config).await);
    let blocks = wire["messages"][0]["content"].as_array().unwrap();
    assert!(blocks[1..=3].iter().all(|part| {
        part["text"]
            .as_str()
            .unwrap()
            .contains("context image budget")
    }));
    assert_eq!(blocks[4]["type"], "image_url");
    assert!(wire.get("prompt_cache_key").is_none());
    let mut no_vision = make_request();
    no_vision.model.vision = false;
    no_vision.tail = Some(user(
        "tail",
        "",
        vec![image("missing", 3), image("failure", 3)],
    ));
    let wire = body(&payload(no_vision, &config).await);
    assert_eq!(storage.reads.load(Ordering::Relaxed), 2);
    assert_eq!(storage.paths.load(Ordering::Relaxed), 6);
    assert!(
        wire["messages"][0]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("saved at /isolated/fixture/image.png")
    );
    assert!(
        wire["messages"][1]["content"][1]["text"]
            .as_str()
            .unwrap()
            .ends_with("accept image input)")
    );
    assert!(
        wire["messages"][2]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|part| part["text"]
                .as_str()
                .unwrap()
                .ends_with("kept in the session)"))
    );
}

#[tokio::test]
async fn current_generation_capabilities_are_keyed_by_upstream_model_name() {
    let storage = Arc::new(TestMedia::default());
    let make = || {
        let mut request = request("actual-model", vec![user("image", "", vec![image("a", 3)])]);
        request.media = Some(storage.clone());
        request
    };
    for (models, projected) in [
        (
            json!([{"name":"alias-selected","capabilities":{"vision":true}}]),
            "text",
        ),
        (
            json!([{"name":"actual-model","capabilities":{"vision":false}}]),
            "text",
        ),
        (
            json!([{"name":"actual-model","capabilities":{"vision":true}}]),
            "image_url",
        ),
    ] {
        let snap = config(
            "http://127.0.0.1",
            Protocol::OpenAi,
            json!({"models":models}),
        );
        assert_eq!(
            body(&payload(make(), &snap).await)["messages"][0]["content"][0]["type"],
            projected
        );
    }
    assert_eq!(storage.reads.load(Ordering::Relaxed), 1);
}
