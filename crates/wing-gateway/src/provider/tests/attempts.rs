use super::*;

async fn consume(call: &mut ProviderCall) -> Result<Usage> {
    let mut final_usage = None;
    while let Some(frame) = timeout(WAIT, call.frames.next()).await.unwrap() {
        match frame? {
            ProviderFrame::Retry(retry) => retry.acknowledge(),
            ProviderFrame::Model(ModelFrame::Completed { usage, .. }) => final_usage = Some(usage),
            _ => (),
        }
    }
    Ok(final_usage.expect("authoritative completion"))
}

#[derive(Debug, PartialEq, Eq)]
enum Sample {
    Usage(bool, u64, u64, u64),
    Retry(u32),
    Stop(bool, Option<String>),
    Cancelled,
}

#[derive(Default)]
struct Samples(Mutex<Vec<Sample>>);

impl ProviderObserver for Samples {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>) {
        assert_eq!(call.request_id.as_deref(), Some("shared-rid"));
        let sample = match observation {
            CallObservation::Usage { usage, .. } => Sample::Usage(
                call.main,
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens,
            ),
            CallObservation::Retry(retry) => Sample::Retry(retry.attempt),
            CallObservation::Completed { usage, .. } => {
                Sample::Stop(call.main, usage.stop_reason.clone())
            }
            CallObservation::Cancelled { .. } => Sample::Cancelled,
            _ => return,
        };
        self.0.lock().unwrap().push(sample);
    }
}

#[tokio::test]
async fn openai_usage_observes_each_wire_sample_before_retry_or_cancel() {
    let report = |prompt, completion| {
        event(json!({"usage":{"prompt_tokens":prompt,"completion_tokens":completion}}))
    };
    let failure = event(json!({"error":{"type":"overloaded_error"}}));
    let mut server = Server::start([
        Reply::sse([
            stop("length"),
            report(17, 1),
            event(json!({"usage":{"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}})),
            failure.clone(),
        ]),
        Reply::sse([stop("stop"), report(18, 2), "data: [DONE]\n\n".into()]),
        Reply::sse([stop("stop"), report(42, 8), "data: [DONE]\n\n".into()]),
        Reply::sse([report(19, 3), failure]),
    ])
    .await;
    let samples = Arc::new(Samples::default());
    let provider = new_with_admin(
        config(
            &server.url("/v1"),
            Protocol::OpenAi,
            json!({"max_retries":1,"max_retry_delay":0}),
        ),
        1,
        Some(samples.clone()),
    );
    let cancel = CancellationToken::new();
    let mut aux = request("actual", vec![]);
    aux.tail = Some(user("tail", "auxiliary", vec![]));
    for (request, expected) in [(request("actual", vec![]), 18), (aux, 42)] {
        let mut call = provider
            .generate_observed(request, Some("shared-rid".into()), cancel.clone())
            .await
            .unwrap();
        assert_eq!(consume(&mut call).await.unwrap().prompt_tokens, expected);
    }
    let mut call = provider
        .generate_observed(
            request("actual", vec![]),
            Some("shared-rid".into()),
            cancel.clone(),
        )
        .await
        .unwrap();
    while let Some(frame) = timeout(WAIT, call.frames.next()).await.unwrap() {
        match frame {
            Ok(ProviderFrame::Retry(_)) => cancel.cancel(),
            Err(error) => assert_eq!(error.kind, ErrorKind::Cancelled),
            _ => (),
        }
    }
    for _ in 0..4 {
        assert_eq!(server.seen().await.path, "/v1/chat/completions");
    }
    assert_eq!(
        *samples.0.lock().unwrap(),
        [
            Sample::Usage(true, 17, 1, 0),
            Sample::Usage(true, 0, 4, 2),
            Sample::Retry(1),
            Sample::Usage(true, 18, 2, 0),
            Sample::Stop(true, Some("stop".into())),
            Sample::Usage(false, 42, 8, 0),
            Sample::Stop(false, Some("stop".into())),
            Sample::Usage(true, 19, 3, 0),
            Sample::Cancelled,
        ]
    );
}

#[tokio::test]
async fn dream_evidence_distinguishes_clean_failed_prefix_from_opaque_and_malformed_events() {
    for (protocol, opaque) in [
        (
            Protocol::OpenAi,
            delta(json!({"function_call":{"arguments":"{"}})),
        ),
        (
            Protocol::Anthropic,
            event(json!({"type":"content_block_start","index":0,
            "content_block":{"type":"server_tool_use","name":"fixture"}})),
        ),
    ] {
        let (path, clean, finish) = if protocol == Protocol::Anthropic {
            (
                "",
                event(json!({"type":"ping"})),
                vec![
                    event(
                        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
                    ),
                    event(json!({"type":"message_stop"})),
                ],
            )
        } else {
            (
                "/v1",
                delta(json!({"content":"retryable"})),
                vec![stop("stop"), "data: [DONE]\n\n".into()],
            )
        };
        let prefixes = [clean, opaque, "data: {malformed\n\n".into()];
        let replies = prefixes.into_iter().flat_map(|prefix| {
            [
                Reply::sse([
                    prefix,
                    event(json!({"type":"error","error":{"type":"overloaded_error"}})),
                ]),
                Reply::sse(finish.clone()),
            ]
        });
        let server = Server::start(replies).await;
        let provider = new_with_admin(
            config(
                &server.url(path),
                protocol,
                json!({"max_retries":1,"max_retry_delay":0}),
            ),
            1,
            None,
        );
        for expected in [(true, false), (true, true), (false, false)] {
            let (call, evidence) = observe_generation(provider.generate_observed(
                request("dream", vec![]),
                None,
                CancellationToken::new(),
            ))
            .await;
            assert!(evidence.get().is_none());
            let mut call = call.unwrap();
            assert!(consume(&mut call).await.unwrap().stop_reason.is_some());
            let facts = evidence.get().unwrap();
            assert_eq!((facts.verified, facts.tool_attempted), expected);
        }
    }
}
