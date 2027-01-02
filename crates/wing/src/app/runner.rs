//! Intent runner — executes side-effects produced by the App state machine.
//!
//! The App state machine declares *what* should happen by pushing `AppIntent`
//! variants. This module implements *how* each intent is executed, keeping
//! I/O concerns out of the core state machine.
//!
//! Fetch-type intents (read-only HTTP queries) are spawned as background
//! tasks to avoid blocking the main event loop. Results are sent back via
//! an mpsc channel as [`FetchResult`] variants.

use tokio::sync::mpsc;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::app::draft::FirstSend;
use crate::app::intent::{
    AppIntent, FetchPayload, FetchResult, GatewayDirectory, SendOutcome, SessionUpdate,
};
use crate::app::settings::GatewaySaveReport;
use crate::app::settings::InterfaceSaveReport;
use crate::app::settings::PendingSettingsSave;
use crate::app::settings::changed_leaf_paths;
use crate::app::transport::Transport;
use crate::app::transport::{GatewayEndpoint, Recovery, draft_request};
use crate::gateway::client::MessageWriteError;
use crate::protocol::{ClientRequest, MediaRef};
use crate::shared::pinning::{is_pinned, pin_tag_ops};
use crate::ui::toast::Toast;
use crate::util::image_compress::CompressOptions;
use crate::util::image_compress::CompressedImage;
use crate::util::image_compress::compress_image;
use crate::util::program_status;
use crate::util::title;

use super::App;

mod draft;
pub use draft::DraftReply;
pub(super) use draft::{new_draft, refresh_draft, resolve_draft, send_from_draft, update_draft};

pub(super) fn apply_fetch_result(
    app: &mut App,
    transport: &mut Option<Transport>,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
    tx: &mpsc::Sender<FetchResult>,
    result: FetchResult,
) {
    match result.payload {
        FetchPayload::Draft(reply) => draft::apply_reply(app, transport, send_chain, tx, *reply),
        FetchPayload::Directory { ref client_id, .. }
            if transport.as_ref().is_none_or(|t| t.client_id != *client_id) => {}
        _ => app.handle_fetch_result(result),
    }
}

/// Upper bound for one clipboard copy as seen from the run loop.
///
/// The helper probe already runs on the blocking pool, but the intent itself
/// is awaited serially by the event loop — a wedged helper (a hung
/// `pbcopy`-alike) would otherwise freeze input and rendering indefinitely.
/// Timing out degrades to the OSC52-less failure path: a `Copy failed` toast
/// with the reason.
const CLIPBOARD_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// L1 读取的在飞闸门：同一时刻只允许一条读取链。
///
/// 与 `App::clipboard_compress_in_flight` 同一条「单并发 + 落地恢复」纪律；读任务的
/// 整个生命周期都在本模块（`ReadClipboard` 分支起任务、任务落地时释放），所以状态
/// 住在这里。分派点（`modal::handle_key`）先 [`claim_clipboard_read`] 再推 intent：
/// 最坏 ~23 s 的读取窗口里连按只会被合并，不再堆 N 条子进程链（N 倍 churn 与 N 个
/// 收尾 toast）。
static CLIPBOARD_READ_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 认领一次 L1 读取：`true` = 本次起链（调用方推 `ReadClipboard`），`false` = 已
/// 有在飞读取，本次触发被合并（调用方什么都不做）。
pub(super) fn claim_clipboard_read() -> bool {
    !CLIPBOARD_READ_IN_FLIGHT.swap(true, Ordering::AcqRel)
}

/// 读取落地（成功或失败都）释放闸门：之后的手势恢复可读。
pub(super) fn release_clipboard_read() {
    CLIPBOARD_READ_IN_FLIGHT.store(false, Ordering::Release);
}

