use crossterm::event::KeyCode;

use super::support::{key, test_app};
use crate::app::{App, AppIntent};

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn assert_selected(app: &App, name: &str) {
    assert_eq!(app.popup.active.completion_text().as_deref(), Some(name));
}

fn tab(app: &mut App) {
    app.handle_key(key(KeyCode::Tab));
    assert!(
        app.drain_intents().is_empty(),
        "Tab should only edit the draft"
    );
}

fn submit(app: &mut App) -> Vec<AppIntent> {
    app.handle_key(key(KeyCode::Enter));
    app.drain_intents()
}

fn assert_aside(intents: &[AppIntent], expected: &str) {
    let [AppIntent::AskAside { question, .. }] = intents else {
        panic!("expected one aside request, got {intents:?}");
    };
    assert_eq!(question, expected);
}

const MULTILINE: &str = "甲\n乙\n丙";

#[test]
fn tab_keeps_compact_instruction() {
    let mut app = test_app();
    type_text(&mut app, "/comp 保留接口约定");
    assert_selected(&app, "/compact");
    app.drain_intents();
    tab(&mut app);
    let intents = submit(&mut app);
    let [AppIntent::CompactSession { instruction }] = intents.as_slice() else {
        panic!("expected one compact request, got {intents:?}");
    };
    assert_eq!(instruction.as_deref(), Some("保留接口约定"));
}

fn aside_with_paste(indent: &str) -> App {
    let mut app = test_app();
    type_text(&mut app, &format!("{indent}/bt "));
    app.handle_paste(MULTILINE);
    assert_selected(&app, "/btw");
    app.drain_intents();
    app
}

#[test]
fn tab_keeps_aside_paste() {
    let mut app = aside_with_paste("");
    tab(&mut app);
    assert_aside(&submit(&mut app), MULTILINE);
}

#[test]
fn enter_keeps_only_the_aside_argument_after_indentation() {
    let mut app = aside_with_paste("  ");
    assert_aside(&submit(&mut app), MULTILINE);
}

#[test]
fn enter_keeps_aside_paste_without_indentation() {
    let mut app = aside_with_paste("");
    assert_aside(&submit(&mut app), MULTILINE);
}

#[test]
fn unmodified_cr_and_lf_complete_and_submit_the_command() {
    for code in [KeyCode::Char('\r'), KeyCode::Char('\n')] {
        let mut app = aside_with_paste("  ");
        app.handle_key(key(code));
        assert_aside(&app.drain_intents(), MULTILINE);
    }
}

#[test]
fn argument_completion_matches_full_spelling_in_36_key_sequences() {
    let long = "界".repeat(201);
    for (short, full) in [("/comp", "/compact"), ("/bt", "/btw")] {
        for indent in ["", "  "] {
            for (argument, pasted) in [("保留接口约定", false), (MULTILINE, true), (&long, true)]
            {
                for (command, use_tab) in [(full, false), (short, false), (short, true)] {
                    let mut app = test_app();
                    type_text(&mut app, &format!("{indent}{command} "));
                    if pasted {
                        app.handle_paste(argument);
                    } else {
                        type_text(&mut app, argument);
                    }
                    if command == short {
                        assert_selected(&app, full);
                    }
                    app.drain_intents();
                    if use_tab {
                        tab(&mut app);
                    }
                    let intents = submit(&mut app);
                    let actual = match (full, intents.as_slice()) {
                        ("/compact", [AppIntent::CompactSession { instruction }]) => {
                            instruction.as_deref()
                        }
                        ("/btw", [AppIntent::AskAside { question, .. }]) => Some(question.as_str()),
                        _ => {
                            panic!("{indent}{command}, Tab={use_tab}, paste={pasted}: {intents:?}")
                        }
                    };
                    assert_eq!(
                        actual,
                        Some(argument),
                        "{indent}{command}, Tab={use_tab}, paste={pasted}"
                    );
                }
            }
        }
    }
}

