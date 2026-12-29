//! Real WebSocket frames from the current Go gateway and the 0.10.0 release.
//! `gateway/internal/httpapi/ws_wire_test.go` owns regeneration and freshness.
//! Check each source independently so one cannot supply keys missing in the other.
//! Event metadata carries a **naive local** `created_at` (no timezone offset),
//! and the list frames carry the post-#343 non-null `created_at` rows that
//! broke the `DateTime<Utc>` mirror.
//!
//! Beyond decoding, every frame is asserted by **round-trip key set**: the
//! re-serialized mirror must carry every key the gateway sends (and no extra
//! non-null key). serde silently drops unknown keys, so a hand-picked field
//! subset would stay green while the mirror misses a field the gateway sends; the
//! round-trip turns that into a red test. The gateway strips top-level nulls, so
//! null keys are stripped from the mirror output before comparing, and keys the
//! mirror deliberately does not consume are declared explicitly (a written
//! decision, not a silent drop).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use wing::protocol::AsideDeltaKind;
use wing::protocol::SessionMessage;
use wing::protocol::WingEvent;

const GO_FRAMES: &str = include_str!("fixtures/wire_events.jsonl");
const V010_FRAMES: &str = include_str!("fixtures/v010/wire_events.jsonl");
const SOURCES: [&str; 2] = [GO_FRAMES, V010_FRAMES];

/// The naive local ISO string used by both gateways.
const CREATED_NAIVE: &str = "2026-01-02T03:04:05.123456";
const SESSION: &str = "20260102-030405-a1b2c3d4";
const REQUEST: &str = "req-contract-0001";
/// 旁路帧的 id（`aside_*` 共用同一个：一个旁路一条 id）。
const ASIDE_REQUEST: &str = "req-contract-aside-1";

/// `created_at` asserted through the re-serialized wire value, not the field
/// type: the contract is "the naive string round-trips verbatim", independent
/// of how the mirror spells the field. On a mirror that demands an offset
/// (`DateTime<Utc>`) the decode fails first — the production bug.
fn wire<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

/// Decode the first frame of `ty` (optionally filtered by a raw-JSON predicate).
fn decode(source: &str, ty: &str, pick: impl Fn(&serde_json::Value) -> bool) -> WingEvent {
    for frame in source.lines() {
        let raw: serde_json::Value = serde_json::from_str(frame).unwrap();
        if raw["type"] == ty && pick(&raw) {
            let event: WingEvent = serde_json::from_str(frame).unwrap();
            // The catch-all must not swallow a known type: a routing miss here
            // means the mirror drifted from the gateway discriminator.
            assert!(
                !matches!(event, WingEvent::Unknown),
                "frame {ty} fell into Unknown"
            );
            assert_eq!(event.event_type(), ty);
            return event;
        }
    }
    panic!("no {ty} frame in the fixture");
}

#[test]
fn every_frame_decodes_to_a_known_variant() {
    for source in SOURCES {
        let mut reader = wing::gateway::Reassembler::default();
        for frame in source.lines() {
            let event: WingEvent = serde_json::from_str(frame).unwrap();
            assert!(
                !matches!(event, WingEvent::Unknown),
                "unknown frame: {frame}"
            );
            let wing::gateway::chunk::Outcome::Deliver(events) = reader.on_text(frame) else {
                panic!("gateway reader rejected {}", event.event_type());
            };
            assert_eq!(events.len(), 1);
            assert_eq!(wire(&events[0]), wire(&event));
        }
    }
}

