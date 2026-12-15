//! Command routing lane tests — the table, its handlers, fetch results.
//!
//! Moved out of `app/mod.rs` when the lanes moved out of the composition
//! root: the assertions are unchanged, only their file changed.

use super::support::*;
use crate::app::commands;
use crate::app::intent::SessionUpdate;
use crate::app::*;
use crate::protocol::SessionSnapshot;
use crate::protocol::{EventMeta, SessionStatus, WingEvent};
use crate::shared::panels::SelectionPanel;
use crate::ui::chat_view::ChatCell;
use crate::ui::input_area::SubmitPayload;

/// Assert that `text` is consumed as a command (not sent to LLM).
fn assert_consumed(text: &str) {
    let mut app = test_app();
    assert!(
        app.try_frontend_command(text),
        "expected '{text}' to be consumed as a command"
    );
}

/// Assert that `text` is NOT consumed (falls through to LLM).
fn assert_not_consumed(text: &str) {
    let mut app = test_app();
    assert!(
        !app.try_frontend_command(text),
        "expected '{text}' to fall through to LLM"
    );
}

// ── Dispatch completeness: all known commands are consumed ──

#[test]
fn test_frontend_commands_consumed() {
    for cmd in [
        "/clear",
        "/new",
        "/copy",
        "/copy 1",
        "/find",
        "/find foo",
        "/tips",
    ] {
        assert_consumed(cmd);
    }
}

#[test]
fn test_http_commands_consumed() {
    for cmd in [
        "/context",
        "/skills",
        "/model",
        "/agents",
        "/model gpt-4o",
        "/agents coder",
        "/title",
        "/title my session",
        "/workdir",
        "/workdir /tmp",
        "/think",
        "/think on",
        "/think off",
        "/think high",
        "/yolo",
        "/yolo on",
        "/yolo off",
        "/compact",
        "/compact keep architecture decisions",
        "/btw what changed?",
        "/reload",
        "/fork abc-123",
        "/rewind def-456",
        "/session sess-789",
        "/ss sess-789",
    ] {
        assert_consumed(cmd);
    }
}

// ── /compact instruction parsing ────────────────────

#[test]
fn test_compact_command_parses_instruction() {
    // `/compact <侧重>` → instruction rides on the intent.
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact keep architecture decisions and pending TODOs"));
    let intents = app.drain_intents();
    assert!(
        matches!(
            &intents[..],
            [AppIntent::CompactSession {
                instruction: Some(i)
            }] if i == "keep architecture decisions and pending TODOs"
        ),
        "expected CompactSession with instruction, got {intents:?}"
    );

    // Bare `/compact` → default strategy (no instruction).
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    let intents = app.drain_intents();
    assert!(
        matches!(
            &intents[..],
            [AppIntent::CompactSession { instruction: None }]
        ),
        "expected CompactSession without instruction, got {intents:?}"
    );
}

// ── Bare commands with no args are consumed (usage toast) ──

#[test]
fn test_bare_commands_consumed() {
    for cmd in ["/find", "/fork", "/rewind", "/session", "/ss"] {
        assert_consumed(cmd);
    }
}

// ── Trailing space with empty args is consumed (not sent to LLM) ──

#[test]
fn test_trailing_space_consumed() {
    for cmd in [
        "/fork ",
        "/rewind ",
        "/session ",
        "/ss ",
        "/model ",
        "/agents ",
    ] {
        assert_consumed(cmd);
    }
}

// ── Unknown commands fall through to LLM ──

#[test]
fn test_unknown_commands_fall_through() {
    for cmd in ["hello world", "/unknown", "/forkabc", "fork abc", "/titlex"] {
        assert_not_consumed(cmd);
    }
}

// ── Intent correctness for key commands ──

#[test]
fn test_fork_produces_intent() {
    let mut app = test_app();
    app.try_frontend_command("/fork uuid-123");
    let intents = app.drain_intents();
    assert!(
        intents.iter().any(
            |i| matches!(i, AppIntent::ForkSession { target_uuid } if target_uuid == "uuid-123")
        )
    );
}

#[test]
fn test_rewind_produces_intent() {
    let mut app = test_app();
    app.try_frontend_command("/rewind uuid-456");
    let intents = app.drain_intents();
    assert!(intents.iter().any(
        |i| matches!(i, AppIntent::RewindSession { target_uuid } if target_uuid == "uuid-456")
    ));
}

#[test]
fn test_session_produces_intent() {
    let mut app = test_app();
    app.try_frontend_command("/session sess-abc");
    let intents = app.drain_intents();
    assert!(
        intents.iter().any(
            |i| matches!(i, AppIntent::ResumeSession { session_id } if session_id == "sess-abc")
        )
    );
}

#[test]
fn test_ss_alias_produces_intent() {
    let mut app = test_app();
    app.try_frontend_command("/ss sess-def");
    let intents = app.drain_intents();
    assert!(
        intents.iter().any(
            |i| matches!(i, AppIntent::ResumeSession { session_id } if session_id == "sess-def")
        )
    );
}

#[test]
fn test_model_command_opens_panel_instead_of_direct_switch() {
    // 4.6/4.7: `/model <name>` no longer switches directly — it opens the
    // panel exactly like `/model` (BREAKING).
    let mut app = test_app();
    app.model_sources = vec![model_group("p", &["gpt-4o"])];
    app.try_frontend_command("/model gpt-4o");
    assert!(app.model_panel.is_some(), "panel must open");
    assert_eq!(app.status.model, "unknown", "no direct model change");
    let intents = app.drain_intents();
    assert!(
        !intents
            .iter()
            .any(|i| matches!(i, AppIntent::UpdateSession(_))),
        "no direct switch request: {intents:?}"
    );
    assert!(intents.iter().any(|i| matches!(i, AppIntent::FetchModels)));
}

// ── /model panel (4.7) ──────────────────────────────────────

fn feed_models(app: &mut App, providers: Vec<wing_api_client::models::ProviderModels>) {
    let session_id = app.session_id().unwrap().to_owned();
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id,
        payload: crate::app::intent::FetchPayload::Directory {
            client_id: String::new(),
            directory: crate::app::intent::GatewayDirectory::Models(
                wing_api_client::models::ModelsResponse { providers },
            ),
        },
    });
}

#[test]
fn test_model_opens_panel_instantly_from_cache_and_preselects() {
    let mut app = test_app();
    app.model_sources = vec![model_group("p", &["m1", "m2"])];
    app.status.provider = Some("p".into());
    app.status.model = "m2".into();
    app.status.model_id = Some("m2".into());
    assert!(app.try_frontend_command("/model"));
    let panel = app.model_panel.as_ref().expect("panel opens from cache");
    assert_eq!(panel.current_page(), 0);
    assert_eq!(panel.cursor(), 1, "preselected the current model");
    assert_eq!(panel.committed_at(0), Some(1), "● on the current model");
    // Rendered in the transcript (like the Ask panel), not near the input.
    let rendered = picker_cell(&app).expect("picker cell shown in the chat");
    assert_eq!(rendered.cursor(), 1);
    let intents = app.drain_intents();
    assert!(
        intents.iter().any(|i| matches!(i, AppIntent::FetchModels)),
        "background refresh requested"
    );
}

#[test]
fn test_model_refused_while_working() {
    let mut app = test_app();
    app.model_sources = vec![model_group("p", &["m1"])];
    app.turn.working = true;
    assert!(app.try_frontend_command("/model"));
    assert!(app.model_panel.is_none(), "no panel while working");
    assert!(
        !app.drain_intents()
            .iter()
            .any(|i| matches!(i, AppIntent::FetchModels))
    );
    assert!(app.toast.is_some(), "refusal toast shown");
}

#[test]
fn test_model_panel_applies_the_id_of_the_selected_page() {
    // 同名模型跨 provider：id 各自独立，选中的是**当前 tab** 那一行的 id
    // （旧世界靠随行携带 provider 消歧；现在 id 本身就是消歧结果）。
    let mut app = test_app();
    app.model_sources = vec![
        model_group("dashscope", &["shared-a"]),
        model_group("dashscope-openai", &["shared-b"]),
    ];
    app.try_frontend_command("/model");
    app.drain_intents();
    app.handle_key(key(crossterm::event::KeyCode::Right)); // → second provider
    app.handle_key(key(crossterm::event::KeyCode::Enter)); // apply
    assert!(app.model_panel.is_none(), "panel closes on apply");
    assert!(
        picker_cell(&app).is_none(),
        "the transient picker cell disappears on apply"
    );
    let intents = app.drain_intents();
    assert!(
        intents.iter().any(|i| matches!(
            i,
            AppIntent::UpdateSession(SessionUpdate { model_id: Some(m), .. }) if m == "shared-b"
        )),
        "the selected row's id is required, got {intents:?}"
    );
}

#[test]
fn test_model_fetch_opens_panel_and_refreshes_in_place() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/model"));
    assert!(app.model_panel.is_none(), "no cache → wait for the fetch");
    feed_models(&mut app, vec![model_group("p", &["m1", "m2"])]);
    assert_eq!(app.model_panel.as_ref().unwrap().page_count(), 1);
    assert!(
        picker_cell(&app).is_some(),
        "the fetched result shows the picker cell"
    );
    // Move the cursor, then refresh: page and cursor stay put.
    app.handle_key(key(crossterm::event::KeyCode::Down));
    assert_eq!(app.model_panel.as_ref().unwrap().cursor(), 1);
    assert_eq!(
        picker_cell(&app).unwrap().cursor(),
        1,
        "the cell mirrors the navigation"
    );
    feed_models(&mut app, vec![model_group("p", &["m1", "m2", "m3"])]);
    assert_eq!(
        app.model_panel.as_ref().unwrap().cursor(),
        1,
        "in-place refresh keeps the cursor"
    );
    assert_eq!(
        picker_cell(&app).unwrap().models().len(),
        3,
        "the open cell refreshes in place"
    );
}

