//! WebSocket connection and ownership of its session subscriptions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::future::join_all;
use wing_api_client::models::StreamCursor;
use wing_api_client::{ApiClientError, GatewayClient as GatewayApiClient};

use crate::gateway::GatewayClient;
use crate::protocol::WingEvent;
use crate::ui::toast::Toast;

/// Gateway connection parameters for reconnection.
#[derive(Debug, Clone)]
pub struct GatewayEndpoint {
    pub ws_url: String,
    pub http_base: String,
    pub api_key: Option<String>,
}

pub struct Transport {
    pub ws: GatewayClient,
    pub http: GatewayApiClient,
    pub client_id: String,
    pub(super) subscriptions: SessionSubscriptions,
}

#[derive(Default, Clone)]
pub(super) struct CursorStore(Arc<Mutex<BTreeMap<String, CursorState>>>);

#[derive(Default)]
struct CursorState {
    confirmed: Option<StreamCursor>,
    bootstrap: Option<BootstrapProgress>,
}

struct BootstrapProgress {
    id: String,
    cursor: StreamCursor,
    seen: u8,
}

impl CursorStore {
    fn ack_event(&self, event: &WingEvent) {
        let Some(meta) = event.meta() else { return };
        let Some(session_id) = event.session_id() else {
            return;
        };
        let mut cursors = self.0.lock().unwrap();
        let state = cursors.entry(session_id.to_owned()).or_default();
        if event.recovery_complete() {
            if let Some(cursor) = &meta.baseline_cursor {
                state.confirmed = Some(cursor.clone());
                state.bootstrap = None;
            }
            return;
        }
        if let (Some(id), Some(cursor)) = (&meta.bootstrap_id, &meta.baseline_cursor) {
            if event.event_type() == "session_history_refreshed" {
                state.confirmed = Some(cursor.clone());
                state.bootstrap = None;
                return;
            }
            let bit = match event.event_type() {
                "sync_session" => 1,
                "session_init" => 2,
                "context_stats" => 4,
                _ => 0,
            };
            if bit != 0 {
                let progress = state.bootstrap.get_or_insert_with(|| BootstrapProgress {
                    id: id.clone(),
                    cursor: cursor.clone(),
                    seen: 0,
                });
                if progress.id == *id {
                    progress.seen |= bit;
                    if progress.seen == 7 {
                        state.confirmed = Some(progress.cursor.clone());
                        state.bootstrap = None;
                    }
                }
                return;
            }
        }
        let Some(cursor) = &meta.cursor else { return };
        if state.confirmed.as_ref().is_none_or(|old| {
            old.epoch == cursor.epoch
                && old.session_id == cursor.session_id
                && cursor.generation == old.generation
                && cursor.seq == old.seq + 1
        }) {
            state.confirmed = Some(cursor.clone());
        }
    }

    #[cfg(test)]
    fn confirmed(&self, session_id: &str) -> Option<StreamCursor> {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .and_then(|state| state.confirmed.clone())
    }
}

#[derive(Clone)]
pub(super) struct SessionSubscriptions {
    http: GatewayApiClient,
    client_id: String,
    owned: Arc<Mutex<BTreeMap<String, Attachment>>>,
    cursors: CursorStore,
}

#[derive(PartialEq, Eq)]
enum Attachment {
    Unknown,
    Confirmed,
}

impl SessionSubscriptions {
    pub async fn subscribe(
        &self,
        id: &str,
        replay: Option<bool>,
    ) -> Result<(), Box<ApiClientError>> {
        self.owned
            .lock()
            .unwrap()
            .insert(id.to_owned(), Attachment::Unknown);
        draft_request(self.http.subscribe_with_replay(id, &self.client_id, replay)).await?;
        self.owned
            .lock()
            .unwrap()
            .insert(id.to_owned(), Attachment::Confirmed);
        Ok(())
    }

