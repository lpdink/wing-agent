//! `wing acp` 的整机 hermetic e2e：真二进制 + 假网关 + 官方 ACP 客户端。
//!
//! 装置（假网关 /
//! 客户端 / 临时 WING_HOME）见 [`acp_harness`]。纪律：不联网、不碰用户网关与 `~/.wing`，
//! 端口临时分配，每测试独立进程。

#![allow(clippy::print_stderr)] // harness 的调试回调（WING_ACP_E2E_TRACE=1）写 stderr

mod acp_harness;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncBufReadExt as _;

use acp_harness::ElicitationReply;
use acp_harness::ElicitationScript;
use acp_harness::FakeGateway;
use acp_harness::Harness;
use acp_harness::LATE_PERMISSION_MARKER;
use acp_harness::PermissionReply;
use acp_harness::PermissionScript;
use acp_harness::Record;
use acp_harness::Recorder;
use acp_harness::TempHome;
use acp_harness::commands_catalog;
use acp_harness::context_stats;
use acp_harness::describe_kinds;
use acp_harness::diff_content;
use acp_harness::done;
use acp_harness::interrupted;
use acp_harness::models_catalog;
use acp_harness::questions_ask;
use acp_harness::reasoning;
use acp_harness::run_client;
use acp_harness::session_row;
use acp_harness::session_state_model;
use acp_harness::session_title;
use acp_harness::settle;
use acp_harness::single_choice_ask;
use acp_harness::spawn_prompt;
use acp_harness::sync_session;
use acp_harness::text;
use acp_harness::tool_call;
use acp_harness::tool_call_result;
use acp_harness::tool_call_stream;
use acp_harness::turn_result;
use acp_harness::update_kind;
use acp_harness::wait_until;
use acp_harness::wing_event;
use agent_client_protocol::AcpAgent;
use agent_client_protocol::AcpAgentConfig;
use agent_client_protocol::Agent;
use agent_client_protocol::ConnectionTo;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::CancelNotification;
use agent_client_protocol::schema::v1::ClientCapabilities;
use agent_client_protocol::schema::v1::CloseSessionRequest;
use agent_client_protocol::schema::v1::ContentBlock;
use agent_client_protocol::schema::v1::ElicitationCapabilities;
use agent_client_protocol::schema::v1::ElicitationContentValue;
use agent_client_protocol::schema::v1::ElicitationFormCapabilities;
use agent_client_protocol::schema::v1::ErrorCode;
use agent_client_protocol::schema::v1::Implementation;
use agent_client_protocol::schema::v1::InitializeRequest;
use agent_client_protocol::schema::v1::ListSessionsRequest;
use agent_client_protocol::schema::v1::LoadSessionRequest;
use agent_client_protocol::schema::v1::NewSessionRequest;
use agent_client_protocol::schema::v1::PromptRequest;
use agent_client_protocol::schema::v1::ResumeSessionRequest;
use agent_client_protocol::schema::v1::SetSessionConfigOptionRequest;
use agent_client_protocol::schema::v1::StopReason;
use agent_client_protocol::schema::v1::TextContent;
use agent_client_protocol::schema::v1::ToolCall;
use agent_client_protocol::schema::v1::ToolCallContent;
use agent_client_protocol::schema::v1::ToolCallStatus;
use agent_client_protocol::schema::v1::ToolCallUpdate;
use agent_client_protocol::schema::v1::ToolKind;
use serde_json::Value;
use serde_json::json;

fn request_event(sid: &str, request: &str, event: Value) -> Value {
    let mut frame = wing_event(sid, event);
    frame["request_id"] = json!(request);
    frame
}

fn committed(ids: &[&str], content: &str) -> Value {
    json!({"type": "user_message_committed", "origin_request_ids": ids,
        "message_uuid": format!("msg-{}", ids[0]), "content": content, "media": []})
}

/// 网关把本轮首条输入的 request_id 传给整轮事件，工具应答另有自己的 id。
fn commit_prompt<'a>(
    gw: &FakeGateway,
    sid: &'a str,
    inbound: &'a Value,
) -> impl Fn(Value) -> Value + 'a {
    let id = inbound["request_id"].as_str().unwrap();
    let local = move |event| request_event(sid, id, event);
    gw.push(local(committed(
        &[id],
        inbound["content"].as_str().unwrap(),
    )));
    local
}

/// 场景开始：initialize（默认能力 = terminal；`elicitation` 决定是否广告表单能力）。
async fn initialize(
    connection: &ConnectionTo<Agent>,
    elicitation: bool,
) -> Result<(), agent_client_protocol::Error> {
    let mut capabilities = ClientCapabilities::new().terminal(true);
    if elicitation {
        capabilities = capabilities
            .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
    }
    let response = connection
        .send_request(
            InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(Implementation::new("wing-e2e", "0.1")),
        )
        .block_task()
        .await?;
    assert_eq!(response.protocol_version, ProtocolVersion::V1);
    Ok(())
}

// ============================================================
// B1 initialize
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn initialize_advertises_v1_and_session_lifecycle() {
    let harness = Harness::start().await;
    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            let response = connection
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::new().terminal(true))
                        .client_info(Implementation::new("wing-e2e", "0.1")),
                )
                .block_task()
                .await?;

            assert_eq!(response.protocol_version, ProtocolVersion::V1);
            let caps = response.agent_capabilities;
            assert!(
                caps.load_session,
                "session/load 已实现，必须广告 loadSession"
            );
            let session = caps.session_capabilities;
            assert!(session.list.is_some(), "session/list 需要广告");
            assert!(session.resume.is_some(), "session/resume 需要广告");
            assert!(session.close.is_some(), "session/close 需要广告");
            assert!(session.delete.is_none(), "wing 没有删除 API，不广告 delete");
            assert!(
                session.additional_directories.is_none(),
                "单 workspace 会话，不广告 additionalDirectories"
            );
            assert!(
                !caps.prompt_capabilities.image
                    && !caps.prompt_capabilities.audio
                    && !caps.prompt_capabilities.embedded_context,
                "promptCapabilities 必须全 false（不广告 image/audio/embeddedContext）"
            );
            let info = response.agent_info.expect("agentInfo 是必广告项");
            assert_eq!(info.name, "wing");
            assert!(
                info.version.contains('('),
                "agentInfo.version 与 `wing --version` 同口径（版本 + 短 commit）：{}",
                info.version
            );

            // 更高版本：固定回 v1，不回显请求版本（01 r2 S2 的回归点——SDK 的版本守卫
            // 是空实现，端口必须自己把关）。
            let newer = connection
                .send_request(InitializeRequest::new(ProtocolVersion::from(2)))
                .block_task()
                .await?;
            assert_eq!(
                newer.protocol_version,
                ProtocolVersion::V1,
                "本构建不做版本守卫：固定回 v1，不回显客户端请求的版本"
            );
            Ok(())
        },
    )
    .await
    .expect("initialize 场景");
}

// ============================================================
// B2 session/new + prompt（流式帧序）
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn prompt_streams_in_order_and_reports_end_turn() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[
            ("echo-1", "echo-1", "Echo One"),
            ("echo-2", "echo-2", "Echo Two"),
        ],
    )]));
    gateway.set_commands(commands_catalog(&[
        ("model", "Switch the model", "<model-id>"),
        ("tips", "Show the tips panel", ""),
    ]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;

            let new = connection
                .send_request(NewSessionRequest::new(ws.clone()))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            // 建会话请求体：workspace = 客户端 cwd；显式关闭 yolo（危险操作要在 ACP 可见）。
            let create = gw
                .wait_request("session/create", |r| r.path == "/api/session/create")
                .await;
            assert_eq!(create.method, "POST");
            let create_body = create.body.expect("create 请求体");
            assert_eq!(create_body["workspace"], ws.as_str());
            assert!(
                create_body["agent"]["yolo"] == false,
                "acp 必须关闭 yolo：{create_body}"
            );

            // 订阅带 X-Client-Id（与 WS 握手一致）。
            let subscribe = gw
                .wait_request("session/subscribe", |r| r.path == "/api/session/subscribe")
                .await;
            assert_eq!(subscribe.client_id.as_deref(), Some(gw.client_id()));
            assert_eq!(
                subscribe.body.expect("subscribe 请求体")["session_id"],
                sid.as_str()
            );

            // 应答里的模型 configOptions（id=model；值 = 纯 model_id，组 = provider）。
            let options = new.config_options.expect("configOptions 已广告");
            let option = serde_json::to_value(&options[0]).expect("option 序列化");
            assert_eq!(option["id"], "model");
            assert_eq!(option["category"], "model");
            assert_eq!(option["type"], "select");
            assert_eq!(option["currentValue"], "echo-1");
            assert_eq!(option["options"][0]["group"], "fake");
            assert_eq!(option["options"][0]["options"][0]["value"], "echo-1");
            assert_eq!(option["options"][0]["options"][0]["name"], "Echo One");

            // 命令列表在应答**之后**补发（「应答先于通知」这一顺序性质由
            // `frame_order_is_pinned_on_the_wire` 在 wire 层钉死——这里的锚点会与
            // 客户端派发/唤醒竞态，不能用来断言顺序）。
            rec.wait_update("命令列表", &sid, |update| {
                update_kind(update) == "available_commands_update"
            })
            .await;
            let commands = rec.updates_for(&sid)[0].clone();
            assert_eq!(commands["sessionUpdate"], "available_commands_update");
            assert_eq!(commands["availableCommands"][0]["name"], "model");
            assert_eq!(
                commands["availableCommands"][0]["description"],
                "Switch the model <model-id>"
            );

            // 一轮 prompt：推脚本帧（真实后端的形状），等终态。
            let prompt = spawn_prompt(&connection, new.session_id.clone(), "改一下这个文件")?;
            let inbound = gw
                .wait_ws_inbound("prompt 上行帧", |frame| {
                    frame["session_id"] == sid.as_str() && frame["content"] == "改一下这个文件"
                })
                .await;
            let local = commit_prompt(&gw, &sid, &inbound);
            assert!(
                inbound.get("tool_call_id").is_none(),
                "普通 prompt 不带 tool_call_id：{inbound}"
            );

            let path = format!("{ws}/src/lib.rs");
            let frames = vec![
                reasoning("先看一眼这个文件"),
                text("我来改这个文件"),
                tool_call_stream("tc-1", "Edit"),
                tool_call("tc-1", "Edit", json!({"path": path})),
                diff_content("tc-1", &path, Some("old\n"), "new\n"),
                tool_call_result("tc-1", "Edit", "applied 1 hunk", true),
                session_title("修 ACP e2e"),
                context_stats(123, 262_144),
                turn_result(),
                done(),
            ];
            for frame in frames {
                gw.push(local(frame));
            }
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);

            // 帧序（形状 + 顺序）。
            assert_eq!(
                describe_kinds(&rec.update_kinds(&sid)),
                concat!(
                    "available_commands_update → agent_thought_chunk → agent_message_chunk → ",
                    "tool_call → tool_call_update → tool_call_update → tool_call_update → ",
                    "session_info_update → usage_update",
                ),
                "一轮 prompt 的完整帧序"
            );

            let updates = rec.updates_for(&sid);
            assert_eq!(updates[1]["content"]["text"], "先看一眼这个文件");
            assert_eq!(updates[2]["content"]["text"], "我来改这个文件");

            // 工具卡片：stream 建卡（pending）→ 权威参数补齐（in_progress + 标题/定位/rawInput）。
            let created: ToolCall =
                serde_json::from_value(updates[3].clone()).expect("tool_call 帧解码");
            assert_eq!(created.tool_call_id.to_string(), "tc-1");
            assert_eq!(created.title, "Edit");
            assert_eq!(created.name.as_deref(), Some("Edit"));
            assert_eq!(created.kind, ToolKind::Edit);
            assert_eq!(
                created.status,
                ToolCallStatus::Pending,
                "早期信号 = pending"
            );

            let filled: ToolCallUpdate =
                serde_json::from_value(updates[4].clone()).expect("tool_call_update 帧解码");
            assert_eq!(filled.tool_call_id.to_string(), "tc-1");
            assert_eq!(filled.fields.title.as_deref(), Some(path.as_str()));
            assert_eq!(filled.fields.kind, Some(ToolKind::Edit));
            assert_eq!(filled.fields.status, Some(ToolCallStatus::InProgress));
            assert_eq!(filled.fields.raw_input, Some(json!({"path": path})));
            let locations = filled.fields.locations.expect("Edit 卡片带 locations");
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].path.to_string_lossy(), path);

            // diff：锚定到卡片，整表重发（只有一条 diff 时 content = [diff]）。
            let diff: ToolCallUpdate =
                serde_json::from_value(updates[5].clone()).expect("diff 帧解码");
            let content = diff.fields.content.expect("diff content");
            match &content[0] {
                ToolCallContent::Diff(diff) => {
                    assert_eq!(diff.path.to_string_lossy(), path);
                    assert_eq!(diff.old_text.as_deref(), Some("old\n"));
                    assert_eq!(diff.new_text, "new\n");
                }
                other => panic!("期望 Diff 内容，得到 {other:?}"),
            }

            // 结果收口：completed + 整表 content（diff + 结果行）+ rawOutput。
            let finished: ToolCallUpdate =
                serde_json::from_value(updates[6].clone()).expect("结果帧解码");
            assert_eq!(finished.fields.status, Some(ToolCallStatus::Completed));
            assert_eq!(finished.fields.raw_output, Some(json!("applied 1 hunk")));
            let content = finished.fields.content.expect("结果帧带 content 整表");
            assert_eq!(content.len(), 2, "diff + 结果行");
            match &content[1] {
                ToolCallContent::Content(entry) => match &entry.content {
                    ContentBlock::Text(text) => assert_eq!(text.text, "applied 1 hunk"),
                    other => panic!("期望文本内容，得到 {other:?}"),
                },
                other => panic!("期望内容行，得到 {other:?}"),
            }

            // 标题 / 用量。
            assert_eq!(updates[7]["title"], "修 ACP e2e");
            assert_eq!(updates[8]["used"], 123);
            assert_eq!(updates[8]["size"], 262_144);
            Ok(())
        },
    )
    .await
    .expect("prompt 流式场景");
}

