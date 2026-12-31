//! Round-trip production Go HTTP responses and the frozen 0.10.0 corpus.
//! `TestHTTPWireFixtures` checks both sets byte for byte. Compare entire objects
//! here so serde defaults and unknown-field handling cannot conceal drift.

use serde_json::Value;
use wing_api_client::models::{
    AsideRequest, AsideResponse, CreateSessionRequest, CreateSessionResponse, ErrorResponse,
    MemoryCreateRequest, MemoryDeleteResponse, MemoryDetail, MemoryListRequest, MemoryPage,
    MemoryReceipt, MemorySearchRequest, MemoryUpdateRequest, ResolveAgentRequest, ResolvedAgent,
    SendMessageRequest, SendMessageResponse, SessionInfoResponse, SessionListResponse,
    SessionListSnapshot, SessionStatusResponse, SettingsGetResponse,
};

macro_rules! sources {
    ($file:literal) => {
        [
            include_str!(concat!("fixtures/", $file, ".json")),
            include_str!(concat!("fixtures/v010/", $file, ".json")),
        ]
    };
}

const CREATED_NAIVE: &str = "2026-01-02T03:04:05.123456";
const ACTIVE_ID: &str = "20260102-030405-a1b2c3d4";
/// The naive local ISO the fixture stamps on the last closed turn (`last_turn_end`).
const STATUS_TURN_END_NAIVE: &str = "2026-01-02T05:06:07.123456";
const LEGACY_ID: &str = "20251231-235959-ffffffff";

fn payload(source: &str, key: &str) -> String {
    serde_json::from_str::<Value>(source).unwrap()[key]
        .as_str()
        .unwrap()
        .to_owned()
}

fn wire<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

/// The mirror must round-trip the gateway row verbatim — every key, every value.
/// A missing mirror field (serde drops it), an extra one, a rename or a retype
/// all break the equality. This is the gate that catches "the gateway added a public
/// field, Rust never mirrored it".
fn assert_row_round_trips(row: &impl serde::Serialize, original: &serde_json::Value) {
    assert_eq!(
        wire(row),
        *original,
        "Rust mirror must round-trip every gateway key verbatim"
    );
}

#[test]
fn settings_get_distinguishes_identical_projections_by_original_template_bytes() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/settings_get_wire.json")).unwrap();
    for (case, initial) in [("initial", true), ("edited", false)] {
        let mut body = fixture[case].clone();
        let response: SettingsGetResponse = serde_json::from_value(body.clone()).unwrap();
        assert_row_round_trips(&response, &body);
        assert_eq!(response.initial_template, initial);
        assert!(response.setup_mode);
        body.as_object_mut().unwrap().remove("initial_template");
        assert!(serde_json::from_value::<SettingsGetResponse>(body).is_err());
    }
    assert_eq!(fixture["initial"]["values"], fixture["edited"]["values"]);
    assert_eq!(
        fixture["initial"]["problems"],
        fixture["edited"]["problems"]
    );
}

#[test]
fn fork_lookup_errors_distinguish_the_target_from_the_source() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/session_fork_errors_wire.json")).unwrap();
    for (case, code, detail) in [
        ("missing_source", "not_found", "session not found"),
        ("unloaded_source", "not_found", "session not found"),
        (
            "event_target",
            "branch_target_not_found",
            r#"UUID "turn-done" is not a message node"#,
        ),
        (
            "missing_target",
            "branch_target_not_found",
            r#"UUID " missing " not found in history"#,
        ),
    ] {
        let body: ErrorResponse = serde_json::from_value(fixture[case].clone()).unwrap();
        assert_row_round_trips(&body, &fixture[case]);
        assert_eq!(body.error, code, "{case}");
        assert_eq!(body.detail.as_deref(), Some(detail), "{case}");
    }
}