    async fn subscribe_recover(&self, id: &str, replay: bool) -> Result<(), Box<ApiClientError>> {
        self.owned
            .lock()
            .unwrap()
            .insert(id.to_owned(), Attachment::Unknown);
        let cursor = self
            .cursors
            .0
            .lock()
            .unwrap()
            .get(id)
            .and_then(|state| state.confirmed.clone());
        if let Some(cursor) = cursor {
            draft_request(
                self.http
                    .subscribe_after(id, &self.client_id, Some(replay), cursor),
            )
            .await?;
        } else if replay {
            draft_request(self.http.subscribe(id, &self.client_id)).await?;
        } else {
            draft_request(self.http.subscribe_live(id, &self.client_id)).await?;
        }
        self.owned
            .lock()
            .unwrap()
            .insert(id.to_owned(), Attachment::Confirmed);
        Ok(())
    }

    pub fn ack_event(&self, event: &WingEvent) {
        self.cursors.ack_event(event);
    }

    pub fn is_confirmed(&self, id: &str) -> bool {
        self.owned.lock().unwrap().get(id) == Some(&Attachment::Confirmed)
    }

    async fn unsubscribe(&self, id: &str) -> Result<(), Box<ApiClientError>> {
        // Keep ownership until the gateway confirms this route was removed.
        self.owned
            .lock()
            .unwrap()
            .insert(id.to_owned(), Attachment::Unknown);
        draft_request(self.http.unsubscribe(id, &self.client_id)).await?;
        self.owned.lock().unwrap().remove(id);
        Ok(())
    }

    /// Disable first-message sends while the connection's routes are being cleared.
    pub fn suspend(&self) {
        for attachment in self.owned.lock().unwrap().values_mut() {
            *attachment = Attachment::Unknown;
        }
    }

    /// Clear every confirmed or possible route. On failure, the owner must drop the WS.
    pub async fn clear(&self) -> Result<()> {
        self.suspend();
        let ids: Vec<_> = self.owned.lock().unwrap().keys().cloned().collect();
        let results = join_all(ids.iter().map(|id| async move {
            self.unsubscribe(id)
                .await
                .with_context(|| format!("unsubscribe {id}"))
        }))
        .await;
        results.into_iter().collect()
    }
}

/// Bound a composer operation independently of the shared HTTP client's budget.
pub(super) async fn draft_request<T>(
    request: impl Future<Output = Result<T, ApiClientError>>,
) -> Result<T, Box<ApiClientError>> {
    Ok(tokio::time::timeout(Duration::from_secs(8), request)
        .await
        .map_err(|_| ApiClientError::Connection("gateway request timed out".into()))??)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    Draft,
    Resumed(String),
    Missing,
    Archived,
}

impl Recovery {
    /// Announce the transition back to a draft.
    pub fn notice(&self) -> Option<Toast> {
        match self {
            Self::Archived => Some(Toast::warning(
                "Session is archived. Opened a draft.",
                Duration::from_secs(10),
            )),
            Self::Missing => Some(Toast::info(
                "Session unavailable. Opened a draft.",
                Duration::from_secs(4),
            )),
            Self::Draft | Self::Resumed(_) => None,
        }
    }
}

impl Transport {
    pub(super) fn cursor_store(&self) -> CursorStore {
        self.subscriptions.cursors.clone()
    }

    pub(crate) fn new(ws: GatewayClient, http: GatewayApiClient) -> Self {
        Self::new_with_cursors(ws, http, CursorStore::default())
    }

    pub(super) fn new_with_cursors(
        ws: GatewayClient,
        http: GatewayApiClient,
        cursors: CursorStore,
    ) -> Self {
        let client_id = ws.client_id().to_owned();
        let subscriptions = SessionSubscriptions {
            http: http.clone(),
            client_id: client_id.clone(),
            owned: Arc::default(),
            cursors,
        };
        Self {
            ws,
            http,
            client_id,
            subscriptions,
        }
    }

