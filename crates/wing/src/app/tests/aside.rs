//! `/btw` 旁路卡片：命令、投影、Esc 优先级、版面。
//!
//! 卡片是一条**独立于 transcript 的带**（聊天带与输入卡之间），所以这些用例读三类事实：
//! 命令面（intent / toast / 草稿还原）、状态机（认领、覆盖、失败、清空）、版面（真帧的
//! 行几何与输入卡角标）。

use super::support::*;
use crate::app::*;
use crate::protocol::AsideDeltaKind;
use crate::protocol::EventMeta;
use crate::protocol::WingEvent;
use crate::ui::aside_card::{FailureKind, Phase};
use crate::ui::chat_view::ChatCell;
use crate::ui::input_area::SubmitPayload;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseEventKind;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn meta(request_id: &str) -> EventMeta {
    EventMeta {
        created_at: "2026-01-01T00:00:00+00:00".into(),
        session_id: Some("test-session".into()),
        request_id: request_id.into(),
    }
}

/// 登记一张卡并使它在飞（与 `/btw` 命令同一条路径）。
fn app_with_aside(question: &str) -> App {
    let mut app = test_app();
    app.clear_welcome();
    assert!(app.try_frontend_command(&format!("/btw {question}")));
    app.drain_intents();
    app
}

/// 一条 `aside_done` 事件（最小形态：只有正文；字段全在的形态见
/// `test_deltas_accumulate_and_done_overwrites`，那里逐字段断言）。
fn aside_done(request_id: &str, content: &str) -> WingEvent {
    WingEvent::AsideDone {
        purpose: "btw".into(),
        content: content.into(),
        reasoning_content: None,
        stop_reason: None,
        prompt_tokens: 0,
        completion_tokens: 0,
        cached_tokens: 0,
        tools_ignored: Vec::new(),
        cache_expected_tokens: None,
        cache_verdict: String::new(),
        duration_ms: 0,
        model: String::new(),
        meta: meta(request_id),
    }
}

/// 一条 `aside_delta`（`kind` 决定它落到哪条通道）。
fn aside_delta(request_id: &str, kind: AsideDeltaKind, content: &str) -> WingEvent {
    WingEvent::AsideDelta {
        purpose: "btw".into(),
        kind,
        content: content.into(),
        meta: meta(request_id),
    }
}

fn aside_id(app: &App) -> String {
    app.aside_card().expect("card").request_id.clone()
}

/// 造一个"turn 在飞"的 app（TurnStarted 是 working 的唯一来源）。
fn app_with_running_turn() -> App {
    let mut app = test_app();
    app.handle_event(WingEvent::TurnStarted { meta: meta("r") });
    app.drain_intents();
    app
}

// ── 命令面 ──────────────────────────────────────────────

/// `/btw <question>` 登记卡片 + 发 intent：不进 pending 队列，也不变成用户消息。
#[test]
fn test_btw_registers_a_card_and_asks() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/btw why is the build broken?"));
    let intents = app.drain_intents();
    let (request_id, question) = match &intents[..] {
        [
            AppIntent::AskAside {
                request_id,
                question,
            },
        ] => (request_id.clone(), question.clone()),
        other => panic!("expected one AskAside, got {other:?}"),
    };
    assert_eq!(question, "why is the build broken?");
    let card = app.aside_card().expect("the command registers the card");
    assert_eq!(card.request_id, request_id, "事件与回执的认领键");
    assert_eq!(card.question, question);
    assert_eq!(card.phase, Phase::Running);
    assert!(app.aside_running());
    assert_eq!(app.chat.pending_len(), 0, "旁路不进 pending 队列");
    assert!(
        app.chat
            .cells
            .iter()
            .all(|cell| !matches!(cell.cell(), crate::ui::chat_view::ChatCell::UserMessage(_))),
        "旁路不变成一条用户消息"
    );
}

/// 空问题：usage toast，不发请求、不登记卡片。
#[test]
fn test_btw_without_a_question_prints_usage() {
    for command in ["/btw", "/btw   "] {
        let mut app = test_app();
        assert!(app.try_frontend_command(command), "{command} is still ours");
        assert!(app.drain_intents().is_empty(), "no request for {command}");
        assert!(app.aside_card().is_none(), "no card for {command}");
        let toast = app.toast.as_ref().expect("usage");
        assert_eq!(toast.message, "Usage: /btw <question>");
        assert_eq!(toast.kind, crate::ui::toast::ToastKind::Info);
    }
}

/// 草稿里没有会话：没有可复用的前缀，就地拒绝（否则卡片会挂在 Running 等一个
/// 永远不会被受理的请求）。文案与其它命令的"先发一条消息"同一句。
#[test]
fn test_btw_without_a_session_is_refused() {
    let mut app = test_app();
    app.reset_to_draft();
    app.drain_intents();
    assert!(app.try_frontend_command("/btw what changed?"));
    assert!(
        app.drain_intents().is_empty(),
        "no request without a session"
    );
    assert!(app.aside_card().is_none());
    let toast = app.toast.as_ref().expect("explains why");
    assert!(
        toast.message.contains("Send a message to start a session"),
        "{}",
        toast.message
    );
}

/// 飞行中第二个 `/btw`：拦下 + 整行原文还给草稿（旧卡片与旧请求都不动）。
#[test]
fn test_a_second_btw_while_one_runs_is_refused_and_keeps_the_text() {
    let mut app = app_with_aside("first question?");
    let request_id = aside_id(&app);

    assert!(app.try_frontend_command("/btw second question?"));
    assert!(app.drain_intents().is_empty(), "只有一条卡片带");
    assert_eq!(app.input.text(), "/btw second question?", "原文回到草稿");
    let toast = app.toast.as_ref().expect("explains why");
    assert_eq!(toast.message, "Wait for the current /btw to finish");
    assert_eq!(toast.kind, crate::ui::toast::ToastKind::Warning);
    let card = app.aside_card().expect("the first card stays");
    assert_eq!(card.request_id, request_id);
    assert_eq!(card.question, "first question?");
}

/// 主 turn 飞行中也能问 —— 旁路与 turn 正交（不排队、不打断、不进 inbox）。
#[test]
fn test_btw_asks_while_the_main_turn_runs() {
    let mut app = app_with_running_turn();
    app.clear_welcome();
    assert!(app.try_frontend_command("/btw what is this repo about?"));
    let intents = app.drain_intents();
    assert!(
        matches!(&intents[..], [AppIntent::AskAside { .. }]),
        "{intents:?}"
    );
    assert!(app.aside_running());
    assert!(app.turn.working, "旁路不改变主 turn 的状态");
    assert_eq!(app.chat.pending_len(), 0);
}

/// 命令表在 pending / 快照 / 压缩三道押后闸**之前**：`/btw` 不受它们影响。
///
/// 这条走 `submit_message`（不是 `try_frontend_command`）：命令被押后闸吃掉时，
/// 用户看到的是"文字留在草稿里"，而任务的「不排队、不变用户消息」就破了。
#[test]
fn test_btw_is_not_held_by_the_deferral_gates() {
    for (label, prepare) in [
        (
            "compacting",
            Box::new(|app: &mut App| app.compacting = true) as Box<dyn Fn(&mut App)>,
        ),
        (
            "snapshot pending",
            Box::new(|app: &mut App| {
                app.pending_session_snapshot = Some(crate::app::PendingSessionSnapshot {
                    session_id: "test-session".into(),
                    deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                });
            }),
        ),
    ] {
        let mut app = test_app();
        prepare(&mut app);
        assert!(app.submit_message(SubmitPayload::text("/btw why?")));
        let intents = app.drain_intents();
        assert!(
            matches!(&intents[..], [AppIntent::AskAside { .. }]),
            "{label}: the command must run before the gates, got {intents:?}"
        );
        assert_eq!(app.chat.pending_len(), 0, "{label}: never queued");
        let card = app.aside_card().expect("the card is registered");
        assert_eq!(card.question, "why?");
        assert!(app.aside_running());
    }
}