/// Keys the gateway sends but the Rust mirror deliberately does not consume.
/// A written decision, not a silent drop: if the mirror ever grows a field for
/// one of these, the round-trip below starts carrying it, and the reclamation
/// assertion at the end of `assert_frame_round_trips` turns red until this
/// declaration is deleted (at which point the key is enforced like any other).
fn unconsumed_keys(ty: &str) -> &'static [&'static str] {
    match ty {
        // The reset frame's seq is the generation's last sequence number; the
        // client only needs the generation to end the watch, so seq is
        // sent-but-unconsumed.
        "session_list_reset" => &["seq"],
        // `ts` is the source Message's timestamp. The only consumer of the turn-level frames is the stdio renderer,
        // which rebuilds the message from `uuid` / `content_blocks` / `model` / `stop_reason` / `usage` and never
        // emits a timestamp; the TUI ignores the vocabulary. Grow a `ts` field on the mirror → delete this entry.
        "assistant_turn" => &["ts"],
        // Telemetry of one LLM call. `provider` and `duration_ms` feed the session usage ledger on the server
        // (audit rows, `/api/session/info`); the TUI's status bar takes the token counters, throughput and cache
        // attribution — never these two. Grow either field → delete it.
        "llm_call_metrics" => &["provider", "duration_ms"],
        // The executor's measured tool time. The TUI times its own tool card
        // and takes the authoritative boundaries from `tool_execution_timing`,
        // so this one is sent-but-unconsumed. Grow the field → delete the entry.
        "tool_call_result" => &["duration_ms"],
        // Same `ts` as `assistant_turn`: the committed record is rendered from
        // the message projection (which carries the timestamp when it matters),
        // while this event only settles the local echo / pushes the bubble.
        "user_message_committed" => &["ts"],
        // Chain-node `uuid`: the gateway appends to the session chain **before** broadcasting (that append mints the
        // uuid), so every live frame carries one. No client consumes node identity (cells / ask card anchor by
        // `tool_call_id`, turn results by type); `sync_session.events[]` ships the same nodes. Grow a `uuid` → delete.
        "ask"
        | "ask_settled"
        | "compact_done"
        | "diff_content"
        | "done"
        | "error"
        | "interrupted"
        | "turn_started"
        | "user_message_accepted" => &["uuid"],
        _ => &[],
    }
}

/// The mirror must carry every key the gateway sends (verbatim value) and no
/// extra non-null key. The gateway strips top-level nulls, so null keys are
/// stripped from the mirror output first; declared sent-but-unconsumed keys are
/// exempt — but a declaration is a *living* statement: the key must still be on
/// the wire (`unconsumed` may not rot into a stale entry) and the mirror must
/// still not carry it (`unconsumed` may not outlive the gap it documents).
/// Catches a mirror that misses / renames / retypes a gateway field.
fn assert_frame_round_trips(event: &WingEvent, original: &serde_json::Value) {
    let ty = original["type"].as_str().unwrap();
    let mut round = wire(event);
    if let Some(obj) = round.as_object_mut() {
        obj.retain(|_, value| !value.is_null());
    }
    let round_obj = round.as_object().unwrap();
    let orig_obj = original.as_object().unwrap();
    let unconsumed = unconsumed_keys(ty);
    for (key, value) in orig_obj {
        if unconsumed.contains(&key.as_str()) {
            continue;
        }
        assert_eq!(
            round_obj.get(key),
            Some(value),
            "{ty}: mirror dropped or changed gateway key {key}"
        );
    }
    for key in round_obj.keys() {
        assert!(
            orig_obj.contains_key(key),
            "{ty}: mirror adds key {key} the gateway never sends"
        );
    }
    for key in unconsumed {
        assert!(
            !round_obj.contains_key(*key),
            "{ty}: the mirror now carries {key} — delete it from unconsumed_keys so the \
             round-trip enforces it"
        );
    }
}