#[test]
fn session_list_response_decodes_real_gateway_rows() {
    for source in sources!("session_list_wire") {
        let raw = payload(source, "list_response");
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let resp: SessionListResponse = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp.sessions.len(), 2);
        assert_row_round_trips(&resp, &original);
        let rows = original["sessions"].as_array().unwrap();
        assert_eq!(resp.sessions.len(), rows.len());
        for (decoded, orig) in resp.sessions.iter().zip(rows) {
            assert_row_round_trips(decoded, orig);
        }

        // The bug-specific shape, spelled out: a non-null naive local string survives
        // verbatim next to a legacy null row (the wire convention shared with
        // `last_interaction` / `TagMeta.added_at`).
        let active = resp.sessions.iter().find(|r| r.id == ACTIVE_ID).unwrap();
        assert_eq!(wire(active)["created_at"], CREATED_NAIVE);
        assert_eq!(
            active.last_interaction.as_deref(),
            Some("2026-01-02T04:05:06.789012")
        );
        assert_eq!(active.last_turn_end, active.last_interaction);
        assert_eq!(
            active.tag_meta["pin"].added_at.as_deref(),
            Some("2026-01-02T04:00:00.000001")
        );
        let legacy = resp.sessions.iter().find(|r| r.id == LEGACY_ID).unwrap();
        assert!(wire(legacy)["created_at"].is_null());
        assert!(active.workspace.as_deref().is_some_and(|v| !v.is_empty()));
        assert_eq!(legacy.workspace, None);
        assert_eq!(legacy.last_interaction, None);
        assert_eq!(legacy.last_turn_end, None);
    }
}

#[test]
fn session_list_snapshot_decodes_real_gateway_rows() {
    for source in sources!("session_list_wire") {
        let raw = payload(source, "snapshot");
        let mut original: Value = serde_json::from_str(&raw).unwrap();
        let snap: SessionListSnapshot = serde_json::from_str(&raw).unwrap();
        // Go emits integral epochs without a decimal point. Compare this f64
        // field numerically after checking its exact integer value on the wire.
        for row in original["sessions"].as_array_mut().unwrap() {
            if let Some(seconds) = row["sort_time"].as_i64() {
                assert_eq!(seconds, 1_767_225_599);
                row["sort_time"] = Value::from(1_767_225_599.0);
            }
        }
        assert_row_round_trips(&snap, &original);
        assert_eq!(snap.generation, 1);
        assert_eq!(snap.seq, 0);
        let list: SessionListResponse =
            serde_json::from_str(&payload(source, "list_response")).unwrap();
        assert_eq!(
            wire(&list.sessions),
            wire(
                &snap
                    .sessions
                    .iter()
                    .map(|row| &row.info)
                    .collect::<Vec<_>>()
            )
        );
        let rows = original["sessions"].as_array().unwrap();
        assert_eq!(snap.sessions.len(), rows.len());
        // SessionListRow flattens SessionInfo and adds sort_time; the round-trip
        // covers the whole row including the gateway's baseline sort key.
        for (decoded, orig) in snap.sessions.iter().zip(rows) {
            assert_row_round_trips(decoded, orig);
        }
        let active = snap
            .sessions
            .iter()
            .find(|r| r.info.id == ACTIVE_ID)
            .unwrap();
        assert_eq!(active.sort_time, 1_767_326_706.789_012);
        let legacy = snap
            .sessions
            .iter()
            .find(|r| r.info.id == LEGACY_ID)
            .unwrap();
        // No interaction / creation record: the gateway falls back to the id prefix.
        assert_eq!(legacy.sort_time, 1_767_225_599.0);
    }
}

// ── `GET /api/session/status` ─────────────────────────────────────────────