/// 上一张卡已经有答案（Done / Failed）：新的 `/btw` 替换它。
#[test]
fn test_a_finished_card_is_replaced_by_the_next_btw() {
    let mut app = app_with_aside("first?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "answer"));
    assert!(!app.aside_running(), "已有答案就不再是 in flight");

    assert!(app.try_frontend_command("/btw second?"));
    assert!(matches!(
        &app.drain_intents()[..],
        [AppIntent::AskAside { .. }]
    ));
    let card = app.aside_card().expect("replaced");
    assert_eq!(card.question, "second?");
    assert_eq!(card.phase, Phase::Running);
    assert_ne!(card.request_id, request_id, "新的一次旁路 = 新的 id");
}

// ── 投影 ────────────────────────────────────────────────

/// `aside_delta` 累积；`aside_done` 用权威全文覆盖（漏帧兜底）；注脚来自用量。
#[test]
fn test_deltas_accumulate_and_done_overwrites() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);

    app.handle_event(WingEvent::AsideStarted {
        purpose: "btw".into(),
        meta: meta(&request_id),
    });
    for chunk in ["the build ", "is broken"] {
        app.handle_event(aside_delta(&request_id, AsideDeltaKind::Text, chunk));
    }
    assert_eq!(app.aside_card().unwrap().answer, "the build is broken");

    app.handle_event(WingEvent::AsideDone {
        purpose: "btw".into(),
        content: "the whole answer".into(),
        reasoning_content: Some("thought".into()),
        stop_reason: Some("end_turn".into()),
        prompt_tokens: 1000,
        completion_tokens: 40,
        cached_tokens: 500,
        tools_ignored: vec!["Bash".into()],
        cache_expected_tokens: Some(1000),
        cache_verdict: "hit".into(),
        duration_ms: 10,
        model: "m".into(),
        meta: meta(&request_id),
    });
    let card = app.aside_card().unwrap();
    assert_eq!(card.phase, Phase::Done);
    assert_eq!(card.answer, "the whole answer", "done 是权威全文");
    assert_eq!(card.thinking, "thought");
    assert!(card.note.contains("ignored 1 tool call"), "{}", card.note);
    assert!(card.note.contains("cached"), "{}", card.note);
}

/// `kind` 分流：reasoning 只进 `thinking`，正文只进 `answer`（互不污染）。
///
/// WHY：设计稿要求"等待答案时显示最近 2 行 thinking"——它只有在 reasoning 与正文
/// 分开走两条通道时才成立；混进正文会污染权威全文，混进 thinking 会让卡片显示答案片段。
#[test]
fn test_delta_kinds_land_on_separate_channels() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);

    app.handle_event(aside_delta(
        &request_id,
        AsideDeltaKind::Reasoning,
        "look at the log",
    ));
    app.handle_event(aside_delta(
        &request_id,
        AsideDeltaKind::Reasoning,
        " then the lockfile",
    ));
    let card = app.aside_card().unwrap();
    assert_eq!(card.thinking, "look at the log then the lockfile");
    assert!(card.answer.is_empty(), "reasoning 不许进正文");

    app.handle_event(aside_delta(
        &request_id,
        AsideDeltaKind::Text,
        "stale cache",
    ));
    let card = app.aside_card().unwrap();
    assert_eq!(card.answer, "stale cache");
    assert_eq!(
        card.thinking, "look at the log then the lockfile",
        "正文不许进 thinking"
    );

    // 终局的 reasoning 是权威副本：覆盖流里累积的那一份。
    app.handle_event(WingEvent::AsideDone {
        purpose: "btw".into(),
        content: "stale cache".into(),
        reasoning_content: Some("authoritative reasoning".into()),
        stop_reason: Some("end_turn".into()),
        prompt_tokens: 10,
        completion_tokens: 1,
        cached_tokens: 0,
        tools_ignored: Vec::new(),
        cache_expected_tokens: None,
        cache_verdict: String::new(),
        duration_ms: 1,
        model: "m".into(),
        meta: meta(&request_id),
    });
    let card = app.aside_card().unwrap();
    assert_eq!(card.thinking, "authoritative reasoning");
    assert_eq!(card.answer, "stale cache");
}

/// 缺 `kind` / 空串 / 未知值的帧在**解码处**就失败：投影没有"未知 kind"这一支。
///
/// `aside_delta` 的形态与客户端同批发布，没有兜底分支：把思考静默画进正文（或反过来）
/// 比一条解码错误难查得多。这条钉住「应用层拿不到坏 kind」这个前提。
#[test]
fn test_a_delta_without_a_valid_kind_never_reaches_the_app() {
    for broken in [
        r#""type": "aside_delta", "purpose": "btw", "content": "x""#,
        r#""type": "aside_delta", "purpose": "btw", "kind": "", "content": "x""#,
        r#""type": "aside_delta", "purpose": "btw", "kind": "thinking", "content": "x""#,
    ] {
        let frame =
            format!(r#"{{{broken}, "created_at": "2026-01-02T03:04:05", "request_id": "r"}}"#);
        assert!(
            serde_json::from_str::<WingEvent>(&frame).is_err(),
            "a bad kind must fail to decode: {frame}"
        );
    }
}

/// 不认识的 `request_id` 一律忽略（会话作用域广播 / 另一个客户端的旁路）。
#[test]
fn test_events_with_a_foreign_request_id_are_ignored() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);

    app.handle_event(aside_delta(
        "some-other-request",
        AsideDeltaKind::Text,
        "not mine",
    ));
    app.handle_event(aside_delta(
        "some-other-request",
        AsideDeltaKind::Reasoning,
        "not mine either",
    ));
    app.handle_event(WingEvent::AsideFailed {
        purpose: "btw".into(),
        message: "not mine".into(),
        meta: meta("some-other-request"),
    });
    app.handle_event(aside_done("some-other-request", "not mine"));

    let card = app.aside_card().unwrap();
    assert_eq!(card.request_id, request_id);
    assert!(card.answer.is_empty(), "别条旁路的正文不许落进来");
    assert!(card.thinking.is_empty(), "别条旁路的思考也不许落进来");
    assert_eq!(card.phase, Phase::Running);
}

#[test]
fn dream_events_leave_the_btw_card_intact() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    let mut delta = aside_delta(&request_id, AsideDeltaKind::Text, "[]");
    let mut done = aside_done(&request_id, "[]");
    if let WingEvent::AsideDelta { purpose, .. } = &mut delta {
        *purpose = "dream".into();
    }
    if let WingEvent::AsideDone { purpose, .. } = &mut done {
        *purpose = "dream".into();
    }
    app.handle_event(delta);
    app.handle_event(done);
    app.handle_event(WingEvent::AsideFailed {
        purpose: "dream".into(),
        message: "Dream failed".into(),
        meta: meta(&request_id),
    });

    let card = app.aside_card().unwrap();
    assert!(card.answer.is_empty());
    assert_eq!(card.phase, Phase::Running);
}

/// `aside_failed`：相转 Failed，文案进正文（渲染用 error 色）。
#[test]
fn test_aside_failed_shows_the_message() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(WingEvent::AsideFailed {
        purpose: "btw".into(),
        message: "Aside failed: model returned no text".into(),
        meta: meta(&request_id),
    });
    let card = app.aside_card().unwrap();
    assert_eq!(card.phase, Phase::Failed(FailureKind::Error));
    assert_eq!(card.answer, "Aside failed: model returned no text");
    assert!(!app.aside_running(), "失败的卡片不再拦下一次 /btw");
}

