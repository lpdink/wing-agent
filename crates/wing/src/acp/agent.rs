//! ACP handler 注册与轮次驱动（`wing acp` 的协议面）。
//!
//! SDK 保留 JSON-RPC 分发与请求关联，wire 按连接协商的版本编解码。
//! 新建、挂载、回放、配置与控制共用同一份会话表及轮次逻辑。
//!
//! 纪律：SDK 的 handler 在 dispatch loop 内执行并阻塞后续消息，因此**任何会等外部
//! 事件的活都必须 `cx.spawn(...)` 出去**（`session/new` 的 HTTP 往返、整轮 prompt、
//! load/resume 的回放、close 的收尾等待、模型热切换的 HTTP 往返都是）。

use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::Agent;
use agent_client_protocol::Client;
use agent_client_protocol::ConnectionTo;
use agent_client_protocol::Error;
use agent_client_protocol::Responder;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::AgentCapabilities;
use agent_client_protocol::schema::v1::AvailableCommand;
use agent_client_protocol::schema::v1::AvailableCommandsUpdate;
use agent_client_protocol::schema::v1::CloseSessionResponse;
use agent_client_protocol::schema::v1::Implementation;
use agent_client_protocol::schema::v1::InitializeRequest;
use agent_client_protocol::schema::v1::InitializeResponse;
use agent_client_protocol::schema::v1::ListSessionsRequest;
use agent_client_protocol::schema::v1::ListSessionsResponse;
use agent_client_protocol::schema::v1::LoadSessionResponse;
use agent_client_protocol::schema::v1::NewSessionResponse;
use agent_client_protocol::schema::v1::PromptResponse;
use agent_client_protocol::schema::v1::ResumeSessionResponse;
use agent_client_protocol::schema::v1::SessionCapabilities;
use agent_client_protocol::schema::v1::SessionCloseCapabilities;
use agent_client_protocol::schema::v1::SessionConfigOption;
use agent_client_protocol::schema::v1::SessionId;
use agent_client_protocol::schema::v1::SessionInfo as SessionListEntry;
use agent_client_protocol::schema::v1::SessionListCapabilities;
use agent_client_protocol::schema::v1::SessionResumeCapabilities;
use agent_client_protocol::schema::v1::SessionUpdate;
use agent_client_protocol::schema::v1::SetSessionConfigOptionResponse;
use agent_client_protocol::schema::v1::StopReason;

use super::AcpArgs;
use super::ask;
use super::model;
use super::session::Attached;
use super::session::HubError;
use super::session::NewSessionParams;
use super::session::SessionHub;
use super::session::Turn;
use super::session::send_update;
use super::translate;
use super::wire::{self, Completion, Peer, Request, configs, encode};
use crate::protocol::WingEvent;
use agent_client_protocol::UntypedMessage;
use agent_client_protocol::schema::v2;
use serde_json::Value;

mod list;

use list::SessionLists;