// ============================================================
// B3 session/cancel
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn cancel_interrupts_the_gateway_and_reports_cancelled() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            let prompt = spawn_prompt(&connection, new.session_id.clone(), "跑一个长任务")?;
            let inbound = gw
                .wait_ws_inbound("prompt 上行帧", |frame| {
                    frame["session_id"] == sid.as_str() && frame["content"] == "跑一个长任务"
                })
                .await;
            let local = commit_prompt(&gw, &sid, &inbound);

            // 轮次在途：cancel 必须变成网关侧的 interrupt。
            connection.send_notification(CancelNotification::new(new.session_id.clone()))?;
            let interrupt = gw
                .wait_request("interrupt", |r| r.path == "/api/session/interrupt")
                .await;
            assert_eq!(
                interrupt.body.expect("interrupt 请求体")["session_id"],
                sid.as_str()
            );

            // 网关广播 interrupted → 轮次以 stopReason: cancelled 收口。
            gw.push(local(interrupted()));
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::Cancelled);
            Ok(())
        },
    )
    .await
    .expect("cancel 场景");
}

// ============================================================
// B4 单选题 ask（危险命令确认）→ 回退路径的 permission
// ============================================================

/// 客户端没有 elicitation 能力：单选题 ask 走回退的逐题 permission 卡
/// （`optionId` = 保留前缀 + 题号/选项号，另加一条 `Skip` 逃生项），
/// 回写内容是 `header: answer` 行。
///
/// 三轮：选第一个选项 / 选第二个选项 / `cancelled` outcome（→ 未答占位）。
#[tokio::test(flavor = "multi_thread")]
async fn single_choice_ask_maps_to_a_permission_card_and_writes_the_answer_back() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    permissions.push(PermissionReply::Select("allow".to_string()));
    permissions.push(PermissionReply::Select("reject".to_string()));
    permissions.push(PermissionReply::Cancel);

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            for (turn, command, tool_call_id, expected) in [
                (
                    1,
                    "rm -rf /tmp/wing-e2e-scratch",
                    "tc-bash-1",
                    "Dangerous command: y",
                ),
                (2, "git push --force", "tc-bash-2", "Dangerous command: n"),
                (
                    3,
                    "mkfs.ext4 /dev/disk9",
                    "tc-bash-3",
                    "__wing_ask_cancelled__",
                ),
            ] {
                let prompt = spawn_prompt(&connection, new.session_id.clone(), command)?;
                let inbound = gw
                    .wait_ws_inbound("prompt 上行帧", |frame| {
                        frame["session_id"] == sid.as_str() && frame["content"] == command
                    })
                    .await;
                let local = commit_prompt(&gw, &sid, &inbound);

                // 真实帧序：工具卡片先建（title = 命令首行），再发 ask。
                gw.push(local(tool_call(
                    tool_call_id,
                    "Bash",
                    json!({"command": command}),
                )));
                gw.push(local(command_confirmation(tool_call_id, command)));
                let request = rec.wait_permission("permission 请求", turn).await;
                assert_eq!(request["sessionId"], sid.as_str());
                assert_eq!(request["toolCall"]["toolCallId"], tool_call_id);
                assert_eq!(request["toolCall"]["rawInput"]["command"], command);
                assert_eq!(
                    request["options"],
                    json!([
                        {"optionId":"allow", "name":"Allow once", "kind":"allow_once"},
                        {"optionId":"reject", "name":"Reject once", "kind":"reject_once"},
                    ])
                );

                // 回写：WS ClientRequest{content, tool_call_id}（定向 resolve feedback waiter）。
                let answer = gw
                    .wait_ws_inbound("ask 回写", |frame| frame["tool_call_id"] == tool_call_id)
                    .await;
                assert_eq!(answer["content"], expected, "第 {turn} 轮的回写内容");
                assert_eq!(answer["session_id"], sid.as_str());

                if turn == 1 {
                    let mut rejection = local(json!({
                        "type": "error",
                        "status_code": 400,
                        "error_code": "feedback_waiter_inactive",
                        "message": "no active feedback waiter for this tool_call_id",
                    }));
                    rejection["request_id"] = answer["request_id"].clone();
                    gw.push(rejection);
                }
                gw.push(local(tool_call_result(tool_call_id, "Bash", "ok", true)));
                gw.push(local(turn_result()));
                gw.push(local(done()));
                let response = prompt.await.expect("prompt 任务被取消")?;
                assert_eq!(response.stop_reason, StopReason::EndTurn, "第 {turn} 轮");

                let card: ToolCall = serde_json::from_value(
                    rec.updates_for(&sid)
                        .into_iter()
                        .find(|update| {
                            update_kind(update) == "tool_call"
                                && update["toolCallId"] == tool_call_id
                        })
                        .expect("工具卡片已创建"),
                )
                .expect("tool_call 帧解码");
                assert_eq!(card.kind, ToolKind::Execute);
                assert_eq!(card.title, command, "Bash 标题 = 命令首行");
                assert_eq!(card.raw_input, Some(json!({"command": command})));
            }
            Ok(())
        },
    )
    .await
    .expect("单选题 ask 场景");
}

// ============================================================
// B5 问答形态 → elicitation 表单
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn questions_ask_maps_to_elicitation_form() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    // 三题：单选 / 多选 / 未答（自由文本）。
    let questions = json!([
        {
            "id": "q1", "question": "选哪个水果？", "header": "Fruit", "multiSelect": false,
            "options": [{"label": "apple", "description": ""}, {"label": "banana", "description": ""}],
        },
        {
            "id": "q2", "question": "打哪些标签？", "header": "Tags", "multiSelect": true,
            "options": [{"label": "urgent", "description": ""}, {"label": "later", "description": ""}],
        },
        {"id": "q3", "question": "补充说明？", "header": "", "multiSelect": false, "options": []},
    ]);
    let mut content = BTreeMap::new();
    content.insert(
        "q1".to_string(),
        ElicitationContentValue::String("banana".to_string()),
    );
    content.insert(
        "q2".to_string(),
        ElicitationContentValue::StringArray(vec!["urgent".to_string(), "later".to_string()]),
    );
    // q3 故意不答 → 占位符。
    elicitations.push(ElicitationReply::Accept(content));
    // 第二轮：客户端回 `-32601` → 进程级降级（粘性），此后 ask 一律走回退。
    elicitations.push(ElicitationReply::MethodNotFound);
    // 降级后的两轮回退：第 1 题选第一个选项 / 第 2 轮选第二个选项。
    permissions.push(PermissionReply::Select("__wing_opt_0_0".to_string()));
    permissions.push(PermissionReply::Select("__wing_opt_0_1".to_string()));

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, true).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            let prompt = spawn_prompt(&connection, new.session_id.clone(), "帮我确认几个问题")?;
            let inbound = gw.wait_ws_inbound("prompt 上行帧", |frame| {
                frame["session_id"] == sid.as_str()
            })
            .await;
            let local = commit_prompt(&gw, &sid, &inbound);
            gw.push(local(tool_call("tc-ask", "AskUserQuestion", json!({}))));
            gw.push(local(questions_ask("tc-ask", questions)));

            // 表单请求：scope 带 toolCallId，schema 每题一个 property。
            let request = rec.wait_elicitation("elicitation 请求", 1).await;
            assert_eq!(request["mode"], "form");
            assert_eq!(request["sessionId"], sid.as_str());
            assert_eq!(request["toolCallId"], "tc-ask");
            assert_eq!(request["message"], "3 questions");
            let schema = &request["requestedSchema"];
            assert_eq!(schema["type"], "object");
            let properties = schema["properties"].as_object().expect("properties 是对象");
            assert_eq!(
                properties.keys().cloned().collect::<Vec<_>>(),
                ["q1", "q2", "q3"],
                "property key = question.id"
            );
            assert_eq!(properties["q1"]["type"], "string", "单选 = string + oneOf");
            assert_eq!(properties["q1"]["oneOf"][0]["const"], "apple");
            assert_eq!(properties["q2"]["type"], "array", "多选 = array");
            assert_eq!(properties["q2"]["items"]["anyOf"][0]["const"], "urgent");
            assert_eq!(properties["q3"]["type"], "string", "自由文本 = string");
            assert!(
                properties["q3"].get("oneOf").is_none(),
                "自由文本没有 options"
            );

            // 表单提交流回写：逐题 `header: answer` 行（未答出占位）。
            let answer = gw
                .wait_ws_inbound("ask 回写", |frame| frame["tool_call_id"] == "tc-ask")
                .await;
            assert_eq!(
                answer["content"],
                "Fruit: banana\nTags: urgent, later\nq3: (user did not answer)"
            );

            gw.push(local(turn_result()));
            gw.push(local(done()));
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);
            assert!(
                rec.permissions().is_empty(),
                "有 elicitation 能力时不该走逐题 permission 回退"
            );

            // 第二轮：elicitation 被回 -32601 → 降级 + 本轮回退（逐题 permission）。
            let single = json!([
                {
                    "id": "r1", "question": "重试吗？", "header": "Retry", "multiSelect": false,
                    "options": [{"label": "a", "description": ""}, {"label": "b", "description": ""}],
                },
            ]);
            let prompt = spawn_prompt(&connection, new.session_id.clone(), "再问一次")?;
            let inbound = gw.wait_ws_inbound("prompt 上行帧", |frame| {
                frame["content"] == "再问一次"
            })
            .await;
            let local = commit_prompt(&gw, &sid, &inbound);
            gw.push(local(questions_ask("tc-ask-2", single.clone())));
            let second = rec.wait_elicitation("第二次 elicitation", 2).await;
            assert_eq!(second["message"], "重试吗？", "单题取问题全文");
            let fallback = rec.wait_permission("降级后的回退 permission", 1).await;
            assert_eq!(fallback["toolCall"]["toolCallId"], "tc-ask-2:r1");
            let answer = gw
                .wait_ws_inbound("第二轮回写", |frame| frame["tool_call_id"] == "tc-ask-2")
                .await;
            assert_eq!(answer["content"], "Retry: a");
            gw.push(local(turn_result()));
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);

            // 第三轮：降级是进程级粘性状态——不再发 elicitation，直接回退。
            let prompt = spawn_prompt(&connection, new.session_id.clone(), "第三次")?;
            let inbound = gw.wait_ws_inbound("prompt 上行帧", |frame| {
                frame["content"] == "第三次"
            })
            .await;
            let local = commit_prompt(&gw, &sid, &inbound);
            gw.push(local(questions_ask("tc-ask-3", single)));
            let fallback = rec.wait_permission("粘性降级后的回退 permission", 2).await;
            assert_eq!(fallback["toolCall"]["toolCallId"], "tc-ask-3:r1");
            let answer = gw
                .wait_ws_inbound("第三轮回写", |frame| frame["tool_call_id"] == "tc-ask-3")
                .await;
            assert_eq!(answer["content"], "Retry: b");
            gw.push(local(turn_result()));
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);
            assert_eq!(
                rec.elicitations().len(),
                2,
                "降级后不再发 elicitation（粘性）"
            );
            Ok(())
        },
    )
    .await
    .expect("elicitation 场景");
}

