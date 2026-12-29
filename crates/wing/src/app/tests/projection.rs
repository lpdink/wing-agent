//! Event projection lane tests — `WingEvent` into chat / turn / status.
//!
//! Moved out of `app/mod.rs` when the lanes moved out of the composition
//! root: the assertions are unchanged, only their file changed.

use super::support::*;
use crate::app::*;
use crate::protocol::AskEndState;
use crate::protocol::AskQuestion;
use crate::protocol::EventMeta;
use crate::protocol::SessionSnapshot;
use crate::protocol::SessionStatus;
use crate::protocol::ToolExecutionTiming;
use crate::protocol::WingEvent;
use crate::shared::panels::ask::AskPanel;
use crate::ui::chat_view::ChatCell;
use crate::ui::input_area::SubmitPayload;
use crate::ui::welcome::SessionFacts;

fn utc_ago(secs: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds(secs)).to_rfc3339()
}

// ── notice events: warn without faking end-of-turn ──

fn notice_event(level: Option<&str>, message: &str) -> WingEvent {
    WingEvent::Notice {
        level: level.unwrap_or("info").to_string(),
        message: message.to_string(),
        attempt: Some(1),
        max_attempts: Some(3),
        retry_in_s: Some(6.0),
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: "r".into(),
        },
    }
}

fn turn_started_event() -> WingEvent {
    WingEvent::TurnStarted {
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: "r".into(),
        },
    }
}

/// The regression: a retry notice must NOT end the turn (the backend is
/// still working on it) — it is a warning cell, not an error cell.
#[test]
fn test_notice_keeps_turn_running_and_renders_warning() {
    let mut app = test_app();
    app.handle_event(turn_started_event());
    let _ = app.drain_intents();
    assert!(app.turn.working, "turn started");

    app.handle_event(notice_event(
        Some("warning"),
        "generate 调用失败 (1/3): TimeoutError: stalled, 6s 后重试",
    ));

    assert!(app.turn.working, "a notice must not finish the turn");
    match app.chat.cells.last().map(|c| c.cell()) {
        Some(ChatCell::WarningMessage(text)) => {
            assert!(text.contains("stalled"), "{text}");
            // 一次性事实只说一遍：消息里已经有 `(1/3)` 与 `6s 后重试`，
            // 前端不再追加 `(attempt 1/3, retrying in 6.0s)`。
            assert_eq!(
                text,
                "generate 调用失败 (1/3): TimeoutError: stalled, 6s 后重试"
            );
            assert!(!text.contains("retrying"), "{text}");
        }
        other => panic!("expected WarningMessage, got {other:?}"),
    }
    // No OSC 9 notification intent (an error would have sent one).
    assert!(
        !app.drain_intents()
            .iter()
            .any(|i| matches!(i, AppIntent::Notify(_))),
        "notice must not raise a desktop notification"
    );
}

#[test]
fn test_notice_missing_level_degrades_to_system_message() {
    let mut app = test_app();
    app.handle_event(notice_event(None, "something happened"));
    assert!(
        matches!(
            app.chat.cells.last().map(|c| c.cell()),
            Some(ChatCell::SystemMessage(text)) if text.contains("something happened")
        ),
        "unknown/missing level must degrade to a plain system message"
    );
    // Also covers an outright unknown level string.
    app.handle_event(notice_event(Some("weird"), "still ok"));
    assert!(matches!(
        app.chat.cells.last().map(|c| c.cell()),
        Some(ChatCell::SystemMessage(_))
    ));
}

#[test]
fn test_notice_without_retry_fields_renders_message_only() {
    let mut app = test_app();
    let warning = WingEvent::Notice {
        level: "warning".into(),
        message: "degraded".into(),
        attempt: None,
        max_attempts: None,
        retry_in_s: None,
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: "r".into(),
        },
    };
    for _ in 0..2 {
        app.handle_event(sync_event(vec![], None, vec![], vec![], None));
        app.handle_event(warning.clone());
    }
    assert_eq!(
        app.chat
            .cells
            .iter()
            .filter(|c| matches!(c.cell(), ChatCell::WarningMessage(_)))
            .count(),
        1,
        "a fresh snapshot replaces the previous subscription warning"
    );
    match app.chat.cells.last().map(|c| c.cell()) {
        Some(ChatCell::WarningMessage(text)) => assert_eq!(text, "degraded"),
        other => panic!("expected WarningMessage, got {other:?}"),
    }
}

/// `error` keeps its "this turn is over" semantics (unchanged by notice).
#[test]
fn test_error_still_finishes_turn() {
    let mut app = test_app();
    app.handle_event(turn_started_event());
    let _ = app.drain_intents();
    app.handle_event(WingEvent::Error {
        message: "boom".into(),
        status_code: 500,
        error_code: None,
        detail: None,
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: "r".into(),
        },
    });
    assert!(!app.turn.working, "error still finishes the turn");
    assert!(matches!(
        app.chat.cells.last().map(|c| c.cell()),
        Some(ChatCell::ErrorMessage(text)) if text == "boom"
    ));
}

fn cell_kinds(app: &App) -> Vec<&'static str> {
    app.chat
        .cells
        .iter()
        .map(|c| match c.cell() {
            ChatCell::UserMessage(_) => "user",
            ChatCell::AssistantMessage(_) => "assistant",
            ChatCell::SystemMessage(_) => "system",
            ChatCell::Thinking(_) => "thinking",
            ChatCell::ToolCall(_) => "tool_call",
            ChatCell::Diff(_) => "diff",
            ChatCell::Ask(_) => "ask",
            ChatCell::Separator => "separator",
            ChatCell::WarningMessage(_) => "warning",
            _ => "other",
        })
        .collect()
}

#[test]
fn test_sync_midturn_restores_working_and_elapsed() {
    // Content in flight (status: working) → working; elapsed from
    // turn_started_at (not recounted from the resume moment).
    let mut app = test_app();
    let uncommitted = serde_json::json!({
        "role": "assistant",
        "content": "partial answer",
    });
    app.handle_event(sync_event(
        vec![serde_json::json!({"role": "user", "content": "hi"})],
        Some(uncommitted),
        vec![],
        vec![],
        Some(utc_ago(5)),
    ));

    assert!(app.turn.working, "mid-turn resume must enter working state");
    let started = app.turn.started_at.expect("started_at set");
    let elapsed = started.elapsed().as_secs();
    assert!(
        (3..=7).contains(&elapsed),
        "elapsed should reflect turn_started_at (~5s), got {elapsed}s"
    );
    // uncommitted rendered via replay_messages (assistant cell present)
    assert!(cell_kinds(&app).contains(&"assistant"));
}

/// The rendered header line of the tool cell with `tool_call_id`.
fn tool_header(app: &App, tool_call_id: &str) -> String {
    let block = app
        .chat
        .cells
        .iter()
        .find_map(|c| match c.cell() {
            ChatCell::ToolCall(b) if b.tool_call_id == tool_call_id => Some(b),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no ToolCall cell for {tool_call_id:?}"));
    block.to_lines(&crate::config::ThemePalette::default(), 10)[0].to_string()
}

/// The mid-execution Bash card of a snapshot fixture.
fn mid_turn_bash_sync(turn_started_ago: i64) -> WingEvent {
    sync_event(
        vec![serde_json::json!({"role": "user", "content": "run it"})],
        Some(serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "tc-bash",
                "name": "Bash",
                "arguments": {"command": "sleep 100", "timeout": 300},
            }],
        })),
        vec![],
        vec![],
        Some(utc_ago(turn_started_ago)),
    )
}

#[test]
fn test_sync_mid_turn_bash_without_execution_fact_omits_timer() {
    let mut app = test_app();
    app.handle_event(mid_turn_bash_sync(837));

    let header = tool_header(&app, "tc-bash");
    assert_eq!(header, "⦁ Bash(sleep 100)");
}

#[test]
fn test_sync_mid_turn_bash_uses_per_call_starts_and_server_duration() {
    let mut app = test_app();
    let mut sync = mid_turn_bash_sync(837);
    let WingEvent::SyncSession(snapshot) = &mut sync else {
        unreachable!();
    };
    let calls = snapshot.uncommitted.as_mut().unwrap()["tool_calls"]
        .as_array_mut()
        .unwrap();
    for (id, command) in [("tc-second", "echo two"), ("tc-unstarted", "echo three")] {
        calls.push(serde_json::json!({
            "id": id, "name": "Bash", "arguments": {"command": command, "timeout": 60},
        }));
    }
    snapshot.tool_execution_timings = [
        (
            "tc-bash".into(),
            ToolExecutionTiming {
                elapsed_ms: 5_000,
                running: true,
                timeout_secs: Some(300.0),
            },
        ),
        (
            "tc-second".into(),
            ToolExecutionTiming {
                elapsed_ms: 12_000,
                running: true,
                timeout_secs: Some(60.0),
            },
        ),
    ]
    .into_iter()
    .collect();
    snapshot.uncommitted_tools.push(serde_json::json!({
        "tool_call_id": "tc-streaming", "tool_name": "Bash",
        "args_fragment": r#"{"command":"echo four","timeout":60}"#,
    }));
    app.handle_event(sync);

    let first = tool_header(&app, "tc-bash");
    assert!(
        first.ends_with(" 5s/300s") || first.ends_with(" 6s/300s"),
        "{first}"
    );
    let second = tool_header(&app, "tc-second");
    assert!(
        second.ends_with(" 12s/60s") || second.ends_with(" 13s/60s"),
        "{second}"
    );
    for id in ["tc-unstarted", "tc-streaming"] {
        let header = tool_header(&app, id);
        assert!(
            !header.contains("/60s") && !header.contains('≤'),
            "{header}"
        );
    }

    app.handle_event(bash_execution_timing("tc-bash", 7_250, false, 300));
    app.handle_event(bash_timing_event(
        "tool_call_result",
        "tc-bash",
        serde_json::json!({"tool_result": "done", "tool_success": true, "duration_ms": 10_000}),
    ));
    assert!(tool_header(&app, "tc-bash").ends_with(" 7s/300s"));
    assert!(tool_header(&app, "tc-second").ends_with("/60s"));
}

fn bash_timing_event(kind: &str, call_id: &str, fields: serde_json::Value) -> WingEvent {
    let mut event = serde_json::json!({
        "type": kind, "session_id": "test-session", "request_id": "r",
        "created_at": "2100-01-01T00:00:00Z", "tool_name": "Bash", "tool_call_id": call_id,
        "tool_args": {"command": "sleep 100", "timeout": 300},
        // Required on every tool_call_result frame — empty = no media.
        "tool_media": [],
    });
    event
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(event).unwrap()
}

fn bash_execution_timing(call_id: &str, elapsed_ms: u64, running: bool, timeout: u64) -> WingEvent {
    bash_timing_event(
        "tool_execution_timing",
        call_id,
        serde_json::json!({
            "timing": {"elapsed_ms": elapsed_ms, "running": running, "timeout_secs": timeout},
        }),
    )
}

#[test]
fn test_live_bash_only_uses_process_timing() {
    let mut app = test_app();
    app.handle_event(bash_timing_event(
        "tool_call",
        "tc-denied",
        serde_json::json!({}),
    ));
    assert_eq!(tool_header(&app, "tc-denied"), "⦁ Bash(sleep 100)");
    app.handle_event(bash_timing_event(
        "tool_call_result",
        "tc-denied",
        serde_json::json!({
            "tool_result": "Command rejected by user.", "tool_success": false, "duration_ms": 2_000,
        }),
    ));
    assert_eq!(tool_header(&app, "tc-denied"), "⦁ Bash(sleep 100)");

    app.handle_event(bash_timing_event(
        "tool_call",
        "tc-live",
        serde_json::json!({}),
    ));
    // The server's wall clock is far ahead. The elapsed baseline and effective
    // budget come from the execution update, independent of event timestamps and tool args.
    app.handle_event(bash_execution_timing("tc-live", 12_000, true, 15));
    let header = tool_header(&app, "tc-live");
    assert!(
        header.ends_with(" 12s/15s") || header.ends_with(" 13s/15s"),
        "{header}"
    );
    app.handle_event(bash_timing_event(
        "tool_call_result",
        "tc-live",
        serde_json::json!({
            "tool_result": "Tool call interrupted by user.", "tool_success": false,
        }),
    ));
    assert_eq!(tool_header(&app, "tc-live"), "⦁ Bash(sleep 100)");
}

/// #108: turn end (Done / Interrupted) drops the timer of a Bash card whose
/// result never arrived — `finish_turn` → `discard_pending_bash_timers`
/// wiring, the app-level counterpart of the `ChatView` unit test. The value
/// at turn end is "execution start → turn end": the completion instant is
/// unknown, so no duration may be displayed.
#[test]
fn test_turn_end_drops_bash_timer_without_result() {
    let bash_call = |app: &mut App| {
        app.handle_event(WingEvent::ToolCall {
            tool_name: "Bash".into(),
            tool_args: serde_json::json!({"command": "sleep 100", "timeout": 300}),
            tool_call_id: "tc-no-result".into(),
            meta: event_meta(),
        });
        app.handle_event(bash_execution_timing("tc-no-result", 3_000, true, 300));
    };
    let assert_dropped = |app: &App, when: &str| {
        let header = tool_header(app, "tc-no-result");
        assert!(
            !header.contains("s/") && !header.contains('≤'),
            "no timer survives {when}: {header}"
        );
        assert!(header.contains("sleep 100"), "card intact: {header}");
    };

    // Done: the turn finished while the result event never showed up.
    let mut app = test_app();
    bash_call(&mut app);
    assert!(
        tool_header(&app, "tc-no-result").contains("/300s"),
        "the live timer is running before the turn ends"
    );
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert_dropped(&app, "Done");

    // Interrupted: same wiring.
    let mut app = test_app();
    bash_call(&mut app);
    app.handle_event(WingEvent::Interrupted {
        dropped_request_ids: Vec::new(),
        meta: event_meta(),
    });
    assert_dropped(&app, "Interrupted");
}