#[test]
fn test_model_fetch_empty_shows_toast_and_no_panel() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/model"));
    feed_models(&mut app, vec![]);
    assert!(app.model_panel.is_none());
    assert!(app.toast.is_some(), "empty result gives a hint");
}

#[test]
fn test_title_set_produces_intent() {
    let mut app = test_app();
    app.try_frontend_command("/title my project");
    let intents = app.drain_intents();
    assert!(intents.iter().any(
        |i| matches!(i, AppIntent::UpdateSession(SessionUpdate { title: Some(t), .. }) if t == "my project")
    ));
}

#[test]
fn test_bare_title_no_intent() {
    let mut app = test_app();
    app.try_frontend_command("/title");
    let intents = app.drain_intents();
    assert!(
        intents.is_empty(),
        "bare /title should only show toast, no intent"
    );
}

#[test]
fn test_bare_fork_no_intent() {
    let mut app = test_app();
    app.try_frontend_command("/fork");
    let intents = app.drain_intents();
    assert!(
        intents.is_empty(),
        "bare /fork should only show usage toast, no intent"
    );
}

// ── Composer pinning & scroll routing ────────────────────

#[test]
fn test_submit_jumps_to_bottom_and_queues_pending() {
    let mut app = test_app();
    app.chat.scroll_up(5); // reading history: auto_scroll=false
    app.input.set_text("hi");
    app.handle_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    ));
    assert!(
        app.chat.is_at_bottom(),
        "submit must pin the view to the bottom"
    );
    // Not committed to history yet — queued until the model accepts it.
    assert!(
        app.chat
            .cells
            .iter()
            .all(|c| !matches!(c.cell(), ChatCell::UserMessage(_))),
        "submitted message must not enter history before acceptance"
    );
    assert_eq!(app.chat.pending.len(), 1);
    assert!(matches!(
        app.chat.pending[0].cell.cell(),
        ChatCell::PendingUserMessage(s) if s.text == "hi"
    ));
}

#[test]
fn test_submit_intent_carries_pending_request_id() {
    let mut app = test_app();
    assert!(app.submit_message(SubmitPayload::text("hello")));

    assert_eq!(app.chat.pending.len(), 1);
    let pending_id = app.chat.pending[0].request_id.clone();

    let intents = app.drain_intents();
    let Some(AppIntent::SendMessage {
        request_id,
        tool_call_id,
        ..
    }) = intents.first()
    else {
        panic!("expected SendMessage intent");
    };
    assert_eq!(request_id, &pending_id);
    assert!(tool_call_id.is_none());
}

// ── The command table itself ────────────────────────────────────────────

/// Every command the router owns must be completable.
///
/// `/tips` 上线时漏掉的正是这条：路由表（`COMMANDS`）和补全兜底表
/// （`TUI_ONLY_COMMANDS`）是两份手写清单，新增一条命令只改前者，用户就永远
/// 看不到它 —— 表单靠人来同步迟早会漏，所以钉成断言。
#[test]
fn test_every_routed_command_is_offered_by_completion() {
    let offered = crate::ui::popup::command::tui_only_names();
    for route in commands::COMMANDS {
        let bare = route.name.trim_start_matches('/');
        assert!(
            offered.contains(&bare),
            "`{}` 能执行却不在补全表里（TUI_ONLY_COMMANDS 少了 `{bare}`）",
            route.name
        );
    }
}

#[test]
fn fetched_commands_keep_wire_defaults_and_local_completions() {
    use crate::app::intent::{FetchPayload, FetchResult};

    let mut app = test_app();
    app.input.set_text("/");
    app.update_popup_from_input();
    assert!(app.popup.active.render_data().is_some());
    let response = serde_json::from_value(serde_json::json!({
        "commands": [{"name": "server-command", "future_field": true}],
    }))
    .unwrap();
    app.handle_fetch_result(FetchResult {
        session_id: app.session_id().unwrap().to_owned(),
        payload: FetchPayload::Directory {
            client_id: String::new(),
            directory: crate::app::intent::GatewayDirectory::Commands(response),
        },
    });
    let cached: &[crate::protocol::CommandInfo] = &app.popup.cache.commands;
    assert_eq!(cached.len(), 1);
    assert!(cached[0].aliases.is_empty());
    assert!(cached[0].description.is_empty());
    assert!(cached[0].params.is_empty());
    let (rows, ..) = app.popup.active.render_data().expect("panel is open");
    assert!(rows.iter().any(|row| row.name == "/server-command"));
    assert!(rows.iter().any(|row| row.name == "/tips"));
}

#[test]
fn test_command_table_names_and_aliases_are_unique() {
    let mut seen = std::collections::BTreeSet::new();
    for route in commands::COMMANDS {
        assert!(seen.insert(route.name), "duplicate spelling {}", route.name);
        for alias in route.aliases {
            assert!(seen.insert(*alias), "duplicate spelling {alias}");
        }
    }
}

#[test]
fn test_command_table_rows_do_not_shadow_each_other() {
    // The table is matched in order, so a row that claims another row's
    // spelling would silently make that command unreachable.
    for (index, route) in commands::COMMANDS.iter().enumerate() {
        assert_eq!(
            commands::COMMANDS
                .iter()
                .position(|r| r.matches(route.name)),
            Some(index),
            "{} must resolve to its own row",
            route.name
        );
        for alias in route.aliases {
            assert_eq!(
                commands::COMMANDS.iter().position(|r| r.matches(alias)),
                Some(index),
                "{alias} must resolve to the row of {}",
                route.name
            );
        }
    }
}

#[test]
fn test_command_table_keeps_exact_and_argument_spellings_apart() {
    let find = |name: &str| {
        commands::COMMANDS
            .iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("{name} is in the table"))
    };

    // A command without arguments claims its exact spelling only: `/clear `
    // (or `/clear now`) is a plain message.
    let clear = find("/clear");
    assert!(clear.matches("/clear"));
    assert!(!clear.matches("/clear "));
    assert!(!clear.matches("/clear now"));

    // An argument-taking command claims both spellings, aliases included.
    let session = find("/session");
    assert!(session.matches("/session"));
    assert!(session.matches("/session sess-1"));
    assert!(session.matches("/ss sess-1"));
    assert!(!session.matches("/sessions sess-1"));
}

#[test]
fn test_every_table_row_is_reachable_through_the_router() {
    // The table is not a parallel list: each row is what the router actually
    // dispatches on, argument-taking rows included.
    for route in commands::COMMANDS {
        let mut app = test_app();
        let line = if route.takes_args {
            format!("{} ", route.name)
        } else {
            route.name.to_string()
        };
        assert!(
            app.try_frontend_command(&line),
            "'{line}' must be consumed by the router"
        );
    }
}

#[test]
fn test_stale_fetch_results_are_discarded() {
    use crate::app::intent::{FetchPayload, FetchResult};

    let mut app = test_app();
    app.handle_fetch_result(FetchResult {
        session_id: "some-other-session".into(),
        payload: FetchPayload::Toast {
            message: "boom".into(),
            is_error: true,
        },
    });
    assert!(
        app.toast.is_none(),
        "a result addressed to another session must not touch the UI"
    );

    app.handle_fetch_result(FetchResult {
        session_id: app.session_id().unwrap().to_owned(),
        payload: FetchPayload::Toast {
            message: "hello".into(),
            is_error: false,
        },
    });
    assert!(app.toast.is_some(), "the current session's result lands");
}

/// Feed a `FetchPayload::Info` result into the app (the `/api/session/info`
/// projection path).
fn feed_info(app: &mut App, model: &str, display_name: Option<&str>) {
    feed_info_full(app, model, None, None, display_name, vec![]);
}

/// 同 [`feed_info`]，但可以带上会话标签（pin 星标的真值来源）。
fn feed_info_with_tags(app: &mut App, model: &str, display_name: Option<&str>, tags: Vec<String>) {
    feed_info_full(app, model, None, None, display_name, tags);
}

/// 完整的 info 夹具：调用名 + 引用词 + provider 事实 + 展示名 + 标签。
fn feed_info_full(
    app: &mut App,
    model: &str,
    model_id: Option<&str>,
    provider_name: Option<&str>,
    display_name: Option<&str>,
    tags: Vec<String>,
) {
    use crate::app::intent::FetchPayload;
    use crate::app::intent::FetchResult;
    use wing_api_client::models::ContextStatsInfo;
    use wing_api_client::models::SessionInfoResponse;

    let session_id = app.session_id().unwrap().to_owned();
    app.handle_fetch_result(FetchResult {
        session_id,
        payload: FetchPayload::Info(Box::new(SessionInfoResponse {
            model: model.into(),
            model_id: model_id.map(str::to_string),
            provider_name: provider_name.map(str::to_string),
            model_display_name: display_name.map(str::to_string),
            template_name: None,
            api_url: "http://x".into(),
            tools: vec![],
            total_tokens: 0,
            context_window_tokens: 0,
            keep_recent_tokens: 0,
            thinking: false,
            reasoning_effort: None,
            yolo: false,
            session_name: None,
            workdir: None,
            parent_session_id: None,
            status: "idle".into(),
            context_stats: ContextStatsInfo {
                message_count: 0,
                total_tokens: 0,
            },
            skills_info: String::new(),
            skills: vec![],
            rules: vec![],
            system_prompt: String::new(),
            tags,
            tag_meta: Default::default(),
            usage: None,
        })),
    });
}