/// 本步实现的 ACP 服务端（跑在 stdio 上，直到客户端关闭连接）。
///
/// 返回 `Ok(())` = stdin EOF（客户端关连接，干净退出）；`Err` = 网关断开或内部错误。
pub(super) async fn serve(
    hub: Arc<SessionHub>,
    args: AcpArgs,
    policy: super::mcp::Policy,
) -> Result<(), Error> {
    let broken_stdout = args.trust_mcp_stdio.as_ref().map(|_| {
        // A child can close its stdin independently of the ACP client's stdout reader.
        crate::util::sigpipe::ignore();
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    });
    let transport = super::mcp::acp_transport(args.trust_mcp_acp.is_some(), broken_stdout.clone());
    let defaults = Arc::new(args);
    let requests = Arc::clone(&hub);
    let notifications = Arc::clone(&hub);
    let lists = Arc::new(SessionLists::default());
    let owner = Arc::clone(&hub);
    let result = Agent
        .builder()
        // The SDK defaults to a v1-only guard. This endpoint routes both schemas in wire.
        .without_acp_version_guard()
        .name("wing")
        .on_receive_request(
            async move |msg: UntypedMessage,
                        responder: Responder<Value>,
                        cx: ConnectionTo<Client>| {
                if msg.method == "initialize" {
                    return responder.respond_with_result(negotiate(&requests, cx, msg.params));
                }
                let Some(peer) = requests.client_connection() else {
                    return responder.respond_with_error(Error::new(
                        -32600,
                        "Initialize the ACP connection first.",
                    ));
                };
                let request = match peer.decode(msg, &policy) {
                    Ok(request) => request,
                    Err(error) => return responder.respond_with_error(error),
                };
                let hub = Arc::clone(&requests);
                let defaults = Arc::clone(&defaults);
                let lists = Arc::clone(&lists);
                let pending = hub.pending_reply();
                let ordered = matches!(request, Request::Prompt { .. } | Request::Config(_));
                let mut job = Box::pin(async move {
                    let result = handle(&hub, &peer, &defaults, &lists, request, responder).await;
                    drop(pending);
                    result
                });
                // Enter the session gate in wire order. A cancel in the same stdin read must see this prompt.
                if ordered && let std::task::Poll::Ready(result) = futures_util::poll!(job.as_mut())
                {
                    return result;
                }
                cx.spawn(job)?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |msg: UntypedMessage, _cx: ConnectionTo<Client>| {
                if msg.method == "mcp/message" {
                    notifications.bridge.notify(msg.params);
                } else if msg.method == "session/cancel"
                    && let Some(peer) = notifications.client_connection()
                {
                    match peer.cancel_id(msg.params) {
                        Ok(id) => notifications.request_cancel(&id),
                        Err(_) => tracing::warn!("acp: invalid session/cancel notification"),
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |cx| {
            // 客户端关连接时通知 hub：WS 断开的收尾窗口据此尽早退出
            // （不做这件事也不影响正确性，只是收尾要等满窗口）。
            let watcher = cx.clone();
            let watcher_hub = Arc::clone(&hub);
            cx.spawn(async move {
                watcher.incoming_closed().await;
                watcher_hub.note_client_closed();
                Ok(())
            })?;

            // 两个终止条件：stdin EOF（正常收尾，退 0）与 WS 断开（报错，退 1）。
            let result = tokio::select! {
                () = cx.incoming_closed() => Ok(()),
                () = hub.closed() => Err(Error::internal_error()
                    .data("session event stream unavailable; wing acp is exiting")),
            };
            hub.shutdown_mcp().await;
            result
        })
        .await;
    // A driver error can drop the foreground future in the middle of shutdown.
    owner.shutdown_mcp().await;
    if let Some(broken) = broken_stdout {
        crate::util::sigpipe::restore_default();
        #[cfg(unix)]
        if broken.load(std::sync::atomic::Ordering::Acquire) {
            // SAFETY: SIGPIPE is valid and has its default disposition again.
            unsafe { libc::raise(libc::SIGPIPE) };
        }
    }
    result
}

// ============================================================
// initialize
// ============================================================

fn negotiate(hub: &SessionHub, cx: ConnectionTo<Client>, params: Value) -> Result<Value, Error> {
    let (v2, request) = wire::initialize(params)?;
    if hub
        .client_connection()
        .is_some_and(|current| current.v2 != v2)
    {
        return Err(wire::invalid(
            "cannot change ACP generation on an open connection",
        ));
    }
    let response = if v2 {
        encode(
            v2::InitializeResponse::new(
                ProtocolVersion::V2,
                v2::Implementation::new("wing", agent_version()),
            )
            .capabilities(
                v2::AgentCapabilities::new().session(
                    v2::SessionCapabilities::new().mcp(
                        v2::McpCapabilities::new()
                            .stdio(v2::McpStdioCapabilities::new())
                            .acp(v2::McpAcpCapabilities::new()),
                    ),
                ),
            ),
        )?
    } else {
        encode(initialize_response(&request))?
    };
    hub.register_client(request.client_capabilities, request.client_info);
    hub.register_client_connection(Peer { cx, v2 });
    Ok(response)
}

async fn handle(
    hub: &Arc<SessionHub>,
    peer: &Peer,
    defaults: &AcpArgs,
    lists: &SessionLists,
    request: Request,
    responder: Responder<Value>,
) -> Result<(), Error> {
    match request {
        Request::New(cwd, servers) => {
            let (mut attached, response) = match create_session(hub, defaults, cwd).await {
                Ok(new) => new,
                Err(error) => return responder.respond_with_error(error),
            };
            if let Err(error) = attached.prepare_mcp(hub, peer, servers).await {
                return responder.respond_with_error(error);
            }
            let id = response.session_id.clone();
            let mut reply = Some(responder);
            if let Err(error) = attached.start_live(peer, || {
                let result = if peer.v2 {
                    encode(
                        v2::NewSessionResponse::new(id.0.clone())
                            .config_options(configs(response.config_options.unwrap_or_default())?),
                    )?
                } else {
                    encode(response)?
                };
                reply.take().expect("new response").respond(result)
            }) {
                attached.rollback(hub).await;
                return match reply {
                    Some(reply) => reply.respond_with_error(error),
                    None => Err(error),
                };
            }
            let active = attached.activate();
            if let Some(commands) = available_commands_update(hub).await {
                active.update(peer, SessionUpdate::AvailableCommandsUpdate(commands))?;
            }
            Ok(())
        }
        Request::Restore {
            id,
            cwd,
            replay,
            load,
            servers,
        } => {
            let key = id.to_string();
            let replay = if replay {
                HistoryReplay::Load
            } else {
                HistoryReplay::Skip
            };
            let attached = match restore_session(hub, peer, id, &cwd, replay, servers).await {
                Ok(attached) => attached,
                Err(error) => return responder.respond_with_error(error),
            };
            let options = model_options(hub, &key).await;
            let response = if peer.v2 {
                configs(options.unwrap_or_default()).and_then(|options| {
                    encode(v2::ResumeSessionResponse::new().config_options(options))
                })
            } else if load {
                encode(LoadSessionResponse::new().config_options(options))
            } else {
                encode(ResumeSessionResponse::new().config_options(options))
            };
            let response = match response {
                Ok(response) => response,
                Err(error) => return responder.respond_with_error(error),
            };
            responder.respond(response)?;
            attached.activate();
            Ok(())
        }
        Request::List(r) => {
            responder.respond_with_result(list_sessions(hub, lists, r).await.and_then(|page| {
                if peer.v2 {
                    encode(wire::convert::<v2::ListSessionsResponse>(page)?)
                } else {
                    encode(page)
                }
            }))
        }
        Request::Config(r) => responder.respond_with_result(
            model::set_config_option(hub, &r).await.and_then(|options| {
                if peer.v2 {
                    encode(v2::SetSessionConfigOptionResponse::new(configs(options)?))
                } else {
                    encode(SetSessionConfigOptionResponse::new(options))
                }
            }),
        ),
        Request::Close(id) => responder.respond_with_result(
            hub.close_session(&id.0)
                .await
                .map_err(hub_error)
                .and_then(|()| {
                    if peer.v2 {
                        encode(v2::CloseSessionResponse::new())
                    } else {
                        encode(CloseSessionResponse::new())
                    }
                }),
        ),
        Request::Prompt { id, text, echo } => {
            let mut turn = match hub.begin_prompt(&id.0, echo).await {
                Ok(turn) => turn,
                Err(error) => return responder.respond_with_error(hub_error(error)),
            };
            // A restored session or a different controller may have enabled YOLO. Keep history readable.
            let info = tokio::select! {
                biased;
                () = hub.stream_dead() => return responder.respond_with_error(hub_error(HubError::Disconnected)),
                info = hub.http.get_session_info(&id.0) => info,
            };
            let info = match info {
                Ok(info) => info,
                Err(err) => {
                    wire::gateway_diagnostic("/api/session/info", &err);
                    return responder.respond_with_error(wire::failure(
                        "Could not read the session approval mode. Check Wing before retrying.",
                    ));
                }
            };
            if info.status == "waiting" {
                return responder.respond_with_error(Error::new(-32602, "Session is waiting for input. Answer or interrupt the pending request in the original client first."));
            }
            if info.yolo {
                return responder.respond_with_error(Error::new(-32602, "YOLO skips command approval. Disable YOLO in Wing before prompting this session through ACP."));
            }
            match turn.submit(hub, text).await {
                Err(error) => return responder.respond_with_error(hub_error(error)),
                Ok(true) => (),
                Ok(false) => {
                    return if peer.v2 {
                        responder.respond_with_error(Error::new(
                            -32800,
                            "Prompt cancelled before submission",
                        ))
                    } else {
                        responder
                            .cast()
                            .respond(PromptResponse::new(StopReason::Cancelled))
                    };
                }
            }
            let mut reply = Some(responder);
            let outcome = run_turn(hub, peer, &id, &mut turn, &mut reply)
                .await
                .unwrap_or_else(Completion::failed);
            match reply {
                Some(reply) if peer.v2 => {
                    reply.respond_with_error(outcome.reason.err().unwrap_or_else(|| {
                        wire::failure(
                            "The prompt was not committed. Reload the session before retrying.",
                        )
                    }))
                }
                Some(reply) => reply.cast().respond_with_result(
                    outcome
                        .reason
                        .map(|reason| PromptResponse::new(reason).usage(outcome.usage)),
                ),
                None => peer.finish(&id.0, outcome),
            }
        }
    }
}

/// v1 uses the stable response shape even for a client offering a higher version without v2 info.
fn initialize_response(request: &InitializeRequest) -> InitializeResponse {
    if request.protocol_version != ProtocolVersion::V1 {
        tracing::warn!(
            requested = %request.protocol_version,
            "acp: client requested a protocol version this build does not support; replying v1",
        );
    }
    InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(agent_capabilities())
        .agent_info(Implementation::new("wing", agent_version()))
}

/// `agentInfo` 的版本串：与 `wing --version` 同口径（版本 + 短 commit）。
///
/// workspace 版本恒为 `0.0.0`，裸版本号在客户端的 About / 日志里没有信息量；
/// commit hash 由 `build.rs` 注入（`WING_COMMIT_HASH`）。
fn agent_version() -> String {
    format!(
        "{} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("WING_COMMIT_HASH")
    )
}

/// agent 能力广告。
///
/// - `loadSession: true`：支持 `session/load`（回放历史为 update 序列）；
/// - `sessionCapabilities { list, resume, close }`：三种会话生命周期方法（`{}` = 支持）；
/// - **不广告** `delete`（wing 无删除 API）与 `additionalDirectories`（单 workspace）；
/// - `promptCapabilities` 保持全 false（不广告 image / audio / embeddedContext）。
fn agent_capabilities() -> AgentCapabilities {
    AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new()),
        )
}

// ============================================================
// session/new
// ============================================================

/// 建 ACP 会话：校验 cwd → 建 wing 会话 → 返回挂载句柄与应答。
///
/// 命令列表由调用方在应答之后补发（见 handler）。
async fn create_session(
    hub: &Arc<SessionHub>,
    defaults: &AcpArgs,
    cwd: PathBuf,
) -> Result<(Attached, NewSessionResponse), Error> {
    let cwd = validate_cwd(&cwd)?;
    let attached = hub
        .new_session(NewSessionParams {
            workspace: cwd,
            defaults: defaults.clone(),
        })
        .await
        .map_err(|error| match error {
            HubError::Gateway(_) => wire::failure("Could not create or subscribe to a Wing session. Check the agent, model and tools."),
            other => hub_error(other),
        })?;

    let session_id = attached.session_id();
    tracing::info!(session_id, "acp: session created");
    // 模型 config options（id=model / category=model / select，值 = 纯 model_id）。
    let options = model_options(hub, session_id).await;
    let session_id = SessionId::new(session_id);
    Ok((
        attached,
        NewSessionResponse::new(session_id).config_options(options),
    ))
}

/// 会话的模型 config options：取不到 / 空表都**不广告**（返回 None），只记日志。
///
/// 建会话 / 打开线程是主目的：模型目录或会话状态的一次失败不该把整个会话打掉。缺了
/// options 的客户端只是没有模型下拉，下一次 `session/load` 或外部变更的中继都会重新构造。
async fn model_options(
    hub: &Arc<SessionHub>,
    session_id: &str,
) -> Option<Vec<SessionConfigOption>> {
    match model::options_for(hub, session_id).await {
        Ok(options) if !options.is_empty() => Some(options),
        Ok(_) => {
            tracing::info!(
                session_id,
                "acp: the gateway lists no models; config options not advertised"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "acp: model config options unavailable; not advertised"
            );
            None
        }
    }
}

/// cwd 校验：ACP 要求绝对路径；相对/不存在都会让后续工具落到意外目录。
fn validate_cwd(cwd: &std::path::Path) -> Result<PathBuf, Error> {
    if !cwd.is_absolute() {
        return Err(wire::invalid("cwd must be an absolute path"));
    }
    if !cwd.is_dir() {
        return Err(wire::invalid("cwd must be an existing directory"));
    }
    Ok(cwd.to_path_buf())
}

/// `/api/commands` → `available_commands_update`（客户端据此提供 `/命令` 补全）。
///
/// 命令调用不需要额外代码：客户端把 `/name args` 当 prompt 发来，网关自己会展开
/// prompt 命令（`gateway/internal/session/session.go` 的 `ExpandInput` 回调）。
async fn available_commands_update(hub: &Arc<SessionHub>) -> Option<AvailableCommandsUpdate> {
    let response = match hub.http.get_commands().await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(error = %err, "acp: /api/commands failed; commands not advertised");
            return None;
        }
    };
    let commands = response
        .commands
        .into_iter()
        .map(|command| {
            let description = if command.params.trim().is_empty() {
                command.description
            } else {
                // 参数提示并进描述：ACP 的 AvailableCommand 只有 name/description/input。
                format!("{} {}", command.description, command.params)
                    .trim()
                    .to_string()
            };
            AvailableCommand::new(command.name, description)
        })
        .collect();
    Some(AvailableCommandsUpdate::new(commands))
}