/// `SessionStatusResponse` 整值 round-trip（lightweight status probe）。
///
/// `last_turn_*` 是 `Option`（缺省 = `None`，语义合法），`status` 是必填——这份
/// fixture 的每个值都取非默认值：`status` 一旦被改名 / 改类型，Rust 侧解码就红
/// （而不是静默空转），而 `last_turn_*` 的改名只会静默变 `None`，所以逐个断言。
#[test]
fn session_status_response_round_trips_the_real_gateway_body() {
    for source in sources!("session_status_wire") {
        let raw = payload(source, "status_response");
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let resp: SessionStatusResponse = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("the mirror must decode the gateway body: {e}"));

        assert_eq!(resp.session_id, ACTIVE_ID);
        assert_eq!(resp.status, "idle");
        assert_eq!(original.as_object().unwrap().len(), 4);
        assert_eq!(resp.last_turn_end.as_deref(), Some(STATUS_TURN_END_NAIVE));
        assert_eq!(
            resp.last_turn_subtype.as_deref(),
            Some("error_during_execution")
        );

        // 键集也是契约：响应只有 4 个字段（轻量是它存在的理由），多一个少一个都要红。
        assert_eq!(wire(&resp), original, "the mirror must round-trip the body");
    }
}

// ── `POST /api/session/aside` ─────────────────────────────────────────────

/// `AsideResponse` 逐字段严格解码。
///
/// 这个镜像除 `request_id` 外每个字段都带 `#[serde(default)]`：网关侧改名 / 改类型
/// 时，serde 会**静默**回落到默认值（`content` 变空串 → 卡片显示 `(no answer)`），
/// Rust 侧仍然全绿。所以每个值都必须断言，且必须是**非默认值**——`0` / `""` / `[]`
/// 的样本挡不住"字段被改名后回了默认"。
#[test]
fn aside_response_decodes_every_field_from_real_gateway_json() {
    for source in sources!("aside_response_wire") {
        let raw = payload(source, "aside_response");
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let resp: AsideResponse = serde_json::from_str(&raw).unwrap();

        assert!(resp.ok);
        assert_eq!(resp.request_id, "req-contract-aside-1");
        assert_eq!(resp.content, "because the fixture is stale");
        assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(resp.tools_ignored, vec!["Bash".to_owned()]);
        assert_eq!(resp.usage.prompt_tokens, 1200);
        assert_eq!(resp.usage.completion_tokens, 80);
        assert_eq!(resp.usage.cached_tokens, 1000);
        assert_eq!(resp.cache_expected_tokens, Some(1000));
        assert_eq!(resp.cache_verdict, "hit");
        assert_eq!(resp.duration_ms, 1234);

        // 逐字段之外再钉一次形状：镜像重序列化必须逐键等于网关那一份（多字段 / 少字段 /
        // 改名都会让它红）。
        assert_eq!(wire(&resp), original, "the mirror must round-trip the body");
    }
}

/// 请求体的两种形状：`request_id` 为 `None` 时**省略键**（让网关生成），`Some` 时原样。
///
/// 这两种形状是 `/api/session/aside` 的入口契约：`None` 发成空值会让网关的
/// `validate_request_id` 拒掉整个请求。
#[test]
fn aside_request_omits_or_carries_the_request_id() {
    let omitted = AsideRequest {
        session_id: "s1".into(),
        content: "why is the build red?".into(),
        request_id: None,
    };
    let json = wire(&omitted);
    assert_eq!(json["session_id"], "s1");
    assert_eq!(json["content"], "why is the build red?");
    assert!(
        json.get("request_id").is_none(),
        "None must omit the key, got {json}"
    );

    let carried = AsideRequest {
        request_id: Some("req-contract-aside-1".into()),
        ..omitted
    };
    let json = wire(&carried);
    assert_eq!(json["request_id"], "req-contract-aside-1");
    assert_eq!(json["session_id"], "s1");
}

// ── `GET /api/session/info` ───────────────────────────────────────────────

/// The naive local ISO the fixture stamps on a closed turn (`last_turn_end`); same
/// convention as `created_at` / `last_interaction`.
const TURN_END_NAIVE: &str = "2026-01-02T05:06:07.123456";