#[test]
fn test_info_carries_the_pin_state_of_the_current_session() {
    // 星标的真值只从这里来（`/api/session/info` 的 tags）：赋值错了方向就反，
    // 点一下想 unpin 结果又 add（幂等自愈，但用户看到的是"没反应"）。
    let mut app = test_app();
    assert!(!app.status.pinned);

    feed_info_with_tags(&mut app, "m", None, vec!["pin".into()]);
    assert!(app.status.pinned, "pin 标签 → 星标点亮");

    // 别的标签不算 pin；unpin 后（标签消失）星标熄灭。
    feed_info_with_tags(&mut app, "m", None, vec!["favorite".into()]);
    assert!(!app.status.pinned, "只有裸 `pin` 才算置顶");
    feed_info_with_tags(&mut app, "m", None, vec!["pin".into()]);
    feed_info_with_tags(&mut app, "m", None, vec![]);
    assert!(!app.status.pinned, "标签被移除 → 星标熄灭");
}

#[test]
fn test_info_display_name_prefers_the_gateway_and_falls_back_locally() {
    let mut app = test_app();
    app.status.provider = Some("qoder".into());
    app.status.model = "dfmodel".into();
    app.model_sources = vec![model_group_with_labels(
        "qoder",
        &["dfmodel"],
        &[("dfmodel", "DeepSeek-Flash")],
    )];

    // No label field: the local snapshot keeps the label on
    // reconnect — resolved by the reference word when one is present.
    feed_info_full(&mut app, "dfmodel", Some("dfmodel"), None, None, vec![]);
    assert_eq!(
        app.status.model_display_name.as_deref(),
        Some("DeepSeek-Flash")
    );

    // Current gateway: the shipped value wins over the local snapshot, and the
    // provider fact comes straight from the response (no clearing hack).
    feed_info_full(
        &mut app,
        "dfmodel",
        Some("dfmodel"),
        Some("qoder"),
        Some("Gateway Label"),
        vec![],
    );
    assert_eq!(
        app.status.model_display_name.as_deref(),
        Some("Gateway Label")
    );
    assert_eq!(app.status.provider.as_deref(), Some("qoder"));

    // Undeclared model: no label is invented, the raw name is the fallback.
    feed_info(&mut app, "mystery", None);
    assert_eq!(app.status.model, "mystery");
    assert_eq!(app.status.model_display_name, None);
}

#[test]
fn test_info_carries_model_id_and_provider_without_a_clearing_hack() {
    // 模型变了 + info 带 provider_name → provider 直接进 status（旧实现在模型变化时
    // 清空 provider，因为 info 那时不带它；现在权威值随 info 一起到）。
    let mut app = test_app();
    app.status.model = "old-model".into();
    app.status.provider = Some("old-provider".into());
    app.status.model_id = Some("old-id".into());

    feed_info_full(
        &mut app,
        "dfmodel-2026",
        Some("ds-flash"),
        Some("qoder"),
        None,
        vec![],
    );
    assert_eq!(app.status.model, "dfmodel-2026");
    assert_eq!(app.status.model_id.as_deref(), Some("ds-flash"));
    assert_eq!(
        app.status.provider.as_deref(),
        Some("qoder"),
        "provider 是权威字段，不是被清空的旧缓存"
    );
}

// ── Session list: the tree order + the two-layer pin ──

/// `/session`（`/ss`）的候选缓存按**树序**排列（唯一实现
/// `shared::session_tree`，与 `wing ps --tree` 共用）：子会话跟在父下面，pin 的根
/// 连同子树整块上浮，子节点的 pin 只在兄弟组内说话。行序由每行自足的排序键
/// （pin 时间 / 子树注意力 / 子树活跃 / id）决定；面板的画法是层视图，见本模块
/// 下半的用例。
///
/// 三条旧重排键的**旧语义**都被逐一覆盖（它们都不再定序）：
/// - **workspace 匹配**：inactive 行的 workspace 正是启动目录，active 行的不是；
/// - **状态 rank 表**：`waiting` 确实会提前，但只经子树注意力——同一个 payload 里
///   更旧的 `working` 行没有这个待遇；
/// - **后端基准序**（active 优先）也不再是行序的来源。
mod session_list {
    use crate::app::App;
    use crate::app::intent::AppIntent;
    use crate::app::tests::support::key;
    use crate::config::AppConfig;
    use crate::config::ThemePalette;
    use crate::shared::pinning::PIN_TAG;
    use crate::ui::popup::selection::LevelHeader;
    use crate::ui::popup::selection::SelectionPopup;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;
    use wing_api_client::models::SessionInfo;
    use wing_api_client::models::TagMeta;

    /// `Ctrl+<letter>`：层视图的翻页键。
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// `pinned_at` 给出时带 `pin` 标签与对应记录。
    fn session(
        id: &str,
        name: &str,
        ws: &str,
        status: &str,
        at: &str,
        pinned_at: Option<&str>,
    ) -> SessionInfo {
        let tags = if pinned_at.is_some() {
            vec![PIN_TAG.to_string()]
        } else {
            vec![]
        };
        let tag_meta = pinned_at
            .map(|stamp| {
                [(
                    PIN_TAG.to_string(),
                    TagMeta {
                        added_at: Some(stamp.to_string()),
                    },
                )]
                .into_iter()
                .collect()
            })
            .unwrap_or_default();
        SessionInfo {
            id: id.into(),
            name: Some(name.into()),
            created_at: None,
            template_name: None,
            workspace: Some(ws.into()),
            parent_session_id: None,
            last_interaction: Some(at.into()),
            last_turn_end: None,
            last_turn_subtype: None,
            status: status.into(),
            tags,
            tag_meta,
            model_id: None,
            model_name: None,
            provider_name: None,
            model_display_name: None,
        }
    }

    fn app() -> App {
        App::new(
            "test-session".into(),
            AppConfig::default(),
            Some("/launch/project".into()),
        )
    }

    /// 一次订阅快照（重连语义：先断开再连上），并把行喂给打开的面板。
    fn feed(app: &mut App, sessions: Vec<SessionInfo>) {
        use wing_api_client::models::{SessionListRow, SessionListSnapshot};
        app.session_sidebar.connection_changed(false);
        app.session_sidebar.connection_changed(true);
        let generation = app
            .session_sidebar
            .watch_action(true)
            .expect("the subscription is due");
        let sessions = sessions
            .into_iter()
            .map(|info| SessionListRow {
                info,
                sort_time: 0.0,
            })
            .collect();
        app.session_sidebar.finish_watch(
            generation,
            Ok(SessionListSnapshot {
                generation,
                seq: 0,
                sessions,
            }),
        );
        app.apply_watched_session_picker();
    }

    fn ids(app: &App) -> Vec<&str> {
        app.popup
            .cache
            .sessions
            .iter()
            .map(|c| c.id.as_str())
            .collect()
    }

    /// 把 `s` 挂到 `parent` 名下（血缘：谁创建了我）。
    fn under(mut s: SessionInfo, parent: &str) -> SessionInfo {
        s.parent_session_id = Some(parent.into());
        s
    }

    #[test]
    fn test_flat_list_orders_by_attention_then_subtree_activity() {
        let mut app = app();
        feed(
            &mut app,
            vec![
                // active（在内存里）且时间最新，但 workspace 与启动目录不匹配。
                session(
                    "active-new",
                    "current work",
                    "/elsewhere/project",
                    "idle",
                    "2025-06-01T00:00:00",
                    None,
                ),
                // 在等人类回答：注意力把它提到最前（时间更旧也一样）。
                session(
                    "active-old-waiting",
                    "waiting for me",
                    "/elsewhere/project",
                    "waiting",
                    "2025-01-01T00:00:00",
                    None,
                ),
                // inactive 的时间居中，workspace 正是启动目录。
                session(
                    "inactive-mid",
                    "old work",
                    "/launch/project",
                    "inactive",
                    "2025-03-01T00:00:00",
                    None,
                ),
                // 在跑轮次但不是注意力：时间最旧就排最后。
                session(
                    "active-older-working",
                    "busy, nobody waits",
                    "/elsewhere/project",
                    "working",
                    "2024-01-01T00:00:00",
                    None,
                ),
            ],
        );

        assert_eq!(
            ids(&app),
            [
                "active-old-waiting",
                "active-new",
                "inactive-mid",
                "active-older-working",
            ],
            "注意力（自己或后代在等你）压过活跃度，其余按最后交互降序；\
             workspace 与状态 rank 表都不参与（`waiting` 只经注意力影响行序）"
        );
        assert_eq!(app.popup.cache.sessions[0].status, "waiting");
        assert_eq!(
            app.popup.cache.sessions[1].last_interaction,
            "2025-06-01T00:00:00"
        );
        // workspace 随候选带下来（展示 + 搜索），但不参与排序。
        assert_eq!(app.popup.cache.sessions[2].workspace, "/launch/project");
    }