// ============================================================
// session/list
// ============================================================

/// `GET /api/session/list` → 按网关顺序筛选并分页。续页只读当前连接保存的投影。
async fn list_sessions(
    hub: &SessionHub,
    lists: &SessionLists,
    request: ListSessionsRequest,
) -> Result<ListSessionsResponse, Error> {
    if let Some(cursor) = request.cursor.as_deref() {
        return lists.next(cursor, request.cwd.as_deref());
    }
    let response = hub.http.list_sessions().await.map_err(|err| {
        tracing::warn!(error = %err, "acp: /api/session/list failed");
        wire::failure("Could not fetch the session list from the gateway.")
    })?;
    let cwd = request.cwd.as_deref();
    let entries = response
        .sessions
        .iter()
        .filter_map(|session| session_entry(session, cwd));
    lists.start(cwd, entries)
}

/// 一条网关会话 → ACP `SessionInfo`，只有绝对 workspace 可以列出。
fn session_entry(
    session: &wing_api_client::models::SessionInfo,
    cwd: Option<&std::path::Path>,
) -> Option<SessionListEntry> {
    let workspace = match session
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|workspace| !workspace.is_empty())
        .map(PathBuf::from)
    {
        Some(workspace) if workspace.is_absolute() => workspace,
        _ => {
            tracing::debug!(
                session_id = %session.id,
                "acp: session without an absolute workspace; not listed",
            );
            return None;
        }
    };
    if cwd.is_some_and(|cwd| cwd != workspace.as_path()) {
        return None;
    }
    let mut entry = SessionListEntry::new(session.id.clone(), workspace);
    if let Some(title) = session
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        entry = entry.title(title.to_string());
    }
    if let Some(updated_at) = session.last_interaction.as_deref().and_then(rfc3339_local) {
        entry = entry.updated_at(updated_at);
    }
    Some(entry)
}

