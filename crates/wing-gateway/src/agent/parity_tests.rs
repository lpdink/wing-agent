use super::*;

#[tokio::test]
async fn all_tools_enter_before_the_first_result_and_commit_in_call_order() {
    check_tool_fan_out(17).await;
}

#[tokio::test]
async fn more_than_sixty_four_tools_preserve_all_call_ids() {
    check_tool_fan_out(65).await;
}

async fn check_tool_fan_out(count: usize) {
    let ids: Vec<_> = (0..count).map(|index| format!("call-{index}")).collect();
    let calls = ids.iter().map(|id| tool(id, "batch_gate")).collect();
    let fixture = Fixture::new(vec![call_script(calls), text("all completed")]);
    let mut agent = fixture.open(settings()).await;
    let input = fixture.input("tool-fan-out");
    let task = tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while fixture.tools.invocations.load(Ordering::SeqCst) < ids.len() {
            fixture.tools.entered.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "entered {} of {} tools before release",
            fixture.tools.invocations.load(Ordering::SeqCst),
            ids.len()
        )
    });
    assert!(
        !fixture
            .bus
            .kinds()
            .iter()
            .any(|kind| kind == "tool_call_result")
    );
    fixture.tools.batch_gate.cancel();
    assert_eq!(settled(task.await.unwrap())["result"], "all completed");
    let rows = fixture.log.all().await;
    let tools: Vec<_> = rows.iter().filter(|row| row["role"] == "tool").collect();
    assert_eq!(tools.len(), ids.len());
    for (row, id) in tools.into_iter().zip(ids) {
        assert_eq!(row["tool_call_id"], id);
        assert_eq!(row["content"], id);
    }
    assert_chain(&rows);
}

#[tokio::test]
async fn oversized_input_and_completion_are_confirmed_without_truncation() {
    let body = format!("{}last character λ", "x".repeat(16 * 1024 * 1024));
    let fixture = Fixture::new(vec![vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        completed(vec![ContentBlock::Text(body.clone())], "stop", false),
    ]]);
    let mut policy = settings();
    policy.model.context_window_tokens = 0;
    let mut agent = fixture.open(policy.clone()).await;
    let mut input = fixture.input("large-messages");
    input.messages[0].content.clone_from(&body);
    let result = settled(agent.run_turn(input, CancellationToken::new()).await);
    assert!(
        result.get("result").and_then(Value::as_str) == Some(body.as_str()),
        "subtype {} and errors {:?}",
        result["subtype"],
        result.get("errors")
    );
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert!(
        rows.iter()
            .any(|row| row["role"] == "user" && row["content"].as_str() == Some(&body))
    );
    assert!(rows.iter().any(|row| row["role"] == "assistant"
        && row["content_blocks"][0]["text"].as_str() == Some(&body)));
    fixture.owner_done(&result).await;
    let cold = fixture.open(policy).await;
    assert!(
        cold.control()
            .request_snapshot()
            .unwrap()
            .prefix
            .messages
            .iter()
            .any(
                |message| matches!(&message.content, ModelContent::User {text, ..} if text == &body)
            )
    );
}

#[tokio::test]
async fn prompt_projects_more_than_256_resources_and_four_mib() {
    let fixture = Fixture::new(vec![]);
    let mut policy = settings();
    let directory = fixture.temp.path().to_owned();
    policy.rule_patterns = vec!["*.md".into(); 257];
    policy.rule_patterns[0] = "big.rule".into();
    let body = format!("{}last rule λ", "s".repeat(4 * 1024 * 1024));
    let expected = body.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::write(directory.join("big.rule"), body).unwrap();
        for index in 0..257 {
            std::fs::write(
                directory.join(format!("{index:03}.md")),
                format!("rule {index}"),
            )
            .unwrap();
        }
    })
    .await
    .unwrap();
    policy.rule_patterns[1] = "*.md".into();
    for (i, pattern) in policy.rule_patterns[2..].iter_mut().enumerate() {
        *pattern = format!("missing-{i}");
    }
    let agent = fixture.open(policy).await;
    let snapshot = agent.control().request_snapshot().unwrap();
    let ModelContent::System(system) = &snapshot.prefix.messages[0].content else {
        panic!("expected system prompt")
    };
    assert!(system.contains(&expected));
    assert!(system.ends_with("rule 256"));
    assert_eq!(snapshot.prefix.cache_parts.len(), 260);
}