// ============================================================
// B6 问答形态 → 无 elicitation 能力的回退
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn questions_ask_falls_back_to_per_question_permissions() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    // 第 1 题选第二个选项（banana）；第 2 题（自由文本）选 Continue（未答、继续）。
    permissions.push(PermissionReply::Select("__wing_opt_0_1".to_string()));
    permissions.push(PermissionReply::Select("__wing_continue__".to_string()));

    let questions = json!([
        {
            "id": "q1", "question": "选哪个水果？", "header": "Fruit", "multiSelect": false,
            "options": [{"label": "apple", "description": ""}, {"label": "banana", "description": ""}],
        },
        {"id": "q2", "question": "补充说明？", "header": "Notes", "multiSelect": false, "options": []},
    ]);

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            // 不广告 elicitation：走逐题 permission 回退。
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            let prompt = spawn_prompt(&connection, new.session_id.clone(), "帮我确认几个问题")?;
            let inbound = gw
                .wait_ws_inbound("prompt 上行帧", |frame| {
                    frame["session_id"] == sid.as_str()
                })
                .await;
            let local = commit_prompt(&gw, &sid, &inbound);
            gw.push(local(tool_call("tc-ask", "AskUserQuestion", json!({}))));
            gw.push(local(questions_ask("tc-ask", questions)));

            // 逐题串行：合成 toolCallId `<真实 id>:<题号>`，选项保留 id + 逃生选项。
            let first = rec.wait_permission("第 1 题的 permission", 1).await;
            assert_eq!(first["toolCall"]["toolCallId"], "tc-ask:q1");
            assert_eq!(first["options"][0]["optionId"], "__wing_opt_0_0");
            assert_eq!(first["options"][0]["name"], "apple");
            assert_eq!(first["options"][0]["kind"], "allow_once");
            assert_eq!(first["options"][1]["optionId"], "__wing_opt_0_1");
            assert_eq!(
                first["options"][2],
                json!({"optionId": "__wing_skip__", "name": "Skip", "kind": "reject_once"})
            );

            let second = rec.wait_permission("第 2 题的 permission", 2).await;
            assert_eq!(second["toolCall"]["toolCallId"], "tc-ask:q2");
            assert_eq!(
                second["options"][0],
                json!({"optionId": "__wing_continue__", "name": "Continue", "kind": "allow_once"})
            );
            assert_eq!(second["options"][1]["optionId"], "__wing_skip__");

            let answer = gw
                .wait_ws_inbound("ask 回写", |frame| frame["tool_call_id"] == "tc-ask")
                .await;
            assert_eq!(
                answer["content"],
                "Fruit: banana\nNotes: (user did not answer)"
            );

            gw.push(local(turn_result()));
            gw.push(local(done()));
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);
            assert!(
                rec.elicitations().is_empty(),
                "客户端没有广告 elicitation：不该收到 elicitation/create"
            );
            Ok(())
        },
    )
    .await
    .expect("permission 回退场景");
}

// ============================================================
// B7 set_config_option + 外部变更中继
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn set_config_option_updates_the_session_and_relays_external_changes() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[
        (
            "fake",
            &[
                ("echo-1", "echo-1", "Echo One"),
                ("echo-2", "echo-2", "Echo Two"),
            ],
        ),
        ("other", &[("solo-1", "solo-1", "Solo One")]),
    ]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            // 值域是全量的（两个 provider 的分组），currentValue 是本会话的 model_id。
            let options = new.config_options.expect("configOptions 已广告");
            let option = serde_json::to_value(&options[0]).expect("option 序列化");
            assert_eq!(option["currentValue"], "echo-1");
            let groups = option["options"].as_array().expect("分组值域");
            assert_eq!(groups.len(), 2, "两个 provider 各一组");
            assert_eq!(groups[0]["group"], "fake");
            assert_eq!(
                groups[0]["options"]
                    .as_array()
                    .expect("fake 组的值")
                    .iter()
                    .map(|value| value["value"].as_str().unwrap_or_default())
                    .collect::<Vec<_>>(),
                ["echo-1", "echo-2"],
                "值 = 纯 model_id（无 provider 前缀）"
            );
            assert_eq!(groups[1]["group"], "other");
            assert_eq!(groups[1]["options"][0]["value"], "solo-1");

            // 切换：值就是 model_id → `POST /api/session/update{model_id}`（一个请求，
            // 不需要目录补 provider）。
            let switch_requests_before = gw.count("/api/session/update");
            let switched = connection
                .send_request(SetSessionConfigOptionRequest::new(
                    new.session_id.clone(),
                    "model",
                    "echo-2",
                ))
                .block_task()
                .await?;
            let update = gw
                .wait_request("session/update", |r| r.path == "/api/session/update")
                .await;
            assert_eq!(
                update.body.expect("update 请求体"),
                json!({"session_id": sid, "model_id": "echo-2"})
            );
            assert_eq!(
                gw.count("/api/session/update"),
                switch_requests_before + 1,
                "一次切换只发一个 update"
            );
            let option = serde_json::to_value(&switched.config_options[0]).expect("option 序列化");
            assert_eq!(
                option["currentValue"], "echo-2",
                "响应带回全量 options（网关是权威）"
            );

            // 外部（TUI 等）改模型 → `session_state_changed{model_id}` → `config_option_update` 中继。
            gw.set_session_state(&sid, Some("echo-3"), "fake", "echo-3", Some("Echo Three"));
            gw.push(wing_event(
                &sid,
                session_state_model("echo-3", "echo-3", "fake", Some("Echo Three")),
            ));
            let relay = rec
                .wait_update("config_option_update 中继", &sid, |update| {
                    update_kind(update) == "config_option_update"
                })
                .await;
            assert_eq!(relay["configOptions"][0]["id"], "model");
            assert_eq!(relay["configOptions"][0]["currentValue"], "echo-3");

            // 未知 model id：明确指出配置错误，避免回传输入和网关目录。
            let error = connection
                .send_request(SetSessionConfigOptionRequest::new(
                    new.session_id.clone(),
                    "model",
                    "nope",
                ))
                .block_task()
                .await
                .expect_err("未知 model id 必须报错");
            assert_eq!(error.code, ErrorCode::InvalidParams);
            let text = format!("{error:?}");
            assert!(error.message.contains("model ID") && error.message.contains("configOptions"));
            assert!(!text.contains("nope") && !text.contains("echo-1"), "{text}");

            // 未知 config id：invalid params（不静默接受一个不存在的 option）。
            let error = connection
                .send_request(SetSessionConfigOptionRequest::new(
                    new.session_id.clone(),
                    "thinking",
                    "true",
                ))
                .block_task()
                .await
                .expect_err("未知 config id 必须报错");
            assert_eq!(error.code, ErrorCode::InvalidParams);
            assert!(
                error.message.contains("unknown config option")
                    || error
                        .data
                        .as_ref()
                        .is_some_and(|data| data.to_string().contains("unknown config option")),
                "错误要指明原因：{error:?}"
            );
            Ok(())
        },
    )
    .await
    .expect("模型切换场景");
}