/// 网关的 `last_interaction`（本地 naive ISO，`datetime.now().isoformat()`）→ RFC3339。
///
/// 解析失败 / 时钟歧义（DST 回拨）→ `None`（ACP 的 `updatedAt` 可选，宁缺毋滥）。
fn rfc3339_local(raw: &str) -> Option<String> {
    let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    naive
        .and_local_timezone(chrono::Local)
        .earliest()
        .map(|at| at.to_rfc3339())
}

// ============================================================
// session/load · session/resume
// ============================================================

/// 挂载后是否回放历史快照（`session/load` 回放；`session/resume` 不回放）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryReplay {
    /// 读 `sync_session` 快照 → 投影成 update 序列。
    Load,
    /// 不回放：挂载后直接补标题 / 用量 / 命令。
    Skip,
}

/// load 在响应前完成历史回放，resume 只订阅增量。
async fn restore_session(
    hub: &Arc<SessionHub>,
    cx: &Peer,
    session_id: SessionId,
    cwd: &std::path::Path,
    replay: HistoryReplay,
    servers: Vec<super::mcp::Server>,
) -> Result<Attached, Error> {
    let key = session_id.to_string();
    let mut attached = attach_existing(hub, &key, cwd, replay).await?;
    attached.prepare_mcp(hub, cx, servers).await?;
    if let Err(error) = attached.start_live(cx, || Ok(())) {
        attached.rollback(hub).await;
        return Err(error);
    }

    for update in session_facts(hub, &key).await {
        send_update(cx, &session_id, update)?;
    }
    if let Some(update) = available_commands_update(hub).await {
        send_update(
            cx,
            &session_id,
            SessionUpdate::AvailableCommandsUpdate(update),
        )?;
    }

    Ok(attached)
}