/// `SessionInfoResponse` 整值 round-trip：网关发的每一个键都要在镜像里有一个同名、
/// 同值、同类型的字段。
///
/// 这条响应体此前不在门禁里——`last_turn_end` / `last_turn_subtype` 自 #230 起就在
/// `/api/session/info` 上，镜像没声明，serde 静默丢掉（`wing wait` 的 idle 出口因此
/// 把 error 会话报成 `success` + exit 0）。少一个字段、改一个名、换一个类型都会红。
#[test]
fn session_info_response_round_trips_real_gateway_bodies() {
    let source = include_str!("fixtures/session_info_wire.json");
    for key in ["info_response", "info_response_legacy"] {
        let raw = payload(source, key);
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let info: SessionInfoResponse = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("{key}: the mirror must decode the gateway body: {e}"));
        assert_row_round_trips(&info, &original);
    }
}

/// The bug-specific shape, spelled out: both last-turn fields survive verbatim on the
/// active row (non-null), and stay `None` — not dropped, not defaulted — on the
/// legacy row that never closed a turn.
#[test]
fn session_info_response_carries_the_last_turn_fields() {
    let source = include_str!("fixtures/session_info_wire.json");
    let active: SessionInfoResponse =
        serde_json::from_str(&payload(source, "info_response")).unwrap();
    assert_eq!(active.last_turn_end.as_deref(), Some(TURN_END_NAIVE));
    assert_eq!(
        active.last_turn_subtype.as_deref(),
        Some("error_during_execution"),
        "the gateway's verdict is what `wing wait` reports off the idle exit"
    );
    // The rest of the optional surface is non-null in the fixture too — a renamed /
    // retyped field would otherwise fall back to a default and stay green.
    assert_eq!(active.status, "idle");
    assert_eq!(active.model_id.as_deref(), Some("qmodel_latest"));
    assert!(!active.skills.is_empty());
    assert!(!active.system_prompt.is_empty());
    assert!(!active.tags.is_empty());
    assert!(active.usage.as_ref().unwrap().prompt_tokens > 0);
    assert!(!active.skills_info.is_empty());
    assert_eq!(
        active.tag_meta["pin"].added_at.as_deref(),
        Some("2026-01-02T04:00:00.000001")
    );
    assert_eq!(active.context_stats.message_count, 7);
    assert_eq!(active.context_stats.total_tokens, 4321);
    assert!(
        active
            .workdir
            .as_deref()
            .is_some_and(|path| !path.is_empty())
    );

    let legacy: SessionInfoResponse =
        serde_json::from_str(&payload(source, "info_response_legacy")).unwrap();
    assert_eq!(legacy.last_turn_end, None);
    assert_eq!(legacy.last_turn_subtype, None);
}

// ── `POST /api/session/create` ────────────────────────────────────────────

/// `CreateSessionResponse` 全值往返（**`title` 是非 null 样本**）。
///
/// `title` 与 `parent_session_id` 都带 `#[serde(default)]`：网关侧改名 / 改类型时
/// serde 会静默回落 `None`（调用方眼里就是"网关没记录标题"）而测试全绿。所以既断言
/// 那个值，又走全值往返——多字段 / 少字段 / 改名 / 改类型都会红。
#[test]
fn create_session_response_decodes_and_round_trips() {
    for source in sources!("session_create_wire") {
        let raw = payload(source, "create_response");
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let resp: CreateSessionResponse = serde_json::from_str(&raw).unwrap();

        assert_eq!(resp.session_id, "20260102-030405-a1b2c3d4");
        assert_eq!(resp.template_name, "default");
        assert_eq!(resp.workspace.as_deref(), Some("/tmp/contract-ws"));
        assert_eq!(resp.backend, "file");
        assert_eq!(resp.parent_session_id, None);
        assert_eq!(resp.title.as_deref(), Some("p-46 proposal title"));

        assert_row_round_trips(&resp, &original);
    }
}