    #[test]
    fn test_children_follow_their_parent_in_tree_order() {
        // A → B → G，且 B 之后还有兄弟 C：深度优先的树序（G 夹在 B 与 C 之间）。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session(
                    "r2",
                    "other root",
                    "/ws",
                    "idle",
                    "2025-06-01T00:00:00",
                    None,
                ),
                session("A", "the team", "/ws", "idle", "2025-01-01T00:00:00", None),
                under(
                    session(
                        "B",
                        "worker one",
                        "/ws",
                        "idle",
                        "2025-02-01T00:00:00",
                        None,
                    ),
                    "A",
                ),
                under(
                    session(
                        "C",
                        "worker two",
                        "/ws",
                        "idle",
                        "2025-03-01T00:00:00",
                        None,
                    ),
                    "A",
                ),
                under(
                    session(
                        "G",
                        "sub-worker",
                        "/ws",
                        "idle",
                        "2025-04-01T00:00:00",
                        None,
                    ),
                    "B",
                ),
            ],
        );

        assert_eq!(ids(&app), ["r2", "A", "B", "G", "C"]);
    }

    #[test]
    fn test_a_pinned_root_floats_with_its_whole_subtree() {
        let mut app = app();
        feed(
            &mut app,
            vec![
                session(
                    "busy",
                    "recent work",
                    "/ws",
                    "idle",
                    "2025-06-01T00:00:00",
                    None,
                ),
                session(
                    "pinned",
                    "the team",
                    "/ws",
                    "inactive",
                    "2025-01-01T00:00:00",
                    Some("2025-05-01T09:00:00"),
                ),
                under(
                    session(
                        "worker",
                        "worker",
                        "/ws",
                        "idle",
                        "2025-02-01T00:00:00",
                        None,
                    ),
                    "pinned",
                ),
            ],
        );

        assert_eq!(
            ids(&app),
            ["pinned", "worker", "busy"],
            "pin 的根连同子树整块上浮（置顶区只对根开放）"
        );
    }

    #[test]
    fn test_a_pinned_child_leads_its_siblings_without_moving_the_parent() {
        // 子节点的 pin 只在兄弟组内说话：它排到兄弟组第一，但既不提升自己
        // （仍然在父下面），也不影响父节点在根组里的位置（父的子树活跃时间
        // 比根兄弟旧，pin 时间不算进父的排序键）。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("busy", "recent", "/ws", "idle", "2025-06-01T00:00:00", None),
                session("parent", "team", "/ws", "idle", "2025-01-01T00:00:00", None),
                under(
                    session(
                        "kid-pinned",
                        "kid",
                        "/ws",
                        "idle",
                        "2025-02-01T00:00:00",
                        Some("2025-05-01T09:00:00"),
                    ),
                    "parent",
                ),
                under(
                    session(
                        "kid-newer",
                        "newer kid",
                        "/ws",
                        "idle",
                        "2025-03-01T00:00:00",
                        None,
                    ),
                    "parent",
                ),
            ],
        );

        assert_eq!(ids(&app), ["busy", "parent", "kid-pinned", "kid-newer"]);
    }

    #[test]
    fn test_a_ghost_parent_degrades_to_a_root() {
        // 父不在列表里（被删 / memory 后端重启 / 弱引用的野生值）→ 升为根，
        // 不挂死、不污染健康行。
        let mut app = app();
        feed(
            &mut app,
            vec![
                under(
                    session(
                        "orphan",
                        "lost child",
                        "/ws",
                        "idle",
                        "2025-06-01T00:00:00",
                        None,
                    ),
                    "ghost",
                ),
                session(
                    "healthy",
                    "fine",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    None,
                ),
            ],
        );

        assert_eq!(ids(&app), ["orphan", "healthy"]);
    }

    // ── 层视图（一次一层） ───────────────────────────────────────

    /// 面板当前的行（id，按渲染顺序）。
    ///
    /// **不重投影**：`update_popup_from_input` 会按草稿重建 popup，光标随之回到第一条
    /// ——读行集的助手不该顺手改掉被测的状态。
    fn panel_ids(app: &App) -> Vec<String> {
        let (rows, ..) = app.popup.active.render_data().expect("panel is open");
        rows.iter().map(|r| r.name.clone()).collect()
    }

    /// 面板每条行的行 1 文本（宽 60 渲染成一帧）。
    ///
    /// 层标题行先占顶上一行，所以第 `i` 条的行 1 在 `header_h + i * 2`（与
    /// `SelectionPopup::render` 的扣减同一份账）。
    fn panel_line1s(app: &App) -> Vec<String> {
        let (rows, state, filter, header) = app.popup.active.render_data().expect("panel is open");
        let count = rows.len();
        let header_h = header.map_or(0, LevelHeader::height);
        let area = Rect::new(0, 0, 60, (count * 2).max(1) as u16 + header_h);
        let mut buf = Buffer::empty(area);
        let palette = ThemePalette::default();
        let mut popup = SelectionPopup::new(rows, state, filter, &palette);
        if let Some(header) = header {
            popup = popup.with_header(header);
        }
        popup.render(area, &mut buf);
        (0..count)
            .map(|i| {
                (0..60u16)
                    .map(|x| buf[(x, header_h + (i * 2) as u16)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// 面板的层标题（当前层的名字；根层 = `None`）。
    fn panel_level_title(app: &App) -> Option<String> {
        let (.., Some(header)) = app.popup.active.render_data().expect("panel is open") else {
            panic!("session panel has a header");
        };
        header.title.clone()
    }

    /// 40 个子会话的 pinned 任务（现场形状）+ 另一个根。
    fn subs_fixture() -> Vec<SessionInfo> {
        let mut sessions = vec![
            session(
                "boss",
                "the team",
                "/ws",
                "inactive",
                "2025-01-01T00:00:00",
                Some("2025-05-01T09:00:00"),
            ),
            session(
                "other",
                "another task",
                "/ws",
                "idle",
                "2025-02-01T00:00:00",
                None,
            ),
        ];
        for i in 0..40 {
            let status = if i == 0 { "waiting" } else { "idle" };
            sessions.push(under(
                session(
                    &format!("kid-{i:02}"),
                    &format!("worker {i:02}"),
                    "/ws",
                    status,
                    "2025-03-01T00:00:00",
                    None,
                ),
                "boss",
            ));
        }
        sessions
    }

    #[test]
    fn test_a_forty_child_task_is_one_row_at_the_root_level() {
        // 用户按 40 多次 ↓ 才能到下一个关心的事——现在那个任务占 1 行。
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_ids(&app), ["boss", "other"]);
        let lines = panel_line1s(&app);
        assert!(
            lines[0].contains("▸40 ?1"),
            "后代总数与在等你的条数：{lines:?}"
        );
        assert!(!lines[1].contains('▸'), "没有后代的根不带徽章：{lines:?}");
    }

    #[test]
    fn test_typing_in_the_level_view_starts_the_search() {
        // 层视图的空过滤词 = 「当前层」而不是「搜索态」：一个字符必须进搜索词。
        // 落回 composer 会把命令名改写成 `/ssk` —— 面板关掉、层位置一起丢。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("alpha", "first", "/ws", "idle", "2025-01-02T00:00:00", None),
                session("beta", "second", "/ws", "idle", "2025-01-01T00:00:00", None),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_ids(&app), ["alpha", "beta"]);

        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.input.text(), "/ss b", "字符进了命令的参数区");
        assert_eq!(
            app.popup.active.session_panel_command(),
            Some("/ss"),
            "面板还在会话子命令态"
        );
        let (rows, state, filter, header) = app.popup.active.render_data().expect("panel is open");
        assert_eq!(filter, "b", "面板进入搜索态");
        assert_eq!(header, Some(&LevelHeader::default()), "搜索态没有标题行");
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["beta"]
        );
        assert_eq!(state.selected, 0);

        // Esc 阶梯不受影响：搜索态的那个 Esc 仍然关面板。
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.popup.active.is_active(), "Esc 关面板");
    }

    #[test]
    fn test_typing_into_an_existing_filter_word_is_plain_draft_editing() {
        // 过滤词已有内容 = 用户正在改搜索词：字符与退格都照旧归 composer。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("alpha", "first", "/ws", "idle", "2025-01-02T00:00:00", None),
                session("beta", "second", "/ws", "idle", "2025-01-01T00:00:00", None),
            ],
        );
        app.input.set_text("/ss b");
        app.update_popup_from_input();
        assert!(!app.popup.active.session_level_view(), "前提：搜索态");

        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.input.text(), "/ss be");
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.input.text(), "/ss b");
        assert_eq!(
            app.popup.active.session_panel_command(),
            Some("/ss"),
            "搜索态自始至终都在同一个面板里"
        );
    }

    #[test]
    fn test_typing_in_another_candidate_panel_still_edits_the_draft() {
        // 只有会话面板的层视图接管字符：其它候选面板（`/fork`）维持今天的行为 ——
        // 字符照常进 composer（草稿变成 `/fork x`，面板块照旧由 `update_popup_from_input`
        // 重新判定）。
        let mut app = app();
        app.popup.cache.branches = vec![("uuid-1".into(), "preview".into())];
        app.input.set_text("/fork ");
        app.update_popup_from_input();
        assert!(app.popup.active.is_active(), "前提：候选面板");

        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.input.text(), "/fork x");
    }

    #[test]
    fn test_enter_and_back_keep_the_cursor_on_the_row_you_came_from() {
        // 两个根，要进去的那个**排在第二行**：这样「光标回到它」与「光标跳回第一条」
        // 才是可区分的两件事。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("aaa", "newer", "/ws", "idle", "2025-02-01T00:00:00", None),
                session("zzz", "older", "/ws", "idle", "2025-01-01T00:00:00", None),
                under(
                    session("kid", "worker", "/ws", "idle", "2025-01-02T00:00:00", None),
                    "zzz",
                ),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_ids(&app), ["aaa", "zzz"], "按子树活跃定序");
        app.drain_intents();

        // ↓ 到第二行，→ 进入它的子会话。
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Right));
        assert_eq!(panel_ids(&app), ["kid"], "层里只剩它的直接子");
        assert_eq!(app.popup.active.selected_name(), Some("kid"));
        assert!(app.drain_intents().is_empty(), "切层不重取数据");

        // 光标离开顶部再退层：回到你刚才进来的那一行（下标 1，不是第一条）。
        app.handle_key(key(KeyCode::Left));
        assert_eq!(panel_ids(&app), ["aaa", "zzz"]);
        assert!(app.drain_intents().is_empty(), "退层不重取数据");
        let (_, state, ..) = app.popup.active.render_data().expect("panel is open");
        assert_eq!(state.selected, 1, "光标回到第二行");
        assert_eq!(app.popup.active.selected_name(), Some("zzz"));
    }

    #[test]
    fn test_entering_puts_the_cursor_on_the_current_session_row() {
        // 当前会话是 boss 的一个子会话：进层后光标应当落在它那一行。
        let mut app = app();
        app.view = crate::app::draft::SessionView::session("kid-07".into());
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.popup.active.selected_name(), Some("kid-07"));
    }

    #[test]
    fn test_the_current_session_marks_its_row_and_its_root_ancestor() {
        let mut app = app();
        app.view = crate::app::draft::SessionView::session("kid-07".into());
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        let rows = {
            app.update_popup_from_input();
            let (rows, ..) = app.popup.active.render_data().expect("panel is open");
            rows.iter()
                .map(|r| {
                    let level = r.rich.as_ref().and_then(|rich| rich.level.as_ref());
                    (r.name.clone(), level.is_some_and(|l| l.current))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows,
            vec![("boss".into(), true), ("other".into(), false)],
            "根层标的是当前会话的根祖先"
        );

        app.handle_key(key(KeyCode::Right));
        let (rows, ..) = app.popup.active.render_data().expect("panel is open");
        let marked: Vec<&str> = rows
            .iter()
            .filter(|r| {
                r.rich
                    .as_ref()
                    .and_then(|rich| rich.level.as_ref())
                    .is_some_and(|level| level.current)
            })
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(marked, ["kid-07"], "进了根祖先的层，标的换成我自己");
    }

    #[test]
    fn test_the_root_level_lists_every_session_the_user_created() {
        // 根层 = 用户自己开的会话：一行不少，与会话在不在内存无关（逐出只是后端的记账）。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("live", "alive", "/ws", "idle", "2025-02-01T00:00:00", None),
                session(
                    "parked",
                    "evicted",
                    "/ws",
                    "inactive",
                    "2025-01-01T00:00:00",
                    None,
                ),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_ids(&app), ["live", "parked"]);
    }

    #[test]
    fn test_a_level_lists_its_inactive_children_too() {
        // 逐出与否是后端的记账：`→` 进去的那一层一行不少（用户不必知道它在不在内存）。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("root", "root", "/ws", "idle", "2025-01-01T00:00:00", None),
                under(
                    session("live", "alive", "/ws", "idle", "2025-02-01T00:00:00", None),
                    "root",
                ),
                under(
                    session(
                        "parked",
                        "evicted",
                        "/ws",
                        "inactive",
                        "2025-03-01T00:00:00",
                        None,
                    ),
                    "root",
                ),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Right));
        assert_eq!(
            panel_ids(&app),
            ["parked", "live"],
            "顺序 = 森林全序（更活跃的 parked 在前）"
        );
        assert_eq!(panel_level_title(&app).as_deref(), Some("root"));

        // 退回去：根层不占标题行。
        app.handle_key(key(KeyCode::Left));
        assert_eq!(panel_level_title(&app), None);
    }

    #[test]
    fn test_the_level_title_names_the_level_and_never_at_the_root() {
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_level_title(&app), None, "根层不占行");
        app.handle_key(key(KeyCode::Right));
        assert_eq!(
            panel_level_title(&app).as_deref(),
            Some("the team"),
            "标题行命名当前层（标题）"
        );
        // 层 ≥1 的 Esc 是退层，不是关闭面板。
        app.handle_key(key(KeyCode::Esc));
        assert!(app.popup.active.is_active(), "Esc 退层后面板还在");
        assert_eq!(app.popup.level_view.depth(), 0);
        // 根层的 Esc 回到今天的阶梯（关面板）。
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.popup.active.is_active());
    }

    #[test]
    fn test_a_leaf_has_no_subs_to_enter() {
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.popup.active.move_down(); // 光标到 "other"（没有子会话）
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.popup.level_view.depth(), 0, "无子 = no-op");
    }

    #[test]
    fn test_a_cyclic_parent_offers_nothing_to_enter() {
        // A ↔ B（手改 metadata）：内核把两者升为根、断开那条边 ⇒ 谁都没有 subs。
        // 面板因此不把「→」变成一次进入空层的旅行。
        let mut app = app();
        feed(
            &mut app,
            vec![
                under(
                    session("A", "a", "/ws", "idle", "2025-01-02T00:00:00", None),
                    "B",
                ),
                under(
                    session("B", "b", "/ws", "idle", "2025-01-01T00:00:00", None),
                    "A",
                ),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert_eq!(panel_ids(&app), ["A", "B"]);
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.popup.level_view.depth(), 0, "两个根都没有 subs");
        assert!(app.popup.active.is_active(), "面板留着");
    }

    #[test]
    fn test_an_archived_scope_falls_back_to_the_root_level() {
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.popup.level_view.depth(), 1);

        // 刷新回来的 payload 里那一层已经不在了（归档 / 删除）。
        let mut sessions = subs_fixture();
        sessions.retain(|s| s.id == "other");
        feed(&mut app, sessions);
        assert_eq!(app.popup.level_view.depth(), 0, "回落根层，不报错");
        assert_eq!(panel_ids(&app), ["other"]);
    }

    #[test]
    fn test_enter_switches_to_the_session_at_any_level() {
        // Enter 永远是「切到该行会话」，不是「进层」——进了层也一样。
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Right));
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Down)); // kid-01
        app.await_session_snapshot("pending-session".into());
        app.handle_key(key(KeyCode::Enter));
        let resumed = app
            .drain_intents()
            .into_iter()
            .find_map(|intent| match intent {
                AppIntent::ResumeSession { session_id } => Some(session_id),
                _ => None,
            });
        assert_eq!(resumed.as_deref(), Some("kid-01"));
        assert!(!app.popup.active.is_active(), "切走后面板关掉");
    }

    #[test]
    fn test_paging_moves_by_a_screen_and_clamps() {
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.handle_key(key(KeyCode::Right)); // 40 条子会话

        let selected = |app: &App| app.popup.active.selected_name().map(str::to_string);
        app.handle_key(ctrl('d'));
        assert_eq!(selected(&app).as_deref(), Some("kid-06"), "一屏 = 6 条");
        app.handle_key(ctrl('d'));
        assert_eq!(selected(&app).as_deref(), Some("kid-12"));
        app.handle_key(ctrl('u'));
        assert_eq!(selected(&app).as_deref(), Some("kid-06"));
        // 两端钳住（不环绕）：连按到顶仍然停在第一条。
        for _ in 0..10 {
            app.handle_key(ctrl('u'));
        }
        assert_eq!(selected(&app).as_deref(), Some("kid-00"));
    }

    /// 真正上屏的帧文本（每行一条）。
    fn frame_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
        use crate::app::tests::support::{draw, test_terminal};
        let mut term = test_terminal(width, height);
        draw(app, &mut term);
        let buf = term.backend().buffer();
        (buf.area.y..buf.area.bottom())
            .map(|y| {
                (buf.area.x..buf.area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// 帧里含 `needle` 的第一行下标。
    fn row_of(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}:\n{}", frame_rows(rows)))
    }

    #[test]
    fn test_the_level_view_draws_badges_and_the_level_title_on_screen() {
        // 端到端：真帧缓冲里的行——任务行带徽章、行 2 与行 1 对齐；进层后层标题行在
        // 顶部，两个孩子各一行（无前缀、无树块）。
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("A", "the team", "/ws", "idle", "2025-01-01T00:00:00", None),
                under(
                    session(
                        "B",
                        "worker one",
                        "/ws",
                        "idle",
                        "2025-02-01T00:00:00",
                        None,
                    ),
                    "A",
                ),
                under(
                    session(
                        "C",
                        "worker two",
                        "/ws",
                        "waiting",
                        "2025-03-01T00:00:00",
                        None,
                    ),
                    "A",
                ),
            ],
        );
        app.input.set_text("/ss");
        app.update_popup_from_input();

        let rows = frame_lines(&mut app, 60, 32);
        // 根层：A 一行带 sub 徽章（2 个子，其中 1 个在等你）。行 1 用时间标签定位
        // （A 的 LAST 是子树最大活跃 = C 的时间；标题在行 2）。
        let a = row_of(&rows, "[03-01 00:00]");
        assert!(rows[a].contains("▸2 ?1"), "{}", frame_rows(&rows));
        // 行 2 的标题缩进 = 行 1 的图标列 + 3（层视图的 gutter 也算在内）。
        let icon_col = rows[a].chars().take_while(|c| *c != '●').count();
        let title_col = rows[a + 1].chars().take_while(|c| *c == ' ').count();
        assert_eq!(title_col, icon_col + 3, "{}", frame_rows(&rows));

        // 进层：层标题行在最上面一行，两个孩子各一行。
        app.handle_key(key(KeyCode::Right));
        let rows = frame_lines(&mut app, 60, 32);
        let header_row = row_of(&rows, "· ← back");
        assert!(
            rows[header_row].trim_start().starts_with("the team"),
            "层标题行命名当前层：{}",
            frame_rows(&rows)
        );
        let b = row_of(&rows, "[02-01 00:00]");
        let c = row_of(&rows, "[03-01 00:00]");
        assert!(
            header_row < c && c < b,
            "层标题行在最上面，层内按注意力定序（在等你的 C 在 B 之前）：{}",
            frame_rows(&rows)
        );
        assert!(
            !rows[b].contains('├') && !rows[b].contains('└'),
            "层视图无前缀：{}",
            frame_rows(&rows)
        );
    }

    #[test]
    fn test_the_search_state_keeps_the_previous_row_shape() {
        // 搜索态与树形之前逐字一致：无徽章、无标记、无标题行、两行形状不变。
        let mut app = app();
        feed(&mut app, subs_fixture());
        app.input.set_text("/ss worker");
        app.update_popup_from_input();
        assert_eq!(panel_level_title(&app), None, "搜索态没有标题行");
        let lines = panel_line1s(&app);
        assert_eq!(
            lines[0], " ? /ws [03-01 00:00]",
            "在等你的那条：状态图标照旧"
        );
        assert_eq!(
            lines[1], " ● /ws [03-01 00:00]",
            "搜索行 1 的形状与树形之前一致"
        );
        assert!(!lines[0].contains('▸'), "{lines:?}");
        assert!(!lines[0].starts_with('❯'), "{lines:?}");

        // 匹配照旧是跨层全量：所有 kid 都叫 "worker NN"。
        let ids = panel_ids(&app);
        assert_eq!(ids.len(), 40);
        assert_eq!(ids[0], "kid-00");
    }

    /// 行文本的调试视图（断言消息用）。
    fn frame_rows(rows: &[String]) -> String {
        rows.iter().map(|r| format!("|{r}|\n")).collect::<String>()
    }

    #[test]
    fn test_pinned_sessions_float_to_the_top_even_when_inactive() {
        let mut app = app();
        feed(
            &mut app,
            vec![
                session(
                    "active-new",
                    "current work",
                    "/ws",
                    "idle",
                    "2025-06-01T00:00:00",
                    None,
                ),
                session(
                    "inactive-pinned",
                    "pinned yesterday",
                    "/ws",
                    "inactive",
                    "2025-01-01T00:00:00",
                    Some("2025-05-01T09:00:00"),
                ),
            ],
        );

        assert_eq!(
            ids(&app),
            ["inactive-pinned", "active-new"],
            "pin 是前端的第一排序键：即使 inactive 也置顶"
        );
        assert!(app.popup.cache.sessions[0].pinned);
    }

    /// pin 标签在、但 `tag_meta` 里没有对应记录（时间未知的真样本）。
    fn pinned_without_record(mut s: SessionInfo) -> SessionInfo {
        s.tags = vec![PIN_TAG.to_string()];
        s.tag_meta.clear();
        s
    }

    #[test]
    fn test_later_pins_sort_earlier_and_unknown_times_sort_last() {
        let mut app = app();
        feed(
            &mut app,
            vec![
                session(
                    "old-pin",
                    "old",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    Some("2025-01-02T00:00:00"),
                ),
                session(
                    "loose-pin",
                    "hand-tagged",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    Some("nonsense"),
                ),
                session(
                    "new-pin",
                    "new",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    Some("2025-06-02T00:00:00"),
                ),
                pinned_without_record(session(
                    "bare-pin",
                    "no record",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    None,
                )),
            ],
        );

        // 有时间的按时间降序；时间未知 / 不可解析的 pin 排在其后，两者并列
        // （活跃度同分）时按 id 升序（`Forest::build` 的确定性 tie-break）。
        assert_eq!(ids(&app), ["new-pin", "old-pin", "bare-pin", "loose-pin"]);
    }

    #[test]
    fn test_refresh_reselects_the_row_by_id() {
        let mut app = app();
        feed(
            &mut app,
            vec![
                session("first", "one", "/ws", "idle", "2025-01-02T00:00:00", None),
                session("second", "two", "/ws", "idle", "2025-01-01T00:00:00", None),
            ],
        );
        // 树序（时间降序）把更旧的 second 放在第二行。
        assert_eq!(ids(&app), ["first", "second"]);
        app.input.set_text("/ss");
        app.update_popup_from_input();
        app.popup.active.move_down(); // 用户把光标移到第二行
        assert_eq!(app.popup.active.selected_name(), Some("second"));

        // 刷新响应：行序翻转（second 被 pin）——光标跟着 id 走。
        feed(
            &mut app,
            vec![
                session("first", "one", "/ws", "idle", "2025-01-02T00:00:00", None),
                session(
                    "second",
                    "two",
                    "/ws",
                    "idle",
                    "2025-01-01T00:00:00",
                    Some("2025-07-01T00:00:00"),
                ),
            ],
        );
        assert_eq!(ids(&app), ["second", "first"]);
        assert_eq!(
            app.popup.active.selected_name(),
            Some("second"),
            "刷新后光标按 session id 重定位，不留在旧下标上"
        );
    }
}