#[tokio::test]
async fn hydrations_cross_sixty_four_while_cancelling_one_session() {
    let fixtures: Vec<_> = (0..65).map(|_| Fixture::new(vec![])).collect();
    let mut waiting = Vec::new();
    for (index, fixture) in fixtures.iter().enumerate() {
        let factory = fixture.factory.clone();
        let gate = Arc::new(Notify::new());
        *fixture.log.read_gate.lock().unwrap() = Some(gate.clone());
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let session = AgentSession {
            session_id: index.to_string(),
            history: fixture.log.clone(),
            settings: settings(),
            events: fixture.bus.clone(),
            files: Arc::new(Files(fixture.temp.path().to_owned())),
            memory: None,
        };
        let mut task = tokio::spawn(async move { factory.open(session, &child).await });
        tokio::select! {
            () = gate.notified() => {},
            result = &mut task => {
                for (stop, _) in &waiting {
                    CancellationToken::cancel(stop);
                }
                panic!("hydration {index} exited before reading: {:?}", result.unwrap().err());
            }
        }
        waiting.push((cancel, task));
    }
    for (cancel, _) in &waiting {
        cancel.cancel();
    }
    for (_, task) in waiting {
        assert_eq!(
            task.await.unwrap().err().unwrap().kind,
            ErrorKind::Cancelled
        );
    }
    for fixture in fixtures {
        let agent = fixture.open(settings()).await;
        agent.close().await.unwrap();
    }
}

#[tokio::test]
async fn more_than_256_open_sessions_keep_their_history_and_close_independently() {
    let fixture = Fixture::new(vec![text("still open")]);
    let mut live = Vec::new();
    for _ in 0..256 {
        let distinct = Fixture::new(vec![]);
        live.push(distinct.open(settings()).await);
    }
    let mut last = fixture.open(settings()).await;
    let request = fixture.input("last-open");
    live.pop().unwrap().close().await.unwrap();
    assert_eq!(
        settled(last.run_turn(request, CancellationToken::new()).await)["result"],
        "still open"
    );
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    for agent in live {
        assert!(agent.control().request_snapshot().is_ok());
        agent.close().await.unwrap();
    }
    last.close().await.unwrap();
}

struct AsideProvider {
    entered: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
}

#[async_trait]
impl ModelProvider for AsideProvider {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let Some(ModelMessage {
            content: ModelContent::User { text, .. },
            ..
        }) = request.tail
        else {
            unreachable!("expected an aside tail")
        };
        let (release, gate) = tokio::sync::oneshot::channel();
        self.entered.send(release).unwrap();
        let frames = async_stream::stream! {
            tokio::select! {
                () = cancel.cancelled() => yield Err(cancelled()),
                result = gate => {
                    result.unwrap();
                    yield completed(vec![ContentBlock::Text(text)], "stop", false).frame;
                }
            }
        };
        Ok(ModelCall {
            frames: Box::pin(frames),
            progress: Arc::new(Progress::default()),
        })
    }
}

