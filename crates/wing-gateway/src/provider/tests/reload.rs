use std::time::Instant;

use super::*;

#[derive(Debug)]
enum Seen {
    Retry(String, u32, FailureClass),
    Usage(String, u64),
    Completed(String, u64, Duration, Option<Duration>),
    Failed(String, FailureClass),
    Cancelled(String),
    Incomplete(String),
}

#[derive(Default)]
struct ObservationLog(Mutex<Vec<Seen>>);

impl ProviderObserver for ObservationLog {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>) {
        assert_eq!(call.provider, "test-provider");
        assert_eq!(call.session_id.as_deref(), Some("affinity-sid"));
        assert_eq!(call.request_id.as_deref(), Some(call.model.as_str()));
        let model = call.model.clone();
        let entry = match observation {
            CallObservation::Retry(notice) => Seen::Retry(model, notice.attempt, notice.class),
            CallObservation::Usage { usage, .. } => Seen::Usage(model, usage.prompt_tokens),
            CallObservation::Completed {
                usage,
                elapsed,
                usage_elapsed,
            } => Seen::Completed(model, usage.prompt_tokens, elapsed, usage_elapsed),
            CallObservation::Failed { class, .. } => Seen::Failed(model, class),
            CallObservation::Cancelled { .. } => Seen::Cancelled(model),
            CallObservation::Incomplete { .. } => Seen::Incomplete(model),
        };
        self.0.lock().unwrap().push(entry);
    }
}

async fn next_observed(call: &mut ProviderCall) -> Option<Result<ProviderFrame>> {
    timeout(WAIT, call.frames.next()).await.unwrap()
}

async fn observed(provider: &Provider, model: &str, stop: CancellationToken) -> ProviderCall {
    provider
        .generate_observed(request(model, vec![]), Some(model.into()), stop)
        .await
        .unwrap()
}

async fn text_result(call: &mut ProviderCall, expected: &str) {
    while let Some(frame) = next_observed(call).await {
        if let ProviderFrame::Model(ModelFrame::Completed { blocks, .. }) = frame.unwrap() {
            assert!(matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == expected));
            assert!(next_observed(call).await.is_none());
            return;
        }
    }
    panic!("no completed frame");
}

#[tokio::test]
async fn retry_is_offered_before_backoff_and_retired_pool_keeps_the_same_call() {
    let mut old = Server::start([
        Reply::json(
            json!({"error":{"message":format!("rate limit {SECRET}")}}),
            429,
        ),
        Reply::sse([
            delta(json!({"content":"old"})),
            stop("stop"),
            event(json!({"usage":{"prompt_tokens":11,"completion_tokens":3}})),
            "data: [DONE]\n\n".into(),
        ]),
    ])
    .await;
    let mut fresh = Server::start([final_text("fresh")]).await;
    let initial = config(
        &old.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":2,"max_retry_delay":0.8,"max_connections":1}),
    );
    let configured = initial.config.clone();
    let receiver = Arc::new(ObservationLog::default());
    let provider = new_with_admin(initial, 1, Some(receiver.clone()));
    let cancel = CancellationToken::new();
    let managed = provider.managed();
    assert_eq!(
        managed
            .port
            .generation_retry_policy(&configured, &cancel)
            .await
            .unwrap()
            .max_retries
            .as_u64()
            .unwrap(),
        2
    );
    let mut call = observed(&provider, "old-request", cancel.child_token()).await;
    assert!(matches!(
        next_observed(&mut call).await.unwrap().unwrap(),
        ProviderFrame::Model(ModelFrame::AttemptStarted(1))
    ));
    let ProviderFrame::Retry(delivery) = next_observed(&mut call).await.unwrap().unwrap() else {
        panic!("retry notice missing")
    };
    let notice = &delivery.notice;
    assert_eq!(
        (
            notice.attempt,
            notice.max_attempts.as_u64().unwrap(),
            notice.class,
            notice.delay
        ),
        (1, 2, FailureClass::Http429, 0.8)
    );
    assert!(notice.detail.contains("rate limited") && !notice.detail.contains(SECRET));
    let first = old.seen().await;
    assert!(old.seen.try_recv().is_err());
    assert!(
        timeout(Duration::from_millis(850), old.seen.recv())
            .await
            .is_err()
    );
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    let notice_received = Instant::now();
    delivery.acknowledge();
    assert_eq!(provider.inflight()["test-provider"], 1);
    let retired = Arc::downgrade(
        &provider
            .registry
            .lock()
            .unwrap()
            .transport("test-provider")
            .unwrap()
            .transport,
    );
    let candidate = config(
        &fresh.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    );
    let ticket = provider
        .prepare_reload(1, 2, candidate, &cancel)
        .await
        .unwrap();
    assert_eq!(ticket.commit().unwrap(), 1);
    assert_eq!(
        managed
            .port
            .generation_retry_policy(&configured, &cancel)
            .await
            .unwrap()
            .max_retries
            .as_u64()
            .unwrap(),
        0
    );

    assert_eq!(provider.inflight()["test-provider"], 1);
    assert!(retired.upgrade().is_some());
    let mut next = observed(&provider, "fresh-request", cancel).await;
    text_result(&mut next, "fresh").await;
    assert_eq!(fresh.seen().await.body["model"], "fresh-request");
    assert!(notice_received.elapsed() < Duration::from_millis(800));
    assert_eq!(provider.inflight()["test-provider"], 1);
    assert!(matches!(
        next_observed(&mut call).await.unwrap().unwrap(),
        ProviderFrame::Model(ModelFrame::AttemptStarted(2))
    ));
    assert!(notice_received.elapsed() >= Duration::from_millis(700));
    let second = old.seen().await;
    assert_eq!(first.body, second.body);
    text_result(&mut call, "old").await;
    assert_eq!(provider.inflight()["test-provider"], 0);
    provider.shutdown().await.unwrap();
    assert!(retired.upgrade().is_none());
    let reports = receiver.0.lock().unwrap();
    assert!(
        matches!(&reports[0], Seen::Retry(model, 1, FailureClass::Http429) if model == "old-request")
    );
    assert!(matches!(&reports[1], Seen::Completed(model, 0, _, None) if model == "fresh-request"));
    assert!(
        matches!(&reports[3], Seen::Completed(model, 11, elapsed, Some(through_usage)) if model == "old-request" && elapsed >= through_usage && *through_usage >= Duration::from_millis(700))
    );
    assert!(matches!(&reports[2], Seen::Usage(model, 11) if model == "old-request"));
    assert_eq!(reports.len(), 4);
}