#[test]
fn tab_keeps_draft_lines_literal_labels_and_both_paste_ids() {
    let mut app = test_app();
    let long = "界".repeat(201);
    let literal = "\u{3000}/bt   中文 [Pasted text #1 +2 lines] ";
    type_text(&mut app, literal);
    app.handle_paste(MULTILINE);
    app.handle_key(crossterm::event::KeyEvent::new(
        KeyCode::Char('j'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    app.handle_paste(&long);
    app.handle_key(key(KeyCode::Left));
    assert_selected(&app, "/btw");
    let original = app.input.text();
    tab(&mut app);
    let completed = original.replacen("/bt", "/btw", 1);
    assert_eq!(app.input.text(), completed);
    assert_eq!(app.input.line_count(), 2);
    assert_eq!(
        app.input.expand_and_get_text(),
        format!("{}{MULTILINE}\n{long}", literal.replacen("/bt", "/btw", 1))
    );
    type_text(&mut app, "尾");
    assert_eq!(app.input.text(), format!("{completed}尾"));
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(
        app.input.text(),
        completed.strip_suffix("[Pasted text #2]").unwrap()
    );
    assert_aside(
        &submit(&mut app),
        &format!("中文 [Pasted text #1 +2 lines] {MULTILINE}"),
    );
}

#[test]
fn tab_keeps_a_command_after_leading_blank_lines() {
    let mut app = test_app();
    app.handle_paste(" \n\u{3000}/bt 中文");
    assert_selected(&app, "/btw");
    tab(&mut app);
    assert_eq!(app.input.text(), " \n\u{3000}/btw 中文");
    assert_aside(&submit(&mut app), "中文");
}

#[test]
fn stale_completion_refreshes_the_popup_and_leaves_the_draft_intact() {
    for code in [KeyCode::Tab, KeyCode::Enter] {
        for (draft, next_selection) in [
            ("different draft", None),
            ("/comp 保留接口约定", Some("/compact")),
        ] {
            let mut app = aside_with_paste("");
            app.input.set_text(draft);
            app.handle_key(key(code));
            assert_eq!(app.input.text(), draft);
            assert_eq!(
                app.popup.active.completion_text().as_deref(),
                next_selection
            );
            assert!(app.drain_intents().is_empty());
        }
    }
}

#[test]
fn completion_declines_to_edit_a_command_name_that_crosses_a_chip() {
    let mut app = test_app();
    type_text(&mut app, "/bt");
    assert_selected(&app, "/btw");
    app.input.insert_str(MULTILINE);
    let original = app.input.text();
    let crate::ui::popup::ActivePopup::Command { filter, .. } = &mut app.popup.active else {
        panic!("expected a command popup");
    };
    *filter = "bt[Pasted".into();
    assert!(submit(&mut app).is_empty());
    assert_eq!(app.input.text(), original);
    assert_eq!(app.input.expand_and_get_text(), format!("/bt{MULTILINE}"));
}

#[test]
fn completion_preserves_in_flight_images_and_reuses_submit_feedback() {
    use crate::ui::input_area::ImageStage;
    use crate::util::image_compress::CompressedImage;

    for use_tab in [false, true] {
        let mut app = test_app();
        type_text(&mut app, "/bt 问题 ");
        let target = app.input.insert_pending_image(ImageStage::Compressing);
        app.update_popup_from_input();
        assert_selected(&app, "/btw");
        if use_tab {
            tab(&mut app);
            assert!(app.input.has_unsettled_images());
        }
        assert!(submit(&mut app).is_empty());
        assert!(app.input.has_unsettled_images());
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .message
                .contains("Image still uploading")
        );
        assert!(app.input.text().starts_with("/btw 问题 [Image #1"));
        app.on_clipboard_compressed(
            target,
            Ok(CompressedImage {
                bytes: vec![0; 12],
                width: 2,
                height: 2,
            }),
        );
        assert!(!app.input.has_unsettled_images());
        assert!(app.input.text().contains("[Image #1 2×2 12B]"));
        assert_aside(&submit(&mut app), "问题");
        assert_eq!(
            app.toast.as_ref().unwrap().message,
            "Image dropped: /btw takes no image"
        );
    }
}

#[test]
fn dynamic_completion_still_waits_for_session_snapshot() {
    let mut app = test_app();
    app.await_session_snapshot("target".into());
    app.popup.cache.commands = vec![crate::protocol::CommandInfo {
        name: "help".into(),
        aliases: Vec::new(),
        description: String::new(),
        params: String::new(),
    }];
    type_text(&mut app, "/he 保留草稿");
    assert_selected(&app, "/help");
    app.drain_intents();
    assert!(submit(&mut app).is_empty());
    assert_eq!(app.input.text(), "/he 保留草稿");
    assert_eq!(
        app.toast.as_ref().unwrap().message,
        "Waiting for session sync"
    );
}

async fn capture_post(app: &mut App) -> Option<(String, serde_json::Value)> {
    use std::convert::Infallible;
    use std::time::Duration;

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, body::Incoming};
    use hyper_util::rt::TokioIo;
    use tokio::{net::TcpListener, sync::mpsc, time::timeout};

    use crate::app::intent::FetchPayload;
    use crate::app::runner::{dispatch_aside, dispatch_compact};

    let intents = submit(app);
    if intents.is_empty() {
        return None;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let http = Some(wing_api_client::GatewayClient::new(&base, None).unwrap());
    let session = app.session_id().unwrap().to_string();
    let (fetch_tx, mut fetch_rx) = mpsc::channel(1);
    match intents.as_slice() {
        [AppIntent::CompactSession { instruction }] => {
            dispatch_compact(http, session, instruction.clone(), fetch_tx).await;
        }
        [
            AppIntent::AskAside {
                request_id,
                question,
            },
        ] => {
            dispatch_aside(
                http,
                session,
                request_id.clone(),
                question.clone(),
                fetch_tx,
            )
            .await;
        }
        _ => panic!("expected one command request, got {intents:?}"),
    }

    let (request_tx, mut request_rx) = mpsc::channel(1);
    let service = service_fn(move |request: Request<Incoming>| {
        let request_tx = request_tx.clone();
        async move {
            assert_eq!(request.method(), Method::POST);
            let path = request.uri().path().to_string();
            let bytes = request.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let reply = match path.as_str() {
                "/api/session/compact" => serde_json::json!({
                    "ok": true, "original_tokens": 1000, "compressed_tokens": 200,
                }),
                "/api/session/aside" => serde_json::json!({
                    "ok": true, "request_id": body["request_id"], "content": "mock answer",
                    "stop_reason": "end_turn", "tools_ignored": [],
                    "usage": {"prompt_tokens": 1200, "completion_tokens": 80, "cached_tokens": 1000},
                    "cache_expected_tokens": 1000, "cache_verdict": "hit", "duration_ms": 12,
                }),
                _ => panic!("unexpected request {path}"),
            };
            request_tx
                .try_send((path, body))
                .expect("one POST per submission");
            Ok::<_, Infallible>(
                Response::builder()
                    .header("content-type", "application/json")
                    .body(Full::new(Bytes::from(reply.to_string())))
                    .unwrap(),
            )
        }
    });
    timeout(Duration::from_secs(10), async {
        let (stream, _) = listener.accept().await.unwrap();
        http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await
            .unwrap();
        let receipt = fetch_rx.recv().await.unwrap();
        assert!(matches!(
            receipt.payload,
            FetchPayload::CompactDone { .. } | FetchPayload::AsideDone { .. }
        ));
    })
    .await
    .expect("POST and simulated receipt should finish");
    let request = request_rx.try_recv().expect("captured POST");
    assert_eq!(
        request_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    );
    Some(request)
}

#[tokio::test]
async fn completed_arguments_reach_the_http_request_once() {
    let mut app = test_app();
    type_text(&mut app, "/comp 保留接口约定");
    assert_selected(&app, "/compact");
    app.drain_intents();
    tab(&mut app);
    let (path, body) = capture_post(&mut app).await.unwrap();
    assert_eq!(path, "/api/session/compact");
    assert_eq!(body["instruction"], "保留接口约定");
    assert_eq!(body["session_id"], "test-session");

    for (indent, use_tab) in [("", true), ("  ", false), ("", false)] {
        let mut app = aside_with_paste(indent);
        if use_tab {
            tab(&mut app);
        }
        let (path, body) = capture_post(&mut app).await.unwrap();
        assert_eq!(path, "/api/session/aside");
        assert_eq!(body["content"], MULTILINE);
        assert_eq!(body["session_id"], "test-session");
    }
}

#[tokio::test]
async fn bare_commands_keep_default_compaction_and_aside_usage() {
    let mut app = test_app();
    type_text(&mut app, "/compact");
    app.drain_intents();
    let (path, body) = capture_post(&mut app).await.unwrap();
    assert_eq!(path, "/api/session/compact");
    assert!(body.get("instruction").is_none());

    let mut app = test_app();
    type_text(&mut app, "/btw");
    app.drain_intents();
    assert!(capture_post(&mut app).await.is_none());
    assert_eq!(
        app.toast.as_ref().unwrap().message,
        "Usage: /btw <question>"
    );
}