/// 快照是权威的会话视图（旁路不在它的重放材料里）→ 卡片跟着丢。
#[test]
fn test_sync_session_drops_the_card() {
    let mut app = app_with_aside("why?");
    assert!(app.aside_card().is_some());
    app.handle_event(sync_event(vec![], None, vec![], vec![], None));
    assert!(app.aside_card().is_none(), "sync 清卡");
}

/// 换会话（adopt 另一条 id）同样丢卡。
#[test]
fn test_switching_sessions_drops_the_card() {
    let mut app = app_with_aside("why?");
    app.adopt_session_identity("another-session".into());
    assert!(app.aside_card().is_none());
}

/// `/clear` 清视图 = 清卡片（它属于这条视图）。
#[test]
fn test_clear_command_drops_the_card() {
    let mut app = app_with_aside("why?");
    assert!(app.try_frontend_command("/clear"));
    assert!(app.aside_card().is_none());
}

// ── HTTP 回执 ───────────────────────────────────────────

fn aside_response(request_id: &str, content: &str) -> wing_api_client::models::AsideResponse {
    wing_api_client::models::AsideResponse {
        ok: true,
        request_id: request_id.into(),
        content: content.into(),
        stop_reason: Some("end_turn".into()),
        tools_ignored: vec!["Bash".into()],
        usage: wing_api_client::models::AsideUsage {
            prompt_tokens: 100,
            completion_tokens: 10,
            cached_tokens: 50,
        },
        cache_expected_tokens: Some(100),
        cache_verdict: "hit".into(),
        duration_ms: 12,
    }
}

/// 成功回执与 `aside_done` 同一条覆盖语义（漏帧时它就够了）。
#[test]
fn test_the_http_receipt_completes_the_card() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideDone {
            request_id: request_id.clone(),
            response: aside_response(&request_id, "the answer"),
        },
    });
    let card = app.aside_card().unwrap();
    assert_eq!(card.phase, Phase::Done);
    assert_eq!(card.answer, "the answer");
    assert!(card.note.contains("tokens"), "{}", card.note);
}

/// 失败回执：文案来自回执（已分过类），相转 Failed。
#[test]
fn test_the_http_failure_receipt_fails_the_card() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.clone(),
            message: "Aside cancelled: interrupted".into(),
        },
    });
    let card = app.aside_card().unwrap();
    assert_eq!(card.phase, Phase::Failed(FailureKind::Cancelled));
    assert_eq!(card.answer, "Aside cancelled: interrupted");
}

/// HTTP 回执可能先于或晚于各条 WS 增量被处理。逐条比对整张卡片以覆盖正文和思考，
/// 再从终端帧验证用户读到的答案或超时文案。
#[test]
fn test_late_deltas_leave_http_receipts_intact_until_aside_done() {
    use crate::app::intent::{FetchPayload, FetchResult};
    use AsideDeltaKind::{Reasoning, Text};

    let timeout = "Aside failed: HTTP request failed: timed out";
    for timed_out in [false, true] {
        for cut in 0..=3 {
            let mut app = app_with_aside("How many?");
            let request_id = aside_id(&app);
            let mut deltas = [(Reasoning, "plan"), (Text, "4"), (Text, "2")].into_iter();
            for (kind, chunk) in deltas.by_ref().take(cut) {
                app.handle_event(aside_delta(&request_id, kind, chunk));
            }
            let (payload, phase, answer) = if timed_out {
                (
                    FetchPayload::AsideFailed {
                        request_id: request_id.clone(),
                        message: timeout.into(),
                    },
                    Phase::Failed(FailureKind::Error),
                    timeout,
                )
            } else {
                (
                    FetchPayload::AsideDone {
                        request_id: request_id.clone(),
                        response: aside_response(&request_id, "42"),
                    },
                    Phase::Done,
                    "42",
                )
            };
            app.handle_fetch_result(FetchResult {
                session_id: "test-session".into(),
                payload,
            });
            let before = app.aside_card().unwrap().clone();
            assert_eq!((before.phase, before.answer.as_str()), (phase, answer));
            assert_eq!(before.thinking, if cut == 0 { "" } else { "plan" });
            for (kind, chunk) in deltas {
                app.handle_event(aside_delta(&request_id, kind, chunk));
                assert_eq!(
                    app.aside_card(),
                    Some(&before),
                    "{phase:?} after {cut} deltas changed on {kind:?} {chunk:?}"
                );
            }

            let mut terminal = test_terminal(80, 30);
            draw(&mut app, &mut terminal);
            let geom = app.geometry.aside().expect("the card was drawn");
            let buf = terminal.backend().buffer();
            assert!(
                (geom.rect.y + 1..geom.rect.bottom()).any(|y| painted(&row_text(buf, y)) == answer),
                "{phase:?} after {cut} deltas must paint {answer:?}:\n{}",
                frame_text(buf)
            );

            let mut done = aside_done(&request_id, "42");
            if let WingEvent::AsideDone {
                reasoning_content, ..
            } = &mut done
            {
                *reasoning_content = Some("complete".into());
            }
            app.handle_event(done);
            let card = app.aside_card().unwrap();
            assert_eq!(
                (card.phase, card.answer.as_str(), card.thinking.as_str()),
                (Phase::Done, "42", "complete"),
                "{phase:?} after {cut} deltas"
            );
        }
    }
}

/// 失败文案归一：事件路径带的是后端原文（没有标签）——卡片补**一个**标签。
#[test]
fn test_an_event_failure_is_labelled_once() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(WingEvent::AsideFailed {
        purpose: "btw".into(),
        message: "model returned no text".into(),
        meta: meta(&request_id),
    });
    assert_eq!(
        app.aside_card().unwrap().answer,
        "Aside failed: model returned no text"
    );
}

/// 后端 500 的 detail 自己就带 `aside failed: ` 前缀，回执再加一次会叠成两个：
/// 卡片只显示一个（两条终局的语法不许随"哪条先到"漂移）。
#[test]
fn test_a_double_labelled_reason_collapses_to_one_label() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.clone(),
            message: "Aside failed: aside failed: LLM API error 500".into(),
        },
    });
    assert_eq!(
        app.aside_card().unwrap().answer,
        "Aside failed: LLM API error 500"
    );

    // 409 的标签是 `Aside cancelled`，不许被改写成失败；原因里的 `aside` 前缀也归一到
    // 同一句 `interrupted`（取消的两种后端拼法只留一个动词）。
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.clone(),
            message: "Aside cancelled: aside interrupted".into(),
        },
    });
    assert_eq!(
        app.aside_card().unwrap().answer,
        "Aside cancelled: interrupted"
    );
}

/// 被 interrupt 的两种后端拼法归一到 `Aside cancelled`（事件原文 / 409 回执两条路）。
#[test]
fn test_an_interrupted_aside_reads_as_cancelled_on_both_paths() {
    // 事件路径：后端 `aside_failed(message="interrupted")`。
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(WingEvent::AsideFailed {
        purpose: "btw".into(),
        message: "interrupted".into(),
        meta: meta(&request_id),
    });
    assert_eq!(
        app.aside_card().unwrap().answer,
        "Aside cancelled: interrupted"
    );

    // 回执路径：409 的分类文案是 `aside interrupted`（同样归一，且不叠标签）。
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.clone(),
            message: "Aside cancelled: aside interrupted".into(),
        },
    });
    assert_eq!(
        app.aside_card().unwrap().answer,
        "Aside cancelled: interrupted"
    );
}

