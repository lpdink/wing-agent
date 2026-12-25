use super::*;

fn next_record(role: &str, content: String, parent: Option<&str>) -> Document {
    let mut record = message_record(role, object(json!({"content": content})));
    if let Some(parent) = parent {
        record.insert("parent_uuid".into(), json!(parent));
    }
    record
}

fn terminal(parent: &str, index: usize) -> Document {
    let mut row = event_record(&identified(event(
        &context(&format!("owner-{index}")),
        "done",
        Document::new(),
    )));
    row.insert("parent_uuid".into(), json!(parent));
    row.insert("ts".into(), json!(history::now()));
    row
}

#[tokio::test]
async fn fallback_syncs_a_terminal_after_large_physical_prefixes_and_checks_cancel() {
    for (count, bytes) in [(8193, 1), (1, 16 * 1024 * 1024 + 1)] {
        let fixture = Fixture::new(vec![]);
        let log = &fixture.log;
        let journal = Journal::new(log.clone(), fixture.bus.clone(), &Hydrated::default());
        let stop = CancellationToken::new();
        let mut rows = Vec::new();
        for _ in 0..count {
            rows.push(next_record("user", "u".repeat(bytes), None));
        }
        let previous = rows.last().unwrap()["uuid"].as_str().unwrap().to_owned();
        journal.append(rows, Append::Regular, &stop).await.unwrap();
        let end = terminal(&previous, 0);
        let expected = end["uuid"].as_str().unwrap().to_owned();
        log.append(vec![end], &stop).await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            journal
                .sync_tail(SID, None, &cancel)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
        assert_eq!(
            journal.confirmed_tip().await.as_deref(),
            Some(previous.as_str())
        );
        assert_eq!(
            journal
                .sync_tail(SID, None, &stop)
                .await
                .unwrap()
                .as_deref(),
            Some(expected.as_str())
        );
        journal
            .append(
                vec![next_record("user", "after".into(), None)],
                Append::Regular,
                &stop,
            )
            .await
            .unwrap();
        let rows = log.all().await;
        assert_chain(&rows);
        assert_eq!(rows.last().unwrap()["parent_uuid"], expected);
    }
}

struct ConfirmedOwner(Mutex<Option<compact::TailUpdate>>);