/// 响应缺少 `title` 键时镜像回落 `None`，读回校验仍判得出"没记录"。
/// 样本由真 fixture 删键得来，不是手写 JSON。
#[test]
fn a_response_without_the_title_field_still_decodes() {
    for source in sources!("session_create_wire") {
        let mut body: serde_json::Value =
            serde_json::from_str(&payload(source, "create_response")).unwrap();
        body.as_object_mut().unwrap().remove("title");

        let resp: CreateSessionResponse = serde_json::from_str(&body.to_string()).unwrap();

        assert_eq!(resp.title, None);
        assert_eq!(resp.session_id, "20260102-030405-a1b2c3d4");
    }
}

/// 请求体的两种形状：`title` 为 `None` 时**省略键**（`skip_serializing_if`），`Some`
/// 时原样带上——空值发出去会被网关的"空标题 400"挡掉整个创建。
#[test]
fn create_session_request_omits_or_carries_the_title() {
    let untitled = CreateSessionRequest::default();
    let json = wire(&untitled);
    assert!(
        json.get("title").is_none(),
        "None must omit the key, got {json}"
    );

    let titled = CreateSessionRequest {
        title: Some("p-46 proposal title".into()),
        ..Default::default()
    };
    let json = wire(&titled);
    assert_eq!(json["title"], "p-46 proposal title");
}

#[test]
fn memory_models_round_trip_gateway_wire() {
    let [go, release] = sources!("memory_wire");
    for (source, current) in [(go, true), (release, false)] {
        let fixture: serde_json::Value = serde_json::from_str(source).unwrap();

        fn check<T: serde::Serialize + serde::de::DeserializeOwned>(
            fixture: &serde_json::Value,
            keys: &[&str],
        ) {
            for key in keys {
                let original = &fixture[key];
                let decoded: T = serde_json::from_value(original.clone())
                    .unwrap_or_else(|error| panic!("{key}: {error}"));
                assert_eq!(&wire(&decoded), original, "{key}");
            }
        }

        check::<MemoryCreateRequest>(
            &fixture,
            &[
                "create_human",
                "create_agent",
                "create_agent_without_workspace",
            ],
        );
        check::<MemoryListRequest>(&fixture, &["list_default", "list_filtered"]);
        check::<MemorySearchRequest>(&fixture, &["search_text", "search_filtered"]);
        check::<MemoryUpdateRequest>(&fixture, &["update_summary", "update_content"]);
        check::<MemoryReceipt>(
            &fixture,
            &["created_human", "created_agent", "updated_dream"],
        );
        assert_eq!(
            fixture.as_object().unwrap().len(),
            if current { 31 } else { 29 }
        );
        if current {
            check::<MemoryReceipt>(
                &fixture,
                &["created_agent_without_workspace", "updated_dream_summary"],
            );
            assert!(
                fixture["created_agent_without_workspace"]
                    .get("workspace")
                    .is_none()
            );
        }
        check::<MemoryPage>(
            &fixture,
            &[
                "list_page",
                "search_page",
                "empty_page",
                "warned_empty_page",
            ],
        );
        check::<MemoryDetail>(
            &fixture,
            &[
                "explicit_detail",
                "trace_detail",
                "trace_local_time_detail",
                "trace_unknown_time_detail",
            ],
        );
        check::<MemoryDeleteResponse>(&fixture, &["deleted"]);

        let trace: MemoryDetail = serde_json::from_value(fixture["trace_detail"].clone()).unwrap();
        assert_eq!(trace.receipt.id, 9_007_199_254_740_993);
        assert_eq!(trace.segment, Some(2));
        assert!(trace.summary.is_none());
        assert_eq!(
            trace.receipt.ts.as_deref(),
            Some("2026-01-02T04:05:06.789012+08:00")
        );
        assert_eq!(
            fixture["trace_local_time_detail"]["ts"],
            "2026-01-02T04:05:06.789012"
        );
        assert!(fixture["trace_unknown_time_detail"].get("ts").is_none());
        for content in [serde_json::Value::Null, serde_json::json!(123)] {
            let mut detail = fixture["explicit_detail"].clone();
            detail["content"] = content;
            assert!(serde_json::from_value::<MemoryDetail>(detail).is_err());
        }

        use wing_api_client::ApiClientError;
        for (key, status, code, may_have_committed) in [
            ("not_found", 404, "not_found", false),
            ("not_found_with_paused_trace", 404, "not_found", false),
            ("trace_read_only", 409, "memory_trace_read_only", false),
            ("busy", 503, "memory_busy", false),
            ("schema_error", 503, "memory_schema_error", false),
            ("write_unconfirmed", 503, "memory_write_unconfirmed", true),
            ("timed_out", 504, "gateway_timeout", true),
            ("unavailable", 503, "service_unavailable", true),
        ] {
            let body: ErrorResponse = serde_json::from_value(fixture[key].clone()).unwrap();
            assert_row_round_trips(&body, &fixture[key]);
            assert_eq!(body.error, code);
            let detail = body.detail.clone().unwrap();
            assert_eq!(detail, fixture[key]["detail"].as_str().unwrap());
            let error = ApiClientError::Api {
                status,
                detail,
                body: Some(body),
            };
            assert_eq!(error.is_not_found(), status == 404);
            assert_eq!(error.is_gateway_timeout(), key == "timed_out");
            assert_eq!(error.is_memory_trace_read_only(), key == "trace_read_only");
            assert_eq!(error.is_memory_busy(), key == "busy");
            assert_eq!(error.is_memory_schema_error(), key == "schema_error");
            assert_eq!(
                error.is_memory_write_unconfirmed(),
                key == "write_unconfirmed"
            );
            assert_eq!(error.memory_write_may_have_committed(), may_have_committed);
        }
    }
}