#[test]
fn every_frame_round_trips_the_gateway_keys() {
    for (source, timeout) in [(GO_FRAMES, wire(&120)), (V010_FRAMES, wire(&120.0))] {
        // Collect the key union per type: a type can have several frame shapes
        // (`error` is both a global frame and a persisted one), so "the gateway
        // still sends this key" is a property of the type, not of one frame.
        let mut sent: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for frame in source.lines() {
            let mut original: serde_json::Value = serde_json::from_str(frame).unwrap();
            let event: WingEvent = serde_json::from_str(frame).unwrap();
            assert_eq!(event.event_type(), original["type"].as_str().unwrap());
            // Bash timeouts are whole seconds. Pin the exact producer spelling and
            // the mirror's f64 representation at both sites, including in snapshots.
            let path = match event {
                WingEvent::ToolExecutionTiming { .. } => Some("/timing/timeout_secs"),
                WingEvent::SyncSession(_) => {
                    Some("/tool_execution_timings/tc-contract-1/timeout_secs")
                }
                _ => None,
            };
            if let Some(path) = path {
                let seconds = original.pointer_mut(path).unwrap();
                assert_eq!(*seconds, timeout);
                *seconds = wire(&seconds.as_f64().unwrap());
            }
            assert_frame_round_trips(&event, &original);
            let ty = original["type"].as_str().unwrap().to_string();
            sent.entry(ty)
                .or_default()
                .extend(original.as_object().unwrap().keys().cloned());
        }
        // A declaration is a living statement about the wire: the key it exempts
        // must still be sent somewhere, or the entry is stale and must go.
        for (ty, keys) in &sent {
            for key in unconsumed_keys(ty) {
                assert!(
                    keys.contains(*key),
                    "{ty}: unconsumed_keys declares {key}, but the gateway no longer sends it — \
                 delete the stale declaration"
                );
            }
        }
    }
}

/// `SessionSnapshot.session_id` 与 `#[serde(flatten)] meta: EventMeta` 的
/// `session_id` 是同一个 JSON 键：反序列化时外层字段先消费掉它，`meta.session_id`
/// 落 `None`。若 `EventMeta` 再把它当 `null` 写回去（flatten 的键后写、后写的赢），
/// 快照里那个真实 id 就被覆盖成 `null`——无任何生产后果（客户端不重发快照），但
/// 一份转发 / 回放的 JSON 会凭空丢掉会话 id。往返键集断言同时会红（剥掉 null 后
/// 「键丢了」）；这条把它钉成具名不变量。
#[test]
fn snapshots_round_trip_keep_their_own_session_id() {
    for source in SOURCES {
        for ty in ["sync_session", "session_history_refreshed"] {
            let event = decode(source, ty, |_| true);
            assert_eq!(event.session_id(), Some(SESSION), "{ty}: 读侧");
            assert_eq!(
                wire(&event)["session_id"],
                serde_json::json!(SESSION),
                "{ty}: 重序列化被 flatten 的 meta 覆盖了"
            );
        }
    }
}

#[test]
fn snapshot_history_decodes_the_optional_tool_outcome() {
    for source in SOURCES {
        for ty in ["sync_session", "session_history_refreshed"] {
            let snapshot = match decode(source, ty, |_| true) {
                WingEvent::SyncSession(snapshot) | WingEvent::SessionHistoryRefreshed(snapshot) => {
                    snapshot
                }
                _ => panic!("{ty}: expected a history snapshot"),
            };
            let tools: Vec<_> = snapshot
                .messages
                .iter()
                .filter(|raw| raw["role"] == "tool")
                .collect();
            let expected = [
                ("tc-history-b", Some(false)),
                ("tc-history-a", Some(true)),
                ("tc-history-c", None),
            ];
            assert_eq!(tools.len(), expected.len(), "{ty}");
            for (raw, (id, success)) in tools.into_iter().zip(expected) {
                let message = SessionMessage::from_json(raw).unwrap();
                assert_eq!(message.tool_call_id.as_deref(), Some(id), "{ty}");
                assert_eq!(message.tool_success, success, "{ty}: {id}");
                if success.is_none() {
                    assert!(raw.get("tool_success").is_none(), "{ty}: {raw}");
                }
            }
            for raw in snapshot.messages.iter().filter(|raw| raw["role"] != "tool") {
                assert!(raw.get("tool_success").is_none(), "{ty}: {raw}");
            }
        }
    }
}

#[test]
fn read_result_keeps_the_image_summary_and_reference() {
    let WingEvent::ToolCallResult {
        tool_args,
        tool_result,
        tool_success,
        tool_media,
        ..
    } = decode(GO_FRAMES, "tool_call_result", |raw| {
        raw["tool_name"] == "Read"
    })
    else {
        panic!("expected a tool result");
    };
    assert!(tool_success);
    assert_eq!(tool_args["path"], "/tmp/shot.png");
    assert!(
        tool_result.starts_with("[image: /tmp/shot.png | png 640x480 | 4.0 KB | id 5f2a5f2a |")
    );
    assert_eq!(tool_media.len(), 1);
    let image = &tool_media[0];
    assert_eq!(image.id, "5f2a".repeat(16));
    assert_eq!(image.mime, "image/png");
    assert_eq!(image.bytes, 4096);
    assert_eq!((image.width, image.height), (640, 480));
    assert_eq!(image.name.as_deref(), Some("shot.png"));
}