#[async_trait]
impl compact::HistoryOwner for ConfirmedOwner {
    async fn confirmed_tail(
        &self,
        sid: &str,
        _: usize,
        _: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<compact::TailUpdate> {
        assert_eq!(sid, SID);
        check_cancel(cancel)?;
        Ok(self.0.lock().unwrap().take().unwrap())
    }
    async fn recovered_compaction(&self, _: &str, _: Option<&str>, _: &[String]) -> Result<()> {
        Ok(())
    }
    async fn refresh(&self, _: compact::RefreshCut) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn owner_port_confirms_a_long_suffix_and_fences_on_authoritative_reopen() {
    let fixture = Fixture::new(vec![]);
    let journal = Journal::new(
        fixture.log.clone(),
        fixture.bus.clone(),
        &Hydrated::default(),
    );
    let stop = CancellationToken::new();
    let start = next_record("user", "root".into(), None);
    let mut tip = start["uuid"].as_str().unwrap().to_owned();
    journal
        .append(vec![start], Append::Regular, &stop)
        .await
        .unwrap();
    let mut tail = Vec::new();
    for index in 0..17 {
        let row = terminal(&tip, index);
        tip = row["uuid"].as_str().unwrap().to_owned();
        tail.push(row);
    }
    fixture.log.append(tail.clone(), &stop).await.unwrap();
    let owner = ConfirmedOwner(Mutex::new(Some(compact::TailUpdate::Events(
        tail.into_iter().map(Into::into).collect(),
    ))));
    assert_eq!(
        journal
            .sync_tail(SID, Some(&owner), &stop)
            .await
            .unwrap()
            .as_deref(),
        Some(tip.as_str())
    );
    *owner.0.lock().unwrap() = Some(compact::TailUpdate::Reopen);
    assert_eq!(
        journal
            .sync_tail(SID, Some(&owner), &stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::HistoryChanged
    );
    assert_eq!(journal.confirmed_tip().await.as_deref(), Some(tip.as_str()));
    let hydrated = journal.reload(&stop).await.unwrap();
    journal.install_recovered(&hydrated).await;
    journal
        .append(
            vec![next_record("user", "after reopen".into(), None)],
            Append::Regular,
            &stop,
        )
        .await
        .unwrap();
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(rows.last().unwrap()["parent_uuid"], tip);
}

#[tokio::test]
async fn more_than_131072_active_rows_are_confirmed_and_reopen() {
    let fixture = Fixture::new(vec![]);
    let journal = Journal::new(
        fixture.log.clone(),
        fixture.bus.clone(),
        &Hydrated::default(),
    );
    let stop = CancellationToken::new();
    let mut rows = (0..131_073_u32)
        .map(|i| next_record("user", i.to_string(), None))
        .collect::<Vec<_>>();
    let last = rows.last().unwrap()["uuid"].clone();
    journal
        .append(std::mem::take(&mut rows), Append::Regular, &stop)
        .await
        .unwrap();
    let reopened = journal.reload(&stop).await.unwrap();
    assert_eq!(reopened.messages.len(), 131_073);
    assert_eq!(reopened.messages[131_072]["content"], "131072");
    assert_eq!(reopened.tip.as_deref(), last.as_str());
    journal.install_recovered(&reopened).await;
    journal
        .append(
            vec![next_record("user", "after reopen".into(), None)],
            Append::Regular,
            &stop,
        )
        .await
        .unwrap();
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(rows.last().unwrap()["parent_uuid"], last);
}

#[tokio::test]
#[ignore = "allocates a real history larger than 256 MiB; run with --ignored"]
async fn active_replay_over_256_mib_preserves_first_and_last_messages() {
    let fixture = Fixture::new(vec![]);
    let stop = CancellationToken::new();
    let mut parent = None;
    for index in 0..17 {
        let row = next_record(
            "user",
            format!("{}:{index}", "m".repeat(16 * 1024 * 1024)),
            parent.as_deref(),
        );
        parent = Some(row["uuid"].as_str().unwrap().to_owned());
        fixture.log.append(vec![row], &stop).await.unwrap();
    }
    let hydrated = hydrate(fixture.log.as_ref(), &stop).await.unwrap();
    assert_eq!(hydrated.tip.as_deref(), parent.as_deref());
    assert_eq!(hydrated.messages.len(), 17);
    for (index, row) in hydrated.messages.iter().enumerate() {
        let value = row["content"].as_str().unwrap();
        assert!(value.ends_with(&format!(":{index}")));
        assert!(value.len() > 16 * 1024 * 1024);
    }
    let journal = Journal::new(fixture.log.clone(), fixture.bus.clone(), &hydrated);
    drop(hydrated);
    journal
        .append(
            vec![next_record("user", "after replay".into(), None)],
            Append::Regular,
            &stop,
        )
        .await
        .unwrap();
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(
        rows.last().unwrap()["parent_uuid"].as_str(),
        parent.as_deref()
    );
}

#[tokio::test]
async fn more_than_262144_frames_are_consumed() {
    let mut frames = vec![Step::frame(ModelFrame::AttemptStarted(1))];
    frames.extend((0..262_145).map(|_| Step::frame(ModelFrame::Text(String::new()))));
    frames.push(completed(
        vec![ContentBlock::Text("all frames consumed".into())],
        "stop",
        false,
    ));
    confirmed_stream(frames, "all frames consumed").await;
}

#[tokio::test]
async fn more_than_4096_content_blocks_are_confirmed() {
    let blocks = (0..4097)
        .map(|_| ContentBlock::Text("x".into()))
        .collect::<Vec<_>>();
    let frames = vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        completed(blocks, "stop", false),
    ];
    confirmed_stream(frames, &"x".repeat(4097)).await;
}

#[tokio::test]
async fn streamed_delta_bytes_exceed_sixteen_mib() {
    let body = "d".repeat(16 * 1024 * 1024 + 1);
    let mut frames = vec![Step::frame(ModelFrame::AttemptStarted(1))];
    frames.extend(
        body.as_bytes()
            .chunks(1024 * 1024)
            .map(|chunk| Step::frame(ModelFrame::Text(std::str::from_utf8(chunk).unwrap().into()))),
    );
    frames.push(completed(
        vec![ContentBlock::Text(body.clone())],
        "stop",
        false,
    ));
    confirmed_stream(frames, &body).await;
}

async fn confirmed_stream(frames: Vec<Step>, expected: &str) {
    let fixture = Fixture::new(vec![frames]);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("shape"), CancellationToken::new())
            .await,
    );
    assert!(
        result.get("result").and_then(Value::as_str) == Some(expected),
        "{:?}",
        result.get("errors")
    );
    fixture.owner_done(&result).await;
    assert_chain(&fixture.log.all().await);
}