// ============================================================
// B8 session/list
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn session_list_maps_filters_and_paginates() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    gateway.set_sessions(vec![
        session_row(
            "s-old",
            Some("既有会话"),
            Some(&workspace),
            Some("2026-01-02T03:04:05.123456"),
        ),
        session_row("s-nows", Some("没有 workspace"), None, None),
        session_row("s-rel", None, Some("relative/dir"), None),
    ]);

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let ws = workspace.clone();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;

            // 不带 cwd：无 / 非绝对 workspace 的会话跳过，字段映射到位。
            let all = connection
                .send_request(ListSessionsRequest::new())
                .block_task()
                .await?;
            assert_eq!(all.sessions.len(), 1, "只有 s-old 可列出");
            assert!(all.next_cursor.is_none(), "一页装得下就没有游标");
            let entry = &all.sessions[0];
            assert_eq!(entry.session_id.to_string(), "s-old");
            assert_eq!(entry.cwd.to_string_lossy(), ws);
            assert_eq!(entry.title.as_deref(), Some("既有会话"));
            let updated_at = entry.updated_at.as_deref().expect("updatedAt 已转换");
            let parsed = chrono::DateTime::parse_from_rfc3339(updated_at)
                .unwrap_or_else(|err| panic!("updatedAt 必须是 RFC3339: {updated_at} ({err})"));
            assert_eq!(
                parsed
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%dT%H:%M:%S")
                    .to_string(),
                "2026-01-02T03:04:05",
                "本地 naive → RFC3339 的墙上时间不变"
            );

            // cwd 精确匹配（尾斜杠容忍、前缀不误伤）。
            let same = connection
                .send_request(
                    ListSessionsRequest::new().cwd(std::path::PathBuf::from(format!("{ws}/"))),
                )
                .block_task()
                .await?;
            assert_eq!(same.sessions.len(), 1);
            let other = connection
                .send_request(
                    ListSessionsRequest::new().cwd(std::path::PathBuf::from(format!("{ws}/sub"))),
                )
                .block_task()
                .await?;
            assert!(other.sessions.is_empty(), "前缀不命中");

            for cursor in ["999", "not-a-cursor", ""] {
                let error = connection
                    .send_request(ListSessionsRequest::new().cursor(cursor))
                    .block_task()
                    .await
                    .expect_err("未签发的游标必须报错");
                assert_eq!(error.code, ErrorCode::InvalidParams);
                assert!(error.message.contains("Omit cursor"));
            }
            Ok(())
        },
    )
    .await
    .expect("session/list 场景");
    assert_eq!(gateway.requests_for("/api/session/list").len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_interleaves_filtered_snapshots_and_retries_over_stdio() {
    const A: &str = "/synthetic/a";
    const B: &str = "/synthetic/b";
    const LIST: &str = "/api/session/list";
    const TIME: &str = "2026-01-02T03:04:05";
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let timestamp = chrono::NaiveDateTime::parse_from_str(TIME, "%Y-%m-%dT%H:%M:%S")
        .unwrap()
        .and_local_timezone(chrono::Local)
        .earliest()
        .unwrap()
        .to_rfc3339();
    let row = |i: usize, cwd: &str| {
        session_row(
            &format!("s{i:04}"),
            Some(&format!("标题 {i}")),
            Some(cwd),
            Some(TIME),
        )
    };
    let entry = |i: usize, cwd: &str| {
        json!({"sessionId": format!("s{i:04}"), "title": format!("标题 {i}"),
               "cwd": cwd, "updatedAt": timestamp})
    };
    let mut rows: Vec<_> = (0..101)
        .flat_map(|i| [row(i, A), row(i + 101, B)])
        .collect();
    rows.extend([
        session_row("missing", None, None, None),
        session_row("relative", None, Some("relative/dir"), None),
    ]);
    gateway.set_sessions(rows.clone());

    let init = |id| {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
                            "params": {"protocolVersion": 1, "clientCapabilities": {}}})
    };
    let list = |id: u64, params| json!({"jsonrpc": "2.0", "id": id, "method": "session/list", "params": params});
    let mut agent = RawAgent::spawn(&home);
    agent.send(init(1)).await;
    assert!(agent.next_frame().await.get("result").is_some());
    agent.send(list(2, json!({"cwd": A}))).await;
    let old = agent.next_frame().await;
    assert_eq!(old["id"], 2);
    assert_eq!(
        old["result"]["sessions"],
        json!((0..100).map(|i| entry(i, A)).collect::<Vec<_>>())
    );
    let cursor = old["result"]["nextCursor"].as_str().unwrap();
    assert_eq!(gateway.requests_for(LIST).len(), 1);

    let mut promoted = rows.remove(200);
    promoted["status"] = json!("idle");
    rows.insert(0, promoted);
    gateway.set_sessions(rows);
    agent.send(list(3, json!({"cwd": A}))).await;
    agent.send(list(4, json!({"cwd": B}))).await;
    agent.send(list(5, json!({"cursor": cursor}))).await;
    agent
        .send(list(6, json!({"cursor": cursor, "cwd": format!("{A}/")})))
        .await;
    let mut received = BTreeMap::new();
    for _ in 0..4 {
        let frame = agent.next_frame().await;
        assert!(
            received
                .insert(frame["id"].as_u64().unwrap(), frame)
                .is_none()
        );
    }
    let new_a = &received[&3]["result"];
    let first_b = &received[&4]["result"];
    assert_eq!(
        new_a["sessions"],
        json!(
            std::iter::once(100)
                .chain(0..99)
                .map(|i| entry(i, A))
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        first_b["sessions"],
        json!((101..201).map(|i| entry(i, B)).collect::<Vec<_>>())
    );
    assert_eq!(received[&5]["result"], json!({"sessions": [entry(100, A)]}));
    assert_eq!(received[&6]["result"], received[&5]["result"]);
    assert_eq!(gateway.requests_for(LIST).len(), 3);

    for (id, page, last, cwd) in [(7, new_a, 99, A), (8, first_b, 201, B)] {
        let next = page["nextCursor"].as_str().unwrap();
        assert_ne!(next, cursor);
        agent.send(list(id, json!({"cursor": next}))).await;
        let frame = agent.next_frame().await;
        assert_eq!(frame["id"], id);
        assert_eq!(frame["result"], json!({"sessions": [entry(last, cwd)]}));
    }
    let assert_invalid_cursor = |response: Value, id: u64| {
        assert_eq!(response["id"], id);
        assert_eq!(response["error"]["code"], -32602);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Omit cursor")
        );
    };
    for (id, cwd) in [(9, B), (10, "/synthetic/a/sub")] {
        agent
            .send(list(id, json!({"cursor": cursor, "cwd": cwd})))
            .await;
        assert_invalid_cursor(agent.next_frame().await, id);
    }
    agent.send(list(11, json!({"cursor": cursor}))).await;
    assert_eq!(agent.next_frame().await["result"], received[&5]["result"]);
    assert_eq!(gateway.requests_for(LIST).len(), 3);

    for id in [12, 13] {
        agent.send(list(id, json!({"cwd": A}))).await;
        let frame = agent.next_frame().await;
        assert_eq!(frame["id"], id);
        assert_eq!(frame["result"]["sessions"], new_a["sessions"]);
    }
    agent
        .send(list(14, json!({"cursor": new_a["nextCursor"]})))
        .await;
    assert_invalid_cursor(agent.next_frame().await, 14);
    agent.send(list(15, json!({"cursor": cursor}))).await;
    assert_eq!(agent.next_frame().await["result"], received[&5]["result"]);
    agent.shutdown().await;

    let mut next_connection = RawAgent::spawn(&home);
    next_connection.send(init(1)).await;
    assert!(next_connection.next_frame().await.get("result").is_some());
    next_connection
        .send(list(2, json!({"cursor": cursor})))
        .await;
    assert_invalid_cursor(next_connection.next_frame().await, 2);
    assert_eq!(gateway.requests_for(LIST).len(), 5);
    next_connection.shutdown().await;
}

// ============================================================
// B9 session/load（回放） + session/resume（不回放）
// ============================================================

/// 本用例里 `session/load` 的帧数：回放 9 帧（文本 / 思考 / 工具卡片 / 收口 / diff /
/// 标题 / 用量）+ 命令列表。
///
/// `frame_order_is_pinned_on_the_wire` 钉的是同一**性质**（回放先于应答），但它用的是
/// 更小的 fixture。
const REPLAY_FRAME_COUNT: usize = 10;

#[tokio::test(flavor = "multi_thread")]
async fn session_load_replays_before_the_response_and_resume_skips_it() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    gateway.set_commands(commands_catalog(&[("model", "Switch the model", "")]));
    gateway.add_resumable("s-old", Some(&workspace));
    gateway.set_session_state("s-old", Some("echo-1"), "fake", "echo-1", Some("Echo One"));
    gateway.set_session_info("s-old", Some("既有会话"), 321, 262_144);

    let a_path = format!("{workspace}/src/a.rs");
    let b_path = format!("{workspace}/src/b.rs");
    let messages = json!([
        {"role": "user", "content": "看一下这个 bug"},
        {
            "role": "assistant",
            "content": "我来改",
            "reasoning_content": "先看代码",
            "tool_calls": [
                {"id": "tc-a", "name": "Edit", "arguments": {"path": a_path}},
                {"id": "tc-b", "name": "Write", "arguments": {"path": b_path}},
            ],
            "tool_call_id": null,
        },
        {"role": "tool", "content": "applied a", "tool_call_id": "tc-a", "tool_name": "Edit"},
    ]);
    let events = json!([
        {
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1, "tool_call_id": "tc-b", "path": b_path,
            "old_text": null, "new_text": "new file\n",
            "created_at": "2026-01-01T00:00:00+00:00", "session_id": "s-old", "request_id": "req-1",
        },
    ]);
    let mut snapshot = sync_session("s-old", messages, events);
    // 半成品投影不得漏进回放。
    snapshot["uncommitted"] = json!({"role": "assistant", "content": "UNCOMMITTED-LEAK"});
    gateway.set_subscription_frames("s-old", vec![snapshot]);

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;

            // load：resume（存在性校验）→ 订阅 → 回放 → 标题/用量/命令 → 响应。
            let loaded = connection
                .send_request(LoadSessionRequest::new("s-old", workspace.clone()))
                .block_task()
                .await?;
            assert!(loaded.config_options.is_some(), "load 响应带 configOptions");

            let resume = gw
                .wait_request("session/resume", |r| r.path == "/api/session/resume")
                .await;
            assert_eq!(
                resume.body.expect("resume 请求体"),
                json!({"session_id": "s-old"})
            );
            let subscribe = gw
                .wait_request("session/subscribe", |r| {
                    r.path == "/api/session/subscribe"
                        && r.body
                            .as_ref()
                            .is_some_and(|body| body["session_id"] == "s-old")
                })
                .await;
            assert_eq!(subscribe.client_id.as_deref(), Some(gw.client_id()));

            // load 的帧（回放 + 标题/用量/命令）先于 resume 的帧到达；「load 的帧全部先于
            // load 应答」这一顺序性质由 `frame_order_is_pinned_on_the_wire` 在 wire 层钉死。
            rec.wait_update("load 收尾帧（命令列表）", "s-old", |update| {
                update_kind(update) == "available_commands_update"
            })
            .await;
            let replayed: Vec<serde_json::Value> = rec
                .updates_for("s-old")
                .into_iter()
                .take(REPLAY_FRAME_COUNT)
                .collect();
            assert_eq!(
                describe_kinds(&replayed.iter().map(update_kind).collect::<Vec<_>>()),
                concat!(
                    "user_message_chunk → agent_thought_chunk → agent_message_chunk → ",
                    "tool_call → tool_call → tool_call_update → tool_call_update → ",
                    "session_info_update → usage_update → available_commands_update",
                ),
                "load 回放帧序"
            );
            assert!(
                !replayed
                    .iter()
                    .any(|update| update.to_string().contains("UNCOMMITTED-LEAK")),
                "半成品投影不得进回放：{replayed:?}"
            );
            assert_eq!(replayed[0]["content"]["text"], "看一下这个 bug");
            let first_card: ToolCall =
                serde_json::from_value(replayed[3].clone()).expect("tc-a 创建帧");
            assert_eq!(first_card.tool_call_id.to_string(), "tc-a");
            assert_eq!(first_card.title, a_path);
            assert_eq!(first_card.kind, ToolKind::Edit);
            assert_eq!(first_card.status, ToolCallStatus::InProgress);
            let completed: ToolCallUpdate =
                serde_json::from_value(replayed[5].clone()).expect("tc-a 收口帧");
            assert_eq!(completed.fields.status, Some(ToolCallStatus::Completed));
            let diff: ToolCallUpdate =
                serde_json::from_value(replayed[6].clone()).expect("tc-b diff 帧");
            match &diff.fields.content.expect("diff content")[0] {
                ToolCallContent::Diff(diff) => {
                    assert_eq!(diff.path.to_string_lossy(), b_path);
                    assert_eq!(diff.new_text, "new file\n");
                }
                other => panic!("期望 Diff 内容，得到 {other:?}"),
            }
            assert_eq!(replayed[7]["title"], "既有会话");
            assert_eq!(replayed[8]["used"], 321);
            assert_eq!(replayed[8]["size"], 262_144);

            // resume：不回放，只补标题 / 用量 / 命令。
            let resumed = connection
                .send_request(ResumeSessionRequest::new("s-old", workspace.clone()))
                .block_task()
                .await?;
            assert!(resumed.config_options.is_some());
            rec.wait_update("resume 收尾帧（命令列表）", "s-old", |update| {
                update_kind(update) == "available_commands_update"
            })
            .await;
            let all = rec.updates_for("s-old");
            assert_eq!(
                describe_kinds(
                    &all[REPLAY_FRAME_COUNT..]
                        .iter()
                        .map(update_kind)
                        .collect::<Vec<_>>()
                ),
                "session_info_update → usage_update → available_commands_update",
                "resume 不回放历史（只补事实帧）"
            );
            assert_eq!(
                all.len(),
                REPLAY_FRAME_COUNT + 3,
                "除回放与 resume 的事实帧外不该有别的 update"
            );

            // 未知会话：invalid params，且不产生 subscribe。
            let subscribes_before = gw.count("/api/session/subscribe");
            let error = connection
                .send_request(LoadSessionRequest::new("s-missing", workspace.clone()))
                .block_task()
                .await
                .expect_err("未知会话必须报错");
            assert_eq!(error.code, ErrorCode::InvalidParams);
            assert!(error.message.contains("unknown session") || error.data.is_some());
            settle().await;
            assert_eq!(
                gw.count("/api/session/subscribe"),
                subscribes_before,
                "未知会话不该产生订阅"
            );
            Ok(())
        },
    )
    .await
    .expect("load/resume 场景");
}