#[test]
fn test_sync_working_status_with_empty_projections_restores_working() {
    // The regression: the turn is in flight but nothing is finalized yet (first LLM call still in flight
    // or exactly at a round boundary). `uncommitted` / `uncommitted_tools` are empty in *both* phases, yet
    // the snapshot says `working`; taking "empty projection" for "idle" left the spinner / title off.
    let mut app = test_app();
    let _ = app.drain_intents();
    app.handle_event(sync_event_with_status(
        SessionStatus::Working,
        vec![serde_json::json!({"role": "user", "content": "hi"})],
        None,
        vec![],
        vec![],
        Some(utc_ago(5)),
    ));

    assert!(
        app.turn.working,
        "a working status must enter working state even with empty projections"
    );
    let started = app.turn.started_at.expect("started_at set");
    let elapsed = started.elapsed().as_secs();
    assert!(
        (3..=7).contains(&elapsed),
        "elapsed should reflect turn_started_at (~5s), got {elapsed}s"
    );
    // The terminal title switched to the working frame (spinner glyph + wing).
    let title = app.drain_intents().into_iter().find_map(|i| match i {
        AppIntent::SetTitle(t) => Some(t),
        _ => None,
    });
    let title = title.expect("working resume sets the title");
    assert!(
        title.starts_with('⠋') && title.ends_with("wing"),
        "title should carry a spinner frame, got: {title}"
    );
}

#[test]
fn test_sync_waiting_status_restores_working() {
    // A pending ask: the turn is in flight, blocked on user input. Live parity
    // — the live path keeps the spinner up while the ask panel is open.
    let mut app = test_app();
    app.handle_event(sync_event_with_status(
        SessionStatus::Waiting,
        vec![],
        None,
        vec![],
        vec![],
        Some(utc_ago(2)),
    ));

    assert!(app.turn.working, "waiting is a turn in flight");
}

#[test]
fn test_sync_idle_status_beats_content_presence() {
    // The status is authoritative: a snapshot that says `idle` must not enter
    // working just because a projection is present (the content is still
    // replayed — it is the *turn state* that follows the status).
    let mut app = test_app();
    app.handle_event(sync_event_with_status(
        SessionStatus::Idle,
        vec![],
        Some(serde_json::json!({"role": "assistant", "content": "committed elsewhere"})),
        vec![],
        vec![],
        None,
    ));

    assert!(!app.turn.working, "idle status wins over content presence");
    assert!(app.turn.started_at.is_none());
    assert!(
        cell_kinds(&app).contains(&"assistant"),
        "content still replays"
    );
}

#[test]
fn test_sync_idle_status_clears_the_previous_turns_working_state() {
    // The mirror image of the regression: a full view replacement under a running turn (session switch /
    // reconnect) with an idle snapshot. The previous session's `Done` never arrives (foreign-session
    // events are filtered), so the snapshot has to clear spinner / elapsed / title.
    let mut app = test_app();
    app.handle_event(turn_started_event());
    assert!(app.turn.working, "turn started");
    let _ = app.drain_intents();

    app.handle_event(sync_event_with_status(
        SessionStatus::Idle,
        vec![],
        None,
        vec![],
        vec![],
        None,
    ));

    assert!(!app.turn.working, "idle snapshot must clear working state");
    assert!(app.turn.started_at.is_none(), "elapsed anchor cleared");
    let title = app.drain_intents().into_iter().find_map(|i| match i {
        AppIntent::SetTitle(t) => Some(t),
        _ => None,
    });
    assert_eq!(
        title.as_deref(),
        Some("☾ wing"),
        "title must go back to idle"
    );
}

#[test]
fn test_sync_titles_use_the_new_sessions_workdir() {
    // The title carries the workdir suffix: when a sync restates the turn state it must be the *new*
    // session's label — the metadata travels in the same snapshot and is restored before the title is
    // composed (an idle sync has no spinner tick to self-correct on).
    let mut app = test_app();
    app.handle_event(turn_started_event());
    let _ = app.drain_intents();

    let mut sync = sync_event_with_status(SessionStatus::Idle, vec![], None, vec![], vec![], None);
    if let WingEvent::SyncSession(SessionSnapshot { agent, .. }) = &mut sync {
        *agent = Some(Box::new(crate::protocol::AgentInfo {
            model_name: "test-model".into(),
            model_id: None,
            system_prompt: None,
            tools: vec![],
            skills: vec![],
            rules: vec![],
            workspace: Some("/home/me/other-project".into()),
            provider_name: None,
            model_display_name: None,
        }));
    }
    app.handle_event(sync);

    let title = app
        .drain_intents()
        .into_iter()
        .find_map(|i| match i {
            AppIntent::SetTitle(t) => Some(t),
            _ => None,
        })
        .expect("idle title restored");
    assert_eq!(
        title, "☾ wing [other-project]",
        "title must use the new session's workdir"
    );
    assert_eq!(
        app.status.workdir.as_deref(),
        Some("/home/me/other-project"),
        "the snapshot's metadata is restored"
    );
}

#[test]
fn test_sync_uncommitted_tools_alone_restores_working() {
    // uncommitted_tools non-empty (args still streaming) → working too.
    let mut app = test_app();
    app.handle_event(sync_event(
        vec![],
        None,
        vec![serde_json::json!({
            "tool_call_id": "tc-1",
            "tool_name": "Bash",
            "args_fragment": "{\"command\": \"sl",
        })],
        vec![],
        Some(utc_ago(2)),
    ));
    assert!(app.turn.working);
    // The streaming tool cell was built via the live ToolCallStream branch.
    assert!(cell_kinds(&app).contains(&"tool_call"));
}

#[test]
fn test_sync_idle_session_not_working() {
    // 6.13: idle session (no uncommitted, no tools) → stays idle.
    let mut app = test_app();
    app.handle_event(sync_event(
        vec![serde_json::json!({"role": "user", "content": "done earlier"})],
        None,
        vec![],
        vec![],
        None,
    ));
    assert!(
        !app.turn.working,
        "idle resume must NOT enter working state"
    );
    assert!(app.turn.started_at.is_none());
}

/// sync_event with an AgentInfo attached (session-facts source).
fn sync_event_with_agent(
    agent: Option<crate::protocol::AgentInfo>,
    messages: Vec<serde_json::Value>,
) -> WingEvent {
    let mut ev = sync_event(messages, None, vec![], vec![], None);
    if let WingEvent::SyncSession(SessionSnapshot {
        agent: agent_slot, ..
    }) = &mut ev
    {
        *agent_slot = agent.map(Box::new);
    }
    ev
}

#[test]
fn test_sync_feeds_the_nameplate_instead_of_pushing_a_banner_cell() {
    // The loaded-skills/rules summary is *session environment*, not a message:
    // it lands in the welcome nameplate's right column (counts from AgentInfo,
    // details left to /skills) — the transcript starts with real content.
    let mut app = test_app();
    let agent = crate::protocol::AgentInfo {
        model_name: "test-model".into(),
        model_id: None,
        system_prompt: None,
        tools: vec![],
        skills: vec!["pdf".into(), "webapp".into()],
        rules: vec!["AGENTS.md".into()],
        workspace: None,
        provider_name: None,
        model_display_name: None,
    };
    app.handle_event(sync_event_with_agent(
        Some(agent),
        vec![serde_json::json!({"role": "user", "content": "hi"})],
    ));

    assert_eq!(
        app.session_facts,
        Some(SessionFacts {
            skills: 2,
            rules: 1
        }),
        "counts ride the snapshot into the nameplate"
    );
    assert!(
        !cell_kinds(&app).contains(&"system"),
        "facts are not a chat cell: {:?}",
        cell_kinds(&app)
    );
    // Replay content is the first thing in the transcript.
    assert_eq!(cell_kinds(&app).first(), Some(&"user"));
}

#[test]
fn test_sync_without_agent_clears_the_facts() {
    // agent: None (no snapshot yet) → no facts line in the nameplate.
    let mut app = test_app();
    app.session_facts = Some(SessionFacts {
        skills: 2,
        rules: 1,
    });
    app.handle_event(sync_event_with_agent(
        None,
        vec![serde_json::json!({"role": "user", "content": "hi"})],
    ));
    assert_eq!(
        app.session_facts, None,
        "a snapshot without agent info clears"
    );
    assert!(!cell_kinds(&app).contains(&"system"));
}

#[test]
fn test_sync_restores_model_display_name() {
    // The snapshot's agent carries the declared display label: the status bar
    // renders it, while `model` keeps the call name (identity).
    let mut app = test_app();
    let agent = crate::protocol::AgentInfo {
        model_name: "dfmodel-2026".into(),
        model_id: Some("ds-flash".into()),
        system_prompt: None,
        tools: vec![],
        skills: vec![],
        rules: vec![],
        workspace: None,
        provider_name: Some("qoder".into()),
        model_display_name: Some("DeepSeek-Flash".into()),
    };
    app.handle_event(sync_event_with_agent(Some(agent), vec![]));
    assert_eq!(app.status.model, "dfmodel-2026");
    assert_eq!(app.status.model_id.as_deref(), Some("ds-flash"));
    assert_eq!(
        app.status.model_display_name.as_deref(),
        Some("DeepSeek-Flash")
    );
    assert_eq!(app.status.model_label(), "DeepSeek-Flash");
    assert_eq!(app.status.provider.as_deref(), Some("qoder"));
}

#[test]
fn test_session_state_changed_prefers_display_name_and_tolerates_absent() {
    let mut app = test_app();
    let meta = || crate::protocol::EventMeta {
        created_at: "2026-01-01T00:00:00+00:00".into(),
        session_id: Some("test-session".into()),
        request_id: "r".into(),
    };

    // New gateway: label travels with the model.
    app.handle_event(WingEvent::SessionStateChanged {
        model: Some("dfmodel-2026".into()),
        model_id: Some("ds-flash".into()),
        provider_name: Some("qoder".into()),
        model_display_name: Some("DeepSeek-Flash".into()),
        thinking: None,
        reasoning_effort: None,
        yolo: None,
        title: None,
        agent: None,
        meta: meta(),
    });
    assert_eq!(app.status.model_label(), "DeepSeek-Flash");

    // Undeclared model: model changes, label resets to the call
    // name (a stale label must not describe the new model).
    app.handle_event(WingEvent::SessionStateChanged {
        model: Some("plain-model".into()),
        model_id: None,
        provider_name: None,
        model_display_name: None,
        thinking: Some(true),
        reasoning_effort: None,
        yolo: None,
        title: None,
        agent: None,
        meta: meta(),
    });
    assert_eq!(app.status.model, "plain-model");
    assert_eq!(app.status.model_display_name, None);
    assert_eq!(app.status.model_label(), "plain-model");
    assert!(app.status.thinking);

    // Model untouched (e.g. yolo toggle): the label stays with its model.
    app.handle_event(WingEvent::SessionStateChanged {
        model: None,
        model_id: None,
        provider_name: None,
        model_display_name: None,
        thinking: None,
        reasoning_effort: None,
        yolo: Some(true),
        title: None,
        agent: None,
        meta: meta(),
    });
    assert_eq!(app.status.model, "plain-model");
    assert!(app.status.yolo);
}

#[test]
fn test_session_state_changed_falls_back_to_the_local_label_when_omitted() {
    // `/api/models` already ships the declared label, but an event may arrive without it. The label the
    // user has already seen must not be dropped to the raw call name just because this frame cannot carry
    // it — and no label may be invented for models the snapshot does not know.
    let mut app = test_app();
    app.status.provider = Some("qoder".into());
    app.model_sources = vec![model_group_with_labels(
        "qoder",
        &["dfmodel"],
        &[("dfmodel", "DeepSeek-Flash")],
    )];
    let meta = crate::protocol::EventMeta {
        created_at: "2026-01-01T00:00:00+00:00".into(),
        session_id: Some("test-session".into()),
        request_id: "r".into(),
    };

    app.handle_event(WingEvent::SessionStateChanged {
        model: Some("dfmodel".into()),
        model_id: Some("dfmodel".into()),
        provider_name: Some("qoder".into()),
        model_display_name: None,
        thinking: None,
        reasoning_effort: None,
        yolo: None,
        title: None,
        agent: None,
        meta: meta.clone(),
    });
    assert_eq!(app.status.model, "dfmodel");
    assert_eq!(
        app.status.model_display_name.as_deref(),
        Some("DeepSeek-Flash"),
        "a known label must survive a gateway that cannot ship it"
    );

    // The local snapshot has nothing for this model → no invented label.
    app.handle_event(WingEvent::SessionStateChanged {
        model: Some("mystery".into()),
        model_id: Some("mystery-id".into()),
        provider_name: None,
        model_display_name: None,
        thinking: None,
        reasoning_effort: None,
        yolo: None,
        title: None,
        agent: None,
        meta,
    });
    assert_eq!(app.status.model_display_name, None);
}