#[tokio::test]
async fn provider_failure_detail_is_complete_in_the_owner_receipt() {
    let description = format!("{}provider tail λ", "E".repeat(5000));
    let error = Step {
        frame: Err(GatewayError::new(ErrorKind::Internal, &description)),
        ..Step::frame(ModelFrame::AttemptStarted(1))
    };
    let fixture = Fixture::new(vec![vec![error]]);
    let mut agent = fixture.open(settings()).await;
    let failure = settled(
        agent
            .run_turn(fixture.input("provider-failure"), CancellationToken::new())
            .await,
    );
    assert_eq!(failure["errors"][0], description);
    assert_eq!(failure["error_event"]["message"], description);
    let rows = fixture.log.all().await;
    assert_eq!(rows.last().unwrap()["errors"][0], description);
}

#[tokio::test]
async fn large_tool_catalog_and_long_model_tool_ids_are_preserved() {
    let id = "i".repeat(4097);
    let name = "n".repeat(4097);
    let mut unknown = tool("unknown", "failed");
    if let ContentBlock::ToolUse(ref mut call) = unknown {
        call.name.clone_from(&name);
    }
    let fixture = Fixture::new(vec![
        call_script(vec![tool(&id, "failed"), unknown]),
        text("handled"),
    ]);
    let mut policy = settings();
    policy
        .tool_refs
        .extend((0..512).map(|i| format!("Custom{i}")));
    let mut agent = fixture.open(policy).await;
    assert_eq!(
        agent
            .control()
            .request_snapshot()
            .unwrap()
            .prefix
            .tools
            .len(),
        513
    );
    let result = settled(
        agent
            .run_turn(fixture.input("large-identifiers"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "handled");
    let rows = fixture.log.all().await;
    let tools: Vec<_> = rows.iter().filter(|row| row["role"] == "tool").collect();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["tool_call_id"], id);
    assert!(tools[1]["content"].as_str().unwrap().contains(&name));
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn one_invocation_admits_and_confirms_seventeen_callbacks() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("all-facts", "callback_fanout")]),
        text("confirmed"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("callback-fanout"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "confirmed");
    let rows = fixture.log.all().await;
    let facts: HashSet<_> = rows
        .iter()
        .filter(|row| row.get("type").is_some_and(|kind| kind == "diff_content"))
        .map(|row| {
            assert_eq!(row["tool_call_id"], "all-facts");
            row["path"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        facts,
        (0..17).map(|index| format!("file-{index}")).collect()
    );
    assert_chain(&rows);
}

#[tokio::test]
async fn ask_beyond_one_day_enters_and_accepts_a_delivered_answer() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("long-ask", "ask_long")]),
        text("answered"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let input = fixture.input("long-ask");
    let task = tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
    fixture.bus.wait_for("ask").await;
    control
        .answer(
            FeedbackAnswer {
                context: context("answer"),
                tool_call_id: "long-ask".into(),
                content: "answer delivered".into(),
                origin_session_id: None,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(settled(task.await.unwrap())["result"], "answered");
    let rows = fixture.log.all().await;
    let settlements: Vec<_> = rows
        .iter()
        .filter(|row| row.get("type").is_some_and(|kind| kind == "ask_settled"))
        .collect();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0]["state"], "answered");
    assert!(
        rows.iter()
            .any(|row| row["role"] == "tool" && row["content"] == "answer delivered")
    );
    assert_chain(&rows);
}

#[tokio::test]
async fn media_reference_count_and_metadata_reach_wire_and_history() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("refs", "large_media")]),
        text("accepted refs"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("media-refs"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "accepted refs");
    let rows = fixture.log.all().await;
    let media = rows.iter().find(|row| row["role"] == "tool").unwrap()["media"]
        .as_array()
        .unwrap();
    assert_eq!(media.len(), 17);
    for (index, reference) in media.iter().enumerate() {
        assert_eq!(reference["id"], format!("{index}-{}", "i".repeat(256)));
        assert_eq!(reference["mime"].as_str().unwrap().len(), 257);
        assert_eq!(reference["name"].as_str().unwrap().len(), 1025);
    }
    let events = fixture.bus.events.lock().unwrap();
    let result_event = events
        .iter()
        .find(|event| event.kind == "tool_call_result")
        .unwrap();
    assert_eq!(result_event.fields["tool_media"].as_array().unwrap(), media);
}

#[test]
fn reminder_preserves_a_tool_schema_larger_than_sixteen_mib() {
    let tool = TestTools::default().resolve("Write").unwrap();
    let mut larger = tool.clone();
    larger.name = "Expanded".into();
    larger.description = format!("{}tool documentation tail λ", "d".repeat(16 * 1024 * 1024));
    let actual = tool_schema::reminder(&[tool], std::slice::from_ref(&larger))
        .unwrap()
        .unwrap();
    assert!(actual.contains(&larger.description));
    assert!(actual.contains("</tools>"));
}