/// Execute a single intent, performing any necessary I/O.
///
/// `transport` is `None` when the gateway connection is lost; intents that
/// require the gateway are silently discarded in that case. `*endpoint` is the
/// gateway the retry ladder would reconnect to — an explicit restart
/// ([`AppIntent::RestartGateway`]) may rewrite it (the config file is the
/// source of truth for host:port, and `Ctrl+R` exists to apply that change).
///
/// `send_chain` is the tail of the message-send pipeline: [`AppIntent::SendMessage`]
/// runs in a background task, and the tail chains consecutive sends so their
/// frames reach the gateway in submission order (see `spawn_send_message`).
///
/// Fetch-type intents are spawned as background tasks; their results arrive
/// asynchronously via `fetch_tx`.
pub async fn execute_intent(
    app: &mut App,
    transport: &mut Option<Transport>,
    endpoint: &mut GatewayEndpoint,
    writer: &mut impl std::io::Write,
    intent: AppIntent,
    fetch_tx: &mpsc::Sender<FetchResult>,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
) {
    match intent {
        AppIntent::CopyToClipboard(text) => {
            // Platform helper first (real system clipboard), OSC52 as the fallback — see `util::clipboard`. The helper
            // probe runs on the blocking pool, but this intent is still awaited serially by the run loop, so bound it:
            // the loop resumes after at most `CLIPBOARD_TIMEOUT` even when a helper wedges.
            let copy = tokio::time::timeout(
                CLIPBOARD_TIMEOUT,
                crate::util::clipboard::copy_best_effort(writer, &text),
            )
            .await;
            let outcome = match copy {
                Ok(Ok(path)) => Ok(path),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(anyhow::anyhow!(
                    "clipboard helper timed out after {} ms",
                    CLIPBOARD_TIMEOUT.as_millis()
                )),
            };
            match outcome {
                Ok(path) => {
                    tracing::debug!(?path, "clipboard copy");
                    app.show_toast(Toast::info("Copied!", std::time::Duration::from_secs(2)));
                }
                Err(e) => {
                    tracing::warn!("clipboard copy failed: {e}");
                    app.show_toast(Toast::warning(
                        format!("Copy failed: {e}"),
                        std::time::Duration::from_secs(3),
                    ));
                }
            }
        }
        AppIntent::ReadClipboard => {
            // 本地剪贴板读取（L1）：子进程都在模块里的阻塞池上调起，这里只把"读取 → 回执"放进后台任务（同
            // `CompressClipboardImage`）。结果属于 composer 而不是会话，`session_id` 只是 `FetchResult` 的形状要求；
            // 在飞闸门已在分派点认领（`claim_clipboard_read`）。
            let tx = fetch_tx.clone();
            let session_id = app.session_id().unwrap_or_default().to_owned();
            tokio::spawn(async move {
                let result = crate::util::clipboard_paste::read_clipboard().await;
                // 先开闸、再把回执送回去（成功或失败都开）：App 处理回执时闸门必须已经
                // 打开，否则紧接着的那次 Ctrl+V 会被误合并成「还在飞」。
                release_clipboard_read();
                let _ = tx
                    .send(FetchResult {
                        session_id,
                        payload: FetchPayload::ClipboardPaste(result),
                    })
                    .await;
            });
        }
        AppIntent::SetSessionPin { pinned } => {
            // pin = 当前会话上的一个普通标签（前端约定，后端零感知）。写走通用标签端点：加 / 删 `pin`，幂等 ——
            // 重复点击不会累积。目标状态 → 请求体是纯函数（`pin_tag_ops`），有单测锚定：翻反了只会"点了没反应"。
            if let (Some(t), Some(session_id)) = (transport.as_ref(), app.session_id()) {
                let http = t.http.clone();
                let session_id = session_id.to_owned();
                let (add, remove) = pin_tag_ops(pinned);
                match http.tag_session(&session_id, add, remove).await {
                    Ok(resp) => {
                        // 以服务端回读为准（而不是点击时的乐观值）。
                        app.status.pinned = is_pinned(&resp.tags);
                        tracing::debug!(pinned = app.status.pinned, "session pin toggled");
                    }
                    Err(e) => {
                        tracing::warn!("session pin failed: {e}");
                        app.show_toast(Toast::warning(
                            format!("Pin failed: {e}"),
                            std::time::Duration::from_secs(3),
                        ));
                    }
                }
            }
        }
        AppIntent::OpenLink(target) => {
            // Resolution + spawn happen on the blocking pool; the intent is
            // awaited with a bound so a wedged opener cannot freeze the UI.
            match crate::util::open::open_target(&target).await {
                Ok(plan) => {
                    tracing::debug!(program = ?plan.program, describe = %plan.describe, "opened link");
                }
                Err(e) => {
                    tracing::warn!("open link failed: {e:#}");
                    app.show_toast(Toast::warning(
                        format!("Open failed: {e:#}"),
                        std::time::Duration::from_secs(3),
                    ));
                }
            }
        }
        AppIntent::SendMessage {
            content,
            tool_call_id,
            request_id,
            images,
        } => {
            let message = OutgoingMessage {
                session_id: app.session_id().unwrap_or_default().to_owned(),
                content,
                tool_call_id,
                request_id,
                images,
            };
            if app.subscription_target().is_none() {
                send_from_draft(app, transport.as_ref(), message, fetch_tx);
            } else {
                dispatch_send_message(
                    app,
                    transport.as_ref(),
                    send_chain,
                    message,
                    fetch_tx.clone(),
                );
            }
        }
        AppIntent::RetryFirstSend => {
            retry_first_send(app, transport.as_ref(), send_chain, fetch_tx.clone());
        }
        AppIntent::CompressClipboardImage {
            target,
            bytes,
            options,
        } => {
            let tx = fetch_tx.clone();
            // 结果属于 composer 而不是会话（`handle_fetch_result` 不看会话守卫），
            // 这里的 session_id 只是 `FetchResult` 的形状要求。
            let session_id = app.session_id().unwrap_or_default().to_owned();
            tokio::spawn(async move {
                let result = compress_clipboard_image(bytes, options).await;
                let _ = tx
                    .send(FetchResult {
                        session_id,
                        payload: FetchPayload::ClipboardImage { target, result },
                    })
                    .await;
            });
        }
        AppIntent::FetchInfo => {
            let Some(session_id) = app.session_id().map(str::to_owned) else {
                return;
            };
            let request_sid = session_id.clone();
            spawn_fetch(
                transport.as_ref(),
                session_id,
                fetch_tx,
                "get session info",
                move |http| async move { http.get_session_info(&request_sid).await },
                |info| FetchPayload::Info(Box::new(info)),
            );
        }
        AppIntent::LoadMedia {
            session_id,
            media_ids,
        } => {
            spawn_media_fetch(
                transport.as_ref().map(|t| t.http.clone()),
                session_id,
                media_ids,
                fetch_tx.clone(),
            );
        }
        AppIntent::FetchCommands => {
            if let Some(t) = transport.as_ref() {
                let client_id = t.client_id.clone();
                spawn_fetch(
                    Some(t),
                    String::new(),
                    fetch_tx,
                    "get commands",
                    |http| async move { http.get_commands().await },
                    move |response| FetchPayload::Directory {
                        client_id,
                        directory: GatewayDirectory::Commands(response),
                    },
                );
            }
        }
        AppIntent::FetchModels => {
            if let Some(t) = transport.as_ref() {
                let client_id = t.client_id.clone();
                spawn_fetch(
                    Some(t),
                    String::new(),
                    fetch_tx,
                    "get models",
                    |http| async move { http.get_models().await },
                    move |response| FetchPayload::Directory {
                        client_id,
                        directory: GatewayDirectory::Models(response),
                    },
                );
            }
        }
        AppIntent::FetchBranches => {
            let Some(session_id) = app.session_id().map(str::to_owned) else {
                return;
            };
            let request_sid = session_id.clone();
            spawn_fetch(
                transport.as_ref(),
                session_id,
                fetch_tx,
                "get branches",
                move |http| async move { http.get_branches(&request_sid).await },
                FetchPayload::Branches,
            );
        }
        AppIntent::FetchAgents => {
            if let Some(t) = transport.as_ref() {
                let client_id = t.client_id.clone();
                spawn_fetch(
                    Some(t),
                    String::new(),
                    fetch_tx,
                    "get agents",
                    |http| async move { http.get_agents().await },
                    move |response| FetchPayload::Directory {
                        client_id,
                        directory: GatewayDirectory::Agents(response),
                    },
                );
            }
        }
        AppIntent::UpdateSession(update) => {
            if app.subscription_target().is_none() {
                update_draft(app, transport.as_ref(), update, fetch_tx);
            } else if let (Some(t), Some(id)) = (transport.as_ref(), app.session_id()) {
                let req = wing_api_client::models::UpdateSessionRequest {
                    session_id: id.to_owned(),
                    model_id: update.model_id.clone(),
                    agent: update.agent.clone(),
                    title: update.title.clone(),
                    thinking: update.thinking,
                    reasoning_effort: update.reasoning_effort.clone(),
                    yolo: update.yolo,
                    workspace: update.workspace.clone(),
                    // TUI 没有工具集编辑器：工具集切换只由 `wing update --tools`
                    // 从 CLI 驱动（同端点，键缺席 = 不动）。
                    tools: None,
                };
                match t.http.update_session(&req).await {
                    Ok(_) => apply_update_session(app, update),
                    Err(e) => {
                        app.chat
                            .push(crate::ui::chat_view::ChatCell::ErrorMessage(format!(
                                "Update failed: {e}"
                            )));
                    }
                }
            }
        }
        AppIntent::NewDraft => new_draft(app, transport.as_ref(), fetch_tx),
        AppIntent::ResolveDraft => refresh_draft(app, transport.as_ref(), fetch_tx),
        AppIntent::ResumeSession {
            session_id: target_id,
        } => {
            resume_session(app, transport, target_id).await;
        }
        AppIntent::ForkSession { target_uuid } => {
            if app.subscription_target().is_none() {
                report_no_session(app);
                return;
            }
            if let Some(t) = transport.as_ref().filter(|_| app.user_input_ready())
                && let Some(old_session_id) = app.session_id().map(str::to_owned)
            {
                match t.http.fork_session(&old_session_id, &target_uuid).await {
                    Ok(resp) => {
                        adopt_new_session(
                            app,
                            t,
                            Some(old_session_id),
                            resp.session_id,
                            Switch::Fork,
                        )
                        .await;
                    }
                    Err(e) => report_switch_failure(app, Switch::Fork, e),
                }
            }
        }
        AppIntent::SaveSidebarWidth { width } => {
            app.finish_sidebar_width_save(save_sidebar_width(width));
        }
        AppIntent::CompactSession { instruction } => {
            // 主循环先执行完本批意图再读下一次输入。切换可以作废这条命令，
            // 下一条 `/compact` 此时还不能入队。
            let Some(super::Compaction::Queued { session_id }) = &app.compaction else {
                return;
            };
            if session_id.as_deref() != app.session_id() {
                tracing::debug!("discarding a queued compaction after its session changed");
                app.finish_compaction();
                return;
            }
            if app.pending_session_snapshot.is_some() {
                app.finish_compaction();
                app.show_snapshot_wait();
                return;
            }
            let Some(session_id) = session_id.clone() else {
                app.finish_compaction();
                report_no_session(app);
                return;
            };
            let request_id = dispatch_compact(
                transport.as_ref().map(|t| t.http.clone()),
                session_id.clone(),
                instruction,
                fetch_tx.clone(),
            )
            .await;
            app.compaction = Some(super::Compaction::InFlight {
                session_id,
                request_id,
            });
        }
        AppIntent::AskAside {
            request_id,
            question,
        } => {
            // 旁路需要会话：草稿里没有可复用的前缀。命令侧已经拦过一次（不然卡片会挂在
            // Running 等一个不会被受理的请求）；这里再挡一次是给 intent 的另一条生路
            // （会话在提交与派发之间被换掉）—— 卡片在本地，必须收到回执才落地。
            let Some(id) = app.session_id().map(str::to_owned) else {
                report_aside_failure(
                    fetch_tx,
                    &request_id,
                    "Aside failed: no session to ask about",
                )
                .await;
                return;
            };
            dispatch_aside(
                transport.as_ref().map(|t| t.http.clone()),
                id,
                request_id,
                question,
                fetch_tx.clone(),
            )
            .await;
        }
        AppIntent::InterruptSession => {
            if let (Some(t), Some(id)) = (transport.as_ref(), app.session_id())
                && let Err(e) = t.http.interrupt_session(id).await
            {
                tracing::warn!("interrupt failed: {e}");
            }
        }
        AppIntent::RewindSession { target_uuid } => {
            if app.subscription_target().is_none() {
                report_no_session(app);
                return;
            }
            if let Some(t) = transport.as_ref().filter(|_| app.user_input_ready())
                && let Some(id) = app.session_id()
            {
                match t.http.rewind_session(id, &target_uuid).await {
                    Ok(_) => {
                        app.show_toast(Toast::info(
                            "Session rewound",
                            std::time::Duration::from_secs(2),
                        ));
                    }
                    Err(e) => {
                        app.show_toast(Toast::error(
                            format!("Rewind failed: {e}"),
                            std::time::Duration::from_secs(3),
                        ));
                    }
                }
            }
        }
        AppIntent::RefreshSession => {
            if app.subscription_target().is_none() {
                refresh_draft(app, transport.as_ref(), fetch_tx);
            } else {
                request_session_snapshot(app, transport.as_ref()).await;
            }
        }
        AppIntent::ReloadSystem => {
            if let Some(t) = transport {
                match t.http.reload_system().await {
                    Ok(resp) => {
                        let status = if resp.ok { "✅" } else { "⚠️" };
                        let details: Vec<String> = resp
                            .results
                            .iter()
                            .map(|r| {
                                if r.ok {
                                    format!("✅ {}", r.name)
                                } else {
                                    format!(
                                        "❌ {}: {}",
                                        r.name,
                                        r.detail.as_deref().unwrap_or("unknown")
                                    )
                                }
                            })
                            .collect();
                        app.show_toast(Toast::info(
                            format!("{status} Reload: {}", details.join(", ")),
                            std::time::Duration::from_secs(4),
                        ));
                    }
                    Err(e) => {
                        app.show_toast(Toast::error(
                            format!("Reload failed: {e}"),
                            std::time::Duration::from_secs(3),
                        ));
                    }
                }
            }
        }
        AppIntent::ShowContextInfo => {
            if app.subscription_target().is_none() && app.show_draft_details(false) {
                return;
            }
            if let (Some(t), Some(session_id)) =
                (transport.as_ref(), app.session_id().map(str::to_owned))
            {
                let http = t.http.clone();
                let tx = fetch_tx.clone();
                let sid = session_id.clone();
                tokio::spawn(async move {
                    match http.get_session_info(&session_id).await {
                        Ok(info) => {
                            let mut text = super::draft::context_usage(
                                info.context_stats.message_count,
                                info.context_stats.total_tokens,
                                info.context_window_tokens,
                            );
                            super::draft::append_system_prompt(&mut text, &info.system_prompt);
                            let _ = tx
                                .send(FetchResult {
                                    session_id: sid,
                                    payload: FetchPayload::ContextInfo(text),
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(FetchResult {
                                    session_id,
                                    payload: FetchPayload::Toast {
                                        message: format!("Context info failed: {e}"),
                                        is_error: true,
                                    },
                                })
                                .await;
                        }
                    }
                });
            }
        }
        AppIntent::ShowSkillsInfo => {
            if app.subscription_target().is_none() && app.show_draft_details(true) {
                return;
            }
            if let (Some(t), Some(session_id)) =
                (transport.as_ref(), app.session_id().map(str::to_owned))
            {
                let http = t.http.clone();
                let tx = fetch_tx.clone();
                let sid = session_id.clone();
                tokio::spawn(async move {
                    match http.get_session_info(&session_id).await {
                        Ok(info) => {
                            let text = super::draft::skills_details(&info.skills_info);
                            let _ = tx
                                .send(FetchResult {
                                    session_id: sid,
                                    payload: FetchPayload::SkillsInfo(text),
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(FetchResult {
                                    session_id,
                                    payload: FetchPayload::Toast {
                                        message: format!("Skills info failed: {e}"),
                                        is_error: true,
                                    },
                                })
                                .await;
                        }
                    }
                });
            }
        }
        AppIntent::SetTitle(t) => {
            if let Err(e) = title::set_title(writer, &t) {
                tracing::warn!("failed to set terminal title: {e}");
            }
        }
        AppIntent::Notify(message) => {
            if let Err(e) = crate::util::osc9::send_notification(writer, &message) {
                tracing::warn!("failed to send OSC 9 notification: {e}");
            }
        }
        AppIntent::SetProgramStatus(report) => {
            if let Err(e) = program_status::write(writer, &report) {
                tracing::warn!("failed to report program status: {e}");
            }
        }
        // ---- 设置面板 ----
        AppIntent::FetchSettings | AppIntent::ReloadSettings => {
            if let Some(t) = transport {
                let http = t.http.clone();
                let session_id = app.session_id().unwrap_or_default().to_owned();
                let tx = fetch_tx.clone();
                tokio::spawn(async move {
                    // schema 是静态目录、get 是当前文档：并发两个请求一次回齐
                    // （面板打开 / 后台刷新 / R 重载三条路径共用这一份结果）。
                    let (schema, state) = tokio::join!(http.settings_schema(), http.settings_get());
                    let payload = match (schema, state) {
                        (Ok(schema), Ok(state)) => FetchPayload::Settings {
                            schema: Box::new(schema),
                            state: Box::new(state),
                        },
                        (Err(e), _) | (_, Err(e)) => FetchPayload::Toast {
                            message: format!("载入设置失败：{e}"),
                            is_error: true,
                        },
                    };
                    let _ = tx
                        .send(FetchResult {
                            session_id,
                            payload,
                        })
                        .await;
                });
            }
        }
        AppIntent::SaveSettings {
            gateway,
            base,
            interface,
            gateway_dirty,
            interface_dirty,
        } => {
            // Interface 半边：本地原子写（几 KB + `.bak`），同步做 —— 用户按下 `s`
            // 之后本地文件是不是写成了，不该等一个 HTTP RTT。
            let report = if interface_dirty {
                let previous = crate::config::store::read_interface_doc()
                    .ok()
                    .map(|read| read.doc);
                let changed = changed_leaf_paths(previous.as_ref(), &interface).len();
                match crate::config::store::write_interface_doc(&interface) {
                    Ok(outcome) => {
                        let report = InterfaceSaveReport::Ok {
                            path: outcome.path.display().to_string(),
                            changed,
                        };
                        app.settle_interface_save(&report, &interface);
                        report
                    }
                    Err(e) => {
                        let report = InterfaceSaveReport::Err {
                            message: e.to_string(),
                        };
                        app.settle_interface_save(&report, &interface);
                        report
                    }
                }
            } else {
                InterfaceSaveReport::Skipped
            };
            // 两半的状态先存住：合并回执（与缓存回写）都读这一份。
            app.settings_save = Some(PendingSettingsSave {
                interface: report,
                document: (*gateway).clone(),
            });
            // Gateway 半边：异步（回执两半合体，不阻塞主循环）。
            if gateway_dirty {
                if let Some(t) = transport.as_ref() {
                    let http = t.http.clone();
                    let session_id = app.session_id().unwrap_or_default().to_owned();
                    let tx = fetch_tx.clone();
                    let request = wing_api_client::models::SettingsSetRequest {
                        base: Some(base),
                        document: (*gateway).clone(),
                    };
                    tokio::spawn(async move {
                        let payload = match http.settings_set(&request).await {
                            Ok(response) => FetchPayload::SettingsSaved(Box::new(response)),
                            Err(e) => FetchPayload::SettingsSaveError {
                                message: e.to_string(),
                                conflict: e.is_conflict(),
                            },
                        };
                        let _ = tx
                            .send(FetchResult {
                                session_id,
                                payload,
                            })
                            .await;
                    });
                } else {
                    app.settle_gateway_save(GatewaySaveReport::Failed {
                        message: "网关未连接".to_string(),
                        conflict: false,
                    });
                }
            } else {
                // 只有 Interface 半边：立刻收口（回执只说那一半）。
                app.settle_gateway_save(GatewaySaveReport::Skipped);
            }
        }
        AppIntent::RestartGateway => {
            if app.draft_switch_blocked() {
                draft::report_draft_error(app, "Restart", "wait for the current draft operation");
            } else {
                super::settings::restart_gateway(app, transport, endpoint).await;
            }
        }
    }
}

/// Upload every attachment before handing the complete request to the writer.
async fn prepare_user_message(
    http: &wing_api_client::GatewayClient,
    message: &mut OutgoingMessage,
) -> Result<ClientRequest, MessageWriteError> {
    let media = if message.images.is_empty() {
        None
    } else {
        let images = std::mem::take(&mut message.images);
        Some(
            upload_images(http, &message.session_id, images)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "image upload failed");
                    MessageWriteError::Unsent(format!("Image upload failed: {error}"))
                })?,
        )
    };
    Ok(ClientRequest {
        session_id: message.session_id.clone(),
        content: std::mem::take(&mut message.content),
        tool_call_id: message.tool_call_id.take(),
        request_id: message.request_id.clone(),
        media,
        // 人在 TUI 里打字：不声明来源（见 `protocol::client_request` 的字段文档）。
        origin_session_id: None,
    })
}

async fn deliver_user_message(
    ws: &crate::gateway::RequestSender,
    request: ClientRequest,
) -> Result<(), MessageWriteError> {
    ws.send_confirmed(request)
        .await
        .map_err(|error| match error {
            MessageWriteError::Unsent(reason) => {
                MessageWriteError::Unsent(format!("Send failed: {reason}"))
            }
            other => other,
        })
}

/// 一条待发消息的载荷：`SendMessage` 的字段 + 目标会话，总是整体传递（也把下面几个
/// 函数的参数表压回可读范围）。
pub(super) struct OutgoingMessage {
    pub(super) session_id: String,
    pub(super) content: String,
    pub(super) tool_call_id: Option<String>,
    pub(super) request_id: String,
    pub(super) images: Vec<CompressedImage>,
}

fn save_sidebar_width(width: u16) -> Result<(), crate::config::store::StoreError> {
    use crate::config::SessionSidebarConfig;
    use crate::shared::doc_edit::{Policy, set_path};
    let width = width.clamp(
        SessionSidebarConfig::MIN_WIDTH,
        SessionSidebarConfig::MAX_WIDTH,
    );
    let key = "layout.session_sidebar.width";
    let steps = wing_api_client::models::parse_path(key).expect("sidebar width has a fixed path");
    crate::config::store::update_interface_int(key, width, |doc| {
        set_path(doc, &steps, serde_json::Value::from(width), Policy::Strict)
    })
}

pub(super) fn dispatch_session_list_watch(
    app: &mut App,
    http: &wing_api_client::GatewayClient,
    client_id: &str,
    token: &str,
    fetch_tx: &mpsc::Sender<FetchResult>,
) {
    let Some(generation) = app.session_sidebar.watch_action(app.connected) else {
        return;
    };
    let client_id = client_id.to_owned();
    let token = token.to_owned();
    spawn_fetch_result(
        http.clone(),
        app.session_id().unwrap_or_default().to_owned(),
        fetch_tx,
        move |http| async move {
            http.subscribe_session_list(&client_id, generation, &token)
                .await
        },
        move |result| {
            Some(FetchPayload::SessionListWatch {
                generation,
                result: result.map_err(|error| error.to_string()),
            })
        },
    );
}

/// Run a background query and send its success to the event loop.
fn spawn_fetch<T, F, Fut>(
    transport: Option<&Transport>,
    session_id: String,
    fetch_tx: &mpsc::Sender<FetchResult>,
    label: &'static str,
    call: F,
    wrap: impl FnOnce(T) -> FetchPayload + Send + 'static,
) where
    T: Send + 'static,
    F: FnOnce(wing_api_client::GatewayClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, wing_api_client::ApiClientError>> + Send + 'static,
{
    if let Some(t) = transport {
        spawn_fetch_result(t.http.clone(), session_id, fetch_tx, call, move |result| {
            result
                .inspect_err(|error| tracing::warn!("{label} failed: {error}"))
                .ok()
                .map(wrap)
        });
    }
}

fn spawn_fetch_result<T, F, Fut>(
    http: wing_api_client::GatewayClient,
    session_id: String,
    fetch_tx: &mpsc::Sender<FetchResult>,
    call: F,
    wrap: impl FnOnce(Result<T, wing_api_client::ApiClientError>) -> Option<FetchPayload>
    + Send
    + 'static,
) where
    T: Send + 'static,
    F: FnOnce(wing_api_client::GatewayClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, wing_api_client::ApiClientError>> + Send + 'static,
{
    let tx = fetch_tx.clone();
    tokio::spawn(async move {
        if let Some(payload) = wrap(call(http).await) {
            let _ = tx
                .send(FetchResult {
                    session_id,
                    payload,
                })
                .await;
        }
    });
}

pub(super) fn report_no_session(app: &mut App) {
    app.show_toast(Toast::info(
        "Send a message to start a session",
        std::time::Duration::from_secs(3),
    ));
}

async fn send_first_message(
    http: &wing_api_client::GatewayClient,
    request: &ClientRequest,
    retry: bool,
) -> Result<(), MessageWriteError> {
    use wing_api_client::{ApiClientError, models::SendMessageRequest};

    let body = SendMessageRequest {
        session_id: request.session_id.clone(),
        content: request.content.clone(),
        tool_call_id: request.tool_call_id.clone(),
        origin_session_id: request.origin_session_id.clone(),
        request_id: Some(request.request_id.clone()),
        media: request.media.clone(),
    };
    match draft_request(http.send_message_request(&body)).await {
        Ok(response) if response.ok && response.request_id == request.request_id => Ok(()),
        Ok(_) => Err(MessageWriteError::Uncertain(
            "unexpected send acknowledgement".into(),
        )),
        // The gateway reports a duplicate ID as a 400 with this exact detail.
        // Only an exact retry can use that reply as evidence of prior delivery.
        Err(error)
            if retry
                && matches!(error.as_ref(), ApiClientError::Api { status: 400, detail, .. }
                    if detail == "request_id already used in this session") =>
        {
            Ok(())
        }
        Err(error)
            if matches!(
                error.as_ref(),
                ApiClientError::Api {
                    status: 400 | 401 | 403 | 404 | 409 | 422,
                    ..
                }
            ) =>
        {
            Err(MessageWriteError::Unsent(format!("Send failed: {error}")))
        }
        Err(error) => Err(MessageWriteError::Uncertain(error.to_string())),
    }
}

/// 恢复和 fork 共用会话订阅切换。
#[derive(Clone, Copy)]
pub(super) enum Switch {
    Resume,
    Fork,
}

impl Switch {
    /// 日志里的动作。
    fn log_message(self) -> &'static str {
        match self {
            Self::Resume => "session resumed",
            Self::Fork => "session forked",
        }
    }

    /// 失败 toast 里"哪个动作失败了"。
    fn action(self) -> &'static str {
        match self {
            Self::Resume => "Resume",
            Self::Fork => "Fork",
        }
    }
}

/// 换会话成功后的统一收尾：先切订阅，再作废会话缓存（顺序即契约）。
pub(super) async fn resume_session(
    app: &mut App,
    transport: &mut Option<Transport>,
    target_id: String,
) {
    if app.draft_switch_blocked() {
        draft::report_draft_error(app, "Resume", "wait for the current draft operation");
        return;
    }
    let Some(t) = transport.as_ref() else {
        return;
    };
    let old_session_id = app.subscription_target().map(str::to_owned);
    if old_session_id.is_none()
        && let Err(error) = t.subscriptions.clear().await
    {
        *transport = None;
        app.set_connected(false);
        draft::report_draft_error(
            app,
            "Resume",
            format_args!("{error:#}; retry after reconnecting"),
        );
        return;
    }
    match t.http.resume_session(&target_id).await {
        Ok(resp) => {
            let from_draft = old_session_id.is_none();
            let switched =
                adopt_new_session(app, t, old_session_id, resp.session_id, Switch::Resume).await;
            if from_draft
                && !switched
                && let Err(error) = t.subscriptions.clear().await
            {
                tracing::warn!(%error, "could not clear draft session subscriptions");
                *transport = None;
                app.set_connected(false);
            }
        }
        Err(e) => report_switch_failure(app, Switch::Resume, e),
    }
}

pub(super) async fn adopt_new_session(
    app: &mut App,
    t: &Transport,
    old_session_id: Option<String>,
    new_sid: String,
    switch: Switch,
) -> bool {
    if let Err(error) = t.switch_session(old_session_id.as_deref(), &new_sid).await {
        report_switch_failure(app, switch, format_args!("{error:#}"));
        return false;
    }
    app.await_session_snapshot(new_sid.clone());
    app.invalidate_session_cache();
    // 压缩在飞的是**旧**会话（回执已认不到这个会话），本地标记跟着作废。
    app.finish_compaction();
    tracing::info!(
        old = ?old_session_id,
        new = new_sid,
        "{}",
        switch.log_message()
    );
    true
}

pub(super) async fn recover_subscription(
    app: &mut App,
    transport: &mut Option<Transport>,
) -> anyhow::Result<Recovery> {
    let Some(t) = transport.as_ref() else {
        anyhow::bail!("transport disconnected");
    };
    let Some(target) = app.subscription_target().map(str::to_owned) else {
        app.set_connected(true);
        app.push_intent(AppIntent::ResolveDraft);
        return Ok(Recovery::Draft);
    };
    let replay = !app.recover_live_only;
    let recovery = t.recover_session(&target, replay).await?;
    app.recover_live_only = false;
    if let Recovery::Resumed(id) = &recovery {
        app.await_session_snapshot(id.clone());
        app.set_connected(true);
        if !replay {
            app.use_live_session();
        }
    } else {
        app.reset_to_draft();
        if recovery == Recovery::Archived {
            // The restore command should stay readable after the narrow toast expires.
            app.chat
                .push(crate::ui::chat_view::ChatCell::WarningMessage(format!(
                    "Session is archived. Restore it with:\nwing archive --restore {target}"
                )));
        }
        if let Err(error) = t.subscriptions.clear().await {
            tracing::warn!(%error, "could not clear subscriptions during recovery");
            *transport = None;
            app.set_connected(false);
        } else {
            app.set_connected(true);
            app.push_intent(AppIntent::ResolveDraft);
        }
    }
    Ok(recovery)
}

pub(super) async fn request_session_snapshot(app: &mut App, transport: Option<&Transport>) {
    let Some(transport) = transport.filter(|_| app.connected) else {
        app.show_toast(Toast::warning(
            "History retry needs a connection",
            std::time::Duration::from_secs(4),
        ));
        return;
    };
    let Some(target) = app.subscription_target().map(str::to_owned) else {
        return;
    };
    let warning = match transport.subscriptions.subscribe(&target, None).await {
        Ok(()) => {
            app.await_session_snapshot(target);
            return;
        }
        Err(error) => format!("Could not request history: {error}"),
    };
    app.show_toast(Toast::warning(warning, std::time::Duration::from_secs(4)));
}

/// `AppIntent::CompactSession` 的落地：无连接直接回失败，有连接把往返挪进后台任务。
///
/// 无连接这条不是防御性代码：intent 在这儿被静默丢掉的话，客户端永远等不到回执，
/// 本地"压缩在飞"就没人解除——之后每条消息都只能留在草稿里。
///
/// 从 `execute_intent` 抽出来是为了可测（同 `dispatch_send_message`）；收的是
/// `http` 而不是 `&Transport`：后者要一条真 WS 连接，而这条路径只用到 HTTP。
pub(super) async fn dispatch_compact(
    http: Option<wing_api_client::GatewayClient>,
    session_id: String,
    instruction: Option<String>,
    fetch_tx: mpsc::Sender<FetchResult>,
) -> String {
    let request_id = crate::protocol::generate_request_id();
    let receipt_id = request_id.clone();
    tokio::spawn(async move {
        let payload = if let Some(http) = http {
            match http
                .compact_session(&session_id, instruction.as_deref())
                .await
            {
                Ok(resp) => FetchPayload::CompactDone {
                    request_id: receipt_id,
                    original: resp.original_tokens,
                    compressed: resp.compressed_tokens,
                },
                Err(e) => FetchPayload::CompactFailed {
                    request_id: receipt_id,
                    message: compact_failure_message(&e),
                },
            }
        } else {
            FetchPayload::CompactFailed {
                request_id: receipt_id,
                message: "Compact failed: not connected".into(),
            }
        };
        let _ = fetch_tx
            .send(FetchResult {
                session_id,
                payload,
            })
            .await;
    });
    request_id
}

/// `AppIntent::AskAside` 的落地：无连接直接回失败，有连接把往返挪进后台任务。
///
/// 无连接这条不是防御性代码：intent 在这儿被静默丢掉的话，卡片会永远停在 Running
/// （用户看不出"根本没发出去"）。收的是 `http` 而不是 `&Transport`：后者要一条真 WS
/// 连接，而这条路径只用到 HTTP（同 `dispatch_compact`）。
pub(super) async fn dispatch_aside(
    http: Option<wing_api_client::GatewayClient>,
    session_id: String,
    request_id: String,
    question: String,
    fetch_tx: mpsc::Sender<FetchResult>,
) {
    let Some(http) = http else {
        report_aside_failure(&fetch_tx, &request_id, "Aside failed: not connected").await;
        return;
    };
    tokio::spawn(async move {
        let payload = match http.aside(&session_id, &question, Some(&request_id)).await {
            Ok(response) => FetchPayload::AsideDone {
                request_id,
                response,
            },
            Err(e) => FetchPayload::AsideFailed {
                request_id,
                message: aside_failure_message(&e),
            },
        };
        let _ = fetch_tx
            .send(FetchResult {
                session_id,
                payload,
            })
            .await;
    });
}

/// 一条不走 HTTP 的旁路失败回执（无连接 / 无会话）。
async fn report_aside_failure(
    fetch_tx: &mpsc::Sender<FetchResult>,
    request_id: &str,
    message: &str,
) {
    let _ = fetch_tx
        .send(FetchResult {
            // 认领按 `request_id`（卡片自己带 id），会话字段只是回执的形状要求。
            session_id: String::new(),
            payload: FetchPayload::AsideFailed {
                request_id: request_id.to_owned(),
                message: message.to_owned(),
            },
        })
        .await;
}

/// 旁路失败的文案：409（等待期间被 interrupt 取消）是可行动的结论，500 / 网络错误是
/// 失败原因 —— 都不该被包成裸的 "API error (409): …"。
fn aside_failure_message(error: &wing_api_client::ApiClientError) -> String {
    match error {
        wing_api_client::ApiClientError::Api { detail, .. } if error.is_conflict() => {
            format!("Aside cancelled: {detail}")
        }
        // 上游失败（空响应 / 流未闭合 / provider 报错）：服务端的 detail 就是原因，
        // 它比 "API error (500): …" 这句壳子有用。
        wing_api_client::ApiClientError::Api { detail, .. } => {
            format!("Aside failed: {detail}")
        }
        _ => format!("Aside failed: {error}"),
    }
}

/// 手动压缩失败的文案：409（会话不空闲 / 已有压缩在飞 / 被中断）说的是**可行动**的
/// 结论，不该被包成"Compact failed: API error (409): …"。
fn compact_failure_message(error: &wing_api_client::ApiClientError) -> String {
    match error {
        wing_api_client::ApiClientError::Api { detail, .. } if error.is_conflict() => {
            format!("Compact refused: {detail}")
        }
        _ => format!("Compact failed: {error}"),
    }
}

/// 换会话失败：一条 3s 错误 toast（文案与三个意图各自的一致）。
fn report_switch_failure(app: &mut App, switch: Switch, error: impl std::fmt::Display) {
    app.show_toast(Toast::error(
        format!("{} failed: {error}", switch.action()),
        std::time::Duration::from_secs(3),
    ));
}

/// `AppIntent::LoadMedia` 的落地：每张媒体图一个后台任务。
///
/// 一张一个任务（lane 已经把并发压在 `MAX_INFLIGHT` 以内）：慢链路上一张慢图不拖住同屏的
/// 其它图。没有连接就立刻回失败——lane 把它记成「抓不到」，不会把这几张图永远挂在「在飞」上
/// （重连后内容重建会重新试）。
pub(super) fn spawn_media_fetch(
    http: Option<wing_api_client::GatewayClient>,
    session_id: String,
    media_ids: Vec<String>,
    fetch_tx: mpsc::Sender<FetchResult>,
) {
    for media_id in media_ids {
        let tx = fetch_tx.clone();
        let session_id = session_id.clone();
        let http = http.clone();
        tokio::spawn(async move {
            let result = match http {
                Some(http) => http
                    .read_media(&session_id, &media_id)
                    .await
                    .map(std::sync::Arc::new)
                    .map_err(|e| e.to_string()),
                None => Err("gateway disconnected".to_string()),
            };
            if let Err(reason) = &result {
                tracing::warn!(media_id = %media_id, "media fetch failed: {reason}");
            }
            let _ = tx
                .send(FetchResult {
                    session_id,
                    payload: FetchPayload::MediaBytes { media_id, result },
                })
                .await;
        });
    }
}

/// `AppIntent::SendMessage` 的落地：无连接 → 本地回填；有连接 → 后台任务（[`spawn_send_message`]）。
///
/// 事件循环**一步都不等网络**：逐张上传 + WS 发送在慢链路（远程网关 / SSH 隧道）上是
/// N 个完整往返，内联 await 会把 UI（重绘 / 按键）冻住秒级；冻结足够久还会把
/// `TermEvent` 通道填满，联动丢粘贴流量。
/// 与 `CompressClipboardImage` 同一个范式：副作用在后台跑，结果经 `FetchResult` 回执回 App。
pub(super) fn dispatch_send_message(
    app: &mut App,
    transport: Option<&Transport>,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
    message: OutgoingMessage,
    fetch_tx: mpsc::Sender<FetchResult>,
) {
    let Some(transport) = transport.filter(|_| {
        app.user_input_ready() && app.subscription_target() == Some(message.session_id.as_str())
    }) else {
        // A new socket can exist before recovery subscribes to the session; keep unsent input in the draft
        // until the event stream is ready. Gateway connection lost — the content goes back to the composer
        // (pure local action, no I/O, so no background task).
        app.restore_failed_send(
            &message.session_id,
            &message.request_id,
            if app.connected && transport.is_some() {
                "Not sent — waiting for session sync"
            } else {
                "Not sent — gateway disconnected"
            },
            None,
        );
        return;
    };
    app.track_local_send(&message.session_id, &message.request_id);
    spawn_send_message(transport, send_chain, message, fetch_tx, app);
}

/// 把一条消息的发送挪进后台任务（[`dispatch_send_message`] 的「有连接」分支）。
///
/// **顺序是契约**：`send_chain` 把相邻两条消息的任务串起来——第二条要等第一条整条
/// （上传 + 发送）结束才开始。后端按帧到达顺序入队（消息顺序是合并语义的一部分），
/// 而两条快速提交（第一条的图还在上传、用户又发了一条）本来由「事件循环内联 await」
/// 天然串行；挪进后台后若不串，第二条会超车。串行只发生在**后台任务之间**，事件循环
/// 一步不等；每条消息内部仍是「先逐张上传（失败即停）→ 再发帧」。
fn spawn_send_message(
    transport: &Transport,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
    mut message: OutgoingMessage,
    fetch_tx: mpsc::Sender<FetchResult>,
    app: &App,
) {
    let http = transport.http.clone();
    let first_send = app.first_send.clone();
    let subscriptions = transport.subscriptions.clone();
    let ws = transport.ws.request_sender();
    let previous = send_chain.take();
    let handle = tokio::spawn(async move {
        if let Some(previous) = previous {
            // 上一条的成败由它自己的回执处理，这里只接顺序。
            let _ = previous.await;
        }
        let directed = message.tool_call_id.is_some();
        let first = first_send.as_ref().filter(|_| !directed);
        let uncertain =
            first.is_some_and(|state| matches!(*state.lock().unwrap(), FirstSend::Uncertain(_)));
        let delivery = if uncertain {
            Err(MessageWriteError::Unsent(
                "Waiting for first message confirmation. Use /recover to retry it".into(),
            ))
        } else {
            match prepare_user_message(&http, &mut message).await {
                Ok(request) => {
                    let pending =
                        first.filter(|state| matches!(*state.lock().unwrap(), FirstSend::Pending));
                    if let Some(state) = pending {
                        if ws.is_open() && subscriptions.is_confirmed(&request.session_id) {
                            *state.lock().unwrap() =
                                FirstSend::Attempting(request.request_id.clone());
                            write_first_send(&http, state, request, false).await
                        } else {
                            Err(MessageWriteError::Unsent(
                                "First message needs an active event subscription".into(),
                            ))
                        }
                    } else {
                        deliver_user_message(&ws, request).await
                    }
                }
                Err(error) => Err(error),
            }
        };
        let outcome = match delivery {
            Ok(()) if directed => return,
            Ok(()) => SendOutcome::Written,
            Err(MessageWriteError::Unsent(reason)) => SendOutcome::Unsent(reason),
            Err(MessageWriteError::Uncertain(reason)) if directed => {
                let _ = fetch_tx
                    .send(FetchResult {
                        session_id: message.session_id,
                        payload: FetchPayload::Toast {
                            message: format!("Message delivery unknown: {reason}"),
                            is_error: true,
                        },
                    })
                    .await;
                return;
            }
            Err(MessageWriteError::Uncertain(reason)) => SendOutcome::Uncertain(reason),
        };
        let payload = FetchPayload::SendFinished {
            request_id: message.request_id,
            outcome,
        };
        let _ = fetch_tx
            .send(FetchResult {
                session_id: message.session_id,
                payload,
            })
            .await;
    });
    *send_chain = Some(handle);
}

/// An explicit retry uses the already prepared body and shares the ordinary send chain.
fn retry_first_send(
    app: &mut App,
    transport: Option<&Transport>,
    send_chain: &mut Option<tokio::task::JoinHandle<()>>,
    fetch_tx: mpsc::Sender<FetchResult>,
) {
    let Some(transport) = transport.filter(|_| app.user_input_ready()) else {
        app.show_toast(Toast::warning(
            "First message retry needs an active event subscription. Try /recover when connected.",
            std::time::Duration::from_secs(4),
        ));
        return;
    };
    let Some(state) = app.first_send.clone() else {
        return;
    };
    app.clear_toast();
    let http = transport.http.clone();
    let subscriptions = transport.subscriptions.clone();
    let ws = transport.ws.request_sender();
    let previous = send_chain.take();
    *send_chain = Some(tokio::spawn(async move {
        if let Some(previous) = previous {
            let _ = previous.await;
        }
        let request = {
            let mut state = state.lock().unwrap();
            let FirstSend::Uncertain(request) = &*state else {
                return;
            };
            let request = request.clone();
            *state = FirstSend::Attempting(request.request_id.clone());
            request
        };
        let session_id = request.session_id.clone();
        let request_id = request.request_id.clone();
        let outcome = if ws.is_open() && subscriptions.is_confirmed(&session_id) {
            match write_first_send(&http, &state, request, true).await {
                Ok(()) => SendOutcome::Written,
                Err(MessageWriteError::Unsent(reason) | MessageWriteError::Uncertain(reason)) => {
                    SendOutcome::Uncertain(reason)
                }
            }
        } else {
            settle_first_send(&state, FirstSend::Uncertain(request));
            SendOutcome::Uncertain("First message retry needs an active event subscription".into())
        };
        let _ = fetch_tx
            .send(FetchResult {
                session_id,
                payload: FetchPayload::SendFinished {
                    request_id,
                    outcome,
                },
            })
            .await;
    }));
}

async fn write_first_send(
    http: &wing_api_client::GatewayClient,
    state: &std::sync::Mutex<FirstSend>,
    request: ClientRequest,
    retry: bool,
) -> Result<(), MessageWriteError> {
    let result = send_first_message(http, &request, retry).await;
    let next = match &result {
        Ok(()) => FirstSend::Confirmed(request.request_id),
        Err(MessageWriteError::Unsent(_)) if !retry => FirstSend::Pending,
        Err(_) => FirstSend::Uncertain(request),
    };
    settle_first_send(state, next);
    result
}

fn settle_first_send(state: &std::sync::Mutex<FirstSend>, next: FirstSend) {
    let mut state = state.lock().unwrap();
    // Exact stream confirmation can arrive before the HTTP reply.
    if matches!(*state, FirstSend::Attempting(_)) {
        *state = next;
    }
}

/// 压缩一张粘贴进来的图片，在阻塞池上（解码 / 缩放 / JPEG 编码都是纯 CPU）。
///
/// 错误在这里格式化成给 toast 的文案；`Err(String)` 而不是 `CompressError`，
/// 是因为调用点只需要一句话（也用于阻塞池的 join 失败）。
pub(super) async fn compress_clipboard_image(
    bytes: Vec<u8>,
    options: CompressOptions,
) -> Result<CompressedImage, String> {
    match tokio::task::spawn_blocking(move || compress_image(&bytes, &options)).await {
        Ok(Ok(image)) => Ok(image),
        Ok(Err(e)) => Err(e.to_string()),
        Err(join) => Err(format!("compression task failed: {join}")),
    }
}

/// 逐张上传（顺序 = 提交顺序 = 消息内 media 列表顺序）。
///
/// 错误在这里格式化成给 toast 的文案（调用点只 toast）；展示名（`name`）不走上传：
/// chip 的 `label` 是纯前端展示（05），后端只存字节与元数据。
async fn upload_images(
    http: &wing_api_client::GatewayClient,
    session_id: &str,
    images: Vec<CompressedImage>,
) -> Result<Vec<MediaRef>, String> {
    let mut refs = Vec::with_capacity(images.len());
    for image in images {
        let uploaded = http
            .upload_media(session_id, image.bytes, None)
            .await
            .map_err(|e| e.to_string())?;
        refs.push(uploaded);
    }
    Ok(refs)
}

/// Apply optimistic local status update after a successful UpdateSession HTTP call.
///
/// Updates `app.status` fields and shows a summary toast.
fn apply_update_session(app: &mut App, update: SessionUpdate) {
    let SessionUpdate {
        model_id,
        agent,
        title,
        thinking,
        reasoning_effort,
        yolo,
        workspace,
    } = update;
    let on_off = |b: bool| if b { "on" } else { "off" };

    // Optimistic model identity, resolved from the last `/api/models` snapshot (the panel that produced
    // this switch rendered from it): call name, provider and display label. When the snapshot does not
    // cover the id (stale cache), the id stands in for the call name — `session_state_changed` corrects it.
    let model = model_id
        .as_deref()
        .map(|id| match app.model_declaration(id) {
            Some((name, provider, label)) => crate::ui::status_bar::ModelUpdate {
                id: Some(id.to_string()),
                name: name.to_string(),
                provider: Some(provider.to_string()),
                display_name: (label != id).then(|| label.to_string()),
            },
            None => crate::ui::status_bar::ModelUpdate {
                id: Some(id.to_string()),
                name: id.to_string(),
                provider: None,
                display_name: None,
            },
        });

    // Build toast parts from non-None fields. The model part goes through the
    // shared formatter so the display label (and the raw id on its own line)
    // match the picker's immediate toast exactly.
    let parts: Vec<String> = [
        model_id.as_deref().map(|id| app.model_switch_toast(id)),
        agent.as_ref().map(|a| format!("Agent: {a}")),
        title.as_ref().map(|t| format!("Title: {t}")),
        thinking.map(|t| format!("Think: {}", on_off(t))),
        reasoning_effort.as_ref().map(|e| format!("Effort: {e}")),
        yolo.map(|y| format!("YOLO: {}", on_off(y))),
        workspace.as_ref().map(|w| format!("Workdir: {w}")),
    ]
    .into_iter()
    .flatten()
    .collect();

    // Apply to local status.
    let affects_list = title.is_some() || workspace.is_some();
    app.status
        .apply_session_update(model, agent, title, thinking, reasoning_effort, yolo);

    if let Some(w) = workspace {
        app.status.workdir = Some(w);
    }

    // Title/workspace changes affect the session list display — invalidate cache.
    if affects_list {
        app.invalidate_session_cache();
    }

    if !parts.is_empty() {
        // The picker showed an immediate toast on Enter; this one is the
        // server-confirmed update (and carries the other fields of a
        // multi-field intent) — same text, refreshed timer.
        app.show_toast(Toast::info(
            parts.join(" · "),
            std::time::Duration::from_secs(3),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::shared::session_list::SessionCandidate;

    async fn list_transport(
        http: wing_api_client::GatewayClient,
        hello: &str,
    ) -> (
        Transport,
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) {
        use futures_util::SinkExt;
        use tokio_tungstenite::{
            WebSocketStream,
            tungstenite::{Message, protocol::Role},
        };

        let (client, server) = tokio::io::duplex(4096);
        let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        peer.send(Message::Text(hello.into())).await.unwrap();
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let ws = crate::gateway::GatewayClient::from_websocket(socket, Default::default())
            .await
            .unwrap();
        (Transport::new(ws, http), peer)
    }

    #[tokio::test]
    async fn session_list_watch_dispatches_subscribe() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = wing_api_client::GatewayClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut read = BufReader::new(&mut stream);
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("POST /api/session/list/subscribe "));
            let mut length = 0;
            let mut matched_client = false;
            loop {
                line.clear();
                read.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                let header = line.to_ascii_lowercase();
                if let Some(size) = header.strip_prefix("content-length:") {
                    length = size.trim().parse().unwrap();
                }
                matched_client |= header.trim() == "x-client-id: test-client";
            }
            assert!(matched_client);
            let mut request = vec![0; length];
            read.read_exact(&mut request).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&request).unwrap(),
                serde_json::json!({"generation": 1, "token": "fixture-token"})
            );
            let body = r#"{"generation":1,"seq":0,"sessions":[]}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let (tx, mut rx) = mpsc::channel(1);
        let mut app = App::new("test-session".into(), AppConfig::default(), None);
        let (transport, _peer) = list_transport(http, r#"{"type":"connected","client_id":"test-client","session_list_watch":1,"session_list_token":"fixture-token"}"#).await;
        assert!(app.session_sidebar_deadline(Some(&transport)).is_some());
        dispatch_session_list_watch(
            &mut app,
            &transport.http,
            &transport.client_id,
            "fixture-token",
            &tx,
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result.payload,
            FetchPayload::SessionListWatch {
                generation: 1,
                result: Ok(_)
            }
        ));
        app.handle_fetch_result(result);
        assert!(app.session_sidebar_deadline(Some(&transport)).is_none());
        tokio::time::timeout(std::time::Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    fn app_with_cached_sessions() -> App {
        let mut app = App::new("test-session".into(), AppConfig::default(), None);
        app.popup.cache.sessions = vec![SessionCandidate {
            id: "s1".into(),
            title: "Old Title".into(),
            workspace: "/old".into(),
            status: "idle".into(),
            last_interaction: "2025-01-01T00:00:00Z".into(),
            pinned: false,
            parent: None,
            pin_added_at: None,
        }];
        app
    }

    #[test]
    fn test_update_session_invalidates_cache_on_title() {
        let mut app = app_with_cached_sessions();
        apply_update_session(
            &mut app,
            SessionUpdate {
                title: Some("New Title".into()),
                ..Default::default()
            },
        );
        assert!(app.popup.cache.sessions.is_empty());
    }

    #[test]
    fn test_update_session_invalidates_cache_on_workspace() {
        let mut app = app_with_cached_sessions();
        apply_update_session(
            &mut app,
            SessionUpdate {
                workspace: Some("/new/dir".into()),
                ..Default::default()
            },
        );
        assert!(app.popup.cache.sessions.is_empty());
    }

    #[test]
    fn test_update_session_preserves_cache_on_model_only() {
        let mut app = app_with_cached_sessions();
        apply_update_session(
            &mut app,
            SessionUpdate {
                model_id: Some("gpt-4o".into()),
                ..Default::default()
            },
        );
        assert!(!app.popup.cache.sessions.is_empty());
    }

    /// The optimistic update resolves the whole identity group (call name /
    /// provider / label) from the `/api/models` snapshot by **id**.
    #[test]
    fn test_update_session_resolves_the_identity_from_the_snapshot() {
        let mut app = app_with_cached_sessions();
        app.model_sources = vec![labeled_sources()];
        apply_update_session(
            &mut app,
            SessionUpdate {
                model_id: Some("dfmodel".into()),
                ..Default::default()
            },
        );
        assert_eq!(app.status.model, "dfmodel");
        assert_eq!(app.status.model_id.as_deref(), Some("dfmodel"));
        assert_eq!(app.status.provider.as_deref(), Some("qoder"));
        assert_eq!(
            app.status.model_display_name.as_deref(),
            Some("DeepSeek-Flash")
        );
    }

    /// id 不在快照里（陈旧缓存）：id 顶上调用名，provider 缺席——权威值随
    /// `session_state_changed` 到达。
    #[test]
    fn test_update_session_with_an_unknown_id_keeps_the_id_as_the_fallback() {
        let mut app = app_with_cached_sessions();
        apply_update_session(
            &mut app,
            SessionUpdate {
                model_id: Some("mystery-id".into()),
                ..Default::default()
            },
        );
        assert_eq!(app.status.model, "mystery-id");
        assert_eq!(app.status.model_id.as_deref(), Some("mystery-id"));
        assert_eq!(app.status.provider, None);
        assert_eq!(app.status.model_display_name, None);
    }

    #[test]
    fn test_update_session_preserves_cache_on_thinking_only() {
        let mut app = app_with_cached_sessions();
        apply_update_session(
            &mut app,
            SessionUpdate {
                thinking: Some(true),
                reasoning_effort: Some("high".into()),
                ..Default::default()
            },
        );
        assert!(!app.popup.cache.sessions.is_empty());
    }

    /// Model group declaring a display name for `dfmodel` — the source the
    /// close-to-the-panel optimistic label is resolved from.
    fn labeled_sources() -> wing_api_client::models::ProviderModels {
        wing_api_client::models::ProviderModels {
            provider: "qoder".into(),
            models: vec![wing_api_client::models::ModelDetail {
                id: "dfmodel".into(),
                name: "dfmodel".into(),
                display_name: Some("DeepSeek-Flash".into()),
                description: None,
                context_window_tokens: None,
                keep_recent_tokens: None,
                capabilities: Default::default(),
            }],
        }
    }

    #[test]
    fn test_update_session_toast_and_status_use_the_display_label() {
        let mut app = app_with_cached_sessions();
        app.model_sources = vec![labeled_sources()];

        apply_update_session(
            &mut app,
            SessionUpdate {
                model_id: Some("dfmodel".into()),
                ..Default::default()
            },
        );

        let toast = app.toast.as_ref().expect("model switch toast");
        assert_eq!(toast.message, "Model: DeepSeek-Flash (qoder)\n↳ dfmodel");
        // The optimistic status carries the label too, so the status bar does
        // not flash the raw name before the gateway event lands.
        assert_eq!(app.status.model, "dfmodel");
        assert_eq!(
            app.status.model_display_name.as_deref(),
            Some("DeepSeek-Flash")
        );
        assert_eq!(app.status.provider.as_deref(), Some("qoder"));
    }

    #[test]
    fn test_compact_failure_message_splits_refusal_from_failure() {
        let refused = wing_api_client::ApiClientError::Api {
            status: 409,
            detail: "session is not idle".into(),
            body: None,
        };
        assert_eq!(
            compact_failure_message(&refused),
            "Compact refused: session is not idle"
        );

        let failed = wing_api_client::ApiClientError::Api {
            status: 500,
            detail: "boom".into(),
            body: None,
        };
        assert!(compact_failure_message(&failed).starts_with("Compact failed: "));
    }

    #[test]
    fn test_update_session_model_without_declaration_keeps_the_toast_single_line() {
        let mut app = app_with_cached_sessions();
        app.model_sources = vec![wing_api_client::models::ProviderModels {
            provider: "p".into(),
            models: vec![wing_api_client::models::ModelDetail {
                id: "plain".into(),
                name: "plain".into(),
                display_name: None,
                description: None,
                context_window_tokens: None,
                keep_recent_tokens: None,
                capabilities: Default::default(),
            }],
        }];

        apply_update_session(
            &mut app,
            SessionUpdate {
                model_id: Some("plain".into()),
                ..Default::default()
            },
        );

        let toast = app.toast.as_ref().expect("model switch toast");
        assert_eq!(toast.message, "Model: plain (p)");
        assert_eq!(app.status.model_display_name, None);
    }
}