#[test]
fn event_metadata_keeps_the_naive_local_timestamp() {
    for source in SOURCES {
        let WingEvent::Text { content, meta } = decode(source, "text", |_| true) else {
            panic!("text frame decoded to the wrong variant");
        };
        assert_eq!(content, "hello from the gateway");
        assert_eq!(meta.created_at, CREATED_NAIVE);
        assert_eq!(meta.session_id.as_deref(), Some(SESSION));
        assert_eq!(meta.request_id, REQUEST);
    }
}

#[test]
fn notice_retry_fields_decode() {
    for source in SOURCES {
        let WingEvent::Notice {
            level,
            message,
            attempt,
            max_attempts,
            retry_in_s,
            meta,
        } = decode(source, "notice", |_| true)
        else {
            panic!("notice frame decoded to the wrong variant");
        };
        assert_eq!(level, "warning");
        assert_eq!(message, "LLM call failed, retrying");
        assert_eq!(attempt, Some(2));
        assert_eq!(max_attempts, Some(5));
        assert_eq!(retry_in_s, Some(1.5));
        assert_eq!(meta.created_at, CREATED_NAIVE);
    }
}

#[test]
fn turn_result_decode() {
    for source in SOURCES {
        let WingEvent::TurnResult {
            subtype,
            is_error,
            result,
            num_turns,
            duration_ms,
            usage,
            meta,
            ..
        } = decode(source, "turn_result", |_| true)
        else {
            panic!("turn_result frame decoded to the wrong variant");
        };
        assert_eq!(subtype, "success");
        assert!(!is_error);
        assert_eq!(result.as_deref(), Some("done"));
        assert_eq!(num_turns, 3);
        assert_eq!(duration_ms, 1234);
        assert_eq!(usage.unwrap()["input_tokens"], 120);
        assert_eq!(meta.created_at, CREATED_NAIVE);
    }
}

#[test]
fn ask_questions_decode_with_camel_case_multi_select() {
    for source in SOURCES {
        let WingEvent::Ask {
            tool_call_id,
            questions,
            meta,
        } = decode(source, "ask", |_| true)
        else {
            panic!("ask frame decoded to the wrong variant");
        };
        assert_eq!(tool_call_id, "tc-contract-1");
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "q1");
        assert_eq!(questions[0].header, "Confirm");
        assert!(!questions[0].multi_select);
        assert_eq!(questions[0].options.len(), 2);
        assert_eq!(questions[0].options[1].label, "no");
        assert_eq!(questions[0].options[1].description, "abort the command");
        assert_eq!(meta.created_at, CREATED_NAIVE);
    }
}

#[test]
fn session_state_changed_decode() {
    for source in SOURCES {
        let WingEvent::SessionStateChanged {
            model,
            model_id,
            provider_name,
            thinking,
            yolo,
            title,
            meta,
            ..
        } = decode(source, "session_state_changed", |_| true)
        else {
            panic!("session_state_changed frame decoded to the wrong variant");
        };
        assert_eq!(model.as_deref(), Some("qwen4-max"));
        assert_eq!(model_id.as_deref(), Some("qmodel_latest"));
        assert_eq!(provider_name.as_deref(), Some("qoder"));
        assert_eq!(thinking, Some(true));
        assert_eq!(yolo, Some(false));
        assert_eq!(title.as_deref(), Some("contract session"));
        assert_eq!(meta.created_at, CREATED_NAIVE);
    }
}

#[test]
fn global_error_frame_has_no_session_id() {
    for source in SOURCES {
        let WingEvent::Error {
            message,
            status_code,
            meta,
            ..
        } = decode(source, "error", |_| true)
        else {
            panic!("error frame decoded to the wrong variant");
        };
        assert_eq!(status_code, 500);
        assert_eq!(message, "gateway-level failure");
        // The gateway strips top-level nulls: a global event arrives without the key.
        assert_eq!(meta.session_id, None);
        assert_eq!(meta.created_at, CREATED_NAIVE);
    }
}