/// resume（校验 + 水合）→ 挂载（arm + subscribe）；返回挂载句柄（持有 gate 与事件接收端）。
///
/// 顺序即语义：`resume` 先校验存在性（404 → invalid params），`attach_and_subscribe`
/// 再把「先 arm 后 subscribe」封死（订阅会立刻推 `sync_session` 快照，晚 arm 就没有
/// 消费者，回放无从谈起）。
async fn attach_existing(
    hub: &Arc<SessionHub>,
    session_id: &str,
    cwd: &std::path::Path,
    replay: HistoryReplay,
) -> Result<Attached, Error> {
    validate_cwd(cwd)?;
    let resumed = hub.http.resume_session(session_id).await.map_err(|err| {
        if err.is_session_archived() {
            wire::invalid(
                "Session is archived. Restore it with `wing archive --restore SESSION_ID` first.",
            )
        } else if err.is_not_found() {
            wire::invalid("unknown session. Choose an ID from session/list.")
        } else {
            wire::failure("Could not resume the session. Check the gateway and session metadata.")
        }
    })?;
    if resumed.session_id != session_id {
        return Err(Error::new(
            -32602,
            "Session ID differs from its canonical ID. Use the ID from session/list.",
        ));
    }
    let matches = resumed.workspace.as_deref().map(std::path::Path::new).is_some_and(|workspace| {
        workspace.is_absolute() && (workspace == cwd || matches!((workspace.canonicalize(), cwd.canonicalize()), (Ok(actual), Ok(requested)) if actual == requested))
    });
    if !matches {
        return Err(wire::invalid("cwd does not match the session workspace"));
    }

    let attached = hub
        .attach_and_subscribe(session_id, replay == HistoryReplay::Load)
        .await
        .map_err(hub_error)?;
    Ok(attached)
}

/// 会话的标题与上下文用量（`GET /api/session/info`）。
///
/// 取不到只记 warn：标题/用量是补充信息，不该让 load/resume 整体失败。
async fn session_facts(hub: &Arc<SessionHub>, session_id: &str) -> Vec<SessionUpdate> {
    match hub.http.get_session_info(session_id).await {
        Ok(info) => translate::session_info_updates(
            info.session_name.as_deref(),
            info.total_tokens,
            info.context_window_tokens,
        ),
        Err(err) => {
            wire::gateway_diagnostic("/api/session/info", &err);
            Vec::new()
        }
    }
}

// ============================================================
// session/prompt
// ============================================================

/// 在途 ask 的收口方式（[`run_turn`] 的等待结果）。
enum AskReply {
    /// 需要回写这个答案（`None` = 无法确认归属，终止等待）。
    Write(Option<ask::AskOutcome>),
    /// 已由外端作答、取消或收到终态，不回写。
    Abandoned,
    Settled,
}

