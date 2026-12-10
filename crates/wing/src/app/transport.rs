//! Transport — encapsulates WS client + HTTP client + client_id.
//!
//! The transport layer is an atomic unit: either fully connected (`Some(Transport)`)
//! or disconnected (`None`). On reconnect, a new `Transport` replaces the old one.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::gateway::{GatewayClient, draft::DraftHttp};
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::CreateSessionRequest;

/// Gateway connection parameters for reconnection.
#[derive(Debug, Clone)]
pub struct GatewayEndpoint {
    pub ws_url: String,
    pub http_base: String,
    pub api_key: Option<String>,
}

/// Encapsulates the full transport layer for gateway communication.
pub struct Transport {
    /// WebSocket client for real-time event streaming.
    pub ws: GatewayClient,
    /// HTTP API client for session lifecycle operations.
    pub http: GatewayApiClient,
    pub(crate) draft_http: DraftHttp,
    pub(super) subscription: Arc<Mutex<Option<String>>>,
    /// Client ID from the WS handshake (used for subscribe/unsubscribe).
    pub client_id: String,
}

/// 会话恢复的结局（调用方据此决定要不要给用户一句提示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// 草稿只需恢复连接和配置。
    Draft,
    /// 原会话被 resume 回来了（正常重连）。
    Resumed,
    /// 原 id 在网关上已不存在（从未落盘的空白会话 / 被删）；起了一个新会话。
    Fresh,
    /// 原 id 在归档区（数据完好且可恢复）；起了一个新会话——必须让用户知道
    /// 「怎么回去」（`wing archive --restore <id>`）。
    Archived,
}

impl Recovery {
    /// 需要用户知道时的提示（`lost_session` = 原来的会话 id）。
    ///
    /// 归档是唯一"数据还在、但要用命令拿回来"的结局：提示里给出可复制的恢复
    /// 命令（`wing archive --restore`）。Resumed / Fresh 不需要额外解释
    /// （Fresh = 原会话已不存在）。
    pub fn notice(self, lost_session: &str) -> Option<crate::ui::toast::Toast> {
        match self {
            Recovery::Archived => Some(crate::ui::toast::Toast::warning(
                format!(
                    "Session {lost_session} is archived; started a fresh one. \
                     Restore it with `wing archive --restore {lost_session}`"
                ),
                Duration::from_secs(10),
            )),
            Recovery::Draft | Recovery::Resumed | Recovery::Fresh => None,
        }
    }
}

impl Transport {
    pub(crate) fn new(
        ws: GatewayClient,
        http: GatewayApiClient,
        endpoint: &GatewayEndpoint,
    ) -> Result<Self> {
        let client_id = ws.client_id().to_owned();
        let draft_http = DraftHttp::new(&endpoint.http_base, endpoint.api_key.as_deref())?;
        Ok(Self {
            ws,
            http,
            draft_http,
            subscription: Arc::default(),
            client_id,
        })
    }

    pub(super) fn remember_subscription(&self, id: String) {
        *self.subscription.lock().unwrap() = Some(id);
    }

    pub(super) fn forget_subscription(&self) {
        self.subscription.lock().unwrap().take();
    }

    /// Switch event subscription from an old session to a new one.
    ///
    /// Keep the old subscription until the new one succeeds.
    pub async fn switch_session(
        &self,
        old_session_id: Option<&str>,
        new_session_id: &str,
    ) -> Result<()> {
        self.http
            .subscribe(new_session_id, &self.client_id)
            .await
            .context("subscribe new session failed")?;
        self.remember_subscription(new_session_id.to_owned());
        if let Some(old_session_id) = old_session_id.filter(|id| *id != new_session_id)
            && let Err(e) = self.http.unsubscribe(old_session_id, &self.client_id).await
        {
            tracing::warn!("unsubscribe old session failed: {e}");
        }
        Ok(())
    }
}

/// Compute exponential backoff delay for reconnect attempts.
///
/// Formula: `min(1s × 2^attempt, 30s)`
/// Produces: 1s, 2s, 4s, 8s, 16s, 30s, 30s, ...
pub fn backoff(attempt: u32) -> Duration {
    let base = Duration::from_secs(1);
    let max = Duration::from_secs(30);
    let delay = base * 2u32.pow(attempt.min(5));
    delay.min(max)
}