#[tokio::test]
async fn aside_question_larger_than_sixteen_mib_reaches_provider_and_settles() {
    let fixture = Fixture::new(vec![]);
    let agent = fixture.open(settings()).await;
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
    let question = format!("{}question tail λ", "Q".repeat(16 * 1024 * 1024));
    let input = AsideRequest {
        context: context("long-aside"),
        question: question.clone(),
        purpose: Some("parity".into()),
        snapshot: agent.control().request_snapshot().unwrap(),
        files: Arc::new(Files(fixture.temp.path().to_owned())),
        events: fixture.bus.clone(),
    };
    let mut run = tokio::spawn(async move { factory.aside(input, CancellationToken::new()).await });
    tokio::select! {
        gate = gates.recv() => gate.unwrap().send(()).unwrap(),
        result = &mut run => panic!("aside exited before reaching provider: {:?}", result.unwrap().err()),
    }
    let result = run.await.unwrap().unwrap();
    assert!(result["content"].as_str() == Some(question.as_str()));
    let events = fixture.bus.events.lock().unwrap();
    let terminal = events
        .iter()
        .find(|event| event.kind == "aside_done")
        .unwrap();
    assert!(terminal.fields["content"].as_str() == Some(question.as_str()));
}

struct GeneratedHistory {
    rows: usize,
    bytes: usize,
    long_ids: bool,
}

#[async_trait]
impl HistoryLog for GeneratedHistory {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        let rows = self.rows;
        let bytes = self.bytes;
        let long_ids = self.long_ids;
        Ok(Box::pin(async_stream::try_stream! {
            let mut parent = None;
            for index in 0..rows {
                let (row, id) = compute(&cancel, move || {
                    let id = if long_ids { format!("{}-{index}", "i".repeat(bytes)) } else { format!("row-{index}") };
                    let mut row = if long_ids {
                        event_record(&identified(event(&context("large-index"), "done", Document::new())))
                    } else {
                        next_record("user", format!("{}-{index}", "p".repeat(bytes)), None)
                    };
                    row["uuid"] = json!(id);
                    if let Some(parent) = parent {
                        row.insert("parent_uuid".into(), json!(parent));
                    }
                    Ok((row, id))
                }).await?;
                parent = Some(id);
                yield row.into();
            }
        }))
    }
    async fn append_records(
        &self,
        _: Vec<crate::boundary::storage::HistoryRecord>,
        _: &CancellationToken,
    ) -> Result<()> {
        unreachable!("read-only history")
    }
    async fn read_aux(
        &self,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        Ok(None)
    }
    async fn write_aux_owned(
        &self,
        _: &str,
        _: crate::boundary::json::OwnedDocument,
        _: &CancellationToken,
    ) -> Result<()> {
        unreachable!("read-only history")
    }
    async fn delete_aux(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!("read-only history")
    }
    async fn seal(&self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore = "holds more than 2 GiB across snapshots; run with --ignored"]
async fn nine_active_snapshots_cross_the_old_resident_byte_budget() {
    let log = GeneratedHistory {
        rows: 15,
        bytes: 16 * 1024 * 1024,
        long_ids: false,
    };
    let stop = CancellationToken::new();
    let mut resident = Vec::new();
    for _ in 0..9 {
        resident.push(hydrate(&log, &stop).await.unwrap());
    }
    for snapshot in &resident {
        assert_eq!(snapshot.tip.as_deref(), Some("row-14"));
        assert_eq!(snapshot.messages.len(), 15);
        assert!(
            snapshot.messages[14]["content"]
                .as_str()
                .unwrap()
                .ends_with("-14")
        );
    }
    resident.pop();
    let after_release = hydrate(&log, &stop).await.unwrap();
    assert_eq!(after_release.tip.as_deref(), Some("row-14"));
}

#[tokio::test]
#[ignore = "crosses the old 3 GiB replay charge with large identifiers; run with --ignored"]
async fn replay_no_longer_rejects_a_topology_above_the_global_charge() {
    let log = GeneratedHistory {
        rows: 42,
        bytes: 16 * 1024 * 1024,
        long_ids: true,
    };
    let hydrated = hydrate(&log, &CancellationToken::new()).await.unwrap();
    assert_eq!(hydrated.rows, 42);
    assert!(hydrated.messages.is_empty());
    assert!(hydrated.tip.as_deref().unwrap().ends_with("-41"));
    assert_eq!(hydrated.tip, hydrated.last_row);
}