/// 终局单调（回执路径）：`aside_done` 先到、失败回执随后 —— 答案不许被覆写。
#[test]
fn test_a_late_failure_receipt_keeps_a_done_answer() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "the answer"));
    assert_eq!(app.aside_card().unwrap().phase, Phase::Done);

    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.clone(),
            message: "Aside failed: HTTP request failed: timed out".into(),
        },
    });

    let card = app.aside_card().unwrap();
    assert_eq!(card.phase, Phase::Done, "Done 是终态");
    assert_eq!(card.answer, "the answer");
}

/// 卡片被关掉之后回执到达：认领失败 → 丢弃（关卡片只隐藏，请求继续跑）。
#[test]
fn test_a_receipt_for_a_closed_card_is_dropped() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "Esc 关掉了卡片");
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideDone {
            request_id: request_id.clone(),
            response: aside_response(&request_id, "the answer"),
        },
    });
    assert!(app.aside_card().is_none(), "回执不许把卡片复活");
}

/// 回执来自另一个会话（或另一个 request_id）：同样丢弃。
#[test]
fn test_a_receipt_with_a_foreign_id_is_dropped() {
    let mut app = app_with_aside("why?");
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "an-older-session".into(),
        payload: crate::app::intent::FetchPayload::AsideDone {
            request_id: "another-request".into(),
            response: aside_response("another-request", "elsewhere"),
        },
    });
    assert_eq!(app.aside_card().unwrap().phase, Phase::Running);
}

// ── Esc 优先级 ──────────────────────────────────────────

/// 空闲时 Esc 关卡片，**不发** interrupt（那会把在飞的旁路一起取消）。
#[test]
fn test_esc_closes_the_card_without_interrupting() {
    let mut app = app_with_aside("why?");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none());
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::InterruptSession)),
        "关卡片不是打断 turn"
    );
    assert!(app.toast.is_none(), "关卡片不需要解释");
}

/// 主 turn 在飞 + 有卡片：**第一次** Esc 只关卡片（不打断 turn），**第二次** Esc
/// （没有卡片了）才走原阶梯打断。
///
/// 有卡片就先关卡，与 turn 是否在飞无关——用户只是顺带问一句，Esc 想把卡片收掉
/// 继续看活跃轨迹，不是要把 turn 停掉。
#[test]
fn test_esc_closes_the_card_before_interrupting_a_running_turn() {
    let mut app = app_with_running_turn();
    app.clear_welcome();
    assert!(app.try_frontend_command("/btw what is this?"));
    app.drain_intents();

    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "有卡片：Esc 先关卡片");
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::InterruptSession)),
        "关卡片不许顺手打断在飞的 turn"
    );
    assert!(app.turn.working, "turn 仍在跑");
    assert!(app.toast.is_none(), "关卡片不需要解释");

    // 没有卡片了：这一次 Esc 才走原阶梯（清草稿 → interrupt）。
    app.handle_key(key(KeyCode::Esc));
    assert!(
        app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::InterruptSession)),
        "无卡片的 Esc 才打断 turn"
    );
}

/// 卡片的优先级高于草稿：有卡片时 Esc 先关卡片（草稿原样留着）。
#[test]
fn test_esc_closes_the_card_before_clearing_the_draft() {
    let mut app = app_with_aside("why?");
    app.input.set_text("half typed");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none());
    assert_eq!(app.input.text(), "half typed", "草稿没被动");
}

/// 阶梯顺序不变：popup 仍排在卡片之前（第一次 Esc 关弹层，卡片留着）。
#[test]
fn test_esc_closes_the_popup_before_the_card() {
    let mut app = app_with_aside("why?");
    open_session_popup(&mut app, 3);
    assert!(app.popup.active.is_active(), "the popup is on screen");

    app.handle_key(key(KeyCode::Esc));
    assert!(!app.popup.active.is_active(), "弹层先关");
    assert!(app.aside_card().is_some(), "卡片留着");

    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "第二次 Esc 才关卡片");
}

/// 所有「Esc 此刻做什么」的提示都读同一条判据（`esc_closes_aside`）：卡片占着 Esc 时
/// 只能承诺关卡片，`Esc to interrupt` 一句都不许留在屏幕上。
///
/// ask 面板的 placeholder 随卡片出现 / 消失更新。
#[test]
fn test_the_ask_placeholder_follows_which_escape_will_do() {
    let mut app = test_app();
    app.clear_welcome();
    app.register_ask_panel(single_choice_panel("ask-1", &["one", "two"]));
    assert_eq!(app.input.placeholder, "Answering above · Esc to interrupt");

    // 卡片出现：placeholder 改说真话（此刻 Esc 只会关卡片）。
    assert!(app.try_frontend_command("/btw why?"));
    app.drain_intents();
    assert_eq!(app.input.placeholder, "Answering above · Esc closes /btw");
    assert!(!app.input.placeholder.contains("Esc to interrupt"));

    // Esc 把卡片关掉（ask 面板还在）：placeholder 恢复原文案。
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "Esc 关掉的是卡片");
    assert_eq!(app.ask_panels.len(), 1, "ask 面板没被动");
    assert_eq!(app.input.placeholder, "Answering above · Esc to interrupt");
}

/// Ctrl+C 第一次的 toast 同样按判据分叉（有卡片时不再说 `Esc to interrupt`）。
#[test]
fn test_the_ctrl_c_toast_follows_which_escape_will_do() {
    let ctrl_c = || KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    let mut app = app_with_aside("why?");
    app.handle_key(ctrl_c());
    let toast = app.toast.as_ref().expect("first press warns");
    assert_eq!(toast.message, "Press Ctrl+C again to quit, Esc closes /btw");

    // 没有卡片：原文案。
    let mut app = app_with_aside("why?");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none());
    app.handle_key(ctrl_c());
    let toast = app.toast.as_ref().expect("first press warns");
    assert_eq!(
        toast.message,
        "Press Ctrl+C again to quit, Esc to interrupt"
    );
}

/// Ask 面板的页脚图例也读那条判据：卡片占着 Esc 时写 `Esc closes /btw`，关掉卡片之后
/// 回到 `Esc interrupt`。两种到达顺序都要成立（ask 先 / 卡片先）。
#[test]
fn test_the_ask_cell_footer_follows_which_escape_will_do() {
    use crate::ui::cells::ask_msg::AskMessage;

    // ask 先到、卡片后到。
    let mut app = test_app();
    app.clear_welcome();
    let panel = single_choice_panel("ask-1", &["one", "two"]);
    app.chat.push(ChatCell::Ask(AskMessage::new(panel.clone())));
    app.register_ask_panel(panel);
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc interrupt"), "{text}");

    assert!(app.try_frontend_command("/btw why?"));
    app.drain_intents();
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc closes /btw"), "{text}");
    assert!(!text.contains("Esc interrupt"), "{text}");

    // Esc 关掉卡片：页脚回到原文案（ask 面板还在）。
    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "Esc 关掉的是卡片");
    assert_eq!(app.ask_panels.len(), 1);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc interrupt"), "{text}");
    assert!(!text.contains("Esc closes /btw"), "{text}");

    // 卡片先到、ask 后到：新推的 ask cell 照当前事实盖章。
    let mut app = app_with_aside("why?");
    let panel = single_choice_panel("ask-2", &["one", "two"]);
    app.chat.push(ChatCell::Ask(AskMessage::new(panel.clone())));
    app.register_ask_panel(panel);
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc closes /btw"), "{text}");
    assert!(!text.contains("Esc interrupt"), "{text}");
}