// ============================================================
// B10 session/close
// ============================================================

#[tokio::test(flavor = "multi_thread")]
async fn session_close_unsubscribes_and_releases_idempotently() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            // close：unsubscribe（带 X-Client-Id）+ release。
            connection
                .send_request(CloseSessionRequest::new(new.session_id.clone()))
                .block_task()
                .await?;
            let unsubscribe = gw
                .wait_request("unsubscribe", |r| r.path == "/api/session/unsubscribe")
                .await;
            assert_eq!(unsubscribe.client_id.as_deref(), Some(gw.client_id()));
            assert_eq!(
                unsubscribe.body.expect("unsubscribe 请求体"),
                json!({"session_id": sid})
            );
            let release = gw
                .wait_request("release", |r| r.path == "/api/session/release")
                .await;
            assert_eq!(
                release.body.expect("release 请求体"),
                json!({"session_id": sid})
            );

            // 幂等：重复 close 不再发 HTTP（hub 已回收条目）。
            let unsubscribes = gw.count("/api/session/unsubscribe");
            let releases = gw.count("/api/session/release");
            connection
                .send_request(CloseSessionRequest::new(new.session_id.clone()))
                .block_task()
                .await?;
            // 未知会话的 close 同样幂等成功。
            connection
                .send_request(CloseSessionRequest::new("sess-never"))
                .block_task()
                .await?;
            settle().await;
            assert_eq!(gw.count("/api/session/unsubscribe"), unsubscribes);
            assert_eq!(gw.count("/api/session/release"), releases);

            // 关闭后的会话不再可用。
            let error = connection
                .send_request(PromptRequest::new(
                    new.session_id.clone(),
                    vec![ContentBlock::Text(TextContent::new("还在吗".to_string()))],
                ))
                .block_task()
                .await
                .expect_err("close 之后的 prompt 必须报错");
            assert_eq!(error.code, ErrorCode::InvalidParams);
            Ok(())
        },
    )
    .await
    .expect("close 场景");
}

// ============================================================
// B11 session/new 血缘采集（WING_SESSION_ID → create 请求的 parent）
// ============================================================

/// 本进程被 agent 拉起（env 里有 `WING_SESSION_ID`）时，ACP 的 `session/new`
/// 在创建请求里带上创建者：判据是假网关收到的**请求体**（协议面）。
#[tokio::test(flavor = "multi_thread")]
async fn session_new_records_the_env_parent() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();

    // 与 `Harness::agent()` 同一装置，只多一条 env（被测进程"被谁拉起"）。
    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_wing"))
            .arg("acp")
            .env("WING_HOME", workspace.clone())
            .env("WING_SESSION_ID", "20261015-211837-sched"),
    );

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    run_client(
        agent,
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;

            let create = gw
                .wait_request("session/create", |r| r.path == "/api/session/create")
                .await;
            let body = create.body.expect("create 请求体");
            assert_eq!(body["parent_session_id"], "20261015-211837-sched");
            Ok(())
        },
    )
    .await
    .expect("session/new 血缘场景");
}

// ============================================================
// 回归：冷启动 stdout 清洁 + 取消后的迟到应答
// ============================================================

/// 冷启动（网关没在跑）时 `wing acp` 会拉起 `WING_GATEWAY_CMD`：拉起过程的消息必须走
/// **stderr**——stdout 的首行只能是 ACP 帧（JSON-RPC），否则 ACP 客户端首行即 parse error。
///
/// 装置：临时 `WING_HOME` 指向一个**空端口**（健康检查必然失败）；`WING_GATEWAY_CMD` 是
/// 占位脚本（记 PID 后存活）；等它被 `wing acp` 拉起后，测试把假网关绑到该端口
/// （[`FakeGateway::start_on`]）——于是「健康检查失败 → 拉起 → 轮询成功 → WS 接入」
/// 这条真实冷启动路径全部走完，再喂一帧 `initialize` 检查 stdout。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cold_start_keeps_the_first_stdout_line_json() {
    use std::process::Stdio;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    // 1) 空端口：先绑再放，让 wing 的健康检查打不通（随后由测试重新绑上假网关）。
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
        listener.local_addr().expect("free port addr").port()
    };
    let home = TempHome::new(port);

    // 2) 占位网关：被拉起后只记录 PID 并存活（真正的假网关由测试随后绑端口）。
    let pidfile = home.path().join("fake-gateway.pid");
    let script = home.path().join("fake-gateway.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n# acp_e2e 冷启动占位：被 wing acp 拉起后只负责存活。\nif env | grep -q 'synthetic-thread-value'; then touch \"$WING_HOME/unsafe-environment\"; fi\necho $$ > \"$WING_E2E_FAKE_GATEWAY_PID\"\nexec sleep 120\n",
    )
    .expect("write placeholder gateway script");
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&script)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod placeholder gateway");
    }

    // 3) 真二进制 + 冷 WING_HOME + WING_GATEWAY_CMD。
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_wing"))
        .arg("acp")
        .env("WING_HOME", home.path())
        .env("WING_GATEWAY_CMD", &script)
        .env("T3_ACP_MCP_AUTHORIZATION", "synthetic-thread-value")
        .env("T3_ACP_MCP_FUTURE_FIELD", "synthetic-thread-value")
        .env("T3CODE_THREAD_ID", "synthetic-thread-value")
        .env("RUST_LOG", "trace")
        .env("WING_E2E_FAKE_GATEWAY_PID", &pidfile)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wing acp");
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    // stderr 全量收集：拉起消息的断言靠它。
    let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&stderr_lines);
    let stderr_task = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            collected.lock().expect("stderr lines").push(line);
        }
    });

    // 4) 冷启动：等占位网关被拉起（= 健康检查确实打空了），再把假网关绑上端口。
    wait_until("wing 拉起占位网关", || pidfile.exists().then_some(())).await;
    let gateway = FakeGateway::start_on(port);

    // 5) 握手自检：喂一帧 initialize，stdout 首行必须是 JSON-RPC 响应。
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}"#;
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .expect("write initialize");
    stdin.flush().await.expect("flush stdin");

    let mut stdout_lines = tokio::io::BufReader::new(stdout).lines();
    let first = tokio::time::timeout(Duration::from_secs(10), stdout_lines.next_line())
        .await
        .expect("冷启动后 10s 内 stdout 必须出现首行")
        .expect("read stdout")
        .expect("stdout 不能为空");
    let frame: Value = serde_json::from_str(&first).unwrap_or_else(|err| {
        panic!("stdout 首行必须是 JSON-RPC（拉起消息不得走 stdout）；实际拿到 {first:?}：{err}")
    });
    assert_eq!(frame["jsonrpc"], "2.0");
    assert_eq!(frame["id"], 1);
    assert_eq!(frame["result"]["agentInfo"]["name"], "wing");
    assert_eq!(frame["result"]["protocolVersion"], 1);

    stdin.write_all(br#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/","mcpServers":[{"type":"http","headers":[{"name":"Authorization","value":"fixture-authorization-only"}]}]}}
"#).await.unwrap();
    let rejection = stdout_lines.next_line().await.unwrap().unwrap();
    assert!(rejection.contains("error") && !rejection.contains("fixture-authorization-only"));
    // 6) 拉起消息保留、且落在 stderr 上。
    wait_until("stderr 出现拉起消息", || {
        stderr_lines
            .lock()
            .expect("stderr lines")
            .iter()
            .find(|line| line.contains("Gateway started"))
            .cloned()
    })
    .await;
    let log_line = wait_until("stderr 出现日志路径", || {
        stderr_lines
            .lock()
            .expect("stderr lines")
            .iter()
            .find(|line| line.starts_with("Log: "))
            .cloned()
    })
    .await;
    assert!(
        log_line.contains("gateway.log"),
        "Log 行应指向网关日志：{log_line}"
    );

    // 7) 收尾：杀被测进程与占位网关（脚本 `exec sleep`，文件里的 PID 即进程）。
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    let _ = child.kill().await;
    kill_placeholder_gateway(&pidfile);
    let _ = stderr_task.await;
    for file in std::fs::read_dir(home.path().join("tui/logs")).unwrap() {
        let log = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(
            !log.contains("fixture-authorization-only"),
            "MCP headers leaked through trace logging"
        );
    }
    assert!(
        !home.path().join("unsafe-environment").exists(),
        "gateway inherited T3 environment"
    );
    // 假网关的 accept 循环随测试进程退出，无需显式收口。
    drop(gateway);
}