#[test]
fn test_sync_clock_skew_clamps_elapsed() {
    // 6.13: turn_started_at in the future (clock skew) → clamp to ~zero,
    // no panic / wrap-around to a huge value.
    let mut app = test_app();
    app.handle_event(sync_event(
        vec![],
        Some(serde_json::json!({"role": "assistant", "content": "x"})),
        vec![],
        vec![],
        Some(utc_ago(-3600)), // 1h in the future
    ));
    assert!(app.turn.working);
    let started = app.turn.started_at.expect("started_at set");
    assert!(
        started.elapsed().as_secs() < 2,
        "future timestamp must clamp elapsed to ~0, not wrap"
    );
}

#[test]
fn test_sync_clears_stale_ask_panels_before_replay() {
    // Reconnect / session switch while an ask is pending: the live-registered panel must be cleared before
    // the replayed pending ask re-registers — otherwise the deque holds a duplicate and a later answer pops
    // the stale front entry (routed to a dead tool_call_id, swallowing the next ask's answer).
    let mut app = test_app();
    // Simulate a live ask registered before the disconnect.
    app.ask_panels.push_back(AskPanel::new(
        "ask-live".into(),
        vec![AskQuestion {
            id: "q0".into(),
            question: "old session question?".into(),
            header: String::new(),
            multi_select: false,
            options: vec![],
        }],
    ));
    // Re-sync: the still-pending ask is replayed (backend filter keeps
    // it) and re-registered.
    let events = vec![serde_json::json!({
        "type": "ask",
        "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
        "tool_call_id": "ask-live",
        "questions": [{"id": "q1", "question": "proceed?",
                       "options": [{"label": "y"}, {"label": "n"}]}],
    })];
    app.handle_event(sync_event(vec![], None, vec![], events, None));
    assert_eq!(
        app.ask_panels.len(),
        1,
        "replayed ask must be the only registered panel"
    );
    assert_eq!(app.ask_panels[0].tool_call_id, "ask-live");
    // And the replayed payload is the one registered (fresh question).
    assert_eq!(app.ask_panels[0].questions[0].id, "q1");
}

#[test]
fn test_sync_diff_anchors_to_uncommitted_tool_call() {
    // (P1-1 regression lock): the tool_use that produced a diff is a *finalized* block → it is in the
    // uncommitted projection → replayed (step 2) before events (step 4) → the diff anchors AFTER its
    // ToolCall cell, not at the tail.
    let mut app = test_app();
    let uncommitted = serde_json::json!({
        "role": "assistant",
        "content": "",
        "tool_calls": [{"id": "tc-edit", "name": "Edit", "arguments": {"path": "main.rs"}}],
    });
    let events = vec![serde_json::json!({
        "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
        "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
        "path": "main.rs",
        "old_text": null,
        "new_text": "fn main() {}",
        "tool_call_id": "tc-edit",
    })];
    app.handle_event(sync_event(
        vec![serde_json::json!({"role": "user", "content": "edit it"})],
        Some(uncommitted),
        vec![],
        events,
        Some(utc_ago(1)),
    ));
    // Order: user → ToolCall(from uncommitted) → Diff(anchored, not tail-appended
    // — here tail and anchored coincide, so assert the adjacency explicitly).
    let kinds = cell_kinds(&app);
    assert_eq!(kinds, vec!["user", "tool_call", "diff"]);
}

#[test]
fn test_direct_diff_event_renders_window_with_absolute_lines() {
    // The live `diff_content` branch consumes the windowed payload the
    // same way replay does: window rows verbatim, absolute gutter numbers.
    let mut app = test_app();
    app.handle_event(WingEvent::DiffContent {
        path: "main.rs".into(),
        old_text: Some("line 7\nline 8\nline 9\nline 10\nline 11".into()),
        new_text: "line 7\nline 8\nline 9\nLINE TEN\nline 11".into(),
        old_start_line: 7,
        new_start_line: 7,
        tool_call_id: "tc-edit".into(),
        meta: crate::protocol::EventMeta {
            created_at: "2026-01-01T00:00:00".into(),
            session_id: None,
            request_id: "r1".into(),
        },
    });

    let ChatCell::Diff(diff) = app.chat.cells[0].cell() else {
        panic!("expected a Diff cell");
    };
    assert_eq!((diff.old_start_line, diff.new_start_line), (7, 7));
    let text: String = diff
        .to_lines(&crate::config::ThemePalette::default(), 80)
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("@@ -7,5 +7,5 @@"), "{text}");
    assert!(text.contains("    7   7 │   line 7"), "{text}");
    assert!(text.contains("       10 │ + LINE TEN"), "{text}");
}

#[test]
fn test_direct_diff_event_repeats_anchor_under_one_tool_call() {
    // `replace_all` sends one event per match position with the same
    // tool_call_id: each lands after its ToolCall (and after the previous
    // diff sibling), preserving emission order.
    let mut app = test_app();
    app.handle_event(WingEvent::ToolCall {
        tool_name: "Edit".into(),
        tool_args: serde_json::json!({"path": "f.txt"}),
        tool_call_id: "tc-all".into(),
        meta: crate::protocol::EventMeta {
            created_at: "2026-01-01T00:00:00".into(),
            session_id: None,
            request_id: "r0".into(),
        },
    });
    for (i, line) in [10usize, 20, 30].into_iter().enumerate() {
        app.handle_event(WingEvent::DiffContent {
            path: "f.txt".into(),
            old_text: Some(format!("old {i}")),
            new_text: format!("NEW {i}"),
            old_start_line: line,
            new_start_line: line,
            tool_call_id: "tc-all".into(),
            meta: crate::protocol::EventMeta {
                created_at: "2026-01-01T00:00:00".into(),
                session_id: None,
                request_id: format!("r{}", i + 1),
            },
        });
    }

    assert_eq!(cell_kinds(&app), vec!["tool_call", "diff", "diff", "diff"]);
    let starts: Vec<usize> = app
        .chat
        .cells
        .iter()
        .filter_map(|c| match c.cell() {
            ChatCell::Diff(d) => Some(d.old_start_line),
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![10, 20, 30]);
}

#[test]
fn test_sync_three_segment_mixed_order() {
    // 6.12: messages → uncommitted → events across a multi-round turn.
    // Committed round (messages) renders first; the in-progress round
    // (uncommitted) next; diffs anchor to whichever ToolCall they belong to.
    let mut app = test_app();
    let messages = vec![
        serde_json::json!({"role": "user", "content": "do two edits"}),
        serde_json::json!({
            "role": "assistant", "content": "",
            "tool_calls": [{"id": "tc-a", "name": "Edit", "arguments": {"path": "a"}}],
        }),
        serde_json::json!({"role": "tool", "tool_call_id": "tc-a", "content": "ok"}),
    ];
    let uncommitted = serde_json::json!({
        "role": "assistant", "content": "",
        "tool_calls": [{"id": "tc-b", "name": "Edit", "arguments": {"path": "b"}}],
    });
    // events in chain order: diff for the committed tc-a AND the in-progress tc-b
    let events = vec![
        serde_json::json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1, "path": "b", "old_text": null,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "new_text": "B", "tool_call_id": "tc-b",
        }),
        serde_json::json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1, "path": "a", "old_text": null,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "new_text": "A", "tool_call_id": "tc-a",
        }),
    ];
    app.handle_event(sync_event(
        messages,
        Some(uncommitted),
        vec![],
        events,
        Some(utc_ago(1)),
    ));
    // Each diff lands directly after its own ToolCall regardless of event order.
    let kinds = cell_kinds(&app);
    assert_eq!(
        kinds,
        vec!["user", "tool_call", "diff", "tool_call", "diff"]
    );
}