/// `/compact` 被在飞的 turn 拒掉时，toast 说的是真实步骤：有卡片时先关卡片再打断。
#[test]
fn test_the_compact_busy_toast_follows_which_escape_will_do() {
    let mut app = app_with_running_turn();
    assert!(app.try_frontend_command("/compact"));
    let toast = app.toast.as_ref().expect("explains why it was refused");
    assert_eq!(
        toast.message,
        "Session is busy — press Esc to interrupt, then /compact"
    );

    let mut app = app_with_running_turn();
    app.clear_welcome();
    assert!(app.try_frontend_command("/btw what is this?"));
    app.drain_intents();
    assert!(app.try_frontend_command("/compact"));
    let toast = app.toast.as_ref().expect("explains why it was refused");
    assert_eq!(
        toast.message,
        "Session is busy — press Esc to close /btw, then Esc to interrupt, then /compact"
    );
    assert!(!app.compacting, "still refused");
}

// ── /btw 的落地（`dispatch_aside`）──
// 直接驱动派发，验证无连接、成功、409、500 四条回执路径（错误分类在 `aside_failure_message`）。

async fn wait_aside_receipt(
    rx: &mut tokio::sync::mpsc::Receiver<crate::app::intent::FetchResult>,
) -> crate::app::intent::FetchPayload {
    tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("回执必须到达")
        .expect("回执通道还开着")
        .payload
}

#[tokio::test]
async fn test_dispatch_aside_without_a_connection_reports_instead_of_silence() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_aside(None, "sess".into(), "req-aside".into(), "why?".into(), tx)
        .await;
    match wait_aside_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::AsideFailed {
            request_id,
            message,
        } => {
            assert_eq!(request_id, "req-aside", "认领键原样回来");
            assert!(message.contains("not connected"), "{message}");
        }
        _ => panic!("expected AsideFailed"),
    }
}

#[tokio::test]
async fn test_dispatch_aside_maps_success_to_the_authoritative_response() {
    let base = json_endpoint(
        200,
        r#"{"ok":true,"request_id":"req-aside","content":"the answer",
            "stop_reason":"end_turn","tools_ignored":["Bash"],
            "usage":{"prompt_tokens":1200,"completion_tokens":80,"cached_tokens":1000},
            "cache_expected_tokens":1000,"cache_verdict":"hit","duration_ms":12}"#,
    )
    .await;
    let http = wing_api_client::GatewayClient::new(&base, None).expect("client");
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_aside(
        Some(http),
        "sess".into(),
        "req-aside".into(),
        "why?".into(),
        tx,
    )
    .await;
    match wait_aside_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::AsideDone {
            request_id,
            response,
        } => {
            assert_eq!(request_id, "req-aside");
            assert_eq!(response.content, "the answer");
            assert_eq!(response.usage.cached_tokens, 1000);
            assert_eq!(response.tools_ignored, vec!["Bash"]);
        }
        _ => panic!("expected AsideDone"),
    }
}

#[tokio::test]
async fn test_dispatch_aside_turns_a_conflict_into_a_cancellation() {
    // 409 = 等答案期间旁路被 interrupt 取消："重试即可"，不是失败原因。
    // 网关的错误响应形状是 `ErrorResponse{error, detail}`（不是 FastAPI 的裸 detail）。
    let base = json_endpoint(409, r#"{"error":"conflict","detail":"aside interrupted"}"#).await;
    let http = wing_api_client::GatewayClient::new(&base, None).expect("client");
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_aside(
        Some(http),
        "sess".into(),
        "req-aside".into(),
        "why?".into(),
        tx,
    )
    .await;
    match wait_aside_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::AsideFailed { message, .. } => {
            assert_eq!(message, "Aside cancelled: aside interrupted");
        }
        _ => panic!("expected AsideFailed"),
    }
}

#[tokio::test]
async fn test_dispatch_aside_keeps_the_upstream_reason_on_failure() {
    // 500 的 detail 就是原因（空响应 / 流未闭合 / provider 报错）——不要那句壳子。
    let base = json_endpoint(
        500,
        r#"{"error":"internal","detail":"model returned no text"}"#,
    )
    .await;
    let http = wing_api_client::GatewayClient::new(&base, None).expect("client");
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_aside(
        Some(http),
        "sess".into(),
        "req-aside".into(),
        "why?".into(),
        tx,
    )
    .await;
    match wait_aside_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::AsideFailed { message, .. } => {
            assert_eq!(message, "Aside failed: model returned no text");
        }
        _ => panic!("expected AsideFailed"),
    }
}

// ── 版面 ────────────────────────────────────────────────

/// 有卡片：聊天带 / 卡片 / 输入卡自上而下相邻，输入卡的角标变成 `├`/`┤`。
#[test]
fn test_the_card_sits_between_the_chat_band_and_the_composer() {
    let mut app = app_with_aside("why is the build broken?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "the lockfile drifted"));
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    let text = frame_text(terminal.backend().buffer());
    let rows: Vec<String> = text.lines().map(str::to_owned).collect();
    let row_of = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row with {needle:?}:\n{text}"))
    };

    let title = row_of("BTW");
    assert_eq!(title, band.bottom() as usize, "卡片紧贴聊天带:\n{text}");
    let answer = row_of("the lockfile drifted");
    assert!(answer > title, "答案在标题下面:\n{text}");
    // 卡片与输入卡之间没有空行；输入卡的上边框两个角变成 `├`/`┤`。
    let top = rows[composer.y as usize].as_str();
    assert!(top.contains('├'), "{top}");
    assert!(top.contains('┤'), "{top}");
    assert!(
        !rows
            .iter()
            .any(|row| row.contains('╰') && row.contains("BTW")),
        "卡片没下边框"
    );
    assert!(composer.y > title as u16, "输入卡在卡片下面");
    assert!(
        rows[composer.y as usize - 1].contains('│'),
        "卡片一直画到输入卡上面一行（中间没有空行）:\n{text}"
    );
}

/// chat 为空（`/clear` 之后、或切到一条空会话）原本是**开屏版式**：卡片带在开屏
/// 分支里不存在，所以有卡片时必须按会话版式排 —— 否则 `/btw` 会被受理、一行不画。
#[test]
fn test_the_card_is_drawn_even_when_the_chat_is_empty() {
    // `test_app()` 保留欢迎屏、chat 为空：正是开屏版式的判据（`app_with_aside`
    // 会关掉欢迎屏，那样就测不到这条了）。
    let mut app = test_app();
    assert!(app.try_frontend_command("/btw why is the build broken?"));
    app.drain_intents();
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "the lockfile drifted"));

    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("BTW"), "the card must be visible:\n{text}");
    assert!(text.contains("Q: why is the build broken?"), "{text}");
    assert!(text.contains("the lockfile drifted"), "{text}");
    assert!(app.geometry.chat_height() > 0, "开屏版式被让位给了会话版式");
}

/// 窄到画不出卡片（< MIN_CARD_WIDTH）时，卡片带不占行、输入卡也不画 `├`/`┤`。
#[test]
fn test_a_card_that_cannot_be_drawn_claims_no_rows() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "answer"));
    // 13 列 → card_area 后 11 列 < MIN_CARD_WIDTH(12)。
    let mut terminal = test_terminal(13, 24);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert_eq!(composer.y, band.bottom(), "不可绘的卡片不占行");
    assert!(app.aside_card().is_some(), "状态还在（关掉由 Esc 负责）");
}

/// 宽 14 列（card_area 后 12 列 = 刚好可绘）：卡片在场、输入卡连线。
#[test]
fn test_the_narrowest_drawable_card_still_connects() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "answer"));
    let mut terminal = test_terminal(14, 24);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert!(composer.y > band.bottom(), "卡片占了一行以上");
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("BTW"), "{text}");
}