#[test]
fn draft_preview_matches_the_created_session() {
    fn check<T: serde::Serialize + serde::de::DeserializeOwned>(value: &Value) -> T {
        let decoded: T = serde_json::from_value(value.clone()).unwrap();
        assert_row_round_trips(&decoded, value);
        decoded
    }
    let draft: Value =
        serde_json::from_str(include_str!("fixtures/draft_requests_v2.json")).unwrap();
    let baseline: Value =
        serde_json::from_str(include_str!("fixtures/resolved_agent_v2.json")).unwrap();
    assert_eq!(draft.as_object().unwrap().len(), 9);
    assert_eq!(baseline.as_object().unwrap().len(), 16);
    let initial = check::<ResolvedAgent>(&baseline);
    assert!(initial.thinking);
    assert!(!initial.skills.is_empty() && !initial.rules.is_empty());
    for key in ["resolve_baseline", "resolve_override"] {
        check::<ResolveAgentRequest>(&draft[key]);
    }
    for key in ["create_baseline", "create_override"] {
        check::<CreateSessionRequest>(&draft[key]);
    }
    let preview = check::<ResolvedAgent>(&draft["resolved_override"]);
    assert!(!preview.thinking);
    assert_eq!(preview.reasoning_effort.as_deref(), Some("high"));
    let created = check::<CreateSessionResponse>(&draft["created_override"]);
    let info = check::<SessionInfoResponse>(&draft["session_info"]);
    assert_eq!(created.template_name, preview.template_name);
    assert_eq!(info.workdir, created.workspace);
    assert_eq!(info.workdir.as_deref(), Some("fixture"));
    for (key, value) in draft["resolved_override"].as_object().unwrap() {
        assert_eq!(draft["session_info"].get(key), Some(value), "{key}");
    }
    let send = check::<SendMessageRequest>(&draft["send"]);
    let sent = check::<SendMessageResponse>(&draft["sent"]);
    assert_eq!(send.session_id, created.session_id);
    assert_eq!(send.media.unwrap().len(), 1);
    assert!(sent.ok);
    assert_eq!(send.request_id, Some(sent.request_id));
}
