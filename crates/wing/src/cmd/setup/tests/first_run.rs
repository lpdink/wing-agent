use super::*;
use wing_api_client::models::{ReloadResponse, ReloadResultItem};

fn gateway_snapshot(case: &str) -> FakeBackend {
    let mut backend = FakeBackend::repair();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../wing-api-client/tests/fixtures/settings_get_wire.json"
    ))
    .unwrap();
    backend.state = serde_json::from_value(fixture[case].clone()).unwrap();
    backend.status.setup_mode = backend.state.setup_mode;
    backend.status.fingerprint = Some(backend.state.fingerprint.clone());
    backend
}

fn fresh() -> FakeBackend {
    gateway_snapshot("initial")
}

fn enter() -> TermEvent {
    key(KeyCode::Enter)
}

fn paste(text: &str) -> TermEvent {
    TermEvent::Paste(text.to_owned())
}

fn fill() -> Vec<TermEvent> {
    vec![
        enter(),
        enter(),
        paste("sample-key\r\n"),
        enter(),
        paste("my-model"),
        enter(),
    ]
}

#[tokio::test]
async fn a_new_gateway_opens_setup_and_saves_a_usable_default() {
    let backend = fresh();
    let mut config = AppConfig::default();
    let (_, first) = run(&backend, &mut config, vec![]).await;
    let first = screen(&first);
    assert!(
        first.contains("选择服务") && first.contains("OpenAI"),
        "{first}"
    );
    assert!(!first.contains("待修复"));
    assert!(backend.sets().is_empty());

    let (outcome, terminal) = run(&backend, &mut config, fill()).await;
    assert_eq!(outcome, SetupOutcome::Ready);
    assert!(screen(&terminal).contains("配置就绪"));
    let sets = backend.sets();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].base.as_ref(), Some(&backend.state.fingerprint));
    let doc = &sets[0].document;
    let provider = &doc["providers"][0];
    assert_eq!(provider["protocol"], "openai");
    assert_eq!(provider["base_url"], "https://api.openai.com/v1");
    assert!(provider.get("explicit_cache_mode").is_none());
    assert_eq!(provider["api_key"], "sample-key");
    assert_eq!(provider["models"][0]["name"], "my-model");
    let agent = &doc["agents"][0];
    assert_eq!(agent["name"], "default");
    assert_eq!(agent["default"], true);
    assert_eq!(agent["model"], "my-model");
    assert_eq!(
        agent["tools"],
        json!([
            "Bash",
            "Read",
            "Write",
            "Edit",
            "Glob",
            "Grep",
            "WebFetch",
            "AskUserQuestion"
        ])
    );
    assert_eq!(doc["yolo"], false);
    assert_eq!(doc["fleet"]["enabled"], false);
    assert!(backend.written_interface().is_empty());
}

#[tokio::test]
async fn chat_cache_default_follows_the_effective_host() {
    for (url, official) in [
        ("https://API.OPENAI.COM:443/v1/?tag=one", true),
        ("https://api.openai.com:8443/模型", true),
        ("https://api.openai.com.example.test/v1", false),
        ("https://proxy.api.openai.com/v1", false),
        ("https://api.openai.com./v1", false),
        ("https://ａｐｉ.openai.com/v1", false),
        ("https://%61pi.openai.com/v1", false),
        (
            "https://proxy.test/api.openai.com?host=api.openai.com",
            false,
        ),
        ("http://127.0.0.1:8080/v1", false),
    ] {
        let mut backend = fresh();
        backend.set = FakeSet::Failed;
        let mut events = fill();
        events.insert(1, paste(url));
        let _ = run(&backend, &mut AppConfig::default(), events).await;
        let sets = backend.sets();
        assert_eq!(sets.len(), 1, "{url}");
        let provider = &sets[0].document["providers"][0];
        assert_eq!(provider["base_url"], url);
        assert_eq!(
            provider.get("explicit_cache_mode"),
            (!official).then_some(&Value::Bool(false)),
            "{url}"
        );
    }
}

#[tokio::test]
async fn end_moves_to_the_character_boundary_after_a_unicode_model_name() {
    let backend = fresh();
    let events = vec![
        enter(),
        enter(),
        paste("sample-key"),
        enter(),
        paste("模型🪶"),
        key(KeyCode::Home),
        key(KeyCode::Right),
        key(KeyCode::End),
        key(KeyCode::Left),
        paste("A"),
        key(KeyCode::End),
        key(KeyCode::Char('2')),
        enter(),
    ];
    let (outcome, _) = run(&backend, &mut AppConfig::default(), events).await;
    assert_eq!(outcome, SetupOutcome::Ready);
    assert_eq!(
        backend.sets()[0].document["providers"][0]["models"][0]["name"],
        "模型A🪶2"
    );
}