/// 没有卡片：版面与原来一样（聊天带直接压着输入卡），角标是 `╭`/`╮`。
#[test]
fn test_without_a_card_the_layout_is_unchanged() {
    let mut app = test_app();
    app.clear_welcome();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert_eq!(composer.y, band.bottom(), "没有卡片带，输入卡紧贴聊天带");
    let text = frame_text(terminal.backend().buffer());
    let top = text.lines().nth(composer.y as usize).unwrap();
    assert!(top.contains('╭'), "{top}");
    assert!(top.contains('╮'), "{top}");
}

/// 矮终端：先压卡片保 chat 的 min 3（约束总和绝不溢出屏高）。
#[test]
fn test_a_short_terminal_gives_the_chat_its_minimum() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    let long: String = (0..40)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_event(aside_done(&request_id, &long));
    let mut terminal = test_terminal(80, 10);
    draw(&mut app, &mut terminal);

    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert!(band.height >= 3, "chat 至少 3 行，got {}", band.height);
    assert_eq!(band.y, 1);
    assert!(composer.bottom() <= 10, "输入卡不许出屏");
    assert!(
        band.bottom() < composer.y,
        "卡片仍占一行以上（{} vs {}）",
        band.bottom(),
        composer.y
    );
}

/// 极矮终端（连 chat 的 min 都放不下）：卡片让位，版面不许溢出。
#[test]
fn test_a_tiny_terminal_drops_the_card_instead_of_overflowing() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "answer"));
    let mut terminal = test_terminal(80, 5);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert_eq!(composer.y, band.bottom(), "卡片整块让位");
}

/// 标题的提示恒为 `Esc close`：主 turn 在飞也一样（有卡片就先关卡片），
/// `Esc interrupt` 这一档在卡片上不存在。
///
/// 同屏的输入卡活动栏也不许再承诺 `Esc to interrupt`：两块连成一体，Esc 此刻只关
/// 卡片，两个不同的按键结果不能出现在同一帧里。
#[test]
fn test_the_card_title_says_escape_closes_even_while_the_turn_runs() {
    let mut app = app_with_running_turn();
    app.clear_welcome();
    assert!(app.try_frontend_command("/btw what is this?"));
    app.drain_intents();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc close"), "{text}");
    assert!(!text.contains("Esc interrupt"), "{text}");
    assert!(
        !text.contains("Esc to interrupt"),
        "活动栏不许再承诺打断（Esc 此刻只关卡片）:\n{text}"
    );
}

/// 没有卡片时活动栏照旧承诺 `Esc to interrupt`（卡片那一档不存在，Esc 会打断）。
#[test]
fn test_without_a_card_the_activity_rail_still_promises_the_interrupt() {
    let mut app = app_with_running_turn();
    app.clear_welcome();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc to interrupt"), "{text}");
}

// ── 滚轮滚动卡片 ────────────────────────────────────────

/// 40 行答案（任何可见窗口都装不下）与一条能滚的聊天消息。
fn long_answer() -> String {
    (0..40)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tall_chat() -> String {
    (0..30)
        .map(|n| format!("chat line {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 一张正文溢出的卡片 + 一条能滚的聊天（两者的滚动位置可以互相做见证）。
fn app_with_scrollable_card() -> App {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, &long_answer()));
    app.chat.push(ChatCell::UserMessage(tall_chat().into()));
    app
}

fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// 一帧里某一行的整行文本（含边框）。
fn row_text(buf: &ratatui::buffer::Buffer, row: u16) -> String {
    (buf.area.x..buf.area.right())
        .map(|x| buf[(x, row)].symbol().to_owned())
        .collect()
}

/// 卡片正文行画在格子里时两端是竖边与空气，比对内容前先剥掉。
fn painted(row: &str) -> &str {
    row.trim_matches(|c| c == '│' || c == ' ')
}

/// 指针在卡片上滚轮：只滚卡片正文，聊天一动不动；画出来的是钉住的那一段。
#[test]
fn test_the_wheel_over_the_card_scrolls_the_card_not_the_chat() {
    let mut app = app_with_scrollable_card();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    let geom = app.geometry.aside().expect("the card was drawn");
    let visible = geom.rect.height as usize - 1;
    assert!(
        geom.total_lines > visible,
        "the fixture must overflow: {} lines in {visible} rows",
        geom.total_lines
    );
    let chat_before = app.chat.scroll_position();
    assert!(chat_before > 0, "the chat has somewhere to scroll");
    let at = (geom.rect.x + 2, geom.rect.y + 2);

    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Immediate,
        "滚轮动了卡片 → 立刻出帧"
    );
    let pinned = geom.total_lines - visible - WHEEL_SCROLL_LINES;
    assert_eq!(app.aside_card().unwrap().scroll_top(), Some(pinned));
    assert_eq!(app.chat.scroll_position(), chat_before, "聊天一动不动");

    // 这一帧画的是钉住的窗口（不是尾部）：每一行正文都是 `lines[pinned + i]`。
    draw(&mut app, &mut terminal);
    let body: Vec<String> = app
        .aside_card()
        .unwrap()
        .lines(
            crate::ui::aside_card::content_width(geom.rect.width),
            &app.palette(),
        )
        .iter()
        .map(line_text)
        .collect();
    let buf = terminal.backend().buffer();
    for index in 0..visible {
        let row = row_text(buf, geom.rect.y + 1 + index as u16);
        assert_eq!(
            painted(&row),
            body[pinned + index].trim(),
            "row {index} should hold lines[{}]\n{}",
            pinned + index,
            frame_text(buf)
        );
    }
    let text = frame_text(buf);
    assert!(
        text.contains("Esc close · wheel"),
        "溢出时标题提示点名真实手势（wheel）:\n{text}"
    );

    // 下滚回到底边：恢复 tail-follow，画的是尾部那一段。
    let steps = (pinned.div_ceil(WHEEL_SCROLL_LINES)) + 1;
    for _ in 0..steps {
        app.handle_mouse(mouse_at(MouseEventKind::ScrollDown, at));
    }
    assert_eq!(
        app.aside_card().unwrap().scroll_top(),
        None,
        "到底 = tail-follow"
    );
    draw(&mut app, &mut terminal);
    let buf = terminal.backend().buffer();
    let max_start = geom.total_lines - visible;
    for index in 0..visible {
        let row = row_text(buf, geom.rect.y + 1 + index as u16);
        assert_eq!(
            painted(&row),
            body[max_start + index].trim(),
            "row {index} should hold the tail lines[{}]\n{}",
            max_start + index,
            frame_text(buf)
        );
    }
}

/// 指针在卡片外（聊天带上）滚轮：只滚聊天，卡片的滚动状态不动。
#[test]
fn test_the_wheel_off_the_card_still_scrolls_the_chat() {
    let mut app = app_with_scrollable_card();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let at = (band.x + 2, band.y + 1);
    assert!(
        app.geometry.aside_at(at.0, at.1).is_none(),
        "the pointer must be off the card"
    );

    let chat_before = app.chat.scroll_position();
    assert!(chat_before >= WHEEL_SCROLL_LINES, "the chat has room");
    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Immediate
    );
    assert_eq!(app.chat.scroll_position(), chat_before - WHEEL_SCROLL_LINES);
    assert_eq!(app.aside_card().unwrap().scroll_top(), None, "卡片没被滚");
}