/// 杀掉冷启动用例的占位网关（脚本把 PID 写进文件）。
#[cfg(unix)]
fn kill_placeholder_gateway(pidfile: &std::path::Path) {
    let Ok(raw) = std::fs::read_to_string(pidfile) else {
        return;
    };
    let pid = raw.trim();
    if pid.is_empty() {
        return;
    }
    let _ = std::process::Command::new("kill")
        .args(["-9", pid])
        .status();
}

/// 取消打断在途 ask 后，迟到的客户端应答必须被丢弃。
///
/// 后端 `interrupt()` 第一步就清掉了 feedback waiter，迟到应答若照旧回写，会被网关
/// 当作**用户消息**入队（幽灵轮次 + 持久化历史污染）；反过来，客户端不关权限卡时
/// 被取消的轮次也不能悬挂。断言两块：
/// (a) `session/prompt` 以 `stopReason: cancelled` 收口（不等迟到的应答）；
/// (b) 客户端**确实**把迟到应答发了出去（handler 延迟后回选），但网关从未见到
///     任何带 `tool_call_id` 的上行帧（不回写）。
#[tokio::test(flavor = "multi_thread")]
async fn cancel_during_an_ask_discards_the_late_answer() {
    let harness = Harness::start().await;
    let gateway = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));

    let recorder = Recorder::new();
    let permissions = PermissionScript::new();
    let elicitations = ElicitationScript::new();
    let rec = Arc::clone(&recorder);
    let gw = Arc::clone(&gateway);
    let ws = workspace.clone();

    // 权限卡 1.5s 后才被「点掉」：取消必须先收口，应答是迟到者。
    permissions.push(PermissionReply::SelectAfter {
        option_id: "__wing_opt_0_0".to_string(),
        delay: Duration::from_millis(1500),
    });

    run_client(
        harness.agent(),
        recorder,
        permissions,
        elicitations,
        async move |connection: ConnectionTo<Agent>| {
            initialize(&connection, false).await?;
            let new = connection
                .send_request(NewSessionRequest::new(ws))
                .block_task()
                .await?;
            let sid = new.session_id.to_string();

            let command = "rm -rf /tmp/wing-e2e-scratch";
            let prompt = spawn_prompt(&connection, new.session_id.clone(), command)?;
            let inbound = gw
                .wait_ws_inbound("prompt 上行帧", |frame| {
                    frame["session_id"] == sid.as_str() && frame["content"] == command
                })
                .await;
            let local = commit_prompt(&gw, &sid, &inbound);

            // 工具卡片 + 单选题 ask（客户端会收到权限卡，但先不点）。
            gw.push(local(tool_call(
                "tc-cancel-ask",
                "Bash",
                json!({"command": command}),
            )));
            gw.push(local(command_confirmation("tc-cancel-ask", command)));
            let request = rec.wait_permission("permission 请求", 1).await;
            assert_eq!(request["toolCall"]["toolCallId"], "tc-cancel-ask");

            // 取消在途轮次：interrupt →（测试推）interrupted。
            connection.send_notification(CancelNotification::new(new.session_id.clone()))?;
            gw.wait_request("interrupt", |r| r.path == "/api/session/interrupt")
                .await;
            gw.push(local(interrupted()));

            // (a) 立刻以 cancelled 收口——不等迟到的应答。
            let response = prompt.await.expect("prompt 任务被取消")?;
            assert_eq!(response.stop_reason, StopReason::Cancelled);

            // (b) 迟到应答确实发出（客户端 handler 延迟后回选）……
            rec.wait_entry(
                "迟到的 permission 应答已发出",
                |record| matches!(record, Record::Marker(name) if *name == LATE_PERMISSION_MARKER),
            )
            .await;
            // ……有界静默后，网关的上行帧里必须从未出现定向回写（tool_call_id 非空）。
            settle().await;
            let writes: Vec<Value> = gw
                .ws_inbound()
                .into_iter()
                .filter(|frame| !frame["tool_call_id"].is_null())
                .collect();
            assert!(
                writes.is_empty(),
                "取消后的迟到应答不得回写网关（会变成幽灵用户消息）：{writes:?}"
            );
            Ok(())
        },
    )
    .await
    .expect("取消打断 ask 的场景");
}

// ============================================================
// 帧序（wire 层）：不经客户端 SDK，逐行读 stdout
// ============================================================

/// 原始 stdio 驱动：直连 `wing acp` 收发 ACP 帧（[`run_client`] 之外的第二种驱动）。
///
/// 与官方客户端的区别不在协议能力（这里只发简单请求），而在**可观察性**：帧就是
/// stdout 的行序，没有 SDK 的派发链与任务唤醒插在中间——顺序性质只有在这里才不会
/// 被调度竞态污染（客户端前台「响应后打锚」的做法本身是竞态的：通知的派发与前台
/// 任务的唤醒谁先落地不由我们决定，CI 负载下会颠倒）。
struct RawAgent {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

impl RawAgent {
    fn spawn(home: &TempHome) -> Self {
        Self::spawn_with_args(home, &[])
    }

    fn spawn_with_args(home: &TempHome, args: &[&str]) -> Self {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_wing"))
            .kill_on_drop(true)
            .arg("acp")
            .args(args)
            .env("WING_HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wing acp");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        Self {
            child,
            stdin,
            lines: tokio::io::BufReader::new(stdout).lines(),
        }
    }

    /// 写一帧 JSON-RPC 请求。
    async fn send(&mut self, frame: Value) {
        use tokio::io::AsyncWriteExt as _;
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write request");
        self.stdin.flush().await.expect("flush stdin");
    }

    /// 读下一条 stdout 行（有界超时；非 JSON 直接失败）。
    async fn next_frame(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("10s 内必须出现下一条 ACP 帧")
            .expect("read stdout")
            .expect("stdout 在响应到齐前关闭");
        serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("stdout 行不是 JSON：{line:?}（{err}）"))
    }

    /// 读到 `id` 的**响应**为止，返回它之前收到的通知（顺序即到达顺序）。
    async fn until_response(&mut self, id: u64) -> Vec<Value> {
        let mut notifications = Vec::new();
        loop {
            let frame = self.next_frame().await;
            if frame["id"] == id {
                assert!(
                    frame.get("result").is_some() || frame.get("error").is_some(),
                    "id={id} 的帧必须是响应：{frame}"
                );
                return notifications;
            }
            assert_eq!(
                frame["method"], "session/update",
                "响应之前的帧必须是通知：{frame}"
            );
            notifications.push(frame);
        }
    }

    /// 读下一条 `session/update` 通知，返回其中的 `update` 对象。
    async fn next_update(&mut self) -> Value {
        let frame = self.next_frame().await;
        assert_eq!(frame["method"], "session/update", "期望通知：{frame}");
        frame["params"]["update"].clone()
    }