#[tokio::test]
async fn existing_config_and_broken_documents_open_repair_instead() {
    let mut running = fresh();
    running.state.setup_mode = false;
    let mut policy = FakeBackend::repair();
    policy.state.values = json!({"providers": [], "agents": [], "yolo": true});
    policy.state.setup_mode = true;
    let mut partial = FakeBackend::repair();
    partial.state.values = json!({"providers": [{"name": "existing"}], "agents": []});
    partial.state.setup_mode = true;
    for backend in [
        gateway_snapshot("edited"),
        running,
        policy,
        partial,
        FakeBackend::repair(),
    ] {
        let (_, terminal) = run(&backend, &mut AppConfig::default(), vec![]).await;
        assert!(screen(&terminal).contains("待修复"));
        assert!(backend.sets().is_empty());
    }
}

#[tokio::test]
async fn narrow_input_hides_the_key_and_keeps_edits_through_resize() {
    let backend = fresh();
    let (device, size) = ResizableBackend::new(80, 24);
    let mut terminal = Terminal::new(device).unwrap();
    let mut events = script([
        key(KeyCode::Down),
        enter(),
        enter(),
        paste("very-long-secret-that-must-never-appear"),
        TermEvent::Resize(24, 7),
    ]);
    events.size = Some(size);
    let outcome = run_setup_tui_with(
        &mut terminal,
        &backend,
        &mut AppConfig::default(),
        &endpoint(),
        &mut events,
    )
    .await
    .unwrap();
    assert_eq!(outcome, SetupOutcome::Quit);
    let buffer = terminal.backend().buffer();
    let screen = buffer_text(&buffer);
    assert!(
        screen.contains("API Key") && screen.contains("•••"),
        "{screen}"
    );
    assert!(!screen.contains("appear"));
    assert!(
        buffer
            .content
            .iter()
            .any(|cell| cell.modifier.contains(Modifier::REVERSED))
    );
    assert!(backend.sets().is_empty());
}

#[tokio::test]
async fn backtracking_and_custom_url_do_not_reuse_another_endpoints_key() {
    let backend = fresh();
    let clear = TermEvent::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let events = vec![
        key(KeyCode::Down),
        enter(),
        enter(),
        paste("old-key"),
        key(KeyCode::Esc),
        paste("no URL"),
        enter(),
        clear,
        paste("https://example.test/proxy"),
        enter(),
        enter(),
        paste("invalid\nmultiline"),
        paste("k-y"),
        key(KeyCode::Left),
        key(KeyCode::Char('q')),
        enter(),
        enter(),
        paste("test-模型"),
        key(KeyCode::Left),
        paste("大"),
        enter(),
    ];
    let (outcome, _) = run(&backend, &mut AppConfig::default(), events).await;
    assert_eq!(outcome, SetupOutcome::Ready);
    let sets = backend.sets();
    assert_eq!(sets.len(), 1);
    let provider = &sets[0].document["providers"][0];
    assert_eq!(provider["base_url"], "https://example.test/proxy");
    assert_eq!(provider["protocol"], "anthropic");
    assert_eq!(provider["max_tokens"], 8192);
    assert!(provider.get("explicit_cache_mode").is_none());
    assert_eq!(provider["api_key"], "k-qy");
    assert_eq!(provider["models"][0]["name"], "test-模大型");
}

#[tokio::test]
async fn a_rejected_save_is_redacted_and_can_be_edited_and_retried() {
    let mut backend = fresh();
    backend.set = FakeSet::Saved(saved_response(
        false,
        "fp-1",
        false,
        vec![problem("providers", "invalid_value", "invalid sample-key")],
    ));
    let mut events = fill();
    events.extend([key(KeyCode::Char('2')), enter()]);
    let (outcome, terminal) = run(&backend, &mut AppConfig::default(), events).await;
    assert_eq!(outcome, SetupOutcome::Quit);
    let text = screen(&terminal);
    assert!(
        text.contains("校验失败") && !text.contains("sample-key"),
        "{text}"
    );
    let sets = backend.sets();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[1].document["agents"][0]["model"], "my-model2");
    assert_eq!(sets[1].base, sets[0].base);
}