#[test]
fn test_replay_matches_live_cell_sequence_across_two_rounds() {
    // Live-vs-replay parity for the common shape: two rounds that each announce their tool calls in text.
    // The TUI's own tests above assert the replay sequence; this one drives the *live* handlers as well, so
    // a drift in the shared `push` rule (separator placement included) cannot slip through.
    let meta = crate::protocol::EventMeta {
        created_at: "2026-01-01T00:00:00".into(),
        session_id: None,
        request_id: "r".into(),
    };

    let mut live = test_app();
    live.handle_event(WingEvent::Reasoning {
        content: "turn one".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::Text {
        content: "Listing the directory.".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::ToolCall {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "ls"}),
        tool_call_id: "tc-ls".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::ToolCallResult {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "ls"}),
        tool_call_id: "tc-ls".into(),
        tool_result: "a.txt".into(),
        tool_success: true,
        model: "test-model".into(),
        tool_media: Vec::new(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::Reasoning {
        content: "turn two".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::Text {
        content: "Now reading a.txt.".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::ToolCall {
        tool_name: "Read".into(),
        tool_args: serde_json::json!({"path": "a.txt"}),
        tool_call_id: "tc-read".into(),
        meta,
    });

    let mut replayed = test_app();
    replayed.handle_event(sync_event(
        vec![
            serde_json::json!({
                "role": "assistant",
                "content": "Listing the directory.",
                "reasoning_content": "turn one",
                "tool_calls": [{"id": "tc-ls", "name": "Bash", "arguments": {"command": "ls"}}],
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "tc-ls", "content": "a.txt"}),
            serde_json::json!({
                "role": "assistant",
                "content": "Now reading a.txt.",
                "reasoning_content": "turn two",
                "tool_calls": [{"id": "tc-read", "name": "Read", "arguments": {"path": "a.txt"}}],
            }),
        ],
        None,
        vec![],
        vec![],
        None,
    ));

    assert_eq!(
        cell_kinds(&live),
        vec![
            "thinking",
            "assistant",
            "tool_call",
            "separator", // turn boundary
            "thinking",
            "assistant",
            "tool_call",
        ]
    );
    assert_eq!(cell_kinds(&replayed), cell_kinds(&live));
}

#[test]
fn test_replay_matches_live_cell_sequence_after_an_anchored_diff() {
    // Replay ≠ live parity for the diff case: resume runs the message pass (and its ReAct separator) before
    // the events pass anchors the diff, so the separator is born where live — the diff already sitting on
    // the tool card when the next round's text arrives — never grows one.
    let meta = crate::protocol::EventMeta {
        created_at: "2026-01-01T00:00:00".into(),
        session_id: None,
        request_id: "r".into(),
    };

    // Live: tool call → its diff → the next round's reasoning + text.
    let mut live = test_app();
    live.handle_event(WingEvent::ToolCall {
        tool_name: "Edit".into(),
        tool_args: serde_json::json!({"path": "a.rs"}),
        tool_call_id: "tc-edit".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::DiffContent {
        path: "a.rs".into(),
        old_text: Some("old".into()),
        new_text: "new".into(),
        old_start_line: 1,
        new_start_line: 1,
        tool_call_id: "tc-edit".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::Reasoning {
        content: "turn two".into(),
        meta: meta.clone(),
    });
    live.handle_event(WingEvent::Text {
        content: "Now verify.".into(),
        meta,
    });

    // Replay: the same conversation through SyncSession.
    let mut replayed = test_app();
    replayed.handle_event(sync_event(
        vec![
            serde_json::json!({
                "role": "assistant", "content": "",
                "tool_calls": [{"id": "tc-edit", "name": "Edit", "arguments": {"path": "a.rs"}}],
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "tc-edit", "content": "ok"}),
            serde_json::json!({
                "role": "assistant",
                "content": "Now verify.",
                "reasoning_content": "turn two",
            }),
        ],
        None,
        vec![],
        vec![serde_json::json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1, "path": "a.rs", "old_text": "old",
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "new_text": "new", "tool_call_id": "tc-edit",
        })],
        None,
    ));

    assert_eq!(
        cell_kinds(&live),
        vec!["tool_call", "diff", "thinking", "assistant"]
    );
    assert_eq!(cell_kinds(&replayed), cell_kinds(&live));
}

#[test]
fn test_sync_replays_pending_ask_answerable() {
    // 6.14: a pending ask replays as an Ask cell AND registers the reply
    // panel, so the user can answer it (resolves the backend waiter).
    use crossterm::event::KeyCode;

    let mut app = test_app();
    let events = vec![serde_json::json!({
        "type": "ask",
        "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
        "tool_call_id": "ask-1",
        "questions": [{"id": "q1", "question": "proceed?", "options": [{"label": "y"}, {"label": "n"}]}],
    })];
    app.handle_event(sync_event(vec![], None, vec![], events, None));

    assert_eq!(cell_kinds(&app), ["ask"]);
    // Answerable: the panel is registered with the right id, its options read
    // from the wire.
    assert_eq!(app.ask_panels.len(), 1);
    let panel = &app.ask_panels[0];
    assert_eq!(panel.tool_call_id, "ask-1");
    assert_eq!(panel.questions.len(), 1);
    assert_eq!(panel.questions[0].question, "proceed?");
    assert_eq!(panel.questions[0].options.len(), 2);
    // The placeholder says the app is waiting for an answer above.
    assert_eq!(app.input.placeholder, "Answering above · Esc to interrupt");

    // Answer it through the keys: commit the first option, then Submit — the
    // reply goes out addressed by the replayed tool_call_id (same channel as
    // the live path).
    app.handle_key(key(KeyCode::Enter)); // commit "y" + advance to confirm
    app.handle_key(key(KeyCode::Enter)); // Submit
    let sent = app.drain_intents().into_iter().find_map(|i| match i {
        AppIntent::SendMessage {
            content,
            tool_call_id,
            ..
        } => Some((content, tool_call_id)),
        _ => None,
    });
    assert_eq!(sent, Some(("q1: y".to_string(), Some("ask-1".into()))));
    assert!(app.ask_panels.is_empty(), "panel popped after answering");
}

#[test]
fn test_live_ask_event_renders_and_registers_a_panel() {
    // The live `WingEvent::Ask` branch builds the panel through the same entry
    // as replay: the questions shape → a registered, answerable panel.
    let mut app = test_app();
    app.handle_event(WingEvent::Ask {
        tool_call_id: "ask-live".into(),
        questions: vec![AskQuestion {
            id: "q1".into(),
            header: "H".into(),
            question: "proceed?".into(),
            multi_select: false,
            options: vec![
                crate::protocol::AskOption {
                    label: "y".into(),
                    description: String::new(),
                },
                crate::protocol::AskOption {
                    label: "n".into(),
                    description: String::new(),
                },
            ],
        }],
        meta: event_meta(),
    });

    assert!(cell_kinds(&app).contains(&"ask"), "ask cell rendered");
    assert_eq!(app.ask_panels.len(), 1);
    assert_eq!(app.ask_panels[0].tool_call_id, "ask-live");
    assert_eq!(app.ask_panels[0].questions[0].options.len(), 2);
}

#[test]
fn an_ask_without_questions_is_answered_cancelled() {
    // Nothing to answer: an empty form would take the keyboard and reply with an
    // empty string (invalid option → the backend re-asks). Answering cancelled
    // resolves the waiter, so the turn cannot hang until the feedback timeout.
    use crate::shared::panels::ask::ASK_CANCEL_CONTENT;

    let mut app = test_app();
    app.handle_event(WingEvent::Ask {
        tool_call_id: "ask-empty".into(),
        questions: Vec::new(),
        meta: event_meta(),
    });
    assert!(app.ask_panels.is_empty(), "no panel, no keyboard takeover");
    assert_eq!(app.modal_owner(), None);
    assert!(!cell_kinds(&app).contains(&"ask"), "nothing rendered");
    assert!(
        matches!(
            app.chat.cells.last().map(|c| c.cell()),
            Some(ChatCell::WarningMessage(text)) if text.contains("without questions")
        ),
        "the user is told why the ask was not shown"
    );
    let sent = app
        .drain_intents()
        .into_iter()
        .find_map(|intent| match intent {
            AppIntent::SendMessage {
                content,
                tool_call_id,
                ..
            } => Some((content, tool_call_id)),
            _ => None,
        });
    assert_eq!(
        sent,
        Some((ASK_CANCEL_CONTENT.to_string(), Some("ask-empty".into()))),
        "the waiter is resolved with the cancel sentinel"
    );
}

#[test]
fn test_sync_replays_a_pending_ask_as_an_answerable_panel() {
    // A pending ask arrives again on resume; replay builds the same panel the
    // live path does, so the card is answerable through the same channel.
    let mut app = test_app();
    let events = vec![serde_json::json!({
        "type": "ask",
        "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
        "tool_call_id": "ask-2",
        "questions": [{
            "id": "q1",
            "question": "dangerous, proceed?",
            "options": [{"label": "yes"}, {"label": "no"}],
        }],
    })];
    app.handle_event(sync_event(vec![], None, vec![], events, None));
    assert!(matches!(app.chat.cells[0].cell(), ChatCell::Ask(_)));
    assert_eq!(app.ask_panels.len(), 1);
    let panel = &app.ask_panels[0];
    assert_eq!(panel.tool_call_id, "ask-2");
    assert_eq!(panel.questions.len(), 1);
    assert_eq!(panel.questions[0].question, "dangerous, proceed?");
    assert_eq!(panel.questions[0].options[0].label, "yes");
}

fn event_meta() -> crate::protocol::EventMeta {
    crate::protocol::EventMeta {
        created_at: "2025-01-01T00:00:00".into(),
        session_id: Some("test-session".into()),
        request_id: "evt-req".into(),
    }
}

fn accepted_event(origin_request_id: &str) -> WingEvent {
    WingEvent::UserMessageAccepted {
        content: String::new(),
        origin_request_id: origin_request_id.into(),
        sender: None,
        origin_session_id: None,
        meta: event_meta(),
    }
}

#[test]
fn test_accepted_event_settles_the_local_send_without_touching_the_transcript() {
    // Acceptance is transport bookkeeping. The bubble moves on
    // `user_message_queued` / `user_message_committed` — an accepted event
    // alone never turns a local echo into history.
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));
    let pending_id = app.chat.pending[0].request_id.clone();
    app.drain_intents();

    app.handle_event(accepted_event(&pending_id));

    assert_eq!(app.chat.pending.len(), 1, "the echo stays queued");
    assert!(app.chat.cells.is_empty(), "nothing was committed");
}

#[test]
fn test_accepted_event_unknown_id_ignored() {
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));
    app.drain_intents();

    app.handle_event(accepted_event("someone-elses-id"));

    // Not ours (another client's request id) — nothing changes.
    assert_eq!(app.chat.pending.len(), 1);
    assert!(app.chat.cells.is_empty());
}

#[test]
fn test_done_leaves_the_pending_queue_alone() {
    // The queue is settled by its own events (`queued` / `committed` /
    // `dropped` / `interrupted`): a turn ending says nothing about whether an
    // input reached the model, so `done` must not promote anything.
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));
    app.drain_intents();

    app.handle_event(WingEvent::Done { meta: event_meta() });

    assert_eq!(app.chat.pending.len(), 1, "still queued");
    assert!(app.chat.cells.is_empty(), "nothing entered history");
}

/// 服务端拒绝：`error` 帧带回**客户端的 `request_id`** 时，命中的
/// pending 条目从队列取回、内容还给草稿；绝不能被随后 `done` 的兜底晋升成「已发送」。
#[test]
fn test_rejected_send_returns_to_the_draft_and_is_never_promoted() {
    let mut app = test_app();
    let picture = crate::util::image_compress::CompressedImage {
        bytes: vec![0xFF; 16],
        width: 8,
        height: 8,
    };
    app.submit_message(SubmitPayload {
        text: "看这张".into(),
        images: vec![crate::ui::input_area::ImagePayload {
            image: picture,
            label: "[Image #1 8×8 16B]".into(),
        }],
    });
    let pending_id = app.chat.pending[0].request_id.clone();
    app.drain_intents();

    app.handle_event(WingEvent::Error {
        message: "invalid media ref".into(),
        status_code: 400,
        error_code: None,
        detail: None,
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: pending_id,
        },
    });

    assert!(app.chat.pending.is_empty(), "被拒的条目出队");
    assert_eq!(
        app.input.text(),
        "看这张[Image #1 8×8 16B]",
        "文本与图片 chip 回到草稿"
    );
    assert!(
        matches!(
            app.chat.cells.last().map(|c| c.cell()),
            Some(ChatCell::ErrorMessage(text)) if text == "invalid media ref"
        ),
        "错误照旧进 chat"
    );
    let toast = app.toast.as_ref().expect("回填要看得见");
    assert_eq!(toast.kind, crate::ui::toast::ToastKind::Warning);
    assert!(
        toast.message.contains("draft restored"),
        "{}",
        toast.message
    );

    // 随后到达的 `done` 不得把它晋升成「已发送」——它已经不在队列里了。
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert!(app.chat.pending.is_empty());
    assert!(
        !app.chat
            .cells
            .iter()
            .any(|c| matches!(c.cell(), ChatCell::UserMessage(_))),
        "被拒的消息绝不进历史（否则它看起来像发成功了）"
    );
}

/// 无关联的 `error`（turn 级失败：`request_id` 是后端新生成的 uuid）匹配不到任何
/// pending 条目——既不碰队列，也不改草稿。
#[test]
fn test_uncorrelated_error_leaves_the_pending_alone() {
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));
    app.drain_intents();

    app.handle_event(WingEvent::Error {
        message: "llm exploded".into(),
        status_code: 500,
        error_code: None,
        detail: None,
        meta: event_meta(),
    });

    assert_eq!(app.chat.pending.len(), 1, "还在队列里等 accepted");
    assert_eq!(app.input.text(), "", "草稿没被改写");
}

#[test]
fn test_interrupted_with_an_empty_drop_list_keeps_the_queue() {
    // The drop list is the whole truth: nothing listed = nothing was discarded
    // (the input arrived while the interrupt was in flight and stays pending).
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));
    app.drain_intents();

    app.handle_event(WingEvent::Interrupted {
        dropped_request_ids: Vec::new(),
        meta: event_meta(),
    });

    assert_eq!(app.chat.pending.len(), 1, "still queued");
    assert!(
        !app.chat
            .cells
            .iter()
            .any(|c| matches!(c.cell(), ChatCell::DiscardedUserMessage(_))),
        "nothing was reported as dropped"
    );
}

#[test]
fn test_interrupted_discards_only_reported_requests() {
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("dropped")));
    app.drain_intents();
    let dropped_id = app.chat.pending[0].request_id.clone();
    assert!(app.submit_message(SubmitPayload::text("survives")));
    app.drain_intents();
    let survives_id = app.chat.pending[1].request_id.clone();

    // 后端明确报出被放弃的 request_id：只有它标为 discarded；打断在途期间
    // 新发的消息仍在 pending（随后被 user_message_committed 落进历史）。
    app.handle_event(WingEvent::Interrupted {
        dropped_request_ids: vec![dropped_id],
        meta: event_meta(),
    });

    assert_eq!(app.chat.pending.len(), 1);
    assert_eq!(app.chat.pending[0].request_id, survives_id);
    assert!(
        app.chat
            .cells
            .iter()
            .any(|c| matches!(c.cell(), ChatCell::DiscardedUserMessage(s) if s.text == "dropped"))
    );
    assert!(
        !app.chat
            .cells
            .iter()
            .any(|c| matches!(c.cell(), ChatCell::DiscardedUserMessage(s) if s.text == "survives"))
    );

    app.handle_event(committed_event(&survives_id, "survives"));
    assert!(app.chat.pending.is_empty());
    assert!(
        app.chat
            .cells
            .iter()
            .any(|c| matches!(c.cell(), ChatCell::UserMessage(s) if s.text == "survives"))
    );
}

fn committed_event(origin_request_id: &str, content: &str) -> WingEvent {
    WingEvent::UserMessageCommitted {
        message_uuid: format!("uuid-{origin_request_id}"),
        origin_request_ids: vec![origin_request_id.into()],
        content: content.into(),
        media: Vec::new(),
        sender: None,
        origin_session_id: None,
        meta: event_meta(),
    }
}

// ── In-app text selection ────────────────────────────────

// ── 思考块的冻结接线（Text / ToolCall / Done / Interrupted）──

/// 触发一次带推理的回合开头，返回思考块是否仍在计时。
fn thinking_active(app: &App) -> Option<bool> {
    app.chat
        .cells
        .iter()
        .find_map(|cached| match cached.cell() {
            ChatCell::Thinking(block) => Some(block.is_active()),
            _ => None,
        })
}

#[test]
fn test_reasoning_freezes_on_text_and_tool_events() {
    // 正文事件 = 思考阶段结束。
    let mut app = test_app();
    app.handle_event(WingEvent::Reasoning {
        content: "let me think".into(),
        meta: event_meta(),
    });
    assert_eq!(thinking_active(&app), Some(true), "推理中");
    app.handle_event(WingEvent::Text {
        content: "answer".into(),
        meta: event_meta(),
    });
    assert_eq!(thinking_active(&app), Some(false), "正文来了就定格");

    // 工具调用事件同样冻结（流式参数与权威调用两个入口）。
    for event in [
        WingEvent::ToolCallStream {
            tool_call_id: "tc".into(),
            tool_name: "Bash".into(),
            args_fragment: "{}".into(),
            is_final: true,
            meta: event_meta(),
        },
        WingEvent::ToolCall {
            tool_name: "Bash".into(),
            tool_args: serde_json::json!({"command": "ls"}),
            tool_call_id: "tc".into(),
            meta: event_meta(),
        },
    ] {
        let mut app = test_app();
        app.handle_event(WingEvent::Reasoning {
            content: "let me think".into(),
            meta: event_meta(),
        });
        app.handle_event(event);
        assert_eq!(thinking_active(&app), Some(false), "工具阶段就定格");
    }
}

