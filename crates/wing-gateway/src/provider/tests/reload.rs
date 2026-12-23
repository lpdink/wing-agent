use std::time::Instant;

use super::*;

#[derive(Debug)]
enum Seen {
    Retry(String, u32, FailureClass),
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
    let receiver = Arc::new(ObservationLog::default());
    let provider = new_with_admin(initial, 1, Some(receiver.clone()));
    let cancel = CancellationToken::new();
    let mut call = observed(&provider, "old-request", cancel.child_token()).await;
    assert!(matches!(
        next_observed(&mut call).await.unwrap().unwrap(),
        ProviderFrame::Model(ModelFrame::AttemptStarted(1))
    ));
    let ProviderFrame::Retry(notice) = next_observed(&mut call).await.unwrap().unwrap() else {
        panic!("retry notice missing")
    };
    let notice_received = Instant::now();
    assert_eq!(
        (
            notice.attempt,
            notice.max_attempts,
            notice.class,
            notice.delay
        ),
        (1, 2, FailureClass::Http429, Duration::from_millis(800))
    );
    assert!(notice.detail.contains("rate limited") && !notice.detail.contains(SECRET));
    let first = old.seen().await;
    assert!(old.seen.try_recv().is_err());
    assert_eq!(provider.inflight()["test-provider"], 1);
    let retired = Arc::downgrade(
        &provider
            .registry
            .lock()
            .unwrap()
            .transport("test-provider")
            .unwrap(),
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
        matches!(&reports[2], Seen::Completed(model, 11, elapsed, Some(through_usage)) if model == "old-request" && elapsed >= through_usage && *through_usage >= Duration::from_millis(700))
    );
    assert_eq!(reports.len(), 3);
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
        Reply::sse([delta(json!({"content":"not final"}))]),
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
async fn prepared_reload_rejects_concurrent_stale_cancelled_and_after_shutdown_tickets() {
    let cfg = config("http://127.0.0.1/v1", Protocol::OpenAi, json!({}));
    let provider = new_with_admin(cfg.clone(), 1, None);
    let stop = CancellationToken::new();
    let child = stop.child_token();
    let ticket = provider
        .prepare_reload(1, 2, cfg.clone(), &child)
        .await
        .unwrap();
    assert_eq!(
        provider
            .prepare_reload(1, 3, cfg.clone(), &stop)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Overloaded
    );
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
    let ticket = provider
        .prepare_reload(1, 3, cfg.clone(), &stop)
        .await
        .unwrap();
    assert_eq!(ticket.commit().unwrap(), 1);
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
async fn out_of_range_anthropic_wire_number_keeps_pairing_in_stream_and_sync() {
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
        assert!(matches!(blocks.as_slice(), [ContentBlock::ToolUse(call)] if
            call.id == "wide" && call.name == "ReadFile" && call.arguments.is_empty() &&
            call.arguments_error.as_ref().unwrap().contains("64-bit")));
    }
}