/// 驱动一轮 prompt，直到终态（或错误）。
///
/// 展示帧由会话分流器推送，`turn.next_event()` 只接收本地交互与终态。
/// `turn_end` 判定终态（`turn_result` / `interrupted` / `error`）。
async fn run_turn(
    hub: &Arc<SessionHub>,
    cx: &Peer,
    session_id: &SessionId,
    turn: &mut Turn,
    reply: &mut Option<Responder<Value>>,
) -> Result<Completion, Error> {
    let mut last_stop = None;
    let session_key = session_id.to_string();
    loop {
        let event = turn.next_event(hub).await.map_err(hub_error)?;
        if let WingEvent::UserMessageCommitted { message_uuid, .. } = event {
            if let Some(reply) = reply.take() {
                reply
                    .cast()
                    .respond(v2::PromptResponse::new(message_uuid))?;
                // The echo and ACK now precede both queued Ask events and independently scheduled MCP calls.
                turn.acknowledged();
            }
            continue;
        }
        if let WingEvent::AssistantTurn { stop_reason, .. } = event {
            last_stop = stop_reason;
            continue;
        }
        if matches!(event, WingEvent::TurnStarted { .. }) {
            // 被打断的轮次没有 turn_result，后继 worker 已经开始新轮次。
            return Ok(Completion {
                reason: Ok(StopReason::Cancelled),
                usage: None,
            });
        }

        // Ask 事件：elicitation 表单（或逐题 permission，见 `ask`）；答案经 WS `ClientRequest` 定向 resolve
        // feedback waiter。就地 await（同会话至多一个在途 agent→client 请求，后续 ask 排队）；等作答时**同时
        // 等事件流终止**：WS 一断就用默认答案收口（否则 `session/prompt` 只以连接消失告终）。
        if turn.answer_failed(&event) {
            return Err(turn.abort_feedback(hub).await);
        }
        if let WingEvent::Ask { tool_call_id, .. } = &event {
            let command = turn.pending_command(tool_call_id);
            if cx.v2 {
                cx.send(
                    &session_key,
                    v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(
                        v2::RequiresActionStateUpdate::new(),
                    )),
                )?;
            }
            let reply = tokio::select! {
                // 优先处理网关已结算或取消的 Ask，避免回写迟到的答复。
                biased;
                ended = turn.ask_ended(tool_call_id) => { if ended.map_err(hub_error)? { AskReply::Settled } else { AskReply::Abandoned } },
                outcome = ask::resolve(hub, cx, session_id, &event, command) => AskReply::Write(outcome),
                () = hub.stream_dead() => {
                    tracing::warn!(
                        session_id = %session_key,
                        tool_call_id = %tool_call_id,
                        "acp: gateway event stream died while an ask was pending; answering with the default"
                    );
                    AskReply::Write(ask::default_answer(&event))
                }
            };
            if cx.v2 && matches!(reply, AskReply::Write(Some(_)) | AskReply::Settled) {
                cx.send(
                    &session_key,
                    v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(
                        v2::RunningStateUpdate::new(),
                    )),
                )?;
            }
            match reply {
                AskReply::Write(Some(outcome)) => {
                    if outcome.elicitation_unsupported {
                        // elicitation 被客户端回 `-32601`：进程级粘性降级，
                        // 此后所有 ask 直接走回退路径。
                        hub.downgrade_elicitation();
                    }
                    turn.answer_ask(tool_call_id, &outcome.answer)
                        .await
                        .map_err(hub_error)?;
                }
                AskReply::Write(None) => return Err(turn.abort_feedback(hub).await),
                AskReply::Settled => {
                    if cx.v2 {
                        cx.send(
                            &session_key,
                            v2::SessionUpdate::Notice(v2::Notice::new(
                                v2::NoticeSeverity::Info,
                                "Request settled outside this client. No further answer is needed.",
                            )),
                        )?;
                    }
                }
                AskReply::Abandoned => tracing::debug!(
                    session_id = %session_key,
                    tool_call_id = %tool_call_id,
                    "acp: ask settled elsewhere or cancelled"
                ),
            }
        }

        if let Some(end) = Completion::from_event(&event, last_stop.as_deref()) {
            return Ok(end);
        }
    }
}

// ============================================================
// hub 错误 → JSON-RPC error
// ============================================================