// ── The `/ss` panel renders the subscribed rows; it never fetches ──

#[test]
fn test_opening_the_session_panel_applies_the_watched_rows() {
    use crate::shared::session_list::SessionCandidate;
    use crate::ui::popup::ActivePopup;

    let mut app = test_app();
    app.popup.cache.sessions = vec![SessionCandidate {
        id: "s1".into(),
        title: "Test".into(),
        workspace: "/tmp".into(),
        status: "idle".into(),
        last_interaction: "2025-01-01T00:00:00Z".into(),
        pinned: false,
        parent: None,
        pin_added_at: None,
    }];
    app.popup.cache.sessions_fetched = true;

    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert!(
        matches!(app.popup.active, ActivePopup::SubCommand { .. }),
        "the cached rows render the panel"
    );
    assert!(
        app.drain_intents().is_empty(),
        "opening the panel must not ask the gateway for the list"
    );

    app.input.set_text("/ss work");
    app.update_popup_from_input();
    assert!(
        app.drain_intents().is_empty(),
        "typing filters, it does not fetch"
    );

    app.input.clear();
    app.update_popup_from_input();
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert!(
        app.drain_intents().is_empty(),
        "reopening does not fetch either"
    );
}

#[test]
fn test_opening_the_panel_with_an_empty_cache_waits_for_the_subscription() {
    use crate::ui::popup::ActivePopup;

    let mut app = test_app();
    assert!(!app.popup.cache.has_sessions());

    app.input.set_text("/ss");
    app.update_popup_from_input();
    // 还没有行集：面板给可见的「加载中」占位（不是无声的命令列表），等订阅推送。
    match &app.popup.active {
        ActivePopup::SubCommand { rows, header, .. } => {
            assert!(rows.is_empty(), "还没有行集");
            assert_eq!(header.title.as_deref(), Some("会话列表加载中…"));
        }
        other => panic!("expected a loading status panel, got {other:?}"),
    }
    let intents = app.drain_intents();
    assert!(
        intents.is_empty(),
        "nothing to request: rows arrive by push, got {intents:?}"
    );
}