    /// Keep the old route until the new one succeeds. A failed unsubscribe
    /// remains in the ownership table for the next draft transition.
    pub async fn switch_session(
        &self,
        old_session_id: Option<&str>,
        new_session_id: &str,
    ) -> Result<()> {
        self.subscriptions
            .subscribe(new_session_id, None)
            .await
            .context("subscribe new session failed")?;
        if let Some(id) = old_session_id.filter(|id| *id != new_session_id)
            && let Err(error) = self.subscriptions.unsubscribe(id).await
        {
            tracing::warn!(session_id = id, "unsubscribe old session failed: {error}");
        }
        Ok(())
    }

    /// Restore a previous session and its subscription, or report why it is unavailable.
    pub async fn recover_session(&self, session_id: &str, replay: bool) -> Result<Recovery> {
        let response = match self.http.resume_session(session_id).await {
            Ok(response) => response,
            Err(error) if error.is_session_archived() => return Ok(Recovery::Archived),
            Err(error) if error.is_not_found() => return Ok(Recovery::Missing),
            Err(error) => return Err(error).context("resume failed during session recovery"),
        };
        self.subscriptions
            .subscribe_recover(&response.session_id, replay)
            .await
            .context("subscribe failed during session recovery")?;
        Ok(Recovery::Resumed(response.session_id))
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
/// Session recovery can retry on this connection after transient failures.
pub async fn connect_transport(endpoint: &GatewayEndpoint) -> Result<Transport> {
    connect_transport_with_cursors(endpoint, CursorStore::default()).await
}

pub(super) async fn connect_transport_with_cursors(
    endpoint: &GatewayEndpoint,
    cursors: CursorStore,
) -> Result<Transport> {
    let ws = GatewayClient::connect(&endpoint.ws_url, endpoint.api_key.as_deref())
        .await
        .context("WS connect failed")?;
    let http = GatewayApiClient::new(&endpoint.http_base, endpoint.api_key.as_deref())
        .context("failed to create HTTP client")?;
    Ok(Transport::new_with_cursors(ws, http, cursors))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor_event(seq: u64) -> WingEvent {
        serde_json::from_value(serde_json::json!({
            "type": "text",
            "created_at": "2026-01-01T00:00:00",
            "session_id": "s1",
            "request_id": "r1",
            "cursor": {
                "epoch": "e1",
                "session_id": "s1",
                "generation": 0,
                "seq": seq
            },
            "content": "text"
        }))
        .unwrap()
    }

    #[test]
    fn cursor_store_only_advances_contiguous_events() {
        let store = CursorStore::default();
        store.ack_event(&cursor_event(1));
        assert_eq!(store.confirmed("s1").unwrap().seq, 1);
        store.ack_event(&cursor_event(3));
        assert_eq!(store.confirmed("s1").unwrap().seq, 1);
        store.ack_event(&cursor_event(2));
        assert_eq!(store.confirmed("s1").unwrap().seq, 2);
    }

    #[test]
    fn recovery_complete_commits_high_water_cursor() {
        let store = CursorStore::default();
        let event: WingEvent = serde_json::from_value(serde_json::json!({
            "type": "session_init",
            "created_at": "2026-01-01T00:00:00",
            "session_id": "s1",
            "request_id": "r1",
            "recovery_complete": true,
            "baseline_cursor": {
                "epoch": "e1",
                "session_id": "s1",
                "generation": 2,
                "seq": 7
            }
        }))
        .unwrap();
        store.ack_event(&event);
        assert_eq!(store.confirmed("s1").unwrap().seq, 7);
        assert_eq!(store.confirmed("s1").unwrap().generation, 2);
    }

    #[test]
    fn recovery_notice_explains_the_transition_to_draft() {
        let notice = Recovery::Archived
            .notice()
            .expect("archived needs a notice");
        assert!(notice.message.contains("archived"));
        assert_eq!(notice.kind, crate::ui::toast::ToastKind::Warning);
        assert!(Recovery::Resumed("s1".into()).notice().is_none());
        assert!(Recovery::Missing.notice().is_some());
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