#[test]
fn session_list_changed_rows_keep_non_null_naive_created_at() {
    for source in SOURCES {
        let WingEvent::SessionListChanged(delta) = decode(source, "session_list_changed", |raw| {
            raw["archive_changed"] == true
        }) else {
            panic!("session_list_changed frame decoded to the wrong variant");
        };
        assert_eq!(delta.generation, 1);
        assert_eq!(delta.seq, 1);
        assert_eq!(delta.archive_changed, Some(true));
        assert_eq!(delta.remove, vec!["20251231-235959-ffffffff"]);
        assert_eq!(delta.upsert.len(), 1);
        let row = &delta.upsert[0];
        assert_eq!(row.info.id, SESSION);
        assert_eq!(wire(row)["created_at"], CREATED_NAIVE);
        assert_eq!(
            row.info.last_interaction.as_deref(),
            Some("2026-01-02T04:05:06.789012")
        );
        assert_eq!(
            row.info.tag_meta["pin"].added_at.as_deref(),
            Some("2026-01-02T04:00:00.000001")
        );
        assert_eq!(row.sort_time, 1_767_326_706.789_012);
    }
}

#[test]
fn session_list_changed_without_archive_key_decode() {
    for source in SOURCES {
        // The gateway omits `archive_changed` entirely when the archive is clean.
        let WingEvent::SessionListChanged(delta) = decode(source, "session_list_changed", |raw| {
            raw.get("archive_changed").is_none()
        }) else {
            panic!("session_list_changed frame decoded to the wrong variant");
        };
        assert_eq!(delta.seq, 2);
        assert_eq!(delta.archive_changed, None);
        assert_eq!(wire(&delta.upsert[0])["created_at"], CREATED_NAIVE);
    }
}

#[test]
fn dream_frames_decode() {
    for source in SOURCES {
        for kind in ["aside_started", "aside_delta", "aside_done", "aside_failed"] {
            let event = decode(source, kind, |raw| raw["purpose"] == "dream");
            let meta = event.meta().expect("aside event metadata");
            assert_eq!(meta.request_id, "req-contract-dream");
            assert_eq!(meta.session_id.as_deref(), Some(SESSION));
            match event {
                WingEvent::AsideStarted { purpose, .. }
                | WingEvent::AsideDelta { purpose, .. }
                | WingEvent::AsideDone { purpose, .. }
                | WingEvent::AsideFailed { purpose, .. } => assert_eq!(purpose, "dream"),
                _ => panic!("expected an aside event"),
            }
        }
    }
}