#[test]
fn test_reasoning_freezes_on_turn_end_and_interrupt() {
    // 回合结束（Done）：finish_turn 兜底冻结。
    let mut app = test_app();
    app.handle_event(WingEvent::Reasoning {
        content: "long thinking".into(),
        meta: event_meta(),
    });
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert_eq!(thinking_active(&app), Some(false), "回合结束定格");

    // 打断（Interrupted）：同样定格，标题行不该永远停在"思考中"。
    let mut app = test_app();
    app.handle_event(WingEvent::Reasoning {
        content: "long thinking".into(),
        meta: event_meta(),
    });
    app.handle_event(WingEvent::Interrupted {
        dropped_request_ids: Vec::new(),
        meta: event_meta(),
    });
    assert_eq!(thinking_active(&app), Some(false), "打断定格");
}

fn user_input_event(kind: &str, mut frame: serde_json::Value) -> WingEvent {
    use serde_json::json;

    frame["type"] = json!(kind);
    frame["created_at"] = json!("2026-01-01T00:00:00Z");
    frame["request_id"] = json!("event-request");
    frame
        .as_object_mut()
        .unwrap()
        .entry("session_id")
        .or_insert(json!("test-session"));
    let event: WingEvent = serde_json::from_value(frame).expect("valid gateway frame");
    assert_eq!(event.event_type(), kind);
    assert_eq!(event.meta().unwrap().request_id, "event-request");
    event
}

fn user_input_snapshot(messages: serde_json::Value, pending: serde_json::Value) -> WingEvent {
    user_input_event(
        "sync_session",
        serde_json::json!({
            "status": "working", "messages": messages, "pending_user_messages": pending
        }),
    )
}

#[test]
fn identical_local_and_remote_inputs_reconcile_by_request_id() {
    use crate::ui::input_area::ImagePayload;
    use serde_json::json;

    for content in ["same text with image", ""] {
        let mut sender = test_app();
        let mut subscriber = test_app();
        let snapshot = user_input_snapshot(json!([]), json!([]));
        let picture = crate::util::image_compress::CompressedImage {
            bytes: vec![0xFF; 16],
            width: 8,
            height: 8,
        };
        for app in [&mut sender, &mut subscriber] {
            app.handle_event(snapshot.clone());
            assert!(app.submit_message(SubmitPayload {
                text: content.into(),
                images: vec![ImagePayload {
                    image: picture.clone(),
                    label: String::new()
                }],
            }));
        }
        let sender_id = sender.chat.pending[0].request_id.clone();
        let subscriber_id = subscriber.chat.pending[0].request_id.clone();
        assert_ne!(sender_id, subscriber_id);
        let mut media = crate::ui::chat_view::media::predicted_media(&picture);
        media.name = Some("server.jpg".into());
        for id in [&sender_id, &subscriber_id] {
            let frame = user_input_event(
                "user_message_queued",
                json!({
                    "origin_request_id": id, "content": content, "media": [media]
                }),
            );
            sender.handle_event(frame.clone());
            subscriber.handle_event(frame);
        }
        for app in [&mut sender, &mut subscriber] {
            let ids: Vec<_> = app.chat.pending.iter().map(|p| &p.request_id).collect();
            assert_eq!(ids, [&sender_id, &subscriber_id]);
            for pending in &app.chat.pending {
                assert!(
                    matches!(pending.cell.cell(), ChatCell::PendingUserMessage(body)
                    if body.text == content && body.media.as_slice() == std::slice::from_ref(&media))
                );
            }
            app.handle_event(accepted_event(&sender_id));
            app.handle_event(WingEvent::Done { meta: event_meta() });
            assert_eq!(app.chat.pending_len(), 2);
            assert!(app.chat.cells.is_empty());
            assert!(!app.turn.working);
        }

        let final_text = if content.is_empty() {
            ""
        } else {
            "merged input"
        };
        let commit = user_input_event(
            "user_message_committed",
            json!({
                "message_uuid": "merged-uuid", "origin_request_ids": [sender_id, subscriber_id],
                "content": final_text, "media": [media, media]
            }),
        );
        sender.handle_event(commit.clone());
        subscriber.handle_event(commit.clone());
        sender.handle_event(commit);
        for app in [&sender, &subscriber] {
            assert_eq!(app.chat.pending_len(), 0);
            assert_eq!(app.chat.len(), 1);
            assert!(
                matches!(app.chat.cells[0].cell(), ChatCell::UserMessage(body)
                if body.text == final_text && body.media == [media.clone(), media.clone()])
            );
        }
    }
}

#[test]
fn remote_tool_images_render_on_the_same_card_live_and_on_replay() {
    use crate::config::rendering::ThinkingMode;
    use crate::config::{LayoutConfig, ThemePalette};
    use crate::render::fit::CellPixels;
    use crate::render::markdown::ImageOpts;
    use crate::render::picture::PictureSource;
    use crate::render::renderable::CellContext;
    use serde_json::{Value, json};

    let mut frames = include_str!("../../../tests/fixtures/wire_remote_media.jsonl")
        .lines()
        .skip(2);
    let mut live: Value = serde_json::from_str(frames.next().unwrap()).unwrap();
    let saved: Value = serde_json::from_str(frames.next().unwrap()).unwrap();
    live["session_id"] = json!("test-session");
    let calls = json!({"role":"assistant", "content":"", "tool_calls":[
        {"id":live["tool_call_id"],"name":live["tool_name"],"arguments":live["tool_args"]},
        {"id":"other","name":"Capture","arguments":{}}
    ]});
    let mut app = test_app();
    app.handle_event(user_input_snapshot(json!([calls]), json!([])));
    app.handle_event(serde_json::from_value(live).unwrap());
    let text = transcript_lines(&mut app);
    assert!(text.iter().any(|line| line.contains("partial")), "{text:?}");
    assert!(
        text.iter().any(|line| line.contains("[Image #1 3×2")),
        "{text:?}"
    );
    let images = ImageOpts::anchor(None, Vec::new(), CellPixels::new(10, 20));
    let ctx = CellContext {
        palette: &ThemePalette::default(),
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &LayoutConfig::default(),
        images: &images,
    };
    let check = |app: &App| {
        let rendered = app.chat.cells[0].cell().render_lines(80, &ctx);
        let anchors: Vec<_> = rendered.images().iter().flatten().collect();
        assert_eq!(anchors.len(), 1);
        assert!(anchors[0].line > 0);
        assert_eq!(
            anchors[0].source,
            PictureSource::Media(saved["media"][0]["id"].as_str().unwrap().into())
        );
        assert!(!app.chat.cells[1].cell().render_lines(80, &ctx).has_images());
    };
    check(&app);
    app.handle_event(user_input_snapshot(json!([calls, saved]), json!([])));
    assert_eq!(transcript_lines(&mut app), text);
    check(&app);
}

#[test]
fn remote_image_failure_under_an_ask_alias_has_a_live_and_replayed_card() {
    use serde_json::json;
    let mut app = test_app();
    let call =
        json!({"tool_name":"AskUserQuestion","tool_call_id":"alias","tool_args":{"screen":2}});
    app.handle_event(user_input_event("tool_call", call.clone()));
    let picture = crate::protocol::predicted_ref(b"diagnostic", "image/png", 7, 3);
    let mut result = call;
    result["tool_result"] = json!("remote diagnosis");
    result["tool_success"] = json!(false);
    result["tool_media"] = json!([picture]);
    app.handle_event(user_input_event("tool_call_result", result));
    let lines = transcript_lines(&mut app);
    assert!(
        lines.iter().any(|l| l.contains("remote diagnosis")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("[Image #1 7×3")),
        "{lines:?}"
    );
    app.handle_event(user_input_snapshot(json!([
        {"role":"assistant","content":"","tool_calls":[{"id":"alias","name":"AskUserQuestion","arguments":{"screen":2}}]},
        {"role":"tool","tool_call_id":"alias","content":"remote diagnosis","tool_success":false,"media":[picture]}
    ]),json!([])));
    assert_eq!(transcript_lines(&mut app), lines);
    assert!(
        matches!(app.chat.cells[0].cell(), ChatCell::ToolCall(b) if b.status == crate::ui::cells::tool_call::ToolStatus::Failed && b.media == [picture])
    );
}

#[test]
fn remote_images_survive_a_reused_call_id_and_results_without_start_events() {
    use serde_json::json;
    for stream in [true, false] {
        let mut app = test_app();
        let mut messages = vec![];
        for round in 0..2 {
            let args = json!({"screen":round});
            let diagnosis = format!("partial {round}");
            let picture =
                crate::protocol::predicted_ref(&[round], "image/png", 7 + u32::from(round), 3);
            app.handle_event(turn_started_event());
            if stream {
                app.handle_event(WingEvent::ToolCallStream {
                    tool_call_id: "same".into(),
                    tool_name: "Capture".into(),
                    args_fragment: args.to_string(),
                    is_final: false,
                    meta: event_meta(),
                });
                let idx = app.chat.tool_call_index("same").unwrap();
                assert!(
                    matches!(app.chat.cells[idx].cell(),ChatCell::ToolCall(b) if b.media.is_empty() && b.result.is_none())
                );
                app.handle_event(WingEvent::ToolCall {
                    tool_call_id: "same".into(),
                    tool_name: "Capture".into(),
                    tool_args: args.clone(),
                    meta: event_meta(),
                });
            }
            app.handle_event(WingEvent::ToolCallResult {
                tool_call_id: "same".into(),
                tool_name: "Capture".into(),
                tool_args: args.clone(),
                meta: event_meta(),
                tool_result: diagnosis.clone(),
                tool_success: false,
                tool_media: vec![picture.clone()],
                model: String::new(),
            });
            app.handle_event(WingEvent::Text {
                content: "after".into(),
                meta: event_meta(),
            });
            app.handle_event(WingEvent::Done { meta: event_meta() });
            messages.extend([
                json!({"role":"assistant","content":"","tool_calls":[{"id":"same","name":"Capture","arguments":args}]}),
                json!({"role":"tool","tool_call_id":"same","content":diagnosis,"tool_success":false,"media":[picture]}),
                json!({"role":"assistant","content":"after"}),
            ]);
        }
        let text = transcript_lines(&mut app);
        let cards: Vec<_> = app
            .chat
            .cells
            .iter()
            .filter_map(|c| match c.cell() {
                ChatCell::ToolCall(b) => Some((b.result.as_deref(), b.media[0].width)),
                _ => None,
            })
            .collect();
        assert_eq!(cards, [(Some("partial 0"), 7), (Some("partial 1"), 8)]);
        app.handle_event(user_input_snapshot(json!(messages), json!([])));
        assert_eq!(transcript_lines(&mut app), text);
    }
}

#[test]
fn read_result_keeps_image_labels_after_truncation_live_and_on_replay() {
    use serde_json::json;
    let mut app = test_app();
    let pic = crate::protocol::predicted_ref(b"sample", "image/png", 80, 60);
    let full = "long text ".repeat(1000);
    let shortened = "head\n... [truncated, original length: 10000 chars]\ntail";
    app.handle_event(WingEvent::ToolCallResult {
        tool_name: "Read".into(),
        tool_args: json!({"path":"chart.png"}),
        tool_call_id: "read".into(),
        tool_result: full,
        tool_success: true,
        model: String::new(),
        tool_media: vec![pic.clone()],
        meta: event_meta(),
    });
    assert!(
        transcript_lines(&mut app)
            .iter()
            .any(|l| l.contains("[Image #1 80×60"))
    );
    app.handle_event(user_input_snapshot(json!([
        {"role":"assistant","content":"","tool_calls":[{"id":"read","name":"Read","arguments":{"path":"chart.png"}}]},
        {"role":"tool","tool_call_id":"read","content":shortened,"tool_success":true,"media":[pic]}
    ]),json!([])));
    assert!(
        matches!(app.chat.cells[0].cell(),ChatCell::ToolCall(b) if b.result.as_deref()==Some(shortened) && b.media==[pic])
    );
    assert!(
        transcript_lines(&mut app)
            .iter()
            .any(|l| l.contains("[Image #1 80×60"))
    );
}

#[test]
fn a_mid_batch_snapshot_warns_only_for_tool_results_still_missing_at_done() {
    use serde_json::json;
    for missing in [true, false] {
        let mut app = test_app();
        let calls = json!({"role":"assistant","content":"","tool_calls":[
            {"id":"early","name":"Capture","arguments":{}}, {"id":"late","name":"Capture","arguments":{}}
        ]});
        app.handle_event(sync_event(vec![], Some(calls), vec![], vec![], None));
        for id in ["early", "late"] {
            if missing && id == "early" {
                continue;
            }
            app.handle_event(WingEvent::ToolCallResult {
                tool_name: "Capture".into(),
                tool_call_id: id.into(),
                tool_args: json!({}),
                tool_result: "done".into(),
                tool_success: true,
                tool_media: vec![],
                model: String::new(),
                meta: event_meta(),
            });
        }
        app.handle_event(WingEvent::Done { meta: event_meta() });
        assert_eq!(
            transcript_lines(&mut app)
                .iter()
                .any(|line| line.contains("/sync")),
            missing
        );
        app.handle_event(WingEvent::Done { meta: event_meta() });
        assert_eq!(
            transcript_lines(&mut app)
                .iter()
                .filter(|line| line.contains("/sync"))
                .count(),
            usize::from(missing)
        );
    }
}