#[tokio::test]
async fn sixty_five_asides_enter_and_cancel_by_session_with_unique_request_ids() {
    let fixture = Fixture::new(vec![]);
    let (entered, mut gates) = tokio::sync::mpsc::unbounded_channel();
    let ports = Arc::new(OptionalPorts {
        path: fixture.temp.path().join("spill"),
        fail_spill: false,
    });
    let factory = new(AgentDependencies {
        config: Arc::new(Config(Document::new())),
        tools: fixture.tools.clone(),
        provider: Arc::new(AsideProvider { entered }),
        cache: ports.clone(),
        spills: ports,
    })
    .unwrap();
    let agent = fixture.open(settings()).await;
    let control = agent.control();
    let make = |index: usize| AsideRequest {
        context: RequestContext {
            session_id: format!("aside-{index}"),
            ..context("same-request")
        },
        question: format!("question {index}"),
        purpose: Some("parity".into()),
        snapshot: control.request_snapshot().unwrap(),
        files: Arc::new(Files(fixture.temp.path().to_owned())),
        events: fixture.bus.clone(),
    };
    let mut running = Vec::new();
    for index in 0..65 {
        let factory = factory.clone();
        let request = make(index);
        let stop = CancellationToken::new();
        let child = stop.clone();
        let mut task = tokio::spawn(async move { factory.aside(request, child).await });
        let gate = tokio::select! {
            gate = gates.recv() => gate.unwrap(),
            result = &mut task => panic!("aside {index} exited before provider admission: {:?}", result.unwrap().err()),
        };
        running.push((stop, task, gate));
    }
    let duplicate = factory
        .aside(make(0), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(duplicate.kind, ErrorKind::InvalidInput);
    let (first, task, _gate) = running.remove(0);
    first.cancel();
    assert_eq!(task.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    for (index, (_, task, gate)) in running.into_iter().enumerate() {
        gate.send(()).unwrap();
        let response = task.await.unwrap().unwrap();
        assert!(
            response["content"]
                .as_str()
                .unwrap()
                .ends_with(&format!("question {}", index + 1))
        );
    }
    let events = fixture.bus.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "aside_started")
            .count(),
        65
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "aside_done")
            .count(),
        64
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "aside_failed"
                && event.session_id.as_deref() == Some("aside-0"))
            .count(),
        1
    );
}

#[tokio::test]
async fn user_batch_larger_than_1024_preserves_every_confirmed_input() {
    let fixture = Fixture::new(vec![text("all inputs accepted")]);
    let mut agent = fixture.open(settings()).await;
    let mut input = fixture.input("large-batch");
    input.messages = (0..1025)
        .map(|index| message(&format!("batch-{index}")))
        .collect();
    let result = settled(agent.run_turn(input, CancellationToken::new()).await);
    assert_eq!(result["result"], "all inputs accepted");
    fixture.owner_done(&result).await;
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    let accepted: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.get("type")
                .is_some_and(|kind| kind == "user_message_accepted")
        })
        .collect();
    assert_eq!(accepted.len(), 1025);
    for (index, row) in accepted.into_iter().enumerate() {
        assert_eq!(row["origin_request_id"], format!("batch-{index}"));
    }
    assert_eq!(rows.last().unwrap()["type"], "done");
}

#[tokio::test]
async fn fallback_tail_beyond_the_old_row_and_byte_limits_is_confirmed() {
    let fixture = Fixture::new(vec![]);
    let log = &fixture.log;
    let cancel = CancellationToken::new();
    let journal = Journal::new(log.clone(), fixture.bus.clone(), &Hydrated::default());
    let beginning = message_record("user", object(json!({"content":"before external events"})));
    journal
        .append(vec![beginning.clone()], Append::Regular, &cancel)
        .await
        .unwrap();
    let mut tip = beginning["uuid"].clone();
    let mut batch = Vec::new();
    for index in 0..17 {
        let mut record = event_record(&identified(event(
            &context(&format!("ext-{index}")),
            "error",
            object(json!({"status_code": 500, "message": "E".repeat(16 * 1024)})),
        )));
        record.insert("parent_uuid".into(), tip);
        record.insert("ts".into(), json!(history::now()));
        tip = record["uuid"].clone();
        batch.push(record);
    }
    log.append(batch, &cancel).await.unwrap();
    assert_eq!(
        journal
            .sync_tail(SID, None, &cancel)
            .await
            .unwrap()
            .as_deref(),
        tip.as_str()
    );
    let after = message_record("user", object(json!({"content":"after external events"})));
    journal
        .append(vec![after], Append::Regular, &cancel)
        .await
        .unwrap();
    let rows = log.all().await;
    assert_chain(&rows);
    assert_eq!(rows.last().unwrap()["parent_uuid"], tip);
}

#[path = "parity_bounds.rs"]
mod bounds;
