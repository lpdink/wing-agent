use super::*;

const ORIGINAL: &str = "test-session";
const TARGET: &str = "target";
const COMPACT_PATH: &str = "/api/session/compact";
const REFUSAL: &str = r#"{"error":"conflict","detail":"fixture refusal"}"#;

async fn gateway() -> FakeGateway {
    FakeGateway::start_with_session_handler(|path, body| match path {
        COMPACT_PATH => match body["instruction"].as_str() {
            Some("old-success") => Some((
                200,
                json!({"ok":true,"original_tokens":101,"compressed_tokens":11}).to_string(),
            )),
            Some("current-success") => Some((
                200,
                json!({"ok":true,"original_tokens":102,"compressed_tokens":12}).to_string(),
            )),
            Some("refused") => Some((409, REFUSAL.into())),
            Some("drop-response") => None,
            _ => panic!("unexpected compaction: {body}"),
        },
        "/api/session/resume" if body["session_id"] == "unavailable" => Some((409, REFUSAL.into())),
        path if path.starts_with("/api/session/info?") => Some((
            200,
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../wing-api-client/tests/fixtures/session_info_wire.json"
            ))
            .parse::<Value>()
            .unwrap()["info_response"]
                .as_str()
                .unwrap()
                .to_owned(),
        )),
        _ => successful_draft_reply(path, body),
    })
    .await
}

async fn resume(runner: &mut Runner, session_id: &str) {
    runner
        .execute(AppIntent::ResumeSession {
            session_id: session_id.into(),
        })
        .await;
}

async fn sync(runner: &mut Runner, session_id: &str) {
    runner.app.handle_event(switch_snapshot(session_id));
    runner.flush().await;
    runner.receive().await; // FetchInfo from adopting the target identity.
    assert_eq!(runner.app.session_id(), Some(session_id));
}

fn apply(runner: &mut Runner, receipt: FetchResult) {
    apply_fetch_result(
        &mut runner.app,
        &mut runner.transport,
        &mut runner.sends,
        &runner.tx,
        receipt,
    );
}

fn toast(runner: &Runner) -> &str {
    &runner.app.toast.as_ref().expect("visible toast").message
}

fn compact_requests(gateway: &FakeGateway) -> Vec<Value> {
    gateway
        .session_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == COMPACT_PATH)
        .map(|(_, body)| body.clone())
        .collect()
}

fn assert_no_send(runner: &Runner, gateway: &FakeGateway) {
    assert!(runner.sends.is_none(), "no send task was started");
    assert_eq!(runner.app.chat.pending_len(), 0);
    assert!(gateway.uploads().is_empty());
    assert!(gateway.frames().is_empty());
}

async fn assert_no_fetch(runner: &mut Runner, intent: AppIntent) {
    let (tx, mut rx) = mpsc::channel(1);
    execute_intent(
        &mut runner.app,
        &mut runner.transport,
        &mut runner.endpoint,
        &mut runner.writer,
        intent,
        &tx,
        &mut runner.sends,
    )
    .await;
    drop(tx);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the intent must not leave a background fetch running")
            .is_none(),
        "the intent must not produce a fetch receipt"
    );
}

#[tokio::test]
async fn stale_compaction_receipts_keep_the_current_image_draft_local() {
    for target in [TARGET, ORIGINAL] {
        for old in ["old-success", "refused"] {
            let gateway = gateway().await;
            let mut runner = Runner::connect(&gateway, test_app()).await;
            runner.enter(&format!("/compact {old}")).await;
            let old_receipt = wait_for_receipt(&mut runner.rx).await;

            resume(&mut runner, TARGET).await;
            assert!(runner.app.compaction.is_none());
            assert!(runner.app.toast.is_none());
            runner.enter("/compact before-snapshot").await;
            assert_eq!(toast(&runner), "Waiting for session sync");
            assert!(runner.app.compaction.is_none());
            sync(&mut runner, TARGET).await;
            if target == ORIGINAL {
                resume(&mut runner, ORIGINAL).await;
                sync(&mut runner, ORIGINAL).await;
            }

            runner.enter("/compact current-success").await;
            let current = wait_for_receipt(&mut runner.rx).await;
            assert_eq!(toast(&runner), "Compacting context…");
            runner.app.input.set_text("draft77");
            let picture = image(0x77, 12);
            runner.app.input.insert_image(picture.clone());
            apply(&mut runner, old_receipt);
            assert_eq!(toast(&runner), "Compacting context…");
            assert_eq!(runner.app.input.text(), "draft77[Image #1 8×8 12B]");

            runner.app.handle_key(key(KeyCode::Enter));
            assert!(runner.app.drain_intents().is_empty());
            assert_no_send(&runner, &gateway);
            assert_eq!(runner.app.input.text(), "draft77[Image #1 8×8 12B]");
            assert!(runner.redraw().await.contains("message kept in the draft"));

            let FetchPayload::CompactDone { request_id, .. } = &current.payload else {
                panic!("current compaction did not return success");
            };
            let duplicate = |session: &str| FetchResult {
                session_id: session.into(),
                payload: FetchPayload::CompactDone {
                    request_id: request_id.clone(),
                    original: 102,
                    compressed: 12,
                },
            };
            let wrong_session = duplicate("other-session");
            let duplicate = duplicate(target);
            apply(&mut runner, wrong_session);
            assert!(toast(&runner).contains("message kept in the draft"));
            assert_eq!(runner.app.input.text(), "draft77[Image #1 8×8 12B]");
            assert_no_send(&runner, &gateway);
            assert!(runner.app.try_frontend_command("/compact third"));
            assert!(runner.app.drain_intents().is_empty());
            assert!(
                runner
                    .redraw()
                    .await
                    .contains("Compaction already in progress")
            );
            assert_eq!(
                compact_requests(&gateway),
                [
                    json!({"session_id":ORIGINAL,"instruction":old}),
                    json!({"session_id":target,"instruction":"current-success"}),
                ]
            );

            apply(&mut runner, current);
            assert!(runner.app.compaction.is_none());
            assert!(
                runner
                    .redraw()
                    .await
                    .contains("Compact done: 102 → 12 tokens")
            );
            assert_no_send(&runner, &gateway);
            runner.app.show_toast(crate::ui::toast::Toast::persistent(
                "later notification",
                ToastKind::Info,
            ));
            apply(&mut runner, duplicate);
            assert_eq!(toast(&runner), "later notification");

            runner.app.handle_key(key(KeyCode::Enter));
            runner.flush().await;
            let send = runner
                .sends
                .take()
                .expect("manual submission started one send");
            tokio::time::timeout(Duration::from_secs(2), send)
                .await
                .expect("send completed")
                .unwrap();
            runner.receive().await;
            let frames = wait_for_frames(&gateway, 1).await;
            let frame: Value = serde_json::from_str(&frames[0]).unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frame["session_id"], target);
            assert_eq!(frame["content"], "draft77");
            assert_eq!(frame["media"].as_array().unwrap().len(), 1);
            let uploads = gateway.uploads();
            assert_eq!(uploads.len(), 1);
            assert_eq!(uploads[0].body, picture.bytes);
        }
    }
}