#[tokio::test]
async fn terminal_cancellation_failure_and_unfinished_generation_report_once() {
    let stalled = Reply {
        before_headers: Some(Arc::new(Notify::new())),
        ..final_text("stalled")
    };
    let mut server = Server::start([
        stalled,
        Reply::json(json!({"error":{"message":"model not found"}}), 400),
        Reply::sse([event(json!({"type":"content_block_start", "content_block":{"type":"text","text":"not final"}}))]),
    ])
    .await;
    let log = Arc::new(ObservationLog::default());
    let provider = new_with_admin(
        config(
            &server.url("/v1"),
            Protocol::OpenAi,
            json!({"max_retries":4}),
        ),
        7,
        Some(log.clone()),
    );
    let cancel = CancellationToken::new();
    let mut call = observed(&provider, "cancel", cancel.clone()).await;
    server.seen().await;
    cancel.cancel();
    for (model, expected) in [
        ("cancel", ErrorKind::Cancelled),
        ("bad", ErrorKind::Unavailable),
        ("unfinished", ErrorKind::Unavailable),
    ] {
        if model == "unfinished" {
            let replacement = config(
                &server.url(""),
                Protocol::Anthropic,
                json!({"max_retries":4}),
            );
            provider
                .prepare_reload(7, 8, replacement, &CancellationToken::new())
                .await
                .unwrap()
                .commit()
                .unwrap();
        }
        if model != "cancel" {
            call = observed(&provider, model, CancellationToken::new()).await;
        }
        while let Some(frame) = next_observed(&mut call).await {
            if let Err(error) = frame {
                assert_eq!(error.kind, expected);
                assert_eq!(is_incomplete_generation(&error), model == "unfinished");
                assert!(next_observed(&mut call).await.is_none());
                break;
            }
        }
    }
    assert_eq!(provider.inflight()["test-provider"], 0);
    provider.shutdown().await.unwrap();
    let error = provider
        .generate_observed(
            request("closed", vec![]),
            Some("closed".into()),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(transport::failure_class(&error), FailureClass::Closed);
    let report = log.0.lock().unwrap();
    assert_eq!(report.len(), 4);
    assert!(matches!(&report[0], Seen::Cancelled(model) if model == "cancel"));
    assert!(matches!(&report[1], Seen::Failed(model, FailureClass::Http4xx) if model == "bad"));
    assert!(matches!(&report[2], Seen::Incomplete(model) if model == "unfinished"));
    assert!(matches!(&report[3], Seen::Failed(model, FailureClass::Closed) if model == "closed"));
}

#[tokio::test]
async fn prepared_reload_competes_at_publication_and_checks_cancellation_and_shutdown() {
    let cfg = config("http://127.0.0.1/v1", Protocol::OpenAi, json!({}));
    let provider = new_with_admin(cfg.clone(), 1, None);
    let stop = CancellationToken::new();
    let child = stop.child_token();
    let ticket = provider
        .prepare_reload(1, 2, cfg.clone(), &child)
        .await
        .unwrap();
    let superseded = provider
        .prepare_reload(1, 4, cfg.clone(), &stop)
        .await
        .unwrap();
    let replacement = provider
        .prepare_reload(1, 3, cfg.clone(), &stop)
        .await
        .unwrap();
    child.cancel();
    assert_eq!(ticket.commit().unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        provider
            .prepare_reload(1, 1, cfg.clone(), &stop)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    assert_eq!(replacement.commit().unwrap(), 1);
    assert_eq!(superseded.commit().unwrap_err().kind, ErrorKind::Conflict);
    assert_eq!(
        provider
            .prepare_reload(1, 4, cfg.clone(), &stop)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    let ticket = provider.prepare_reload(3, 4, cfg, &stop).await.unwrap();
    provider.shutdown().await.unwrap();
    let later = config("http://127.0.0.1/v1", Protocol::OpenAi, json!({}));
    assert_eq!(
        provider
            .prepare_reload(3, 5, later, &stop)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
    assert_eq!(ticket.commit().unwrap_err().kind, ErrorKind::Unavailable);
    assert!(provider.inflight().is_empty());
}

#[tokio::test]
async fn automatic_reload_rejects_entire_bad_catalog_and_recovers_on_next_valid_snapshot() {
    let mut old = Server::start([
        final_text("old"),
        final_text("kept"),
        final_text("still kept"),
    ])
    .await;
    let mut fresh = Server::start([final_text("new")]).await;
    let initial = config(&old.url("/v1"), Protocol::OpenAi, json!({}));
    let source = Arc::new(Source(Mutex::new(initial)));
    let provider = Arc::new(Provider::make(
        Some(source.clone()),
        Registry::default(),
        None,
    ));
    let port = provider.managed();
    let cancel = CancellationToken::new();
    let mut call = start(&port, request("original", vec![]), cancel.clone()).await;
    assert!(matches!(&completed(&mut call).await.0[0], ContentBlock::Text(text) if text == "old"));
    old.seen().await;
    let mut rejected = config(&fresh.url("/v1"), Protocol::OpenAi, json!({}));
    Arc::get_mut(&mut rejected).unwrap().effective["providers"] =
        json!([{"name":"test-provider"},{"name":"unresolvable"}]);
    *source.0.lock().unwrap() = rejected;
    for expected in ["kept", "still kept"] {
        let mut call = start(&port, request("after-disk-publish", vec![]), cancel.clone()).await;
        assert!(
            matches!(&completed(&mut call).await.0[0], ContentBlock::Text(text) if text == expected)
        );
        old.seen().await;
    }
    assert!(fresh.seen.try_recv().is_err());
    *source.0.lock().unwrap() = config(&fresh.url("/v1"), Protocol::OpenAi, json!({}));
    let mut call = start(&port, request("good-reload", vec![]), cancel).await;
    assert!(matches!(&completed(&mut call).await.0[0], ContentBlock::Text(text) if text == "new"));
    fresh.seen().await;
}

#[tokio::test]
async fn anthropic_initial_input_is_ignored_and_sync_preserves_wide_numbers() {
    let huge = "9".repeat(400);
    let block =
        format!(r#"{{"type":"tool_use","id":"wide","name":"ReadFile","input":{{"size":{huge}}}}}"#);
    let stream = Reply::sse([
        format!(
            "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{block}}}\n\n"
        ),
        event(json!({"type":"content_block_stop","index":0})),
        event(json!({"type":"message_stop"})),
    ]);
    let sync = Reply {
        chunks: vec![Bytes::from(format!(r#"{{"content":[{block}]}}"#))],
        ..Reply::json(Value::Null, 200)
    };
    let server = Server::start([stream, sync]).await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_retries":0}),
    ));
    for stream in [true, false] {
        let mut request = request("wide", vec![]);
        request.stream = stream;
        let mut call = start(&provider, request, CancellationToken::new()).await;
        let (blocks, _, attempted, _) = completed(&mut call).await;
        assert!(attempted);
        let [ContentBlock::ToolUse(tool)] = blocks.as_slice() else {
            panic!("{blocks:?}")
        };
        assert_eq!((tool.id.as_str(), tool.name.as_str()), ("wide", "ReadFile"));
        assert!(tool.arguments_error.is_none());
        if stream {
            assert!(tool.arguments.is_empty());
        } else {
            assert_eq!(
                crate::boundary::json::history_literal(&tool.arguments["size"]),
                Some(huge.as_str())
            );
        }
    }
}

#[tokio::test]
async fn anthropic_tool_raw_selection_is_safe_for_duplicate_keys_and_unrelated_fields() {
    let duplicate = r#"{"type":"tool_use","id":"t1","name":"ReadFile","input":{},"input":{"n":18446744073709551617}}"#;
    let wide =
        r#"{"type":"tool_use","id":"t1","name":"ReadFile","input":{"n":18446744073709551617}}"#;
    let gigantic = "9".repeat(400);
    let huge = wide.replace("18446744073709551617", &gigantic);
    let stream = |block: &str| {
        Reply::sse([
            format!(
                r#"data: {{"type":"content_block_start","content":"annotation","content_block":{block}}}"#
            ) + "\n\n",
            event(json!({"type":"content_block_stop"})),
            event(json!({"type":"message_stop"})),
        ])
    };
    let sync = |block: &str| Reply {
        chunks: vec![Bytes::from(format!(r#"{{"content":[{block}]}}"#))],
        ..Reply::json(Value::Null, 200)
    };
    let server = Server::start([
        stream(duplicate),
        stream(wide),
        stream(&huge),
        sync(duplicate),
        sync(&huge),
    ])
    .await;
    let provider = managed(config(
        &server.url(""),
        Protocol::Anthropic,
        json!({"max_retries":0}),
    ));
    for (stream, literal) in [
        (true, None),
        (true, None),
        (true, None),
        (false, Some("18446744073709551617")),
        (false, Some(gigantic.as_str())),
    ] {
        let mut req = request("tool", vec![]);
        req.stream = stream;
        let (blocks, _, attempted, _) =
            completed(&mut start(&provider, req, CancellationToken::new()).await).await;
        assert!(attempted);
        let [ContentBlock::ToolUse(tool)] = blocks.as_slice() else {
            panic!("{blocks:?}")
        };
        assert_eq!(tool.id, "t1");
        assert!(tool.arguments_error.is_none());
        if let Some(literal) = literal {
            assert_eq!(
                crate::boundary::json::history_literal(&tool.arguments["n"]),
                Some(literal)
            );
        } else {
            assert!(tool.arguments.is_empty());
        }
    }
}

#[test]
fn abandoned_reload_future_cancels_catalog_build_before_next_provider() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(check_abandoned_reload());
}

async fn check_abandoned_reload() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    struct BlockingSnapshot {
        inner: Arc<Snap>,
        catalog: Document,
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        looked_up: AtomicUsize,
    }
    impl ConfigSnapshot for BlockingSnapshot {
        fn provider(&self, name: &str) -> Result<Arc<crate::boundary::config::ProviderConfig>> {
            self.looked_up.fetch_add(1, Ordering::SeqCst);
            if let Some(entered) = self.entered.lock().unwrap().take() {
                entered.send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            self.inner.provider(name)
        }
        fn effective(&self) -> &Document {
            &self.catalog
        }
        fn model(&self, id: &str) -> Result<ModelBinding> {
            self.inner.model(id)
        }
        fn template(&self, name: Option<&str>) -> Result<AgentTemplate> {
            self.inner.template(name)
        }
        fn expand_prompt(&self, name: &str, arguments: &str) -> Option<String> {
            self.inner.expand_prompt(name, arguments)
        }
    }
    let initial = config("http://127.0.0.1/v1", Protocol::OpenAi, json!({}));
    let provider = new_with_admin(initial.clone(), 1, None);
    let (blocking_started, saturated) = oneshot::channel();
    let (free_default_pool, gate) = std::sync::mpsc::channel::<()>();
    let blocker = tokio::task::spawn_blocking(move || {
        blocking_started.send(()).unwrap();
        gate.recv_timeout(WAIT).unwrap();
    });
    timeout(WAIT, saturated).await.unwrap().unwrap();
    let mut waiting = tokio::task::spawn_blocking(|| ());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    let (enter, entered) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let candidate = Arc::new(BlockingSnapshot {
        inner: initial.clone(),
        catalog: document(json!({"providers":[{"name":"test-provider"},{"name":"second"}]})),
        entered: Mutex::new(Some(enter)),
        release: Mutex::new(wait),
        looked_up: AtomicUsize::new(0),
    });
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (provider, candidate, cancel) = (provider.clone(), candidate.clone(), cancel.clone());
        async move { provider.prepare_reload(1, 2, candidate, &cancel).await }
    });
    timeout(WAIT, entered).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    assert!(!cancel.is_cancelled());
    assert_eq!(
        provider
            .prepare_reload(1, 3, initial, &cancel)
            .await
            .unwrap()
            .commit()
            .unwrap(),
        1
    );
    assert!(futures_util::poll!(&mut waiting).is_pending());
    let mut shutdown = std::pin::pin!(provider.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    assert!(futures_util::poll!(&mut waiting).is_pending());
    free_default_pool.send(()).unwrap();
    blocker.await.unwrap();
    waiting.await.unwrap();
    assert_eq!(candidate.looked_up.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn anthropic_usage_through_message_stop_and_session_only_logs_are_authoritative() {
    const CHILD: &str = "S5_PROVIDER_LOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .current_dir(dir.path())
            .env(CHILD, "1")
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let output = command.args(["--exact", "provider::tests::reload::anthropic_usage_through_message_stop_and_session_only_logs_are_authoritative", "--nocapture"]).output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use crate::services::ops::{CorrelationFormat, CorrelationLayer};
    use std::io::Write;
    use tracing::Instrument;
    use tracing_subscriber::layer::SubscriberExt;
    #[derive(Clone)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let output = Log(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::registry().with(CorrelationLayer).with(
        tracing_subscriber::fmt::layer()
            .event_format(CorrelationFormat)
            .with_ansi(false)
            .with_writer({
                let output = output.clone();
                move || output.clone()
            }),
    );
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let gate = Arc::new(Notify::new());
    let mut reply = Reply::sse([
        [
            event(json!({"type":"message_start","message":{"usage":{"input_tokens":19}}})),
            event(
                json!({"type":"content_block_start","content_block":{"type":"text","text":"body"}}),
            ),
            event(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}})),
        ]
        .concat(),
        event(json!({"type":"message_stop"})),
    ]);
    reply.after_first = Some(gate.clone());
    let mut server = Server::start([
        reply,
        Reply::json(json!({"error":{"message":"model not found"}}), 400),
        Reply::json(
            json!({
                "error":{"type":"overloaded_error","message":SECRET},
                "content":[{"type":"text","text":"sync body"}], "usage":{"input_tokens":19},
            }),
            200,
        ),
    ])
    .await;
    struct Sample(Mutex<Option<(Duration, Duration)>>);
    impl ProviderObserver for Sample {
        fn observe(&self, _: &CallIdentity, sample: CallObservation<'_>) {
            if let CallObservation::Completed {
                usage,
                elapsed,
                usage_elapsed,
            } = sample
            {
                assert_eq!(usage.prompt_tokens, 19);
                *self.0.lock().unwrap() = Some((elapsed, usage_elapsed.unwrap()));
            }
        }
    }
    let sample = Arc::new(Sample(Mutex::new(None)));
    let provider = new_with_admin(
        config(
            &server.url(""),
            Protocol::Anthropic,
            json!({"max_retries":0}),
        ),
        1,
        Some(sample.clone()),
    );
    let begun = Instant::now();
    async {
        let mut initial_request = request("one\ntwo", vec![]);
        initial_request.session_id = Some("inner-only".into());
        let mut call = provider
            .generate_observed(initial_request, None, CancellationToken::new())
            .instrument(crate::services::ops::session_span(
                "outer-session",
                Some("outer-request"),
            ))
            .await
            .unwrap();
        server.seen().await;
        while !matches!(
            next_observed(&mut call).await.unwrap().unwrap(),
            ProviderFrame::Model(ModelFrame::Text(_))
        ) {}
        assert!(
            timeout(Duration::from_millis(50), call.frames.next())
                .await
                .is_err()
        );
        let before_release = begun.elapsed();
        gate.notify_one();
        text_result(&mut call, "body").await;
        let (elapsed, usage_elapsed) = sample.0.lock().unwrap().unwrap();
        assert!(elapsed >= usage_elapsed);
        assert!(usage_elapsed + Duration::from_millis(10) >= before_release);
        let mut rejected = request("line\nbreak", vec![]);
        rejected.session_id = Some("second-session".into());
        let mut call = provider
            .generate_observed(
                rejected,
                Some("inner-request".into()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        while let Some(frame) = next_observed(&mut call).await {
            if let Err(error) = frame {
                assert!(error.detail.contains("line\\nbreak") && !error.detail.contains('\n'));
            }
        }
        let mut plain = request("without request", vec![]);
        plain.session_id = Some("plain-only".into());
        plain.stream = false;
        let mut call = provider
            .generate_observed(plain, None, CancellationToken::new())
            .instrument(tracing::info_span!("ordinary_parent"))
            .await
            .unwrap();
        text_result(&mut call, "sync body").await;
    }
    .await;
    let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    let begin: Vec<_> = text
        .lines()
        .filter(|line| line.contains("[BEGIN]"))
        .collect();
    assert_eq!(begin.len(), 3, "{text}");
    assert!(
        begin[0].contains("[inner-only]")
            && begin[0].contains("one\\ntwo")
            && !begin[0].contains("outer-request"),
        "{text}"
    );
    assert!(
        begin[1].contains("[second-session inner-request]") && begin[1].contains("line\\nbreak"),
        "{text}"
    );
    assert!(begin[2].contains("[plain-only]"), "{text}");
    let warnings: Vec<_> = text
        .lines()
        .filter(|line| line.contains("error in a successful model response"))
        .collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(
        warnings[0].contains("[plain-only]") && warnings[0].contains("overloaded"),
        "{text}"
    );
    assert!(!text.contains(SECRET));
}

#[tokio::test]
async fn large_progress_and_tool_counts_complete_and_match_the_snapshot() {
    let pair = delta(json!({"content":"x","reasoning_content":"y"}));
    let stream = Reply::sse([pair.repeat(131_073), "data: [DONE]\n\n".into()]);
    let start_tools: Vec<_> = (0..4097)
        .map(|index| json!({"index":index,"id":format!("tool-{index}"),"function":{"name":"Demo"}}))
        .collect();
    let blocks = Reply::sse([
        delta(json!({"tool_calls":start_tools})),
        delta(json!({"content":"after tools"})),
        "data: [DONE]\n\n".into(),
    ]);
    let sync_large = Reply::json(
        json!({"choices":[{"message":{"content":"z".repeat((16 << 20) + 1)}}]}),
        200,
    );
    let sync_blocks = Reply::json(
        json!({"choices":[{"message":{"content":"final", "reasoning_content":"reason", "tool_calls":start_tools}}]}),
        200,
    );
    let mut server = Server::start([stream, blocks, sync_large, sync_blocks]).await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":0}),
    ));
    let mut call = start(
        &provider,
        request("frame-bound", vec![]),
        CancellationToken::new(),
    )
    .await;
    let mut count = 0;
    let mut terminal = false;
    while let Some(frame) = next(&mut call).await {
        match frame.unwrap() {
            ModelFrame::Reasoning(text) => {
                assert_eq!(text, "y");
                count += 1;
            }
            ModelFrame::Text(text) => {
                assert_eq!(text, "x");
                count += 1;
            }
            ModelFrame::Completed { blocks, .. } => {
                assert!(
                    matches!(&blocks[1], ContentBlock::Text(text) if text == &"x".repeat(131_073))
                );
                terminal = true;
            }
            _ => (),
        }
    }
    assert!(terminal);
    assert_eq!(count, 2 * 131_073);
    assert!(
        matches!(&call.progress.snapshot().blocks[1], ContentBlock::Text(text) if text.len() == 131_073)
    );
    server.seen().await;
    let mut call = start(
        &provider,
        request("block-count", vec![]),
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(completed(&mut call).await.0.as_slice(), [ContentBlock::Text(text)] if text == "after tools")
    );
    assert_eq!(call.progress.snapshot().unfinished_tool_calls, 4097);
    server.seen().await;
    for (model, block_count) in [("sync-large", 1), ("sync-blocks", 4099)] {
        let mut req = request(model, vec![]);
        req.stream = false;
        let mut call = start(&provider, req, CancellationToken::new()).await;
        let blocks = completed(&mut call).await.0;
        assert_eq!(blocks.len(), block_count);
        if model == "sync-large" {
            assert!(matches!(&blocks[0], ContentBlock::Text(text) if text.len() == (16 << 20) + 1));
        } else {
            assert!(matches!(&blocks[4098], ContentBlock::ToolUse(tool) if tool.id == "tool-4096"));
        }
        server.seen().await;
    }
}

#[tokio::test]
async fn openai_clean_eof_keeps_authoritative_text_and_unfinished_tool_count() {
    let pending = delta(
        json!({"content":"prefix", "tool_calls":[{"id":"pending","function":{"name":"Demo","arguments":"{"}}]}),
    );
    let mut server = Server::start([
        Reply::sse([delta(json!({"content":"no marker"}))]),
        Reply::sse([pending]),
    ])
    .await;
    let provider = managed(config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":2,"max_retry_delay":0}),
    ));
    for (index, expected) in ["no marker", "prefix"].into_iter().enumerate() {
        let mut call = start(
            &provider,
            request("clean-eof", vec![]),
            CancellationToken::new(),
        )
        .await;
        let (blocks, usage, attempted, _) = completed(&mut call).await;
        assert!(matches!(blocks.as_slice(), [ContentBlock::Text(text)] if text == expected));
        assert_eq!(usage.stop_reason, None);
        assert_eq!(call.progress.snapshot().unfinished_tool_calls, index);
        assert_eq!(call.progress.snapshot().attempt, Some(1));
        assert_eq!(attempted, index > 0);
        server.seen().await;
    }
}

#[tokio::test]
async fn truncated_http_body_is_a_transport_retry_and_unacknowledged_notice_can_cancel() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut part = [0u8; 4096];
            let size = socket.read(&mut part).await.unwrap();
            assert!(size > 0);
            request.extend_from_slice(&part[..size]);
            let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..end]);
            let content = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if request.len() >= end + 4 + content {
                break;
            }
        }
        let frame = delta(json!({"content":"network partial"}));
        let header = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
            frame.len() + 200
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        socket.write_all(frame.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    let provider = new_with_admin(
        config(
            &format!("http://{addr}/v1"),
            Protocol::OpenAi,
            json!({"max_retries":1,"max_retry_delay":0.01}),
        ),
        1,
        None,
    );
    let cancel = CancellationToken::new();
    let mut call = observed(&provider, "truncated-connection", cancel.clone()).await;
    let retry = loop {
        if let ProviderFrame::Retry(retry) = next_observed(&mut call).await.unwrap().unwrap() {
            break retry;
        }
    };
    assert_eq!(retry.notice.class, FailureClass::Connect);
    assert_eq!(call.progress.snapshot().attempt, Some(1));
    cancel.cancel();
    assert!(
        matches!(next_observed(&mut call).await, Some(Err(error)) if error.kind == ErrorKind::Cancelled)
    );
    retry.acknowledge();
    assert!(next_observed(&mut call).await.is_none());
    assert_eq!(provider.inflight()["test-provider"], 0);
    upstream.await.unwrap();
}

#[tokio::test]
async fn dropping_unpolled_call_releases_connection_and_inflight() {
    let mut waiting = final_text("unconsumed");
    waiting.before_headers = Some(Arc::new(Notify::new()));
    let mut server = Server::start([waiting, final_text("next")]).await;
    let provider = new_with_admin(
        config(
            &server.url("/v1"),
            Protocol::OpenAi,
            json!({"max_connections":1}),
        ),
        1,
        None,
    );
    let first = observed(&provider, "unpolled", CancellationToken::new()).await;
    server.seen().await;
    let mut second = observed(&provider, "next", CancellationToken::new()).await;
    assert_eq!(provider.inflight()["test-provider"], 2);
    drop(first);
    text_result(&mut second, "next").await;
    assert_eq!(provider.inflight()["test-provider"], 0);
}

#[tokio::test]
async fn observed_header_and_http_failures_preserve_retry_budget_and_terminal_detail() {
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        for (status, class, detail, retries) in [
            (
                None,
                FailureClass::HeaderTimeout,
                "response header timeout",
                2,
            ),
            (Some(500), FailureClass::Http5xx, "LLM API error 500", 2),
            (Some(400), FailureClass::Http4xx, "model not found", 0),
        ] {
            let replies = (0..=retries).map(|_| match status {
                Some(status) => Reply::json(
                    json!({"error":{"message":format!("model not found {SECRET}")}}),
                    status,
                ),
                None => Reply {
                    before_headers: Some(Arc::new(Notify::new())),
                    ..Reply::sse([])
                },
            });
            let mut server = Server::start(replies).await;
            let log = Arc::new(ObservationLog::default());
            let provider = new_with_admin(
                config(
                    &server.url(""),
                    protocol,
                    json!({
                        "max_retries":2,"max_retry_delay":0.001,"timeout_first_chunk":0.15,
                    }),
                ),
                1,
                Some(log.clone()),
            );
            let mut call = observed(&provider, "failure-model", CancellationToken::new()).await;
            let mut first = None;
            for attempt in 1..=retries + 1 {
                assert!(matches!(next_observed(&mut call).await.unwrap().unwrap(),
                    ProviderFrame::Model(ModelFrame::AttemptStarted(n)) if n == attempt));
                let request = server.seen().await;
                if let Some(expected) = &first {
                    assert_eq!(expected, &request.body);
                } else {
                    first = Some(request.body);
                }
                if attempt <= retries {
                    let ProviderFrame::Retry(delivery) =
                        next_observed(&mut call).await.unwrap().unwrap()
                    else {
                        panic!("missing retry notice for {class:?}");
                    };
                    assert_eq!(
                        (
                            delivery.notice.attempt,
                            delivery.notice.max_attempts.as_u64().unwrap(),
                            delivery.notice.class
                        ),
                        (attempt, 2, class)
                    );
                    assert!(
                        delivery.notice.detail.contains(detail)
                            && !delivery.notice.detail.contains(SECRET)
                    );
                    assert!(server.seen.try_recv().is_err());
                    delivery.acknowledge();
                }
            }
            let error = next_observed(&mut call)
                .await
                .unwrap()
                .err()
                .expect("terminal provider error");
            assert!(error.detail.contains(detail) && !error.detail.contains(SECRET));
            assert_eq!(
                error.kind,
                if status.is_some() {
                    ErrorKind::Unavailable
                } else {
                    ErrorKind::TimedOut
                }
            );
            assert!(next_observed(&mut call).await.is_none());
            assert!(server.seen.try_recv().is_err());
            assert_eq!(provider.inflight()["test-provider"], 0);
            let entries = log.0.lock().unwrap();
            assert_eq!(entries.len(), retries as usize + 1);
            assert!(
                matches!(&entries[retries as usize], Seen::Failed(model, observed)
                if model == "failure-model" && *observed == class)
            );
        }
    }
}