// ── The streaming guard vs. the panels that still fetch ──

#[test]
fn test_a_panels_first_fetch_survives_a_running_turn() {
    use crate::app::intent::AppIntent;

    type Matcher = fn(&AppIntent) -> bool;
    let cases: [(&str, Matcher); 2] = [
        ("/fork ", |intent| {
            matches!(intent, AppIntent::FetchBranches)
        }),
        ("/agents ", |intent| {
            matches!(intent, AppIntent::FetchAgents)
        }),
    ];
    for (input, expected) in cases {
        let mut app = test_app();
        app.turn.working = true;

        app.input.set_text(input);
        app.update_popup_from_input();
        let intents = app.drain_intents();
        assert_eq!(
            intents.len(),
            1,
            "{input}: the first frame must be requested even while streaming, got {intents:?}"
        );
        assert!(expected(&intents[0]), "{input}: wrong resource {intents:?}");
    }
}

// ── 手动压缩的交互守卫（准入 / 压缩中禁发 / 回执收口）──
//
// 后端是权威判据（非 idle 一律 409），这里守的是"用户在 TUI 上看到什么"：
// 不许发、不许重复压、压缩中发的消息原样还回草稿、回执到了就解除拦截。

/// 造一个"turn 在飞"的 app（TurnStarted 是 working 的唯一来源）。
fn app_with_running_turn() -> App {
    let mut app = test_app();
    app.handle_event(WingEvent::TurnStarted {
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00+00:00".into(),
            session_id: Some("test-session".into()),
            request_id: "r".into(),
        },
    });
    app.drain_intents();
    app
}