/// Establish the transport layer: WebSocket handshake + HTTP client.
///
/// Transport-level only — no session operations. Keeping this separate from
/// session recovery preserves the invariant that a client holds at most one
/// WebSocket: session-level failures (resume 404, transient errors) never
/// tear the transport down, so retries reuse the existing connection instead
/// of piling up new ones.
pub async fn connect_transport(endpoint: &GatewayEndpoint) -> Result<Transport> {
    // 1. WS connect (performs the handshake; yields our client_id).
    let ws = GatewayClient::connect(&endpoint.ws_url, endpoint.api_key.as_deref())
        .await
        .context("WS connect failed")?;

    // Create the HTTP client after the WS handshake.
    let http = GatewayApiClient::new(&endpoint.http_base, endpoint.api_key.as_deref())
        .context("failed to create HTTP client")?;

    Transport::new(ws, http, endpoint)
}

impl Transport {
    /// Recover session event streaming over this transport after a (re)connect.
    ///
    /// 1. `resume` the session (loads it from disk into gateway memory after
    ///    a gateway restart)
    /// 2. `subscribe` — re-establishes event routing; the gateway then pushes
    ///    a SyncSession which updates App state (session_id, chat replay).
    ///
    /// A 404 from resume means the old session is unavailable. Start a fresh
    /// session over this WebSocket so the current TUI can continue.
    ///
    /// Any other failure (network error, 5xx) is transient: returned as `Err`
    /// for the caller to retry with backoff. The WebSocket itself stays
    /// untouched either way — one client, one socket, many session attempts.
    pub async fn recover_session(
        &self,
        session_id: &str,
        workspace: Option<&str>,
    ) -> Result<(String, Recovery)> {
        self.recover_session_with_replay(session_id, workspace, true)
            .await
    }

    pub(super) async fn recover_session_with_replay(
        &self,
        session_id: &str,
        workspace: Option<&str>,
        replay: bool,
    ) -> Result<(String, Recovery)> {
        let (effective_id, outcome) = match self.http.resume_session(session_id).await {
            Ok(_) => (session_id.to_string(), Recovery::Resumed),
            Err(e) if e.is_not_found() => {
                // 归档会话不可 resume（冻结）：仍然落到新会话兜底，但把
                // 「怎么回去」交给调用方（用户可见的提示），日志也留一行。
                let archived = e.is_session_archived();
                if archived {
                    tracing::warn!(
                        session = session_id,
                        "session is archived; starting a fresh one \
                         (restore it with `wing archive --restore`)"
                    );
                }
                let req = CreateSessionRequest {
                    workspace: workspace.map(str::to_string),
                    // 血缘（软信号，与首建 / `/new` 同一口径）：TUI 进程被 agent
                    // 拉起时，接替会话也记下同一个创建者。
                    parent_session_id: crate::cmd::common::session_id_from_env(),
                    ..Default::default()
                };
                let resp = self
                    .http
                    .create_session(&req)
                    .await
                    .context("create_session failed during session recovery")?;
                tracing::info!(
                    lost = session_id,
                    fresh = %resp.session_id,
                    "session not found; started a fresh one"
                );
                (
                    resp.session_id,
                    if archived {
                        Recovery::Archived
                    } else {
                        Recovery::Fresh
                    },
                )
            }
            // Transient: caller retries with backoff; transport stays up.
            Err(e) => {
                return Err(e).context("resume failed during session recovery");
            }
        };

        let subscribed = if replay {
            self.http.subscribe(&effective_id, &self.client_id).await
        } else {
            self.http
                .subscribe_live(&effective_id, &self.client_id)
                .await
        };
        subscribed.context("subscribe failed during session recovery")?;

        Ok((effective_id, outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 归档结局必须说清"怎么回去"；其余结局不该多嘴。
    #[test]
    fn recovery_notice_names_the_restore_command_for_archived_sessions() {
        let notice = Recovery::Archived
            .notice("20261001-120000-abcd")
            .expect("archived must tell the user something");
        assert!(notice.message.contains("is archived"), "{}", notice.message);
        assert!(
            notice
                .message
                .contains("wing archive --restore 20261001-120000-abcd"),
            "{}",
            notice.message
        );
        assert_eq!(notice.kind, crate::ui::toast::ToastKind::Warning);

        assert!(Recovery::Resumed.notice("s1").is_none());
        assert!(Recovery::Fresh.notice("s1").is_none());
    }

    #[test]
    fn test_backoff_sequence() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
    }

    #[test]
    fn test_backoff_cap_at_30s() {
        assert_eq!(backoff(5), Duration::from_secs(30));
        assert_eq!(backoff(6), Duration::from_secs(30));
        assert_eq!(backoff(10), Duration::from_secs(30));
        assert_eq!(backoff(100), Duration::from_secs(30));
    }
}