#[tokio::test]
async fn public_call_paths_preserve_sid_rid_and_settle_once() {
    #[derive(Default)]
    struct CompletedIdentities(Mutex<Vec<(String, Option<String>)>>);

    impl ProviderObserver for CompletedIdentities {
        fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>) {
            assert_eq!(call.session_id.as_deref(), Some("affinity-sid"));
            assert!(matches!(observation, CallObservation::Completed { .. }));
            self.0
                .lock()
                .unwrap()
                .push((call.model.clone(), call.request_id.clone()));
        }
    }

    let mut server = Server::start([
        final_text("ordinary"),
        final_text("correlated"),
        final_text("observed"),
        final_text("leased"),
    ])
    .await;
    let identities = Arc::new(CompletedIdentities::default());
    let provider = new_with_admin(
        config(&server.url("/v1"), Protocol::OpenAi, json!({})),
        1,
        Some(identities.clone()),
    );
    let port = provider.managed().port;
    let cancel = CancellationToken::new();
    let mut ordinary = port
        .generate(request("ordinary", vec![]), cancel.clone())
        .await
        .unwrap();
    assert!(
        matches!(&completed(&mut ordinary).await.0[0], ContentBlock::Text(text) if text == "ordinary")
    );
    assert!(
        timeout(WAIT, ordinary.frames.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(server.seen().await.body["model"], "ordinary");

    let mut correlated = port
        .generate_for_request(
            request("correlated", vec![]),
            Some("request-rid"),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(
        matches!(&completed(&mut correlated).await.0[0], ContentBlock::Text(text) if text == "correlated")
    );
    assert!(
        timeout(WAIT, correlated.frames.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(server.seen().await.body["model"], "correlated");

    let mut observed = port
        .generate_observed(
            request("observed", vec![]),
            Some("observed-rid".into()),
            cancel.clone(),
        )
        .await
        .unwrap();
    text_result(&mut observed, "observed").await;
    assert_eq!(server.seen().await.body["model"], "observed");

    let mut leased_request = request("leased", vec![]);
    leased_request.model.model_id = None;
    let lease = provider
        .lease_model(&leased_request.model, &cancel)
        .await
        .unwrap();
    let mut leased = lease
        .generate_observed(leased_request, Some("lease-rid".into()), cancel)
        .await
        .unwrap();
    text_result(&mut leased, "leased").await;
    assert_eq!(server.seen().await.body["model"], "leased");
    assert_eq!(
        *identities.0.lock().unwrap(),
        [
            ("ordinary".into(), None),
            ("correlated".into(), Some("request-rid".into())),
            ("observed".into(), Some("observed-rid".into())),
            ("leased".into(), Some("lease-rid".into())),
        ]
    );
    provider.shutdown().await.unwrap();
}

#[tokio::test]
async fn ordered_retry_waits_for_ack_and_cancellation_settles_without_retrying() {
    let packets = (0..24).map(|index| delta(json!({"content":index.to_string()})));
    let mut server = Server::start([Reply::interrupted(packets), final_text("independent")]).await;
    let observations = Arc::new(ObservationLog::default());
    let cfg = config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_connections":1,"max_retries":1,"max_retry_delay":0}),
    );
    let provider = Arc::new(Provider::make(
        None,
        Registry::new(cfg, 1),
        Some(observations.clone()),
    ));
    let cancel = CancellationToken::new();
    let mut call = observed(&provider, "stalled-retry", cancel.clone()).await;
    server.seen().await;
    assert!(matches!(
        next_observed(&mut call).await.unwrap().unwrap(),
        ProviderFrame::Model(ModelFrame::AttemptStarted(1))
    ));
    for index in 0..24 {
        assert!(
            matches!(next_observed(&mut call).await.unwrap().unwrap(), ProviderFrame::Model(ModelFrame::Text(text)) if text == index.to_string())
        );
        if index == 0 {
            assert_eq!(call.progress.discarded_attempt(), None);
            let snapshot = call.progress.snapshot();
            assert!(
                matches!(snapshot.blocks.as_slice(), [ContentBlock::Text(text)] if text == "0")
            );
        }
    }
    let ProviderFrame::Retry(delivery) = next_observed(&mut call).await.unwrap().unwrap() else {
        panic!("missing retry delivery");
    };
    assert_eq!(call.progress.discarded_attempt(), Some(1));
    assert_eq!(delivery.notice.attempt, 1);
    assert_eq!(provider.inflight()["test-provider"], 1);
    let mut independent = observed(&provider, "independent", CancellationToken::new()).await;
    assert_eq!(server.seen().await.body["model"], "independent");
    text_result(&mut independent, "independent").await;
    assert_eq!(provider.inflight()["test-provider"], 1);
    cancel.cancel();
    assert_eq!(
        next_observed(&mut call).await.unwrap().err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert!(next_observed(&mut call).await.is_none());
    assert!(server.seen.try_recv().is_err());
    assert_eq!(provider.inflight()["test-provider"], 0);
    assert!(
        observations
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|seen| matches!(seen, Seen::Cancelled(model) if model == "stalled-retry"))
    );
    drop(delivery);
    provider.shutdown().await.unwrap();
}

#[test]
fn retry_policy_uses_python_defaults_and_binary64_backoff() {
    let policy = |options| {
        let config = config("http://127.0.0.1:1", Protocol::OpenAi, options);
        RetryPolicy::from_config(&config.config)
    };
    let default = policy(json!({})).unwrap();
    assert_eq!(default.max_retries.as_u64().unwrap(), 10);
    assert_eq!(default.delay_after(1).unwrap(), 3.0);
    assert_eq!(default.delay_after(10).unwrap(), 180.0);
    assert!(policy(json!({"max_retries":null})).is_err());
    assert!(policy(json!({"max_retry_delay":null})).is_err());
    assert!(
        policy(json!({"max_retries":-1}))
            .unwrap()
            .check_initial()
            .is_err()
    );
    let zero = policy(json!({"max_retries":0,"max_retry_delay":0})).unwrap();
    assert!(zero.check_initial().is_ok());
    assert_eq!(zero.max_retries.as_u64().unwrap(), 0);
    assert_eq!(zero.delay_after(1).unwrap(), 0.0);
    let policy = policy(json!({"max_retries":u64::MAX,"max_retry_delay":1e100})).unwrap();
    assert_eq!(policy.max_retries.as_u64().unwrap(), u64::MAX);
    assert_eq!(policy.delay_after(42).unwrap(), 6_597_069_766_656.0);
    assert_eq!(policy.delay_after(1024).unwrap(), 1e100);
    assert!(policy.delay_after(1025).is_err());
}

#[tokio::test]
async fn wide_retry_notice_remains_exact_and_cancel_stops_the_actual_backoff() {
    let mut server = Server::start([Reply::json(json!({"error":"slow down"}), 429)]).await;
    let observations = Arc::new(ObservationLog::default());
    let cfg = config(
        &server.url("/v1"),
        Protocol::OpenAi,
        json!({"max_retries":4_294_967_295_u64,"max_retry_delay":2_147_483_648.0}),
    );
    let provider = Provider::make(None, Registry::new(cfg, 1), Some(observations.clone()));
    let cancel = CancellationToken::new();
    let mut call = observed(&provider, "wide-delay", cancel.clone()).await;
    assert_eq!(server.seen().await.body["model"], "wide-delay");
    assert!(matches!(
        next_observed(&mut call).await.unwrap().unwrap(),
        ProviderFrame::Model(ModelFrame::AttemptStarted(1))
    ));
    let ProviderFrame::Retry(delivery) = next_observed(&mut call).await.unwrap().unwrap() else {
        panic!("missing retry delivery");
    };
    assert_eq!(delivery.notice.attempt, 1);
    assert_eq!(
        delivery.notice.max_attempts.as_u64().unwrap(),
        4_294_967_295
    );
    assert_eq!(delivery.notice.class, FailureClass::Http429);
    assert_eq!(delivery.notice.delay, 3.0);
    assert!(observations.0.lock().unwrap().is_empty());
    delivery.acknowledge();
    assert!(
        timeout(Duration::from_millis(75), call.frames.next())
            .await
            .is_err()
    );
    assert!(
        matches!(observations.0.lock().unwrap().as_slice(), [Seen::Retry(model, 1, FailureClass::Http429)] if model == "wide-delay")
    );
    cancel.cancel();
    assert_eq!(
        next_observed(&mut call).await.unwrap().err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert!(next_observed(&mut call).await.is_none());
    assert!(server.seen.try_recv().is_err());
    provider.shutdown().await.unwrap();
}