/// 指针在卡片上、但内容不够滚：吃掉事件（不重绘），**不穿透**去滚聊天。
#[test]
fn test_a_card_that_fits_swallows_the_wheel_instead_of_scrolling_the_chat() {
    let mut app = app_with_aside("why?");
    let request_id = aside_id(&app);
    app.handle_event(aside_done(&request_id, "short answer"));
    app.chat.push(ChatCell::UserMessage(tall_chat().into()));
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    let geom = app.geometry.aside().expect("the card was drawn");
    assert!(
        geom.total_lines < geom.rect.height as usize,
        "the fixture must fit: {} lines in {} rows",
        geom.total_lines,
        geom.rect.height - 1
    );
    let chat_before = app.chat.scroll_position();
    let at = (geom.rect.x + 2, geom.rect.y + 2);

    for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
        assert_eq!(
            app.handle_mouse(mouse_at(kind, at)),
            MouseOutcome::Ignored,
            "没得滚 → 不重绘"
        );
        assert_eq!(
            app.chat.scroll_position(),
            chat_before,
            "{kind:?} 不许穿到聊天"
        );
        assert_eq!(app.aside_card().unwrap().scroll_top(), None);
    }
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Esc close"), "{text}");
    assert!(!text.contains("· wheel"), "不溢出就不写 wheel:\n{text}");
}

/// 卡片关掉之后：旧矩形先吃掉这一次滚轮（屏幕上卡片还在，没有可滚的东西，也不漏给
/// 聊天），下一帧矩形作废，同一个位置的滚轮回落到聊天。
#[test]
fn test_a_closed_card_releases_the_wheel_back_to_the_chat() {
    let mut app = app_with_scrollable_card();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let geom = app.geometry.aside().expect("the card was drawn");
    let at = (geom.rect.x + 2, geom.rect.y + 2);
    let chat_before = app.chat.scroll_position();

    app.handle_key(key(KeyCode::Esc));
    assert!(app.aside_card().is_none(), "Esc 关掉了卡片");
    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Ignored,
        "还没重画的旧矩形：没有卡片可滚，也不漏给聊天"
    );
    assert_eq!(app.chat.scroll_position(), chat_before);

    draw(&mut app, &mut terminal);
    assert!(app.geometry.aside().is_none(), "卡片没了，命中区跟着作废");
    let chat_before = app.chat.scroll_position();
    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Immediate
    );
    assert_eq!(
        app.chat.scroll_position(),
        chat_before - WHEEL_SCROLL_LINES,
        "旧位置上的滚轮回落到聊天"
    );
}

/// 卡片画不出来（窄终端 / 矮终端）时旧矩形同样失效：滚轮不再属于卡片。
#[test]
fn test_an_undrawable_card_releases_the_wheel_back_to_the_chat() {
    for (width, height) in [(13u16, 24u16), (80, 5)] {
        let mut app = app_with_scrollable_card();
        let mut terminal = test_terminal(80, 24);
        draw(&mut app, &mut terminal);
        let geom = app.geometry.aside().expect("drawn at 80x24");
        let at = (geom.rect.x + 2, geom.rect.y + 2);
        // 先把卡片滚起来：这样下面「卡片没被滚」才不是空断言。
        assert_eq!(
            app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
            MouseOutcome::Immediate
        );
        let pinned = app.aside_card().unwrap().scroll_top().expect("pinned");

        // 终端变成卡片画不出来的尺寸（窄 / 矮）：卡片让位，旧矩形作废。
        let mut terminal = test_terminal(width, height);
        draw(&mut app, &mut terminal);
        assert!(
            app.geometry.aside().is_none(),
            "{width}x{height}: the card is not drawn"
        );
        assert!(app.aside_card().is_some(), "状态还在，只是画不出来");

        // 旧卡片的位置（夹到新屏内）：滚轮归聊天，卡片状态一动不动。
        let inside = (at.0.min(width - 1), at.1.min(height - 1));
        assert!(
            app.geometry.aside_at(inside.0, inside.1).is_none(),
            "{width}x{height}: 旧矩形不再接管"
        );
        let chat_before = app.chat.scroll_position();
        assert!(
            chat_before >= WHEEL_SCROLL_LINES,
            "{width}x{height}: the chat has room to scroll"
        );
        assert_eq!(
            app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, inside)),
            MouseOutcome::Immediate,
            "{width}x{height}: 滚轮归聊天"
        );
        assert_eq!(
            app.chat.scroll_position(),
            chat_before - WHEEL_SCROLL_LINES,
            "{width}x{height}: 聊天真的滚了"
        );
        assert_eq!(
            app.aside_card().unwrap().scroll_top(),
            Some(pinned),
            "{width}x{height}: 卡片没被滚"
        );
    }
}

// ── 帧级的滚动夹紧（`draw` 里那一步）──────────────────

/// 终端变高之后卡片装得下（或钉住的锚点越过新底边）：`draw` 把锚点归一成
/// tail-follow，再变矮回原尺寸也不会「复活」用户早已离开的位置。
///
/// 这条守的是 `draw` 里的 `clamp_scroll` 调用点：`AsideCard` 自己的单测只直接调方法。
#[test]
fn test_a_taller_frame_reclamps_the_pinned_anchor() {
    let mut app = app_with_scrollable_card();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let geom = app.geometry.aside().expect("the card was drawn");
    let at = (geom.rect.x + 2, geom.rect.y + 2);

    // 上滚一格（3 行）：钉在底边以上。
    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Immediate
    );
    assert!(app.aside_card().unwrap().scroll_top().is_some());

    // 终端变高：卡片能装下更多行，旧锚点落到新底边之下 → 归一成 tail-follow。
    let mut tall = test_terminal(80, 60);
    draw(&mut app, &mut tall);
    assert_eq!(
        app.aside_card().unwrap().scroll_top(),
        None,
        "锚点越过新底边 → tail-follow"
    );

    // 再变矮回来：旧锚点不许复活。
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let card = app.aside_card().unwrap();
    assert_eq!(card.scroll_top(), None, "旧位置不复活");
    let body: Vec<String> = card
        .lines(
            crate::ui::aside_card::content_width(geom.rect.width),
            &app.palette(),
        )
        .iter()
        .map(line_text)
        .collect();
    let visible = geom.rect.height as usize - 1;
    let first_body = row_text(terminal.backend().buffer(), geom.rect.y + 1);
    assert_eq!(
        painted(&first_body),
        body[geom.total_lines - visible].trim(),
        "画的是尾部（tail-follow），不是原钉住的那一行"
    );
}

/// `finish` 换成更短的权威全文：`draw` 夹紧之后锚点回到 tail-follow。
#[test]
fn test_a_shorter_answer_reclamps_the_pinned_anchor() {
    let mut app = app_with_scrollable_card();
    let request_id = aside_id(&app);
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let geom = app.geometry.aside().expect("the card was drawn");
    let at = (geom.rect.x + 2, geom.rect.y + 2);
    assert_eq!(
        app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
        MouseOutcome::Immediate
    );
    assert!(app.aside_card().unwrap().scroll_top().is_some());

    app.handle_event(aside_done(&request_id, "short"));
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.aside_card().unwrap().scroll_top(),
        None,
        "短答案装得下 → tail-follow"
    );
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("short"), "新正文画出来了:\n{text}");
}

fn aside_failure(app: &mut App, request_id: &str, message: &str) {
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::AsideFailed {
            request_id: request_id.into(),
            message: message.into(),
        },
    });
}

fn aside_failed(request_id: &str, purpose: &str, message: &str) -> WingEvent {
    WingEvent::AsideFailed {
        purpose: purpose.into(),
        message: message.into(),
        meta: meta(request_id),
    }
}