#[test]
fn test_compact_refused_while_turn_runs() {
    let mut app = app_with_running_turn();
    assert!(app.try_frontend_command("/compact keep the design"));
    assert!(
        app.drain_intents().is_empty(),
        "turn 在飞时不得发出压缩请求"
    );
    let toast = app.toast.as_ref().expect("说明为什么被拒");
    assert_eq!(toast.kind, crate::ui::toast::ToastKind::Warning);
    assert!(toast.message.contains("busy"), "{}", toast.message);
    assert!(!app.compacting);
}

#[test]
fn test_compact_starts_with_a_persistent_toast() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact keep the design"));
    let intents = app.drain_intents();
    assert!(
        matches!(
            &intents[..],
            [AppIntent::CompactSession {
                instruction: Some(i)
            }] if i == "keep the design"
        ),
        "{intents:?}"
    );
    assert!(app.compacting, "压缩在飞：发送要被拦下");
    let toast = app.toast.as_ref().expect("进行中提示");
    assert!(toast.persistent, "压缩可能跑几十秒，提示不能自己过期");
    assert_eq!(toast.message, "Compacting context…");
}

#[test]
fn test_second_compact_is_refused_while_one_runs() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();
    assert!(app.try_frontend_command("/compact"));
    assert!(app.drain_intents().is_empty(), "不许并发两次压缩");
    let toast = app.toast.as_ref().expect("说明为什么被拒");
    assert_eq!(toast.message, "Compaction already in progress");
}

#[test]
fn test_send_is_held_in_the_draft_while_compacting() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();

    assert!(app.submit_message(SubmitPayload::text("hello")));
    assert!(
        app.drain_intents().is_empty(),
        "压缩中不得把消息投出去（后端也会把它压在 inbox 里）"
    );
    assert_eq!(app.chat.pending_len(), 0, "不得留一条悬着的 pending");
    assert_eq!(app.input.text(), "hello", "草稿原样还回 composer");
    let toast = app.toast.as_ref().expect("说明为什么没发出去");
    assert_eq!(toast.kind, crate::ui::toast::ToastKind::Warning);
}

#[test]
fn test_compact_done_clears_the_block() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();
    assert!(app.compacting, "命令本身必须置位（下面的回执才有东西可清）");

    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::CompactDone {
            original: 100,
            compressed: 10,
        },
    });
    assert!(!app.compacting);
    let toast = app.toast.as_ref().expect("完成提示");
    assert_eq!(toast.message, "Compact done: 100 → 10 tokens");
}

#[test]
fn test_compact_failure_clears_the_block() {
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();

    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::CompactFailed {
            message: "Compact refused: session is not idle".into(),
        },
    });
    assert!(!app.compacting, "失败回执必须解除发送拦截");
    let toast = app.toast.as_ref().expect("失败提示");
    assert_eq!(toast.kind, crate::ui::toast::ToastKind::Error);
}

#[test]
fn test_a_compaction_receipt_from_another_session_still_clears_the_block() {
    // 回执在会话守卫**之前**分派：否则换了会话就永远没人解除"压缩在飞"。
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();

    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "an-older-session".into(),
        payload: crate::app::intent::FetchPayload::CompactDone {
            original: 10,
            compressed: 1,
        },
    });
    assert!(!app.compacting, "切换前会话的回执也要解除拦截");
    assert!(app.toast.is_none(), "但不要在别的会话里 toast 它的结果");
}

// ── /compact 的落地（`dispatch_compact`）──
//
// 直接驱动压缩派发，验证无连接、成功和 409 三条回执路径。

async fn wait_compaction_receipt(
    rx: &mut tokio::sync::mpsc::Receiver<crate::app::intent::FetchResult>,
) -> crate::app::intent::FetchPayload {
    tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("回执必须到达")
        .expect("回执通道还开着")
        .payload
}

#[tokio::test]
async fn test_dispatch_compact_without_a_connection_reports_instead_of_silence() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_compact(None, "sess".into(), None, tx).await;
    match wait_compaction_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::CompactFailed { message } => {
            assert!(message.contains("not connected"), "{message}");
        }
        _ => panic!("expected CompactFailed"),
    }
}

#[tokio::test]
async fn test_dispatch_compact_maps_success_to_the_token_pair() {
    let base = json_endpoint(
        200,
        r#"{"ok":true,"original_tokens":1000,"compressed_tokens":200}"#,
    )
    .await;
    let http = wing_api_client::GatewayClient::new(&base, None).expect("client");
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_compact(Some(http), "sess".into(), None, tx).await;
    match wait_compaction_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::CompactDone {
            original,
            compressed,
        } => {
            assert_eq!((original, compressed), (1000, 200));
        }
        _ => panic!("expected CompactDone"),
    }
}

#[tokio::test]
async fn test_dispatch_compact_turns_a_409_into_a_refusal_line() {
    // 网关的错误响应形状是 `ErrorResponse{error, detail}`（不是 FastAPI 的裸 detail）。
    let base = json_endpoint(
        409,
        r#"{"error":"conflict","detail":"session is not idle"}"#,
    )
    .await;
    let http = wing_api_client::GatewayClient::new(&base, None).expect("client");
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::app::runner::dispatch_compact(Some(http), "sess".into(), None, tx).await;
    match wait_compaction_receipt(&mut rx).await {
        crate::app::intent::FetchPayload::CompactFailed { message } => {
            assert_eq!(message, "Compact refused: session is not idle");
        }
        _ => panic!("expected CompactFailed"),
    }
}

#[test]
fn test_compact_refused_while_a_message_is_queued() {
    let mut app = test_app();
    app.chat.push_pending(
        "req-1".into(),
        crate::ui::chat_view::Submission::text("still queued"),
    );
    assert!(app.try_frontend_command("/compact"));
    assert!(
        app.drain_intents().is_empty(),
        "排队输入等同「这一轮马上要开跑」"
    );
    let toast = app.toast.as_ref().expect("说明为什么被拒");
    assert!(toast.message.contains("queued"), "{}", toast.message);
    assert!(!app.compacting);
}

#[test]
fn test_a_switched_sync_session_ends_the_compaction_block() {
    // 会话身份在压缩期间变了（重连换成了新会话）：回执再也不会认领，标记必须作废。
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();
    assert!(app.compacting);

    let mut event = sync_event_with_status(
        SessionStatus::Idle,
        Vec::new(),
        None,
        Vec::new(),
        Vec::new(),
        None,
    );
    if let WingEvent::SyncSession(SessionSnapshot { session_id, .. }) = &mut event {
        *session_id = "a-newer-session".into();
    }
    app.await_session_snapshot(event.session_id().unwrap().into());
    app.handle_event(event);

    assert!(!app.compacting, "换了会话就没人能解除旧的压缩标记");
    assert!(app.toast.is_none(), "顺手把持久提示也收掉");
}

#[test]
fn test_finish_compaction_leaves_other_persistent_toasts_alone() {
    // 断线提示也是持久的：压缩收口顺手抹掉它，断着线的用户就再也看不到提示了。
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();
    app.show_toast(Toast::persistent(
        "⚡ Connection lost — reconnecting…",
        crate::ui::toast::ToastKind::Warning,
    ));

    app.finish_compaction();
    assert!(!app.compacting);
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.message.as_str()),
        Some("⚡ Connection lost — reconnecting…")
    );
}

#[test]
fn test_finish_compaction_keeps_a_plain_toast() {
    // 只清"压缩中"那条持久提示；普通的 3s 提示是别的事情，不该被顺手抹掉。
    let mut app = test_app();
    assert!(app.try_frontend_command("/compact"));
    app.drain_intents();
    app.show_toast(Toast::info(
        "something else",
        std::time::Duration::from_secs(3),
    ));

    app.finish_compaction();
    assert!(!app.compacting);
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.message.as_str()),
        Some("something else")
    );
}

// ── /find：在当前 transcript 里跳转 ──────────────────────────────────

/// 提案里钉死的那 31 格 transcript：needle `zebra` 命中 `{3, 7, 11, 20, 30}`。
///
/// 第 15 格是 ToolCall（id `tc`），给中段锚定插入当锚点 —— 它在 11 和 20 之间，
/// 插一格之后 `20 → 21`、`30 → 31`，而 `3 / 7 / 11` 原地不动。
const FIND_HIT_CELLS: [usize; 5] = [3, 7, 11, 20, 30];
const FIND_ANCHOR_CELL: usize = 15;

fn app_with_find_transcript() -> App {
    use crate::ui::cells::tool_call::ToolCallBlock;

    let mut app = test_app();
    app.clear_welcome();
    for index in 0..31 {
        let cell = if index == FIND_ANCHOR_CELL {
            ChatCell::ToolCall(ToolCallBlock::new(
                "Bash".into(),
                serde_json::json!({"command": "pwd"}),
                "tc".into(),
            ))
        } else if FIND_HIT_CELLS.contains(&index) {
            ChatCell::SystemMessage(format!("zebra at {index}"))
        } else {
            ChatCell::SystemMessage(format!("plain {index}"))
        };
        app.chat.push(cell);
    }
    app
}

/// 跳到第 `index` 格之后 `scroll_offset` 该落在哪：那一格的顶部行，被 `scroll_to`
/// 的 `min(max_scroll)` 夹过（跳到最后一屏时会落到底并重新 follow）。
fn find_expected_scroll(app: &App, index: usize) -> usize {
    let viewport_h = app.chat.geometry().area.height as usize;
    let max_scroll = app.chat.content_height().saturating_sub(viewport_h);
    app.chat
        .cell_top_line(index)
        .expect("laid out by the draw")
        .min(max_scroll)
}