/// 旁路（`/btw`）四帧：受理 / 增量 / 终局 / 失败。终局样本是全字段非 null 的那一条
/// （`tools_ignored` / `cache_expected_tokens` 都在），所以「镜像漏字段」在这里就红。
#[test]
fn aside_frames_decode() {
    for source in SOURCES {
        let WingEvent::AsideStarted { purpose, meta } = decode(source, "aside_started", |_| true)
        else {
            panic!("aside_started frame decoded to the wrong variant");
        };
        assert_eq!(purpose, "btw");
        assert_eq!(meta.request_id, ASIDE_REQUEST);
        assert_eq!(meta.session_id.as_deref(), Some(SESSION));
        assert_eq!(meta.created_at, CREATED_NAIVE);

        // 两条增量：正文与 reasoning 各一条（`kind` 是必填的封闭词表，决定卡片往哪条
        // 通道追加；未知值在 `events.rs` 的解码处就失败）。
        let WingEvent::AsideDelta {
            purpose,
            kind,
            content,
            ..
        } = decode(source, "aside_delta", |raw| raw["kind"] == "text")
        else {
            panic!("aside_delta (text) frame decoded to the wrong variant");
        };
        assert_eq!(purpose, "btw");
        assert_eq!(kind, AsideDeltaKind::Text);
        assert_eq!(
            wire(&kind),
            serde_json::json!("text"),
            "线格式是 snake_case"
        );
        assert_eq!(content, "because the fixture is stale");

        let WingEvent::AsideDelta { kind, content, .. } =
            decode(source, "aside_delta", |raw| raw["kind"] == "reasoning")
        else {
            panic!("aside_delta (reasoning) frame decoded to the wrong variant");
        };
        assert_eq!(kind, AsideDeltaKind::Reasoning);
        assert_eq!(wire(&kind), serde_json::json!("reasoning"));
        assert_eq!(content, "the fixture is generated");

        let WingEvent::AsideDone {
            purpose,
            content,
            reasoning_content,
            stop_reason,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            tools_ignored,
            cache_expected_tokens,
            cache_verdict,
            duration_ms,
            model,
            meta,
        } = decode(source, "aside_done", |_| true)
        else {
            panic!("aside_done frame decoded to the wrong variant");
        };
        assert_eq!(purpose, "btw");
        assert_eq!(content, "because the fixture is stale");
        assert_eq!(
            reasoning_content.as_deref(),
            Some("the fixture is generated")
        );
        assert_eq!(stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(prompt_tokens, 1200);
        assert_eq!(completion_tokens, 80);
        assert_eq!(cached_tokens, 1000);
        assert_eq!(tools_ignored, vec!["Bash"]);
        assert_eq!(cache_expected_tokens, Some(1000));
        assert_eq!(cache_verdict, "hit");
        assert_eq!(duration_ms, 1234);
        assert_eq!(model, "qwen4-max");
        assert_eq!(meta.request_id, ASIDE_REQUEST);

        let WingEvent::AsideFailed {
            purpose, message, ..
        } = decode(source, "aside_failed", |_| true)
        else {
            panic!("aside_failed frame decoded to the wrong variant");
        };
        assert_eq!(purpose, "btw");
        assert_eq!(message, "model returned no text");
    }
}

#[test]
fn session_list_reset_decode() {
    for source in SOURCES {
        let WingEvent::SessionListReset { generation } =
            decode(source, "session_list_reset", |_| true)
        else {
            panic!("session_list_reset frame decoded to the wrong variant");
        };
        assert_eq!(generation, Some(1));
    }
}

#[test]
fn both_gateways_drive_tui_replay_and_stdio_rendering() {
    use wing::app::replay::{AskAnchors, replay_messages};
    use wing::stdio::{OutputFormat, renderer::StdioRenderer, stdout::StdoutSink};
    use wing::ui::chat_view::ChatView;

    for source in SOURCES {
        let WingEvent::SyncSession(snapshot) = decode(source, "sync_session", |_| true) else {
            panic!("expected sync_session");
        };
        let mut chat = ChatView::new();
        replay_messages(&mut chat, &snapshot.messages, &mut AskAnchors::default());
        for id in ["tc-history-a", "tc-history-b", "tc-history-c"] {
            assert!(chat.tool_call_index(id).is_some(), "missing tool cell {id}");
        }
        let results: Vec<WingEvent> = source
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|event| {
                matches!(
                    event,
                    WingEvent::ToolResultTurn {
                        interrupted: Some(true),
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(results.len(), 2);
        for result in results {
            let (reader, writer) = std::io::pipe().unwrap();
            let output = std::thread::spawn(move || std::io::read_to_string(reader).unwrap());
            let mut renderer = StdioRenderer::new(
                OutputFormat::StreamJson,
                std::time::Instant::now(),
                SESSION.into(),
                std::sync::Arc::new(StdoutSink::new(Box::new(writer))),
                false,
            );
            assert!(!renderer.handle_event(&decode(source, "assistant_turn", |_| true)));
            assert!(!renderer.handle_event(&result));
            assert!(renderer.handle_event(&decode(source, "interrupted", |_| true)));
            drop(renderer);
            let text = output.join().unwrap();
            let rows: Vec<serde_json::Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 3);
            assert_eq!(
                rows[1]["message"]["content"][0]["content"],
                wire(&result)["content"]
            );
            assert_eq!(rows[2]["terminal_reason"], "aborted_tools");
        }
    }
}

#[test]
fn scoped_tool_rpc_preserves_the_prompt_route() {
    use wing::protocol::ClientRequest;
    use wing_api_client::models::{WsToolCallCancel, WsToolCallRequest};

    let mut frames = include_str!("fixtures/wire_scoped_tools.jsonl").lines();
    let prompt = frames.next().unwrap();
    let call = frames.next().unwrap();
    let cancel = frames.next().unwrap();
    assert!(frames.next().is_none());
    let message: ClientRequest = serde_json::from_str(prompt).unwrap();
    let request: WsToolCallRequest = serde_json::from_str(call).unwrap();
    let stop: WsToolCallCancel = serde_json::from_str(cancel).unwrap();
    assert_eq!(
        wire(&message),
        serde_json::from_str::<serde_json::Value>(prompt).unwrap()
    );
    assert_eq!(
        wire(&request),
        serde_json::from_str::<serde_json::Value>(call).unwrap()
    );
    assert_eq!(
        wire(&stop),
        serde_json::from_str::<serde_json::Value>(cancel).unwrap()
    );
    for frame in [call, cancel] {
        let event: WingEvent = serde_json::from_str(frame).unwrap();
        assert_eq!(
            wire(&event),
            serde_json::from_str::<serde_json::Value>(frame).unwrap()
        );
        assert!(event.meta().is_none());
    }
    assert_eq!(message.scoped_tools[0].name, request.name);
    assert_eq!(request.session_id.as_ref(), Some(&message.session_id));
    assert_eq!(request.request_id.as_ref(), Some(&message.request_id));
    assert_eq!(request.frame_type, "tool_call_request");
    assert_eq!(request.call_id, stop.call_id);
    assert_eq!(stop.frame_type, "tool_call_cancel");
}

#[test]
fn scoped_tool_numbers_are_never_silently_rounded() {
    use wing::protocol::ClientRequest;
    use wing_api_client::models::WsToolCallRequest;

    fn check_event(raw: &str, expected: &serde_json::Value) {
        let wing::gateway::chunk::Outcome::Deliver(events) =
            wing::gateway::Reassembler::default().on_text(raw)
        else {
            panic!("an unrepresentable argument must not disconnect the gateway");
        };
        let [
            WingEvent::ToolCallRequest {
                call_id, arguments, ..
            },
        ] = events.as_slice()
        else {
            panic!("lost the private route")
        };
        let frame: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(frame["call_id"], call_id.as_str());
        assert_eq!(arguments, expected);
    }

    let mut frames = include_str!("fixtures/wire_scoped_numbers.jsonl").lines();
    for number in ["18446744073709551617", "0.123456789012345678901"] {
        let prompt = frames.next().unwrap();
        let call = frames.next().unwrap();
        assert!(prompt.contains(number) && call.contains(number));
        let errors = [
            serde_json::from_str::<ClientRequest>(prompt).unwrap_err(),
            serde_json::from_str::<WsToolCallRequest>(call).unwrap_err(),
        ];
        for err in errors {
            assert!(err.to_string().contains("lossless"), "{err}");
        }
        check_event(call, &serde_json::Value::Null);
    }
    // The shortest decimal for this f64 is identical to the Go token.
    let prompt: ClientRequest = serde_json::from_str(frames.next().unwrap()).unwrap();
    let raw = frames.next().unwrap();
    let call: WsToolCallRequest = serde_json::from_str(raw).unwrap();
    let limit = &prompt.scoped_tools[0].input_schema["properties"]["limit"]["const"];
    assert_eq!(limit.to_string(), "90.33333333333333");
    assert_eq!(call.arguments["bounds"][0].to_string(), "90.33333333333333");
    check_event(raw, &call.arguments);
    assert!(frames.next().is_none());
}

#[test]
fn scoped_tool_list_checks_the_original_mcp_json() {
    use wing_api_client::models::parse_tool_json;
    let raw = r#"{"tools":[{"name":"test","inputSchema":{"const":9007199254740993}}]}"#;
    assert_eq!(parse_tool_json(raw).unwrap().to_string(), raw);
    let bad = raw.replace("9007199254740993", "0.123456789012345678901");
    let err = parse_tool_json(&bad).unwrap_err().to_string();
    assert!(err.contains("numeric precision") && !err.contains("inputSchema"));
}