#[test]
fn a_steer_commit_sits_between_tool_results_and_next_generation() {
    use serde_json::json;

    let mut app = test_app();
    app.handle_event(user_input_snapshot(json!([]), json!([])));
    app.handle_event(user_input_event(
        "user_message_queued",
        json!({
            "origin_request_id": "steer", "content": "queued steer", "media": []
        }),
    ));
    for call_id in ["call-a", "call-b"] {
        app.handle_event(WingEvent::ToolCall {
            tool_name: "Read".into(),
            tool_args: json!({}),
            tool_call_id: call_id.into(),
            meta: event_meta(),
        });
    }
    for (call_id, result) in [("call-b", "result B"), ("call-a", "result A")] {
        app.handle_event(WingEvent::ToolCallResult {
            tool_name: "Read".into(),
            tool_args: json!({}),
            tool_call_id: call_id.into(),
            tool_result: result.into(),
            tool_success: true,
            tool_media: vec![],
            model: String::new(),
            meta: event_meta(),
        });
    }
    app.handle_event(user_input_event("user_message_committed", json!({
        "message_uuid": "steer-uuid", "origin_request_ids": ["steer"], "content": "steer", "media": []
    })));
    app.handle_event(WingEvent::Text {
        content: "next".into(),
        meta: event_meta(),
    });

    assert!(app.turn.working);
    assert_eq!(app.chat.pending_len(), 0);
    assert!(matches!(app.chat.cells[0].cell(), ChatCell::ToolCall(block)
        if block.tool_call_id == "call-a" && block.result.as_deref() == Some("result A")));
    assert!(matches!(app.chat.cells[1].cell(), ChatCell::ToolCall(block)
        if block.tool_call_id == "call-b" && block.result.as_deref() == Some("result B")));
    assert!(
        matches!(app.chat.cells[2].cell(), ChatCell::UserMessage(body) if body.text == "steer")
    );
    assert!(matches!(app.chat.cells[3].cell(), ChatCell::AssistantMessage(text) if text == "next"));
}

#[test]
fn reconnect_replaces_optimistic_entries_and_dedupes_commits_against_history() {
    use serde_json::json;

    let mut app = test_app();
    app.handle_event(user_input_snapshot(json!([]), json!([])));
    assert!(app.submit_message(SubmitPayload::text("lost echo")));
    let origin = app.chat.pending[0].request_id.clone();

    app.set_connected(false);
    app.set_connected(true);
    // The subscription is established but the App has yet to read its snapshot.
    assert!(app.submit_message(SubmitPayload::text("new optimistic echo")));
    let new_origin = app.chat.pending[0].request_id.clone();
    let picture =
        json!({"id": "a".repeat(64), "mime": "image/png", "bytes": 16, "width": 8, "height": 8});
    let message = json!({"uuid": "committed", "role": "user", "content": "lost echo"});
    app.handle_event(user_input_snapshot(
        json!([message, message]),
        json!([
            {"origin_request_id": "pending-picture", "content": "", "media": [picture]},
            {"origin_request_id": "pending-text", "content": "queued text", "media": []}
        ]),
    ));
    assert_eq!(app.chat.len(), 1);
    assert_eq!(app.chat.pending_len(), 3);
    assert!(
        matches!(app.chat.pending[0].cell.cell(), ChatCell::PendingUserMessage(body)
        if body.text.is_empty() && body.media.len() == 1 && body.media[0].id == picture["id"])
    );
    assert_eq!(app.chat.pending[1].request_id, "pending-text");
    assert_eq!(app.chat.pending[2].request_id, new_origin);
    app.handle_event(user_input_event("user_message_committed", json!({
        "message_uuid": "committed", "origin_request_ids": [origin], "content": "lost echo", "media": []
    })));
    assert_eq!(app.chat.len(), 1);
    assert_eq!(app.chat.pending_len(), 3);

    assert!(app.submit_message(SubmitPayload::text("upload in flight")));
    let in_flight = app.chat.pending.last().unwrap().request_id.clone();
    app.handle_event(user_input_snapshot(
        json!([message]),
        json!([
            {"origin_request_id": "pending-text", "content": "queued text", "media": []}
        ]),
    ));
    assert_eq!(app.chat.pending_len(), 3);
    assert_eq!(app.chat.pending[1].request_id, new_origin);
    assert_eq!(app.chat.pending[2].request_id, in_flight);
}

#[test]
fn specific_drops_leave_inputs_for_the_next_turn_and_switch_resets_sync() {
    use serde_json::json;

    let mut app = test_app();
    app.handle_event(user_input_snapshot(
        json!([]),
        json!([
            {"origin_request_id": "dropped-batch", "content": "dropped input", "media": []},
            {"origin_request_id": "dropped-queue", "content": "interrupted", "media": []},
            {"origin_request_id": "survives", "content": "after interrupt", "media": []}
        ]),
    ));
    app.handle_event(user_input_event(
        "user_messages_dropped",
        json!({
            "origin_request_ids": ["dropped-batch", "unknown"]
        }),
    ));
    assert!(app.turn.working);
    app.handle_event(WingEvent::Interrupted {
        dropped_request_ids: vec!["dropped-queue".into()],
        meta: event_meta(),
    });
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert_eq!(app.chat.pending_len(), 1);
    assert_eq!(app.chat.pending[0].request_id, "survives");
    assert!(
        matches!(app.chat.cells[0].cell(), ChatCell::DiscardedUserMessage(body) if body.text == "dropped input")
    );
    assert!(
        matches!(app.chat.cells[1].cell(), ChatCell::DiscardedUserMessage(body) if body.text == "interrupted")
    );
    app.handle_event(user_input_event("user_message_committed", json!({
        "message_uuid": "survivor", "origin_request_ids": ["survives"], "content": "after interrupt", "media": []
    })));
    app.handle_event(turn_started_event());
    assert_eq!(app.chat.pending_len(), 0);
    assert!(
        matches!(app.chat.cells[2].cell(), ChatCell::UserMessage(body) if body.text == "after interrupt")
    );

    app.await_session_snapshot("old-session".into());
    app.handle_event(user_input_event(
        "sync_session",
        json!({"session_id": "old-session", "status": "idle", "pending_user_messages": []}),
    ));
    app.handle_event(user_input_event(
        "user_message_queued",
        json!({
            "origin_request_id": "foreign", "content": "other session", "media": []
        }),
    ));
    assert_eq!(app.chat.pending_len(), 0);
    assert!(app.chat.cells.is_empty());
    // A turn ending on the adopted session says nothing about a fresh local
    // echo: it stays queued until its own commit event arrives.
    assert!(app.submit_message(SubmitPayload::text("still queued")));
    let mut meta = event_meta();
    meta.session_id = Some("old-session".into());
    app.handle_event(WingEvent::Done { meta });
    assert_eq!(app.chat.pending_len(), 1, "done promotes nothing");
    assert!(app.chat.cells.is_empty());
}

#[test]
fn an_overflowing_media_ref_preserves_sync_and_attachment_order() {
    use serde_json::json;

    let picture = |digit: &str, width: u64| {
        json!({
            "id": digit.repeat(64), "mime": "image/png", "bytes": 16,
            "width": width, "height": 8
        })
    };
    let media = json!([
        picture("b", 16),
        picture("c", u64::from(u32::MAX) + 1),
        picture("a", 8)
    ]);
    let queued = json!({"origin_request_id": "request", "content": "", "media": media});
    let history = json!({"uuid": "previous", "role": "user", "content": "previous"});
    let mut app = test_app();
    app.handle_event(user_input_snapshot(json!([history]), json!([queued])));
    assert_eq!(app.chat.len(), 1);
    assert_eq!(app.chat.pending_len(), 1);
    app.handle_event(user_input_event("user_message_queued", queued));
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert_eq!(app.chat.pending_len(), 1);
    let ChatCell::PendingUserMessage(body) = app.chat.pending[0].cell.cell() else {
        panic!("pure image input")
    };
    let expected_ids = ["b".repeat(64), "a".repeat(64)];
    assert_eq!(
        body.media
            .iter()
            .map(|picture| &picture.id)
            .collect::<Vec<_>>(),
        expected_ids.iter().collect::<Vec<_>>()
    );
    let expected = body.clone();

    let commit = user_input_event(
        "user_message_committed",
        json!({
            "message_uuid": "picture", "origin_request_ids": ["request"], "content": "", "media": media
        }),
    );
    app.handle_event(commit.clone());
    assert_eq!(app.chat.pending_len(), 0);
    assert!(matches!(app.chat.cells[1].cell(), ChatCell::UserMessage(body) if body == &expected));

    app.handle_event(user_input_snapshot(
        json!([history, {"uuid": "picture", "role": "user", "content": "", "media": media}]),
        json!([]),
    ));
    app.handle_event(commit);
    assert_eq!(app.chat.len(), 2);
    assert!(matches!(app.chat.cells[1].cell(), ChatCell::UserMessage(body) if body == &expected));
}

#[test]
fn a_remote_tool_result_releases_its_ask_while_other_asks_remain() {
    use crossterm::event::KeyCode;
    use serde_json::json;

    let mut app = test_app();
    app.handle_event(user_input_snapshot(json!([]), json!([])));
    for id in ["answered-elsewhere", "still-open"] {
        app.handle_event(user_input_event(
            "ask",
            json!({
                "tool_call_id": id,
                "questions": [{
                    "id": "q1",
                    "question": "Allow?",
                    "options": [{"label": "y"}, {"label": "n"}],
                }],
            }),
        ));
    }
    app.await_session_snapshot("test-session".into());
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ask_panels.len(), 2);
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::SendMessage { .. }))
    );
    app.pending_session_snapshot = None;

    app.handle_event(user_input_event(
        "tool_call_result",
        json!({
            "tool_call_id": "answered-elsewhere", "tool_name": "Bash", "tool_args": {},
            "tool_result": "approved and finished", "tool_success": true, "tool_media": []
        }),
    ));
    assert!(app.turn.working);
    assert_eq!(app.ask_panels.len(), 1);
    assert_eq!(app.ask_panels[0].tool_call_id, "still-open");
    app.handle_key(key(KeyCode::Enter)); // commit the highlighted option
    app.handle_key(key(KeyCode::Enter)); // Submit
    assert!(app.drain_intents().iter().any(|intent| matches!(intent, AppIntent::SendMessage { tool_call_id: Some(id), .. } if id == "still-open")));
}

#[test]
fn history_refresh_replays_history_and_the_queue_without_losing_local_echo() {
    use serde_json::json;

    let mut app = test_app();
    let stale = json!({"origin_request_id": "stale", "content": "old queue", "media": []});
    app.handle_event(user_input_snapshot(
        json!([{"role": "user", "uuid": "old", "content": "old history"}]),
        json!([stale]),
    ));
    assert!(app.submit_message(SubmitPayload::text("local send in flight")));
    let local = app.chat.pending[1].request_id.clone();
    let media =
        json!([{"id": "a".repeat(64), "mime": "image/png", "bytes": 16, "width": 8, "height": 8}]);
    let refreshed = json!({
        "status": "working",
        "messages": [{"role": "user", "uuid": "canonical", "content": "compacted history"}],
        "pending_user_messages": [{"origin_request_id": "remote-picture", "content": "", "media": media}],
        "uncommitted": {"role": "assistant", "content": "in progress"}
    });
    app.handle_event(user_input_event("session_history_refreshed", refreshed));

    assert!(app.turn.working);
    assert_eq!(app.chat.len(), 2);
    assert!(
        matches!(app.chat.cells[0].cell(), ChatCell::UserMessage(body) if body.text == "compacted history")
    );
    assert!(
        matches!(app.chat.cells[1].cell(), ChatCell::AssistantMessage(text) if text == "in progress")
    );
    assert_eq!(app.chat.pending_len(), 2);
    assert_eq!(app.chat.pending[0].request_id, "remote-picture");
    assert!(
        matches!(app.chat.pending[0].cell.cell(), ChatCell::PendingUserMessage(body) if body.text.is_empty() && body.media.len() == 1)
    );
    assert_eq!(app.chat.pending[1].request_id, local);
    app.handle_event(WingEvent::Done { meta: event_meta() });
    assert_eq!(app.chat.pending_len(), 2);
    app.handle_event(user_input_event("user_message_committed", json!({
        "message_uuid": "canonical", "origin_request_ids": [], "content": "compacted history", "media": []
    })));
    assert_eq!(app.chat.len(), 2);
}

#[test]
fn history_refresh_cannot_complete_a_pending_subscription() {
    use serde_json::json;

    let mut app = test_app();
    app.await_session_snapshot("target".into());
    app.handle_event(user_input_event(
        "session_history_refreshed",
        json!({
            "session_id": "target", "status": "idle", "pending_user_messages": []
        }),
    ));
    assert_eq!(app.session_id(), Some("test-session"));
    assert!(!app.user_input_ready());
    app.handle_event(user_input_event(
        "sync_session",
        json!({
            "session_id": "target", "status": "idle", "pending_user_messages": []
        }),
    ));
    assert_eq!(app.session_id(), Some("target"));
    assert!(app.user_input_ready());
}