#[tokio::test]
async fn current_compaction_failures_release_the_guard_and_are_visible() {
    for (instruction, expected) in [
        ("refused", "Compact refused: fixture refusal"),
        ("drop-response", "Compact failed:"),
        ("no-connection", "Compact failed: not connected"),
    ] {
        let gateway = gateway().await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        if instruction == "no-connection" {
            runner.transport = None;
        }
        runner.command(&format!("/compact {instruction}")).await;
        assert!(runner.app.compaction.is_some());
        runner.app.input.set_text("draft77");
        runner.app.input.insert_image(image(0x77, 12));
        runner.app.handle_key(key(KeyCode::Enter));
        assert!(runner.app.drain_intents().is_empty());
        runner.receive().await;
        assert!(runner.app.compaction.is_none());
        assert_eq!(runner.app.input.text(), "draft77[Image #1 8×8 12B]");
        assert_eq!(runner.app.toast.as_ref().unwrap().kind, ToastKind::Error);
        assert!(runner.redraw().await.contains(expected));
        assert_no_send(&runner, &gateway);
    }
}

#[tokio::test]
async fn failed_switch_leaves_the_original_compaction_in_charge() {
    let gateway = gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.enter("/compact old-success").await;
    let active = wait_for_receipt(&mut runner.rx).await;
    resume(&mut runner, "unavailable").await;
    assert_eq!(runner.app.session_id(), Some(ORIGINAL));
    assert!(toast(&runner).contains("Resume failed"));
    runner.enter("draft77").await;
    assert!(toast(&runner).contains("message kept in the draft"));
    assert_no_send(&runner, &gateway);
    apply(&mut runner, active);
    assert_eq!(toast(&runner), "Compact done: 101 → 11 tokens");
    assert!(runner.app.compaction.is_none());
    assert_eq!(runner.app.input.text(), "draft77");
}

#[tokio::test]
async fn resetting_to_draft_invalidates_queued_work_and_in_flight_receipts() {
    let gateway = gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    assert!(runner.app.try_frontend_command("/compact never-dispatched"));
    let queued = runner.app.drain_intents().pop().unwrap();
    runner.app.reset_to_draft();
    assert_no_fetch(&mut runner, queued).await;
    assert!(compact_requests(&gateway).is_empty());
    assert!(runner.app.compaction.is_none());

    resume(&mut runner, ORIGINAL).await;
    sync(&mut runner, ORIGINAL).await;
    runner.enter("/compact refused").await;
    let old = wait_for_receipt(&mut runner.rx).await;
    runner.app.reset_to_draft();
    runner.app.input.set_text("draft77");
    assert!(runner.app.toast.is_none());
    apply(&mut runner, old);
    assert!(runner.app.toast.is_none());
    assert_eq!(runner.app.input.text(), "draft77");
    assert_no_send(&runner, &gateway);
}

#[tokio::test]
async fn a_snapshot_wait_that_starts_after_queueing_prevents_dispatch() {
    let gateway = gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    assert!(runner.app.try_frontend_command("/compact never-dispatched"));
    runner.app.await_session_snapshot(ORIGINAL.into());
    let queued = runner.app.drain_intents().pop().unwrap();
    assert_no_fetch(&mut runner, queued).await;
    assert_eq!(toast(&runner), "Waiting for session sync");
    assert!(runner.app.compaction.is_none());
    assert!(compact_requests(&gateway).is_empty());
}

#[tokio::test]
async fn a_mismatched_queued_session_is_discarded_without_leaving_a_guard() {
    let gateway = gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    assert!(runner.app.try_frontend_command("/compact never-dispatched"));
    let queued = runner.app.drain_intents().pop().unwrap();
    // Simulate an identity change before dispatch that bypassed the normal cleanup.
    runner.app.view = crate::app::draft::SessionView::session(TARGET.into());
    assert_no_fetch(&mut runner, queued).await;
    assert!(compact_requests(&gateway).is_empty());
    assert!(runner.app.compaction.is_none());
    assert!(runner.app.toast.is_none());
}