#[tokio::test]
async fn retry_keeps_the_original_fingerprint_after_an_unconfirmed_write() {
    for (reply, message) in [
        (FakeSet::Conflict, "配置已变更"),
        (FakeSet::Failed, "保存失败"),
    ] {
        let mut backend = fresh();
        backend.set = reply;
        let mut events = fill();
        events.push(enter());
        let (outcome, terminal) = run(&backend, &mut AppConfig::default(), events).await;
        assert_eq!(outcome, SetupOutcome::Quit);
        assert!(screen(&terminal).contains(message));
        assert_eq!(
            backend.sets()[1].base.as_ref(),
            Some(&backend.state.fingerprint)
        );
    }
}

#[tokio::test]
async fn confirmed_save_explains_activation_or_status_failure_without_rewriting() {
    for (step, query_failed, expected) in [
        (Some("runtime sample-key"), false, "runtime •••"),
        (Some("background jobs"), false, "background jobs"),
        (None, true, "状态查询失败"),
        (None, false, "网关未就绪"),
    ] {
        let mut backend = fresh();
        backend.status_failures = if query_failed { 2 } else { 0 };
        let mut reply = saved_response(true, "fp-2", false, vec![]);
        reply.reload = step.map(|name| ReloadResponse {
            ok: false,
            results: vec![
                ReloadResultItem {
                    name: "config.yaml".into(),
                    ok: true,
                    detail: None,
                },
                ReloadResultItem {
                    name: name.into(),
                    ok: false,
                    detail: Some("private sample-key".into()),
                },
            ],
        });
        backend.set = FakeSet::Saved(reply);
        let mut terminal = Terminal::new(TestBackend::new(24, 7)).unwrap();
        let mut events = script(fill().into_iter().chain([enter(), key(KeyCode::Esc)]));
        let outcome = run_setup_tui_with(
            &mut terminal,
            &backend,
            &mut AppConfig::default(),
            &endpoint(),
            &mut events,
        )
        .await
        .unwrap();
        assert_eq!(outcome, SetupOutcome::Quit);
        let text = screen(&terminal);
        for message in ["配置已保存", expected, "wing config doctor", "Enter 复查"] {
            assert!(text.contains(message), "{text}");
        }
        assert!(
            !text.contains("sample-key") && !text.contains("private"),
            "{text}"
        );
        assert_eq!(backend.sets().len(), 1);
        assert_eq!(backend.status_calls.get(), 2);
    }
}

#[tokio::test]
async fn status_recovery_after_save_can_continue_without_a_second_write() {
    let mut backend = fresh();
    backend.set = FakeSet::Saved(saved_response(true, "fp-2", false, vec![]));
    backend.status_failures = 1;
    backend.status.valid = true;
    backend.status.setup_mode = false;
    backend.status.problems.clear();
    backend.status.fingerprint = Some("fp-2".into());
    let mut events = fill();
    events.push(enter());
    let (outcome, _) = run(&backend, &mut AppConfig::default(), events).await;
    assert_eq!(outcome, SetupOutcome::Ready);
    assert_eq!(backend.sets().len(), 1);
    assert_eq!(backend.status_calls.get(), 2);
}

#[tokio::test]
async fn switching_presets_discards_old_fields_and_redacts_the_new_key_in_warnings() {
    let mut backend = fresh();
    let mut reply = saved_response(true, "fp-2", true, vec![]);
    reply.warnings.push("check sample-key".into());
    backend.set = FakeSet::Saved(reply);
    let mut events = vec![
        enter(),
        paste("https://old.example.test"),
        enter(),
        paste("old-key"),
        enter(),
        paste("old-model"),
        key(KeyCode::Esc),
        key(KeyCode::Esc),
        key(KeyCode::Esc),
        key(KeyCode::Up),
    ];
    events.extend(fill());
    let (outcome, terminal) = run(&backend, &mut AppConfig::default(), events).await;
    assert_eq!(outcome, SetupOutcome::Ready);
    let sets = backend.sets();
    assert_eq!(sets.len(), 1);
    let provider = &sets[0].document["providers"][0];
    assert_eq!(provider["base_url"], "https://api.deepseek.com");
    assert_eq!(provider["explicit_cache_mode"], false);
    assert_eq!(provider["api_key"], "sample-key");
    assert_eq!(provider["models"][0]["name"], "my-model");
    let text = screen(&terminal);
    assert!(
        text.contains("check •••") && !text.contains("sample-key"),
        "{text}"
    );
}