/// hub 层失败 → ACP JSON-RPC error（未知会话 = invalid params；其余 = internal error）。
fn hub_error(error: HubError) -> Error {
    match error {
        HubError::UnknownSession(_) => {
            wire::invalid("unknown session. Open it on this connection first.")
        }
        HubError::Mcp(detail) => wire::failure(detail),
        HubError::Disconnected => {
            wire::failure("Gateway connection lost. Reconnect and reload the session.")
        }
        HubError::Timeout(detail) if detail.contains("sync_session") => wire::failure(
            "Timed out waiting for the sync_session snapshot. Retry loading the session.",
        ),
        HubError::Timeout(_) => {
            wire::failure("Session operation timed out. Check its status before retrying.")
        }
        HubError::Gateway(detail) if detail.starts_with("interrupt failed") => {
            wire::failure("Interrupt failed. The session may still be running.")
        }
        HubError::Gateway(detail) if detail.starts_with("input left the queue") => {
            wire::failure("Input left the queue without a confirmed commit. Check session history.")
        }
        HubError::Gateway(_) => {
            wire::failure("Wing gateway request failed. Check the session and gateway status.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::SessionConfigSelectOption;
    use agent_client_protocol::schema::v1::SessionConfigSelectOptions;
    use serde_json::json;

    /// `configOptions` 缺席 = 不广告（不是空数组）；有值时是我们在 `model` 模块里
    /// 构造的那份（`session/new` / `load` / `resume` 三个响应共用同一形状）。
    #[test]
    fn session_responses_carry_the_model_option_only_when_advertised() {
        let bare = serde_json::to_value(NewSessionResponse::new(SessionId::new("s1")))
            .expect("response serializes");
        assert_eq!(bare["sessionId"], "s1");
        assert!(
            bare.get("configOptions").is_none(),
            "取不到目录 / 没有值时不发 configOptions 字段"
        );

        let option = SessionConfigOption::select(
            "model",
            "Model",
            "dashscope:glm-4.6",
            SessionConfigSelectOptions::Ungrouped(vec![SessionConfigSelectOption::new(
                "dashscope:glm-4.6",
                "GLM-4.6",
            )]),
        );
        let advertised = serde_json::to_value(
            NewSessionResponse::new(SessionId::new("s1")).config_options(Some(vec![option])),
        )
        .expect("response serializes");
        assert_eq!(advertised["configOptions"][0]["id"], "model");
        assert_eq!(
            advertised["configOptions"][0]["currentValue"],
            "dashscope:glm-4.6"
        );

        // load / resume 的响应形状同款（字段名 `configOptions`）。
        let loaded = serde_json::to_value(LoadSessionResponse::new()).expect("serializes");
        assert!(loaded.get("configOptions").is_none());
        let resumed = serde_json::to_value(ResumeSessionResponse::new()).expect("serializes");
        assert!(resumed.get("configOptions").is_none());
    }

    #[test]
    fn initialize_replies_v1_and_advertises_session_lifecycle() {
        let request: InitializeRequest = serde_json::from_value(json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": true, "writeTextFile": true},
                "terminal": true
            },
            "clientInfo": {"name": "zed", "version": "0.190.0"}
        }))
        .expect("initialize fixture decodes");

        let response = initialize_response(&request);
        assert_eq!(response.protocol_version, ProtocolVersion::V1);
        assert!(
            response.agent_capabilities.load_session,
            "session/load 已实现，必须广告 loadSession"
        );
        let session = &response.agent_capabilities.session_capabilities;
        assert!(session.list.is_some(), "session/list 需要广告");
        assert!(session.resume.is_some(), "session/resume 需要广告");
        assert!(session.close.is_some(), "session/close 需要广告");
        assert!(
            session.delete.is_none(),
            "wing 没有删除 API，不广告 session/delete"
        );
        assert!(
            session.additional_directories.is_none(),
            "单 workspace 会话，不广告 additionalDirectories"
        );
        assert!(
            !response.agent_capabilities.prompt_capabilities.image
                && !response.agent_capabilities.prompt_capabilities.audio
                && !response
                    .agent_capabilities
                    .prompt_capabilities
                    .embedded_context,
            "prompt capabilities must stay false until images are supported"
        );
        let info = response.agent_info.expect("agentInfo is advertised");
        assert_eq!(info.name, "wing");
        assert_eq!(
            info.version,
            format!(
                "{} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("WING_COMMIT_HASH")
            ),
            "agentInfo 与 `wing --version` 同口径（版本 + 短 commit）"
        );
    }

    #[test]
    fn initialize_with_a_newer_protocol_version_still_replies_v1() {
        // 本构建不做版本守卫：更高版本既不能 echo 回去（那等于声称支持 v2），
        // 也不能静默错答——固定回 v1，客户端自己判断要不要继续。
        let request: InitializeRequest = serde_json::from_value(json!({
            "protocolVersion": 2,
            "clientCapabilities": {},
        }))
        .expect("initialize fixture decodes");

        let response = initialize_response(&request);
        assert_eq!(response.protocol_version, ProtocolVersion::V1);
    }

    #[test]
    fn cwd_must_be_absolute_and_exist() {
        let err = validate_cwd(std::path::Path::new("relative/dir")).expect_err("rejects relative");
        assert_eq!(
            err.code,
            agent_client_protocol::schema::v1::ErrorCode::InvalidParams
        );

        let missing = std::path::Path::new("/nonexistent/wing-acp-cwd");
        assert!(validate_cwd(missing).is_err());

        let here = std::env::current_dir().expect("cwd");
        assert_eq!(validate_cwd(&here).expect("absolute dir is accepted"), here);
    }

    #[test]
    fn hub_errors_map_to_jsonrpc_codes() {
        use agent_client_protocol::schema::v1::ErrorCode;
        assert_eq!(
            hub_error(HubError::UnknownSession("s1".into())).code,
            ErrorCode::InvalidParams
        );
        assert_eq!(
            hub_error(HubError::Disconnected).code,
            ErrorCode::InternalError
        );
        assert_eq!(
            hub_error(HubError::Gateway("500".into())).code,
            ErrorCode::InternalError
        );
        assert_eq!(
            hub_error(HubError::Timeout("snapshot".into())).code,
            ErrorCode::InternalError
        );
    }

    // ---- session/list ----

    /// 网关 `SessionInfo` fixture（只填本步用到的字段）。
    fn api_session(
        id: &str,
        name: Option<&str>,
        workspace: Option<&str>,
        last_interaction: Option<&str>,
    ) -> wing_api_client::models::SessionInfo {
        wing_api_client::models::SessionInfo {
            id: id.to_string(),
            name: name.map(str::to_string),
            created_at: None,
            template_name: None,
            workspace: workspace.map(str::to_string),
            parent_session_id: None,
            last_interaction: last_interaction.map(str::to_string),
            last_turn_end: None,
            last_turn_subtype: None,
            status: "inactive".to_string(),
            tags: Vec::new(),
            tag_meta: std::collections::HashMap::new(),
            model_id: None,
            model_name: None,
            provider_name: None,
            model_display_name: None,
        }
    }

    fn project_first_page(
        sessions: Vec<wing_api_client::models::SessionInfo>,
        cwd: Option<&std::path::Path>,
    ) -> Result<ListSessionsResponse, Error> {
        SessionLists::default().start(
            cwd,
            sessions
                .iter()
                .filter_map(|session| session_entry(session, cwd)),
        )
    }

    #[test]
    fn list_maps_fields_and_skips_sessions_without_an_absolute_workspace() {
        let response = project_first_page(
            vec![
                api_session(
                    "s1",
                    Some("修 ACP 前端"),
                    Some("/Users/x/proj"),
                    Some("2026-01-02T03:04:05.123456"),
                ),
                api_session(
                    "s2",
                    Some("没有 workspace"),
                    None,
                    Some("2026-01-02T03:04:05"),
                ),
                api_session("s3", None, Some("relative/dir"), None),
                api_session("s4", Some("空 workspace"), Some("   "), None),
            ],
            None,
        )
        .expect("no cursor → Ok");

        assert_eq!(
            response.sessions.len(),
            1,
            "无 / 非绝对 workspace 的会话跳过"
        );
        assert!(response.next_cursor.is_none(), "一页装得下 → 没有下一页");
        let entry = &response.sessions[0];
        assert_eq!(entry.session_id.to_string(), "s1");
        assert_eq!(entry.cwd, PathBuf::from("/Users/x/proj"));
        assert_eq!(entry.title.as_deref(), Some("修 ACP 前端"));
        assert!(entry.additional_directories.is_empty());
        let updated_at = entry.updated_at.as_deref().expect("updatedAt 已转换");
        let parsed = chrono::DateTime::parse_from_rfc3339(updated_at)
            .unwrap_or_else(|err| panic!("updatedAt 必须是 RFC3339: {updated_at} ({err})"));
        // 本地 naive ISO 转回 RFC3339：墙上时间不变。
        assert_eq!(
            parsed
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
            "2026-01-02T03:04:05"
        );
    }

    #[test]
    fn list_keeps_sessions_with_unparsable_timestamps_and_blank_names() {
        let response = project_first_page(
            vec![api_session(
                "s1",
                Some("   "),
                Some("/tmp/x"),
                Some("not-a-timestamp"),
            )],
            None,
        )
        .expect("no cursor → Ok");

        assert_eq!(response.sessions.len(), 1, "时间戳坏掉不丢会话");
        let entry = &response.sessions[0];
        assert!(entry.updated_at.is_none(), "解析失败 → 不发 updatedAt");
        assert_eq!(entry.title, None, "空白 name 视同没有标题");
    }

    #[test]
    fn list_filters_by_cwd_exactly_but_tolerates_path_spelling() {
        let sessions = || {
            vec![
                api_session("s1", None, Some("/work/a"), None),
                api_session("s2", None, Some("/work/b"), None),
                api_session("s3", None, Some("/work/a/sub"), None),
            ]
        };

        let all = project_first_page(sessions(), None).expect("no cursor");
        assert_eq!(all.sessions.len(), 3, "不带 cwd = 不过滤");

        let filtered = project_first_page(sessions(), Some(std::path::Path::new("/work/a")))
            .expect("no cursor");
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session_id.to_string(), "s1");

        // `PathBuf` 按组件比较：尾斜杠 / 冗余分隔符不影响匹配。
        let sloppy = project_first_page(sessions(), Some(std::path::Path::new("/work/a/")))
            .expect("no cursor");
        assert_eq!(sloppy.sessions.len(), 1);
        assert_eq!(sloppy.sessions[0].session_id.to_string(), "s1");

        // 前缀不匹配（`/work/a` 不会命中 `/work/a/sub`）。
        let sub = project_first_page(sessions(), Some(std::path::Path::new("/work/a/sub")))
            .expect("no cursor");
        assert_eq!(sub.sessions.len(), 1);
        assert_eq!(sub.sessions[0].session_id.to_string(), "s3");
    }

    #[test]
    fn local_naive_timestamps_convert_to_rfc3339() {
        for raw in [
            "2026-01-02T03:04:05",
            "2026-01-02T03:04:05.123456",
            "2026-01-02T03:04:05.123",
        ] {
            let rfc3339 = rfc3339_local(raw).unwrap_or_else(|| panic!("{raw} 应当可转换"));
            assert!(chrono::DateTime::parse_from_rfc3339(&rfc3339).is_ok());
        }
        for raw in ["", "2026-01-02", "2026-01-02 03:04:05", "garbage"] {
            assert!(rfc3339_local(raw).is_none(), "{raw:?} 应当拒绝");
        }
    }
}