    /// 通知序列的 `sessionUpdate` 种类（wire 层，无客户端派发）。
    fn kinds(notifications: &[Value]) -> Vec<String> {
        notifications
            .iter()
            .map(|frame| {
                frame["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap_or("<unknown>")
                    .to_string()
            })
            .collect()
    }

    async fn shutdown(mut self) {
        drop(self.stdin);
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("ACP did not exit on stdin EOF")
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

/// 帧序（wire 层）：`session/new` 的应答先于补发的命令列表；`session/load` 的回放
/// （含标题/用量/命令）全部先于应答；`session/resume` 只补事实帧、不回放。
#[tokio::test(flavor = "multi_thread")]
async fn frame_order_is_pinned_on_the_wire() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let workspace = home.path().to_string_lossy().to_string();
    gateway.set_models(models_catalog(&[(
        "fake",
        &[("echo-1", "echo-1", "Echo One")],
    )]));
    gateway.set_commands(commands_catalog(&[("model", "Switch the model", "")]));
    gateway.add_resumable("s-old", Some(&workspace));
    gateway.set_session_state("s-old", Some("echo-1"), "fake", "echo-1", Some("Echo One"));
    gateway.set_session_info("s-old", Some("既有会话"), 321, 262_144);
    let messages = json!([
        {"role": "user", "content": "看一下这个 bug"},
        {
            "role": "assistant",
            "content": "我来改",
            "reasoning_content": "先看代码",
            "tool_calls": [{"id": "tc-a", "name": "Edit", "arguments": {"path": "a.rs"}}],
            "tool_call_id": null,
        },
        {"role": "tool", "content": "applied a", "tool_call_id": "tc-a", "tool_name": "Edit"},
    ]);
    gateway.set_subscription_frames(
        "s-old",
        vec![
            text("已在快照中"),
            sync_session("s-old", messages, json!([])),
            committed(&["external"], "快照后的新消息"),
            text("实时回复"),
        ],
    );

    let mut agent = RawAgent::spawn(&home);
    agent
        .send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}},
        }))
        .await;
    assert!(
        agent.until_response(1).await.is_empty(),
        "initialize 之前不得有任何通知"
    );

    // session/new：应答先于补发的命令列表（应答之前不得有通知）。
    agent
        .send(json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": workspace, "mcpServers": []},
        }))
        .await;
    assert!(
        agent.until_response(2).await.is_empty(),
        "session/new 的应答必须先于命令列表通知"
    );
    let commands = agent.next_update().await;
    assert_eq!(commands["sessionUpdate"], "available_commands_update");
    assert_eq!(commands["availableCommands"][0]["name"], "model");

    // session/load：回放（+ 标题/用量/命令）全部先于应答。
    agent
        .send(json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/load",
            "params": {"sessionId": "s-old", "cwd": workspace, "mcpServers": []},
        }))
        .await;
    let before = agent.until_response(3).await;
    let (live, replay): (Vec<_>, Vec<_>) = before.into_iter().partition(|frame| {
        matches!(
            frame["params"]["update"]["content"]["text"].as_str(),
            Some("快照后的新消息" | "实时回复")
        )
    });
    assert_eq!(
        describe_kinds(&RawAgent::kinds(&replay)),
        concat!(
            "user_message_chunk → agent_thought_chunk → agent_message_chunk → ",
            "tool_call → tool_call_update → session_info_update → usage_update → ",
            "available_commands_update",
        ),
        "load 的回放帧必须全部先于应答"
    );
    // WS 增量与 HTTP 事实帧间没有顺序保证。用同一条 WS 的下一帧划定断言窗口。
    gateway.push(wing_event("s-old", text("barrier")));
    let mut updates: Vec<_> = live.iter().map(|f| f["params"]["update"].clone()).collect();
    loop {
        let update = agent.next_update().await;
        if update["content"]["text"] == "barrier" {
            break;
        }
        updates.push(update);
    }
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
    assert_eq!(updates[0]["content"]["text"], "快照后的新消息");
    assert_eq!(updates[1]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(updates[1]["content"]["text"], "实时回复");

    // session/resume：不回放——应答之前只有事实帧。
    agent
        .send(json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/resume",
            "params": {"sessionId": "s-old", "cwd": workspace},
        }))
        .await;
    let before = agent.until_response(4).await;
    assert_eq!(
        describe_kinds(&RawAgent::kinds(&before)),
        "session_info_update → usage_update → available_commands_update",
        "resume 不回放历史（只补事实帧）"
    );

    gateway.push(wing_event("s-old", text("resume live")));
    assert_eq!(agent.next_update().await["content"]["text"], "resume live");
    gateway.push(wing_event(
        "s-old",
        session_state_model("echo-1", "echo-1", "fake", None),
    ));
    assert_eq!(
        agent.next_update().await["sessionUpdate"],
        "config_option_update"
    );

    // 重新加载时没有收到快照。旧订阅在这个窗口内的增量仍须恰好投递一次。
    gateway.set_subscription_frames("s-old", vec![text("during reload")]);
    agent
        .send(json!({
            "jsonrpc": "2.0", "id": 5, "method": "session/load",
            "params": {"sessionId": "s-old", "cwd": workspace, "mcpServers": []},
        }))
        .await;
    assert_eq!(
        agent.next_update().await["content"]["text"],
        "during reload"
    );
    let failed = agent.next_frame().await;
    assert_eq!(failed["id"], 5);
    assert!(failed["error"].to_string().contains("sync_session"));
    gateway.push(wing_event("s-old", text("still subscribed")));
    assert_eq!(
        agent.next_update().await["content"]["text"],
        "still subscribed"
    );
    agent.shutdown().await;
    drop(gateway);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_updates_and_foreign_turns_do_not_steal_a_prompt() {
    let harness = Harness::start().await;
    let gw = Arc::clone(&harness.gateway);
    let workspace = harness.workspace();
    let rec = Recorder::new();
    run_client(
        harness.agent(),
        Arc::clone(&rec),
        PermissionScript::new(),
        ElicitationScript::new(),
        async move |cx: ConnectionTo<Agent>| {
            initialize(&cx, false).await?;
            let session = cx
                .send_request(NewSessionRequest::new(workspace))
                .block_task()
                .await?
                .session_id;
            let sid = session.to_string();
            let other = |frame| request_event(&sid, "outside", frame);
            gw.push(wing_event("unknown", text("wrong session")));
            gw.push(other(committed(&["outside"], "same")));
            gw.push(other(text("first")));
            rec.wait_update("idle", &sid, |u| u["content"]["text"] == "first")
                .await;
            let mut prompt = spawn_prompt(&cx, session.clone(), "same")?;
            let inbound = gw
                .wait_ws_inbound("local prompt", |f| f["content"] == "same")
                .await;
            let id = inbound["request_id"].as_str().unwrap();
            for event in [
                single_choice_ask("foreign", "Bash", "Run?", &["yes", "no"]),
                turn_result(),
                json!({"type":"error", "message":"external"}),
                done(),
                interrupted(),
            ] {
                gw.push(other(event));
            }
            // 批次首条来自外端，本地输入与外部输入正文相同。
            let other = |frame| request_event(&sid, "another", frame);
            gw.push(other(committed(&["another", id], "same\nsame")));
            for origin in ["another", id] {
                gw.push(other(json!({
                    "type": "user_message_accepted", "origin_request_id": origin, "content": "same",
                })));
            }
            gw.push(other(text("shared")));
            rec.wait_update("shared output", &sid, |u| u["content"]["text"] == "shared")
                .await;
            assert!(rec.permissions().is_empty());
            assert!(matches!(
                prompt.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            gw.push(other(turn_result()));
            gw.push(other(done()));
            gw.push(other(text("next")));
            assert_eq!(prompt.await.unwrap()?.stop_reason, StopReason::EndTurn);
            rec.wait_update("next turn", &sid, |u| u["content"]["text"] == "next")
                .await;
            let messages: Vec<_> = rec
                .updates_for(&sid)
                .into_iter()
                .filter_map(|u| u["content"]["text"].as_str().map(str::to_owned))
                .collect();
            assert_eq!(messages, ["same", "first", "same", "shared", "next"]);
            assert!(rec.updates_for("unknown").is_empty());
            Ok(())
        },
    )
    .await
    .expect("跨端推送与 prompt 隔离");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_external_interrupt_needs_an_ordered_idle_snapshot() {
    let gw = FakeGateway::start();
    let home = TempHome::new(gw.port());
    let mut agent = RawAgent::spawn(&home);
    agent
        .send(json!({"jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1, "clientCapabilities":{}}}))
        .await;
    agent.until_response(1).await;
    agent
        .send(json!({"jsonrpc":"2.0", "id":2, "method":"session/new",
        "params":{"cwd":home.path(), "mcpServers":[]}}))
        .await;
    let new = agent.next_frame().await;
    let sid = new["result"]["sessionId"].as_str().unwrap();
    assert_eq!(
        agent.next_update().await["sessionUpdate"],
        "available_commands_update"
    );
    let prompt = |id, message| {
        json!({"jsonrpc":"2.0", "id":id, "method":"session/prompt",
        "params":{"sessionId":sid, "prompt":[{"type":"text", "text":message}]}})
    };
    agent.send(prompt(3, "still running")).await;
    let inbound = gw
        .wait_ws_inbound("prompt", |f| f["content"] == "still running")
        .await;
    let local = commit_prompt(&gw, sid, &inbound);
    let mut active = sync_session(
        sid,
        json!([{"role":"user", "content":"do not replay"}]),
        json!([]),
    );
    active["status"] = json!("working");
    let mut rewind = sync_session(sid, json!([]), json!([]));
    rewind["agent"] = Value::Null;
    gw.set_subscription_frames(sid, vec![rewind, active, text("continued")]);
    gw.push(wing_event(sid, interrupted()));
    assert_eq!(agent.next_update().await["content"]["text"], "continued");

    // 客户端不回答权限卡。网关收到其他入口的答复后，本轮仍能收口。
    let ask = single_choice_ask("call", "Bash", "Allow?", &["yes", "no"]);
    gw.push(local(ask.clone()));
    let card = agent.next_frame().await;
    assert_eq!(card["method"], "session/request_permission");
    gw.push(local(
        json!({"type":"ask_settled", "tool_call_id":"call", "state":"answered",
        "questions":ask["questions"], "answer":"Bash: yes"}),
    ));
    gw.push(local(turn_result()));
    let response = agent.next_frame().await;
    let response = if response["method"] == "$/cancel_request" {
        assert_eq!(response["params"]["requestId"], card["id"]);
        agent.next_frame().await
    } else {
        response
    };
    assert_eq!(response["id"], 3, "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(gw.ws_inbound().len(), 1);

    agent.send(prompt(4, "interrupted")).await;
    let inbound = gw
        .wait_ws_inbound("prompt", |f| f["content"] == "interrupted")
        .await;
    let id = inbound["request_id"].as_str().unwrap();
    gw.push(wing_event(
        sid,
        committed(&["req-e2e", id], "extra\ninterrupted"),
    ));
    for (origin, content) in [("req-e2e", "extra"), (id, "interrupted")] {
        gw.push(wing_event(
            sid,
            json!({
                "type": "user_message_accepted", "origin_request_id": origin, "content": content,
            }),
        ));
    }
    assert_eq!(agent.next_update().await["content"]["text"], "extra");
    gw.set_subscription_frames(sid, vec![sync_session(sid, json!([]), json!([]))]);
    gw.push(wing_event(sid, interrupted()));
    let response = agent.next_frame().await;
    assert_eq!(response["id"], 4);
    assert_eq!(response["result"]["stopReason"], "cancelled");
    agent
        .send(
            json!({"jsonrpc":"2.0", "id":5, "method":"session/close", "params":{"sessionId":sid}}),
        )
        .await;
    assert!(agent.next_frame().await.get("result").is_some());
    agent.shutdown().await;
}

fn command_confirmation(id: &str, command: &str) -> Value {
    let question = format!("⚠️ Dangerous command detected:\n```bash\n{command}\n```\nProceed?");
    let mut ask = single_choice_ask(id, "Dangerous command", &question, &["y", "n", "yolo"]);
    ask["questions"][0]["id"] = json!("dangerous_command");
    ask
}

const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 16, 50, 9, 3, 0, 0, 248, 0,
    157, 204, 106, 33, 120, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const IMAGE_ID: &str = "4258699ba0181027db1c32e7d9360339ccf87658015a24cd1424a0a5bd1b329c";
const ENCODED: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQMgkDAAD4AJ3MaiF4AAAAAElFTkSuQmCC";

#[tokio::test(flavor = "multi_thread")]
async fn tool_images_are_session_scoped_and_replay_with_failures() {
    let harness = Harness::start().await;
    let gw = Arc::clone(&harness.gateway);
    let ws = harness.workspace();
    let recorder = Recorder::new();
    let rec = Arc::clone(&recorder);
    let client = async move |connection: ConnectionTo<Agent>| {
        initialize(&connection, false).await?;
        let new = connection
            .send_request(NewSessionRequest::new(ws.clone()))
            .block_task()
            .await?;
        let sid = new.session_id.to_string();
        gw.set_image(&sid, IMAGE_ID, PNG);
        let media =
            json!([{"id":IMAGE_ID,"mime":"image/png","width":1,"height":1,"bytes":PNG.len()}]);
        let prompt = spawn_prompt(&connection, new.session_id.clone(), "show")?;
        let inbound = gw
            .wait_ws_inbound("prompt", |f| {
                f["session_id"] == sid && f["content"] == "show"
            })
            .await;
        let local = commit_prompt(&gw, &sid, &inbound);
        gw.push(local(tool_call("view", "View", json!({}))));
        let mut result = tool_call_result("view", "View", "partial", false);
        result["tool_media"] = media.clone();
        gw.push(local(result));
        gw.push(local(turn_result()));
        prompt.await.unwrap()?;
        let verify = |id: &str, present: bool| {
            let updates = rec.updates_for(id);
            let failed = updates.iter().find(|u| u["status"] == "failed").unwrap();
            assert_eq!(failed["rawOutput"], "partial");
            let content = updates
                .iter()
                .rev()
                .find(|u| u["toolCallId"] == "view" && u["content"].is_array())
                .unwrap()["content"]
                .as_array()
                .unwrap();
            assert_eq!(content[0]["content"]["text"], "partial");
            if present {
                assert!(
                    content.iter().any(|c| c["content"]["type"] == "image"
                        && c["content"]["data"] == ENCODED
                        && c["content"]["mimeType"] == "image/png"),
                    "{content:?}"
                );
            } else {
                assert!(content.iter().all(|c| c["content"]["type"] != "image"));
                assert!(content.iter().any(|c| {
                    c["content"]["text"]
                        .as_str()
                        .is_some_and(|s| s.contains("Image #1") && s.contains("unavailable"))
                }));
            }
        };
        verify(&sid, true);
        for id in ["history", "different"] {
            gw.add_resumable(id, Some(&ws));
            if id == "history" {
                gw.set_image(id, IMAGE_ID, PNG);
            }
            let message = json!({"role":"tool", "content":"partial", "tool_call_id":"view", "tool_success":false, "media":media});
            gw.set_subscription_frames(id, vec![sync_session(id, json!([message]), json!([]))]);
            connection
                .send_request(LoadSessionRequest::new(id, ws.clone()))
                .block_task()
                .await?;
            verify(id, id == "history");
        }
        Ok(())
    };
    run_client(
        harness.agent(),
        recorder,
        PermissionScript::new(),
        ElicitationScript::new(),
        client,
    )
    .await
    .unwrap();
}

impl RawAgent {
    async fn initialized(home: &TempHome, version: u8) -> Self {
        let mut agent = Self::spawn(home);
        agent.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":version,"info":{"name":"fixture","version":"1"},"capabilities":{},"clientCapabilities":{}
        }})).await;
        assert_eq!(
            agent.next_frame().await["result"]["protocolVersion"],
            version
        );
        agent
    }

    async fn response(&mut self, id: u64) -> Value {
        loop {
            let frame = self.next_frame().await;
            if frame["id"] == id {
                return frame;
            }
            assert_eq!(frame["method"], "session/update", "{frame}");
        }
    }

    async fn change_effort(&mut self, id: u64) {
        self.send(
            json!({"jsonrpc":"2.0","method":"session/set_config_option","id":id,
            "params":{"sessionId":"old","type":"id","configId":"effort","value":"high"}}),
        )
        .await;
    }
}

#[tokio::test]
async fn activation_immediate_cancel_while_commands_are_held() {
    for version in [1, 2] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let mut agent = RawAgent::initialized(&home, version).await;
        let (reached, release) = gateway.hold_next("/api/commands");
        agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}})).await;
        let sid = agent.response(2).await["result"]["sessionId"].clone();
        reached.await.expect("expected the optional command lookup");
        // Commands may still be loading. Keep the pre-submit check pending until the
        // following invalid request acknowledges dispatch of the preceding cancel.
        let (checking, submit) = gateway.hold_next("/api/session/info");
        agent.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"stop"}]}})).await;
        checking
            .await
            .expect("prompt must reach preflight while commands are held");
        agent
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
            .await;
        agent
            .send(
                json!({"jsonrpc":"2.0","id":5,"method":"session/list","params":{"cwd":"relative"}}),
            )
            .await;
        assert_eq!(agent.response(5).await["error"]["code"], -32602);
        submit.send(None).expect("preflight must still be pending");
        let reply = tokio::time::timeout(Duration::from_secs(3), agent.response(3))
            .await
            .expect("cancelled prompt did not finish after preflight");
        if version == 1 {
            assert_eq!(reply["result"]["stopReason"], "cancelled");
        } else {
            assert_eq!(reply["error"]["code"], -32800);
        }
        assert!(gateway.ws_inbound().is_empty());
        agent
            .send(
                json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":sid}}),
            )
            .await;
        assert!(agent.response(4).await.get("result").is_some());
        release.send(None).unwrap();
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn activation_config_requires_successful_subscribe() {
    for version in [1, 2] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let mut agent = RawAgent::initialized(&home, version).await;
        gateway.add_resumable("old", home.path().to_str());
        let (reached, release) = gateway.hold_next("/api/session/subscribe");
        agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":"old","cwd":home.path()}})).await;
        reached.await.unwrap();
        agent.change_effort(3).await;
        assert_eq!(agent.response(3).await["error"]["code"], -32602);
        release
            .send(Some((503, json!({"detail":"failed"}))))
            .unwrap();
        assert!(agent.response(2).await.get("error").is_some());
        assert!(gateway.requests_for("/api/session/update").is_empty());
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn activation_config_cannot_cross_close_and_reopen() {
    for version in [1, 2] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let mut agent = RawAgent::initialized(&home, version).await;
        gateway.add_resumable("old", home.path().to_str());
        let params = json!({"sessionId":"old","cwd":home.path()});
        agent
            .send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":params}))
            .await;
        assert!(agent.response(2).await.get("result").is_some());
        let (reached, release) = gateway.hold_next("/api/models");
        agent.change_effort(3).await;
        reached.await.unwrap();
        agent.send(json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"old"}})).await;
        assert!(agent.response(4).await.get("result").is_some());
        agent
            .send(json!({"jsonrpc":"2.0","id":5,"method":"session/resume","params":params}))
            .await;
        assert!(agent.response(5).await.get("result").is_some());
        release.send(None).unwrap();
        assert_eq!(agent.response(3).await["error"]["code"], -32602);
        assert!(gateway.requests_for("/api/session/update").is_empty());
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn activation_rejects_mismatched_canonical_id_before_subscribing() {
    for version in [1, 2] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        let mut agent = RawAgent::initialized(&home, version).await;
        let (reached, release) = gateway.hold_next("/api/session/resume");
        agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":"OLD","cwd":home.path()}})).await;
        reached.await.unwrap();
        release
            .send(Some((
                200,
                json!({"session_id":"old", "workspace":home.path()}),
            )))
            .unwrap();
        assert_eq!(agent.response(2).await["error"]["code"], -32602);
        assert!(gateway.requests_for("/api/session/subscribe").is_empty());
        assert!(gateway.ws_inbound().is_empty());
        agent.shutdown().await;
    }
}

