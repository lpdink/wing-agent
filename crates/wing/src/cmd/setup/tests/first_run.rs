use super::*;
use wing_api_client::models::SecretPresence;

fn fresh() -> FakeBackend {
    let mut backend = FakeBackend::repair();
    // 实测 settings.Boot 的首次 GET 已经有模板和写盘指纹，问题顺序不参与判定。
    backend.state.values = json!({"agents": [], "providers": []});
    backend.state.problems.reverse();
    backend.state.setup_mode = true;
    backend.status.setup_mode = true;
    backend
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
    assert_eq!(sets[0].base.as_deref(), Some("fp-1"));
    let doc = &sets[0].document;
    let provider = &doc["providers"][0];
    assert_eq!(provider["protocol"], "openai");
    assert_eq!(provider["base_url"], "https://api.openai.com/v1");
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
            "AskUserQuestion"
        ])
    );
    assert_eq!(doc["yolo"], false);
    assert_eq!(doc["fleet"]["enabled"], false);
    assert!(backend.written_interface().is_empty());
}

#[tokio::test]
async fn existing_config_and_broken_documents_open_repair_instead() {
    for values in [
        json!({}),
        json!({"providers": [], "agents": [], "yolo": true}),
        json!({"providers": [{"name": "existing"}], "agents": []}),
    ] {
        let mut backend = fresh();
        backend.state.values = values;
        let (_, terminal) = run(&backend, &mut AppConfig::default(), vec![]).await;
        assert!(screen(&terminal).contains("待修复"));
        assert!(backend.sets().is_empty());
    }
    let mut state = fresh().state;
    state.setup_mode = false;
    assert!(!wizard::is_initial_template(&state));
    state.setup_mode = true;
    state.secrets.insert(
        "gateway.auth.keys[0]".into(),
        SecretState {
            state: SecretPresence::Set,
            hint: None,
        },
    );
    assert!(!wizard::is_initial_template(&state));
    state.secrets.clear();
    state
        .problems
        .push(problem("", "parse_error", "invalid yaml"));
    assert!(!wizard::is_initial_template(&state));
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
async fn retry_only_adopts_a_fingerprint_after_a_confirmed_write() {
    for (reply, base, message) in [
        (FakeSet::Conflict, "fp-1", "配置已变更"),
        (FakeSet::Failed, "fp-1", "保存失败"),
        (
            FakeSet::Saved(saved_response(true, "fp-2", false, vec![])),
            "fp-2",
            "网关未就绪",
        ),
    ] {
        let mut backend = fresh();
        backend.set = reply;
        let mut events = fill();
        events.push(enter());
        let (outcome, terminal) = run(&backend, &mut AppConfig::default(), events).await;
        assert_eq!(outcome, SetupOutcome::Quit);
        assert!(screen(&terminal).contains(message));
        assert_eq!(backend.sets()[1].base.as_deref(), Some(base));
    }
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
    assert_eq!(provider["api_key"], "sample-key");
    assert_eq!(provider["models"][0]["name"], "my-model");
    let text = screen(&terminal);
    assert!(
        text.contains("check •••") && !text.contains("sample-key"),
        "{text}"
    );
}