#[test]
fn precise_gateway_events_clear_uncertain_originals_in_either_order() {
    use crate::app::intent::{FetchPayload, FetchResult, SendOutcome};
    use crate::ui::chat_view::Submission;
    use serde_json::json;

    for (kind, input) in [
        (
            "user_message_queued",
            json!({"origin_request_id": "r", "content": "same text", "media": []}),
        ),
        (
            "user_message_committed",
            json!({"message_uuid": "m", "origin_request_ids": ["r"], "content": "same text", "media": []}),
        ),
        (
            "user_messages_dropped",
            json!({"origin_request_ids": ["r"]}),
        ),
        ("interrupted", json!({"dropped_request_ids": ["r"]})),
    ] {
        for event_first in [false, true] {
            let mut app = test_app();
            app.chat
                .push_pending("r".into(), Submission::text("same text"));
            app.track_local_send("test-session", "r");
            let mut foreign = input.clone();
            foreign["session_id"] = json!("other-session");
            app.handle_event(user_input_event(kind, foreign));
            assert_eq!(app.local_sends.len(), 1);
            if event_first {
                app.handle_event(user_input_event(kind, input.clone()));
            }
            app.handle_fetch_result(FetchResult {
                session_id: "test-session".into(),
                payload: FetchPayload::SendFinished {
                    request_id: "r".into(),
                    outcome: SendOutcome::Uncertain("write interrupted".into()),
                },
            });
            if !event_first {
                assert_eq!(app.local_sends.len(), 1);
                assert!(app.toast.as_ref().unwrap().message.contains("/recover"));
                app.handle_event(user_input_event(kind, input.clone()));
            }
            assert!(app.local_sends.is_empty());
            assert!(app.try_frontend_command("/recover"));
            assert!(app.input.is_empty());
        }
    }
}

#[test]
fn only_exact_pending_snapshot_ids_settle_uncertain_originals() {
    use crate::app::intent::{FetchPayload, FetchResult, SendOutcome};
    use crate::ui::chat_view::Submission;
    use serde_json::json;

    let mut app = test_app();
    app.chat
        .push_pending("r".into(), Submission::text("some text"));
    app.track_local_send("test-session", "r");
    app.handle_fetch_result(FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::SendFinished {
            request_id: "r".into(),
            outcome: SendOutcome::Uncertain("write interrupted".into()),
        },
    });
    let history = json!([{"role": "user", "uuid": "r", "content": "some text"}]);
    app.handle_event(user_input_snapshot(
        history,
        json!([{"origin_request_id": "other", "media": [], "content": "some text"}]),
    ));
    assert_eq!(app.local_sends.len(), 1);
    assert!(app.input.is_empty());
    app.handle_event(user_input_snapshot(
        json!([]),
        json!([{"origin_request_id": "r", "media": [], "content": "some text"}]),
    ));
    assert!(app.local_sends.is_empty());
    assert!(app.input.is_empty());
}

// ── ask settlement（事件对：pending → settled）─────────────────────
// A settled ask renders **only** from the event (never from a tool call / tool result correlation): live
// and resume replay feed the same entry (`ChatView::settle_ask`), making the parity structural.

/// The whole transcript as plain text lines — the byte-for-byte comparison
/// surface for live-vs-replay parity.
fn transcript_lines(app: &mut App) -> Vec<String> {
    use crate::config::rendering::ThinkingMode;
    use crate::config::{LayoutConfig, ThemePalette};
    use crate::render::markdown::ImageOpts;
    use crate::render::renderable::CellContext;

    let palette = ThemePalette::default();
    let layout = LayoutConfig::default();
    let ctx = CellContext {
        palette: &palette,
        thinking_mode: ThinkingMode::Visible,
        thinking_expanded: None,
        layout: &layout,
        images: ImageOpts::off(),
    };
    app.chat
        .cells
        .iter()
        .flat_map(|cell| cell.cell().to_lines(80, &ctx))
        .map(|line| line.to_string())
        .collect()
}

fn ask_questions_json() -> serde_json::Value {
    serde_json::json!([
        {
            "id": "flavor",
            "header": "Flavor",
            "question": "Which flavor?",
            "multiSelect": false,
            "options": [{"label": "vanilla"}, {"label": "mocha"}],
        }
    ])
}

fn ask_event() -> WingEvent {
    WingEvent::Ask {
        tool_call_id: "call_ask".into(),
        questions: serde_json::from_value(ask_questions_json()).unwrap(),
        meta: event_meta(),
    }
}

fn settled_ask_event(state: AskEndState, answer: Option<&str>) -> WingEvent {
    WingEvent::AskSettled {
        tool_call_id: "call_ask".into(),
        questions: serde_json::from_value(ask_questions_json()).unwrap(),
        state,
        answer: answer.map(str::to_string),
        meta: event_meta(),
    }
}