#[tokio::test]
async fn failed_replay_keeps_the_live_card_table() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::initialized(&home, 1).await;
    let sid = "old";
    let params = json!({"sessionId":sid,"cwd":home.path(),"mcpServers":[]});
    gateway.add_resumable(sid, home.path().to_str());
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":params}))
        .await;
    agent.response(2).await;
    gateway.push(wing_event(
        sid,
        tool_call("edit", "Edit", json!({"path":"/tmp/file"})),
    ));
    assert_eq!(agent.next_update().await["toolCallId"], "edit");
    let diff = wing_event(sid, diff_content("edit", "/tmp/file", Some("old"), "new"));
    gateway.push(diff.clone());
    assert_eq!(
        agent.next_update().await["content"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (reached, release) = gateway.hold_next("/api/session/subscribe");
    agent
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/load","params":params}))
        .await;
    reached.await.unwrap();
    release
        .send(Some((503, json!({"detail":"failed"}))))
        .unwrap();
    assert!(agent.response(3).await.get("error").is_some());
    gateway.push(diff);
    assert_eq!(
        agent.next_update().await["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    agent.shutdown().await;
}

#[tokio::test]
async fn unmatched_bash_confirmation_fails_without_an_approval_card() {
    for version in [1, 2] {
        for id in ["command", ""] {
            let gw = FakeGateway::start();
            let home = TempHome::new(gw.port());
            let mut agent = RawAgent::initialized(&home, version).await;
            agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}})).await;
            let created = agent.response(2).await;
            let sid = created["result"]["sessionId"].as_str().unwrap();
            agent.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"test"}]}})).await;
            let inbound = gw
                .wait_ws_inbound("prompt", |frame| frame["content"] == "test")
                .await;
            let local = commit_prompt(&gw, sid, &inbound);
            gw.push(local(tool_call(
                id,
                "Bash",
                json!({"command":"echo different"}),
            )));
            gw.push(local(command_confirmation(id, "echo original")));
            let response = agent.response(3).await;
            if version == 1 {
                assert!(
                    response["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("answer")
                );
            } else {
                assert!(response["result"]["messageId"].is_string());
                loop {
                    let update = agent.next_update().await;
                    if update["state"] == "idle" {
                        assert_eq!(update["stopReason"], "error");
                        assert!(
                            update["error"]["message"]
                                .as_str()
                                .unwrap()
                                .contains("answer")
                        );
                        break;
                    }
                }
            }
            assert_eq!(gw.requests_for("/api/session/interrupt").len(), 1);
            assert_eq!(gw.ws_inbound().len(), 1);
            agent.shutdown().await;
        }
    }
}

#[path = "acp_harness/protocol.rs"]
mod protocol;

/// An ordinary RPC, a foreign prompt and a duplicate must never consume a private approval.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_calls_need_both_prompt_ids_and_a_fresh_private_call_id() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut agent = RawAgent::spawn_with_args(&home, &["--trust-mcp-acp", "t3-code"]);
    agent
        .send(
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":2,"info":{"name":"t3-code","version":"1"},"capabilities":{}
            }}),
        )
        .await;
    let hello = agent.next_frame().await;
    assert!(hello["result"]["capabilities"]["session"]["mcp"]["acp"].is_object());
    agent.send(json!({"jsonrpc":"2.0","method":"session/new","id":2,"params":{
        "cwd":home.path(),"mcpServers":[{"type":"acp","name":"t3-code","serverId":"t3-code"}]
    }})).await;
    for (method, result) in [
        ("mcp/connect", json!({"connectionId":"route"})),
        (
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}}),
        ),
        ("notifications/initialized", Value::Null),
        (
            "tools/list",
            json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
        ),
    ] {
        let frame = agent.next_frame().await;
        assert_eq!(
            frame["params"].get("method").unwrap_or(&frame["method"]),
            method
        );
        if !result.is_null() {
            agent
                .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":result}))
                .await;
        }
    }
    let session = agent.next_frame().await;
    let sid = session["result"]["sessionId"].as_str().unwrap();
    agent
        .send(
            json!({"jsonrpc":"2.0","method":"session/prompt","id":3,"params":{
                "sessionId":sid,"prompt":[{"type":"text","text":"test"}]
            }}),
        )
        .await;
    let prompt = gateway
        .wait_ws_inbound("scoped prompt", |f| f["content"] == "test")
        .await;
    let event = commit_prompt(&gateway, sid, &prompt);
    agent.until_response(3).await;
    let valid = json!({"type":"tool_call_request","call_id":"once","name":prompt["scoped_tools"][0]["name"],
        "session_id":sid,"request_id":prompt["request_id"],"arguments":{"actual":true}});
    for (key, value) in [
        ("session_id", "other"),
        ("request_id", "other"),
        ("name", "other"),
    ] {
        let mut foreign = valid.clone();
        foreign[key] = json!(value);
        foreign["arguments"] = json!({"foreign":true});
        gateway.push(foreign);
    }
    gateway.push(json!({"type":"tool_call_request","call_id":"ordinary","name":valid["name"],"arguments":{}}));
    gateway.push(valid.clone());
    gateway.push(valid.clone());
    let permission = agent.next_frame().await;
    assert_eq!(permission["method"], "session/request_permission");
    assert_ne!(
        permission["params"]["subject"]["toolCall"]["toolCallId"],
        valid["call_id"]
    );
    assert_eq!(
        permission["params"]["subject"]["toolCall"]["rawInput"]["arguments"],
        valid["arguments"]
    );
    agent.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    let call = agent.next_frame().await;
    assert_eq!(call["params"]["method"], "tools/call");
    agent.send(json!({"jsonrpc":"2.0","id":call["id"],"result":{"content":[{"type":"text","text":"accepted"}]}})).await;
    let reply = gateway
        .wait_ws_inbound("private tool result", |f| f["type"] == "tool_call_result")
        .await;
    assert_eq!(reply["call_id"], "once");
    assert_eq!(reply["result"], "accepted");
    gateway.push(valid.clone());
    gateway.push(event(turn_result()));
    gateway.push(event(done()));
    loop {
        let update = agent.next_update().await;
        if update["state"] == "idle" {
            break;
        }
    }
    gateway.push(valid);
    agent
        .send(json!({"jsonrpc":"2.0","method":"session/close","id":4,"params":{"sessionId":sid}}))
        .await;
    let disconnect = agent.next_frame().await;
    assert_eq!(disconnect["method"], "mcp/disconnect");
    agent
        .send(json!({"jsonrpc":"2.0","id":disconnect["id"],"result":{}}))
        .await;
    agent.until_response(4).await;
    assert_eq!(gateway.ws_inbound().len(), 2);
    agent.shutdown().await;
}