/// transcript 里所有 `/find` 通知（哨兵前缀），按出现顺序。
fn find_notices(app: &App) -> Vec<String> {
    app.chat
        .cells
        .iter()
        .filter_map(|cell| match cell.cell() {
            ChatCell::SystemMessage(text)
                if text.starts_with(crate::ui::chat_view::FIND_NOTICE_PREFIX) =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// 首次 `/find <text>` 落**最新**的一条命中；之后每次无参 `/find` 往上一条，到顶
/// 回绕 —— 5 个命中的固定序列是 `30 → 20 → 11 → 7 → 3 → 30`。通知一直是同一格被
/// 原地改写（不追加），文案跟着命中走。
#[test]
fn find_walks_the_hits_backwards_and_wraps() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let cells_before = app.chat.len();

    assert!(app.try_frontend_command("/find zebra"));
    assert_eq!(
        app.chat.scroll_position(),
        find_expected_scroll(&app, 30),
        "the newest hit comes first"
    );
    // `5/5`：分子是这一条命中在**升序** hits 里的 1 基位置 —— 最新那条排第 5。
    assert_eq!(find_notices(&app), ["Find 5/5 · #31 system · zebra at 30"]);
    // 通知格在末尾、跳到老命中时在屏幕外：同一条文案也走 toast，当场看得见。
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.message.as_str()),
        Some("Find 5/5 · #31 system · zebra at 30")
    );

    // 30 → 20 → 11 → 7 → 3（第一步就是 `p == len - 1`），第 6 次（`p == 0`）回绕到 30。
    let hops = [
        (20usize, "Find 4/5 · #21 system · zebra at 20"),
        (11, "Find 3/5 · #12 system · zebra at 11"),
        (7, "Find 2/5 · #8 system · zebra at 7"),
        (3, "Find 1/5 · #4 system · zebra at 3"),
        (30, "Find 5/5 · #31 system · zebra at 30"),
    ];
    for (cell, notice) in hops {
        assert!(app.try_frontend_command("/find"));
        assert_eq!(
            app.chat.scroll_position(),
            find_expected_scroll(&app, cell),
            "should land on cell {cell}"
        );
        assert_eq!(find_notices(&app), [notice]);
        assert_eq!(
            app.chat.len(),
            cells_before + 1,
            "one notice, rewritten in place"
        );
    }
}

/// 只有一个命中时无参 `/find` 原地不动（`p == 0` 回绕到 `hits.last()`，还是它）。
#[test]
fn find_with_a_single_hit_stays_on_it() {
    let mut app = test_app();
    app.clear_welcome();
    app.chat.push(ChatCell::SystemMessage("plain".into()));
    app.chat.push(ChatCell::SystemMessage("zebra once".into()));
    app.chat.push(ChatCell::SystemMessage("plain tail".into()));
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    assert!(app.try_frontend_command("/find zebra"));
    let landed = app.chat.scroll_position();
    assert_eq!(landed, find_expected_scroll(&app, 1));
    assert!(app.try_frontend_command("/find"));
    assert_eq!(app.chat.scroll_position(), landed, "still the same hit");
    assert_eq!(find_notices(&app), ["Find 1/1 · #2 system · zebra once"]);
}

/// 空命中：toast 一句，滚动位置不动，也不写通知。
#[test]
fn find_without_a_match_toasts_and_leaves_the_viewport_alone() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    let viewport_h = app.chat.geometry().area.height as usize;
    let before = app.chat.cell_top_line(11).expect("laid out");
    app.chat.scroll_to(before, viewport_h);
    let cells_before = app.chat.len();

    assert!(app.try_frontend_command("/find zzz"));
    assert_eq!(app.chat.scroll_position(), before, "no jump");
    assert_eq!(app.chat.len(), cells_before, "no notice written");
    assert!(find_notices(&app).is_empty());
    let toast = app.toast.as_ref().expect("no-match toast");
    assert!(toast.message.contains("zzz"), "{}", toast.message);
}

/// 还没搜过就敲无参 `/find`：给用法提示。
#[test]
fn find_without_a_needle_yet_shows_usage() {
    let mut app = app_with_find_transcript();
    assert!(app.try_frontend_command("/find"));
    let toast = app.toast.as_ref().expect("usage toast");
    assert!(toast.message.contains("/find"), "{}", toast.message);
}

/// 整份 transcript 被重建（`clear()` bump epoch）→ 通知格和锚都没了，状态丢掉、
/// 让用户重新 `/find`（不是 bug：通知是本地 cell，不进 history）。
#[test]
fn find_is_dropped_when_the_transcript_is_rebuilt() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    assert!(app.try_frontend_command("/find zebra"));

    app.chat.clear();
    assert!(app.try_frontend_command("/find"));
    let toast = app.toast.as_ref().expect("reloaded toast");
    assert!(toast.message.contains("reload"), "{}", toast.message);

    // 状态已经丢掉：再一条无参 `/find` 走「还没有 needle」那条。
    app.clear_toast();
    assert!(app.try_frontend_command("/find"));
    let toast = app.toast.as_ref().expect("usage toast");
    assert!(toast.message.contains("/find"), "{}", toast.message);
}

/// 锚被中段插入顶走之后，无参 `/find` 仍然落在**真命中**格上：取锚之前最靠后的那条
/// 命中 —— 这里是 `11`（不是被顶到 21 的那格，也不是 20）。
#[test]
fn find_stays_on_a_real_hit_after_a_mid_transcript_insert() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    // 30 → 20：锚落在 20。
    assert!(app.try_frontend_command("/find zebra"));
    assert!(app.try_frontend_command("/find"));
    assert_eq!(app.chat.scroll_position(), find_expected_scroll(&app, 20));

    // 在 20 前面（锚点是第 15 格的 ToolCall）插一格：20 → 21、30 → 31，11 不动。
    app.chat
        .insert_after_tool_call("tc", ChatCell::SystemMessage("inserted".into()))
        .expect("the tool call is the anchor");

    assert!(app.try_frontend_command("/find"));
    assert_eq!(
        app.chat.scroll_position(),
        find_expected_scroll(&app, 11),
        "a real hit (11), not the shifted cell"
    );
    // 通知格也跟着漂了一格，但它是按**内容**找回来的：仍然只有一条、原地改写。
    assert_eq!(find_notices(&app), ["Find 3/5 · #12 system · zebra at 11"]);
}

/// 锚比所有命中都老（那一格不再命中 / 内容变了）→ 回绕到最新的一条，不越界。
#[test]
fn find_wraps_to_the_newest_hit_when_the_anchor_is_older_than_every_hit() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    assert!(app.try_frontend_command("/find zebra"));

    // 把锚挪到所有命中之前（`/find` 的状态只在 app 内部，白盒一步）。
    app.find.as_mut().expect("search state").last_cell = Some(0);
    assert!(app.try_frontend_command("/find"));
    assert_eq!(app.chat.scroll_position(), find_expected_scroll(&app, 30));
}

/// 首帧之前高度表还是空的：通知写了、toast 说一句，但**不猜坐标**（不滚动）。
/// 锚也不推进 —— 画出第一帧之后再敲一次 `/find`，落的还是同一条命中（不是上一条）。
#[test]
fn find_before_the_first_frame_writes_the_notice_without_guessing_a_position() {
    let mut app = app_with_find_transcript();
    assert!(app.try_frontend_command("/find zebra"));
    assert_eq!(app.chat.scroll_position(), 0, "no guessed jump");
    assert_eq!(find_notices(&app), ["Find 5/5 · #31 system · zebra at 30"]);
    let toast = app.toast.as_ref().expect("not-laid-out toast");
    assert!(toast.message.contains("not laid out"), "{}", toast.message);

    // 第一帧画出来了：再敲一次，落点还是刚才通告的那条（30），不是它的上一条（20）。
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    assert!(app.try_frontend_command("/find"));
    assert_eq!(app.chat.scroll_position(), find_expected_scroll(&app, 30));
    assert_eq!(find_notices(&app), ["Find 5/5 · #31 system · zebra at 30"]);
}

/// turn 在跑的时候不往 transcript 追加通知格：尾部多一格 SystemMessage 会把正在流式
/// 的回复撕成两格、并吃掉 ReAct 分隔线。结果照样跳到命中，toast 里还是那一行。
#[test]
fn find_during_a_turn_only_toasts_and_leaves_the_transcript_alone() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    app.turn.working = true;
    let cells_before = app.chat.len();

    assert!(app.try_frontend_command("/find zebra"));
    assert_eq!(app.chat.len(), cells_before, "no cell appended mid-turn");
    assert!(find_notices(&app).is_empty());
    assert_eq!(
        app.chat.scroll_position(),
        find_expected_scroll(&app, 30),
        "still jumps"
    );
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.message.as_str()),
        Some("Find 5/5 · #31 system · zebra at 30")
    );
}

/// 视口被压成 0 行（band 折叠）时跟着「还没量过」同一条早退：不猜坐标、不滚动。
#[test]
fn find_does_not_guess_a_position_when_the_band_has_no_rows() {
    let mut app = app_with_find_transcript();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    set_chat_height(&mut app, 0);
    app.chat.jump_top();

    assert!(app.try_frontend_command("/find zebra"));
    assert_eq!(
        app.chat.scroll_position(),
        0,
        "no jump into an invisible band"
    );
    let toast = app.toast.as_ref().expect("not-laid-out toast");
    assert!(toast.message.contains("not laid out"), "{}", toast.message);
}