#[test]
fn a_settled_ask_renders_identically_live_and_from_replay() {
    // Live lane: the tool-call events, the pending ask, then the settlement and the tool result — exactly
    // the frames a running turn emits. The transcript continues afterwards, which makes the card's
    // *position* observable: an ask appended at the tail would sort after the follow-up text.
    let mut live = test_app();
    live.handle_event(WingEvent::Text {
        content: "One moment.".into(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCallStream {
        tool_call_id: "call_ask".into(),
        tool_name: "AskUserQuestion".into(),
        args_fragment: "{\"questions\":[]}".into(),
        is_final: true,
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCall {
        tool_name: "AskUserQuestion".into(),
        tool_args: serde_json::json!({"questions": ask_questions_json()}),
        tool_call_id: "call_ask".into(),
        meta: event_meta(),
    });
    live.handle_event(ask_event());
    live.handle_event(settled_ask_event(
        AskEndState::Answered,
        Some("Flavor: mocha"),
    ));
    live.handle_event(WingEvent::ToolCallResult {
        tool_name: "AskUserQuestion".into(),
        tool_args: serde_json::json!({"questions": ask_questions_json()}),
        tool_call_id: "call_ask".into(),
        tool_result: "mocha".into(),
        tool_success: true,
        model: String::new(),
        tool_media: Vec::new(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::Text {
        content: "Here you go.".into(),
        meta: event_meta(),
    });

    // Resume lane: the same turn, replayed from its projections. The backend
    // hands over the answered **settlement** only (the pending record of a
    // settled ask is filtered out by the waiter rule).
    let mut replayed = test_app();
    let settled = serde_json::json!({
        "type": "ask_settled",
        "tool_call_id": "call_ask",
        "questions": ask_questions_json(),
        "state": "answered",
        "answer": "Flavor: mocha",
        "created_at": "2026-01-01T00:00:00",
        "request_id": "req-fixture",
    });
    replayed.handle_event(sync_event(
        vec![
            serde_json::json!({
                "role": "assistant",
                "content": "One moment.",
                "tool_calls": [{
                    "id": "call_ask",
                    "name": "AskUserQuestion",
                    "arguments": {"questions": ask_questions_json()},
                }],
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "call_ask",
                "content": "mocha",
            }),
            serde_json::json!({"role": "assistant", "content": "Here you go."}),
        ],
        None,
        Vec::new(),
        vec![settled],
        None,
    ));

    // The card sits between the two assistant texts in both lanes — that is what
    // makes this a position assertion and not just a content one.
    assert_eq!(cell_kinds(&live), vec!["assistant", "ask", "assistant"]);
    assert_eq!(cell_kinds(&replayed), cell_kinds(&live));

    let live_lines = transcript_lines(&mut live);
    assert_eq!(
        live_lines,
        transcript_lines(&mut replayed),
        "live != resume"
    );
    let text = live_lines.join("\n");
    assert!(text.contains("? Flavor"), "{text}");
    assert!(text.contains("  → mocha"), "{text}");
    assert!(!text.contains("AskUserQuestion"), "no tool card: {text}");
    assert!(
        text.find("One moment.") < text.find("? Flavor")
            && text.find("? Flavor") < text.find("Here you go."),
        "the record stays where it was asked: {text}"
    );
}

#[test]
fn a_bash_confirmation_card_lands_where_live_drew_it() {
    // A dangerous-command confirmation is an ask on the **Bash** call's id, so its
    // card has to find that call's chain position too — otherwise the resumed
    // transcript puts the confirmation after everything that followed it.
    let bash_questions = || {
        serde_json::from_value::<Vec<AskQuestion>>(serde_json::json!([{
            "id": "dangerous_command",
            "header": "Dangerous command",
            "question": "Proceed?",
            "multiSelect": false,
            "options": [{"label": "y"}, {"label": "n"}],
        }]))
        .expect("question fixture")
    };
    let mut live = test_app();
    live.handle_event(WingEvent::Text {
        content: "Checking the command.".into(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCall {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "rm -rf /tmp/x"}),
        tool_call_id: "call_bash".into(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::Ask {
        tool_call_id: "call_bash".into(),
        questions: bash_questions(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::AskSettled {
        tool_call_id: "call_bash".into(),
        questions: bash_questions(),
        state: AskEndState::Answered,
        answer: Some("Dangerous command: y".into()),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCallResult {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "rm -rf /tmp/x"}),
        tool_call_id: "call_bash".into(),
        tool_result: "done".into(),
        tool_success: true,
        model: String::new(),
        tool_media: Vec::new(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::Text {
        content: "Removed.".into(),
        meta: event_meta(),
    });

    let settled = serde_json::json!({
        "type": "ask_settled",
        "state": "answered",
        "tool_call_id": "call_bash",
        "questions": serde_json::to_value(bash_questions()).unwrap(),
        "answer": "Dangerous command: y",
        "created_at": "2026-01-01T00:00:00",
        "request_id": "req-fixture",
    });
    let mut replayed = test_app();
    replayed.handle_event(sync_event(
        vec![
            serde_json::json!({
                "role": "assistant",
                "content": "Checking the command.",
                "tool_calls": [{
                    "id": "call_bash",
                    "name": "Bash",
                    "arguments": {"command": "rm -rf /tmp/x"},
                }],
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "call_bash",
                "content": "done",
            }),
            serde_json::json!({"role": "assistant", "content": "Removed."}),
        ],
        None,
        Vec::new(),
        vec![settled],
        None,
    ));

    // Both lanes: text, Bash card, confirmation record, follow-up text.
    assert_eq!(
        cell_kinds(&live),
        vec!["assistant", "tool_call", "ask", "assistant"]
    );
    assert_eq!(cell_kinds(&replayed), cell_kinds(&live));
    assert_eq!(
        transcript_lines(&mut replayed),
        transcript_lines(&mut live),
        "the confirmation record sits in the same place in both lanes"
    );
    assert!(
        app_has_no_panels(&replayed),
        "a settled ask is not answerable"
    );
}

fn app_has_no_panels(app: &App) -> bool {
    app.ask_panels.is_empty()
}

#[test]
fn a_reask_resume_registers_only_the_round_that_is_still_pending() {
    // What the backend dispatches for a Bash confirmation answered with something unparseable and then asked
    // again under the same tool_call_id: round 1's settlement, then round 2's pending record. The interactive
    // panel must be the second card only — the settled round is a card nobody can answer any more.
    let questions = |text: &str| {
        serde_json::to_value(
            serde_json::from_value::<Vec<AskQuestion>>(serde_json::json!([{
                "id": "dangerous_command",
                "header": "Dangerous command",
                "question": text,
                "multiSelect": false,
                "options": [{"label": "y"}, {"label": "n"}],
            }]))
            .expect("question fixture"),
        )
        .expect("questions serialize")
    };
    let settled = serde_json::json!({
        "type": "ask_settled",
        "tool_call_id": "call_bash",
        "questions": questions("Proceed?"),
        "state": "answered",
        "answer": "Dangerous command: ?",
        "created_at": "2026-01-01T00:00:00",
        "request_id": "req-fixture",
    });
    let reasked = "⚠️ Please choose one of the options.";
    let pending = serde_json::json!({
        "type": "ask",
        "tool_call_id": "call_bash",
        "questions": questions(reasked),
        "created_at": "2026-01-01T00:00:01",
        "request_id": "req-fixture",
    });

    let mut app = test_app();
    app.handle_event(sync_event(
        vec![serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_bash",
                "name": "Bash",
                "arguments": {"command": "rm -rf /tmp/x"},
            }],
        })],
        None,
        Vec::new(),
        vec![settled, pending],
        None,
    ));

    assert_eq!(app.ask_panels.len(), 1, "only the pending round answers");
    assert_eq!(app.ask_panels[0].tool_call_id, "call_bash");
    assert_eq!(
        app.ask_panels[0].questions[0].question, reasked,
        "the keyboard belongs to the round that is actually waiting"
    );
    // Both rounds leave a card, in chain order.
    let states: Vec<Option<AskEndState>> = app
        .chat
        .cells
        .iter()
        .filter_map(|cell| match cell.cell() {
            ChatCell::Ask(msg) => Some(msg.panel.settled),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![Some(AskEndState::Answered), None],
        "round 1 renders as a settled record, round 2 as the live card"
    );
}

#[test]
fn askuserquestion_tool_card_never_appears_in_either_lane() {
    // Live: streaming args, the authoritative tool call, and the result.
    let mut live = test_app();
    live.handle_event(WingEvent::ToolCallStream {
        tool_call_id: "call_ask".into(),
        tool_name: "AskUserQuestion".into(),
        args_fragment: "{}".into(),
        is_final: true,
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCall {
        tool_name: "AskUserQuestion".into(),
        tool_args: serde_json::json!({}),
        tool_call_id: "call_ask".into(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::ToolCallResult {
        tool_name: "AskUserQuestion".into(),
        tool_args: serde_json::json!({}),
        tool_call_id: "call_ask".into(),
        tool_result: "mocha".into(),
        tool_success: true,
        model: String::new(),
        tool_media: Vec::new(),
        meta: event_meta(),
    });
    assert_eq!(cell_kinds(&live), Vec::<&str>::new(), "nothing to draw");

    // Replay: the assistant's tool_calls and the matching tool message.
    let mut replayed = test_app();
    replayed.handle_event(sync_event(
        vec![
            serde_json::json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_ask",
                    "name": "AskUserQuestion",
                    "arguments": {"questions": ask_questions_json()},
                }],
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "call_ask",
                "content": "mocha",
            }),
        ],
        None,
        Vec::new(),
        Vec::new(),
        None,
    ));
    assert_eq!(
        cell_kinds(&replayed),
        Vec::<&str>::new(),
        "the ask event owns the card; the tool call and its result draw nothing"
    );
}

#[test]
fn a_bash_confirmation_keeps_its_tool_card() {
    // The suppression is about AskUserQuestion only: a dangerous-command
    // confirmation still shows the Bash card (its ask card is a second cell).
    let mut app = test_app();
    app.handle_event(WingEvent::ToolCall {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "rm -rf /tmp/x"}),
        tool_call_id: "call_bash".into(),
        meta: event_meta(),
    });
    app.handle_event(WingEvent::Ask {
        tool_call_id: "call_bash".into(),
        questions: serde_json::from_value(serde_json::json!([
            {
                "id": "dangerous_command",
                "header": "Dangerous command",
                "question": "Proceed?",
                "multiSelect": false,
                "options": [{"label": "y"}, {"label": "n"}],
            }
        ]))
        .unwrap(),
        meta: event_meta(),
    });
    app.handle_event(WingEvent::AskSettled {
        tool_call_id: "call_bash".into(),
        questions: serde_json::from_value(serde_json::json!([
            {
                "id": "dangerous_command",
                "header": "Dangerous command",
                "question": "Proceed?",
                "multiSelect": false,
                "options": [{"label": "y"}, {"label": "n"}],
            }
        ]))
        .unwrap(),
        state: AskEndState::Answered,
        answer: Some("Dangerous command: y".to_string()),
        meta: event_meta(),
    });
    app.handle_event(WingEvent::ToolCallResult {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command": "rm -rf /tmp/x"}),
        tool_call_id: "call_bash".into(),
        tool_result: "done".into(),
        tool_success: true,
        model: String::new(),
        tool_media: Vec::new(),
        meta: event_meta(),
    });

    assert_eq!(
        cell_kinds(&app),
        vec!["tool_call", "ask"],
        "Bash card stays"
    );
    let lines = transcript_lines(&mut app);
    let text = lines.join("\n");
    assert!(
        text.contains("Bash"),
        "the Bash tool card is unchanged: {text}"
    );
    assert!(
        text.contains("  → y"),
        "the confirmation is a settled record: {text}"
    );
}

#[test]
fn a_settled_record_retires_a_panel_the_user_never_answered() {
    // Expiry: the panel was registered (keyboard owner, `blocked` status) and
    // the settle event retires it while keeping the card.
    let mut app = test_app();
    app.handle_event(ask_event());
    assert_eq!(app.ask_panels.len(), 1);
    assert_eq!(
        app.modal_owner(),
        Some(crate::app::modal::ModalOwner::AskPanel)
    );

    app.handle_event(settled_ask_event(AskEndState::Expired, None));
    assert!(app.ask_panels.is_empty(), "no longer answerable");
    assert_ne!(
        app.modal_owner(),
        Some(crate::app::modal::ModalOwner::AskPanel)
    );
    let text = transcript_lines(&mut app).join("\n");
    assert!(text.contains("⏱ No answer — the ask timed out."), "{text}");
    assert!(text.contains("Which flavor?"), "the question stays: {text}");
}

#[test]
fn bash_reask_settles_the_oldest_unsettled_card() {
    // The Bash confirmation re-asks under the same tool_call_id: the chain is
    // `pending → answered → pending → answered`, so each settlement claims the
    // oldest card its predecessor left unclaimed (not "the newest with this id").
    let mut app = test_app();
    for _ in 0..2 {
        app.handle_event(ask_event());
    }
    app.handle_event(settled_ask_event(
        AskEndState::Answered,
        Some("Dangerous command: ?"),
    ));
    app.handle_event(settled_ask_event(
        AskEndState::Answered,
        Some("Dangerous command: y"),
    ));

    assert_eq!(cell_kinds(&app), vec!["ask", "ask"]);
    let rendered: Vec<String> = app
        .chat
        .cells
        .iter()
        .map(|cell| match cell.cell() {
            ChatCell::Ask(msg) => format!(
                "{:?} {:?}",
                msg.panel.settled,
                msg.panel.answer.clone().unwrap_or_default()
            ),
            other => panic!("expected an ask cell, got {other:?}"),
        })
        .collect();
    assert_eq!(
        rendered,
        vec![
            "Some(Answered) \"Dangerous command: ?\"".to_string(),
            "Some(Answered) \"Dangerous command: y\"".to_string()
        ]
    );
    // Neither is answerable, and no third card appeared from the settle records.
    assert!(app.ask_panels.is_empty());
}

#[test]
fn a_settled_record_without_a_live_card_draws_its_own_card() {
    // Resume of a session whose pending record is gone (compacted away, or
    // filtered by the waiter rule): the settlement is self-contained, so the
    // card is built from the event's own questions.
    let mut app = test_app();
    app.handle_event(settled_ask_event(
        AskEndState::Answered,
        Some("Flavor: vanilla"),
    ));
    assert_eq!(cell_kinds(&app), vec!["ask"]);
    let text = transcript_lines(&mut app).join("\n");
    assert!(text.contains("Which flavor?"), "{text}");
    assert!(text.contains("  → vanilla"), "{text}");
    assert!(
        app.ask_panels.is_empty(),
        "a settled record is never answerable"
    );
}

#[test]
fn an_ask_without_questions_reads_the_same_live_and_from_replay() {
    // An empty `ask` is not answerable: live answers it cancelled on the spot and leaves one warning line.
    // The record that follows carries no questions either, so a resume must leave that same line —
    // otherwise the same session reads differently depending on how you got there.
    let mut live = test_app();
    live.handle_event(WingEvent::Ask {
        tool_call_id: "call_ask".into(),
        questions: Vec::new(),
        meta: event_meta(),
    });
    live.handle_event(WingEvent::AskSettled {
        tool_call_id: "call_ask".into(),
        questions: Vec::new(),
        state: AskEndState::Cancelled,
        answer: None,
        meta: event_meta(),
    });

    let settled = serde_json::json!({
        "type": "ask_settled",
        "state": "cancelled",
        "tool_call_id": "call_ask",
        "questions": [],
        "created_at": "2026-01-01T00:00:00",
        "request_id": "req-fixture",
    });
    let mut replayed = test_app();
    replayed.handle_event(sync_event(
        Vec::new(),
        None,
        Vec::new(),
        vec![settled],
        None,
    ));

    assert_eq!(cell_kinds(&live), vec!["warning"]);
    assert_eq!(cell_kinds(&replayed), cell_kinds(&live));
    assert_eq!(
        transcript_lines(&mut replayed),
        transcript_lines(&mut live),
        "the empty-ask line is the same in both lanes"
    );
    assert!(replayed.ask_panels.is_empty());
}

#[test]
fn a_settled_record_without_questions_renders_nothing() {
    let mut app = test_app();
    app.handle_event(WingEvent::AskSettled {
        tool_call_id: "call_ask".into(),
        questions: Vec::new(),
        state: AskEndState::Answered,
        answer: Some("Flavor: vanilla".into()),
        meta: event_meta(),
    });
    assert_eq!(cell_kinds(&app), Vec::<&str>::new());
    assert!(app.ask_panels.is_empty());
}

// ── 发送方归属（origin）：live 路径的标注 ──────────────────────

/// 跨会话消息在收件方 mid-turn 时排队：**快照重建**的排队气泡同样带标注
/// （否则重连 / 切会话后 `↳ from` 会消失，提交后又出现）。
#[test]
fn a_snapshot_pending_message_keeps_its_sender_label() {
    use serde_json::json;

    let mut app = test_app();
    app.clear_welcome();
    let pending = json!([
        {
            "origin_request_id": "queued-from-child",
            "content": "done: all green",
            "media": [],
            "origin_session_id": "20261015-211837-child",
        }
    ]);
    app.handle_event(user_input_snapshot(json!([]), pending));

    let body = match app.chat.pending[0].cell.cell() {
        ChatCell::PendingUserMessage(body) => body.clone(),
        other => panic!("expected a pending user message, got {other:?}"),
    };
    assert_eq!(
        body.origin_session_id.as_deref(),
        Some("20261015-211837-child")
    );

    let drawn = drawn_frame(&mut app);
    assert!(drawn.contains("↳ from 20261015-211837-child"), "{drawn}");
}

/// `wing run` 投递的消息在**收到的会话**里也要标出谁发的（live 路径）。
///
/// 字段走 `user_message_committed`（正文从没被改过），TUI 在气泡内容的第一行画一条
/// `↳ from <sid>`；没有来源的消息（人自己打字）不画。
#[test]
fn a_committed_message_from_another_session_is_labelled() {
    let mut app = test_app();
    app.clear_welcome();
    app.handle_event(WingEvent::UserMessageCommitted {
        message_uuid: "uuid-origin".into(),
        origin_request_ids: vec!["req-origin".into()],
        content: "done: all green".into(),
        media: Vec::new(),
        sender: Some(crate::protocol::MessageSender::Agent),
        origin_session_id: Some("20261015-211837-child".into()),
        meta: event_meta(),
    });

    let body = app
        .chat
        .cells
        .iter()
        .find_map(|cell| match cell.cell() {
            ChatCell::UserMessage(body) => Some(body.clone()),
            _ => None,
        })
        .expect("committed user cell");
    assert_eq!(body.text, "done: all green", "正文一个字都不改");
    assert_eq!(
        body.origin_session_id.as_deref(),
        Some("20261015-211837-child")
    );

    let drawn = drawn_frame(&mut app);
    assert!(drawn.contains("↳ from 20261015-211837-child"), "{drawn}");
}

#[test]
fn a_wake_message_keeps_its_label_through_live_events_and_snapshots() {
    use serde_json::json;

    let mut live = test_app();
    live.clear_welcome();
    let mut resumed = test_app();
    resumed.clear_welcome();
    let pending = json!({
        "origin_request_id": "req-wake",
        "content": "source session settled",
        "media": [],
        "sender": "wake",
        "origin_session_id": "source",
    });
    live.handle_event(user_input_event("user_message_queued", pending.clone()));
    resumed.handle_event(user_input_snapshot(json!([]), json!([pending])));
    let label = "↳ wake from source";
    for app in [&mut live, &mut resumed] {
        assert_eq!(app.chat.pending.len(), 1);
        let frame = drawn_frame(app);
        assert!(frame.contains(label), "{frame}");
    }

    live.handle_event(user_input_event(
        "user_message_committed",
        json!({
            "message_uuid": "wake-message",
            "origin_request_ids": ["req-wake"],
            "content": "source session settled",
            "media": [],
            "sender": "wake",
            "origin_session_id": "source",
        }),
    ));
    resumed.handle_event(user_input_snapshot(
        json!([{
            "role": "user",
            "uuid": "wake-message",
            "content": "source session settled",
            "sender": "wake",
            "origin_session_id": "source",
        }]),
        json!([]),
    ));
    for app in [&mut live, &mut resumed] {
        assert!(app.chat.pending.is_empty());
        let mut terminal = test_terminal(60, 20);
        draw(app, &mut terminal);
        let buffer = terminal.backend().buffer();
        let frame = frame_text(buffer);
        assert_eq!(frame.matches(label).count(), 1, "{frame}");
        assert!(frame.contains("source session settled"), "{frame}");
        let arrow = buffer
            .content
            .iter()
            .find(|cell| cell.symbol() == "↳")
            .unwrap();
        assert_eq!(arrow.fg, app.palette().dim);
    }
}

#[test]
fn an_explicit_user_message_hides_the_source_session_label() {
    use serde_json::json;

    let mut app = test_app();
    app.clear_welcome();
    app.handle_event(user_input_event(
        "user_message_committed",
        json!({
            "message_uuid": "human-message",
            "origin_request_ids": ["req-local"],
            "content": "typed by me",
            "sender": "user",
            "origin_session_id": "source",
        }),
    ));

    let drawn = drawn_frame(&mut app);
    assert!(drawn.contains("typed by me"), "{drawn}");
    assert!(!drawn.contains('↳'), "{drawn}");
    assert!(!drawn.contains("source"), "{drawn}");
}

/// 真正上屏的一帧（文本形态）：标注行是气泡内容的第一行，所以断言必须读像素化之后的帧。
fn drawn_frame(app: &mut App) -> String {
    let mut term = test_terminal(60, 20);
    draw(app, &mut term);
    let buf = term.backend().buffer().clone();
    frame_text(&buf)
}