#[test]
fn pinned_aside_frames_show_the_latest_failure_without_moving_either_window() {
    let question = "Q01\nQ02\nQ03\nQ04\nQ05\nQ06\nQ07\nQ08\nQ09\nQ10";
    for http_first in [false, true] {
        let mut app = app_with_aside(question);
        app.chat.push(ChatCell::UserMessage(tall_chat().into()));
        let request_id = aside_id(&app);
        let mut terminal = test_terminal(80, 24);
        draw(&mut app, &mut terminal);
        let rect = app.geometry.aside().unwrap().rect;
        let at = (rect.x + 2, rect.y + 2);
        let chat_position = app.chat.scroll_position();
        assert!(chat_position > 0);
        for _ in 0..2 {
            assert_eq!(
                app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)),
                MouseOutcome::Immediate
            );
        }
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        let body: Vec<_> = (rect.y + 1..rect.bottom())
            .map(|y| row_text(buf, y))
            .collect();
        assert_eq!(body.len(), 7);
        assert_eq!(painted(&body[0]), "Q: Q01");
        assert_eq!(painted(&body[6]), "Q07");
        assert!(!row_text(buf, rect.y).contains("Failed"));
        assert!(!row_text(buf, rect.y).contains("Cancelled"));

        for http in [http_first, !http_first] {
            let (status, reason) = if http {
                aside_failure(&mut app, &request_id, "Aside cancelled: aside interrupted");
                ("Cancelled", "Aside cancelled: interrupted")
            } else {
                app.handle_event(aside_failed(&request_id, "btw", "model returned no text"));
                ("Failed", "Aside failed: model returned no text")
            };
            draw(&mut app, &mut terminal);
            let buf = terminal.backend().buffer();
            let title = row_text(buf, rect.y);
            assert!(
                title.contains(&format!("BTW ─ {status} ─ Esc close · wheel")),
                "{title}"
            );
            assert_eq!(app.geometry.aside().unwrap().rect, rect);
            assert_eq!(app.aside_card().unwrap().scroll_top(), Some(0));
            assert_eq!(app.chat.scroll_position(), chat_position);
            for (y, expected) in (rect.y + 1..rect.bottom()).zip(&body) {
                assert_eq!(row_text(buf, y), *expected);
            }
            assert_eq!(app.aside_card().unwrap().answer, reason);
        }

        for _ in 0..2 {
            app.handle_mouse(mouse_at(MouseEventKind::ScrollDown, at));
        }
        draw(&mut app, &mut terminal);
        assert_eq!(app.aside_card().unwrap().scroll_top(), None);
        assert_eq!(app.chat.scroll_position(), chat_position);
        let buf = terminal.backend().buffer();
        assert_eq!(
            painted(&row_text(buf, rect.bottom() - 1)),
            app.aside_card().unwrap().answer
        );
    }
}

#[test]
fn aside_failure_titles_follow_card_ownership_and_success() {
    use crate::app::intent::{FetchPayload, FetchResult};

    let mut app = app_with_aside("original question");
    let request_id = aside_id(&app);
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let title_y = app.geometry.aside().unwrap().rect.y;
    let waiting = row_text(terminal.backend().buffer(), title_y);

    aside_failure(&mut app, "other-request", "Aside cancelled: interrupted");
    app.handle_event(aside_failed("other-request", "btw", "interrupted"));
    app.handle_event(aside_failed(&request_id, "dream", "interrupted"));
    draw(&mut app, &mut terminal);
    assert_eq!(row_text(terminal.backend().buffer(), title_y), waiting);

    app.handle_event(aside_failed(&request_id, "btw", "interrupted"));
    draw(&mut app, &mut terminal);
    let rect = app.geometry.aside().unwrap().rect;
    assert!(row_text(terminal.backend().buffer(), rect.y).contains("Cancelled"));

    app.handle_fetch_result(FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::AsideDone {
            request_id: request_id.clone(),
            response: aside_response(&request_id, "authoritative answer"),
        },
    });
    draw(&mut app, &mut terminal);
    let success = frame_text(terminal.backend().buffer());
    assert!(success.contains("authoritative answer"));
    assert!(!success.contains("Cancelled") && !success.contains("Failed"));
    aside_failure(&mut app, &request_id, "Aside failed: late timeout");
    app.handle_event(aside_failed(&request_id, "btw", "interrupted"));
    draw(&mut app, &mut terminal);
    assert_eq!(frame_text(terminal.backend().buffer()), success);

    app.handle_key(key(KeyCode::Esc));
    app.handle_event(aside_failed(&request_id, "btw", "interrupted"));
    aside_failure(&mut app, &request_id, "Aside failed: late timeout");
    draw(&mut app, &mut terminal);
    assert!(app.geometry.aside().is_none());
    assert!(app.try_frontend_command("/btw next question"));
    assert_ne!(aside_id(&app), request_id);
    app.handle_event(aside_failed(&request_id, "btw", "interrupted"));
    aside_failure(&mut app, &request_id, "Aside failed: late timeout");
    draw(&mut app, &mut terminal);
    let next = frame_text(terminal.backend().buffer());
    assert!(next.contains("Waiting for answer…") && next.contains("next question"));
    assert!(!next.contains("Failed") && !next.contains("Cancelled"));
}

#[test]
fn aside_status_fits_the_smallest_frame_and_long_reasons_remain_scrollable() {
    let mut app = app_with_aside("日志检查记录 确认请求是否完成");
    let request_id = aside_id(&app);
    let details: Vec<_> = (1..=30).map(|n| format!("details line {n:02}")).collect();
    let reason = details.join("\n");
    let mut terminal = test_terminal(80, 24);
    for (failure, status) in [("Aside failed", "Failed"), ("Aside cancelled", "Cancelled")] {
        aside_failure(&mut app, &request_id, &format!("{failure}: {reason}"));
        for (width, height, card_width, card_height) in [
            (80, 24, 78, 8),
            (14, 24, 12, 8),
            (14, 8, 12, 1),
            (80, 8, 78, 1),
        ] {
            terminal.backend_mut().resize(width, height);
            draw(&mut app, &mut terminal);
            let rect = app.geometry.aside().unwrap().rect;
            assert_eq!((rect.width, rect.height), (card_width, card_height));
            let title = row_text(terminal.backend().buffer(), rect.y);
            let painted = title.trim();
            assert!(
                painted.contains(status) && painted.starts_with('╭') && painted.ends_with('╮'),
                "{title}"
            );
            if card_width == 12 {
                assert!(!title.contains("BTW") && !title.contains("Esc"), "{title}");
            }
            assert_eq!(title.contains("wheel"), card_width == 78 && card_height > 1);
        }
        terminal.backend_mut().resize(13, 24);
        draw(&mut app, &mut terminal);
        assert!(app.geometry.aside().is_none());
    }

    terminal.backend_mut().resize(80, 24);
    draw(&mut app, &mut terminal);
    let rect = app.geometry.aside().unwrap().rect;
    let at = (rect.x + 2, rect.y + 2);
    let mut seen = std::collections::HashSet::new();
    for _ in 0..=details.len() {
        let buf = terminal.backend().buffer();
        assert!(row_text(buf, rect.y).contains("Cancelled"));
        for y in rect.y + 1..rect.bottom() {
            seen.insert(painted(&row_text(buf, y)).to_owned());
        }
        if app.handle_mouse(mouse_at(MouseEventKind::ScrollUp, at)) != MouseOutcome::Immediate {
            break;
        }
        draw(&mut app, &mut terminal);
    }
    assert_eq!(app.aside_card().unwrap().scroll_top(), Some(0));
    assert!(
        seen.contains("Q: 日 志 检 查 记 录  确 认 请 求 是 否 完 成"),
        "{seen:?}"
    );
    assert!(seen.contains("Aside cancelled: details line 01"));
    for detail in &details[1..] {
        assert!(seen.contains(detail), "missing reason row: {detail}");
    }
}
