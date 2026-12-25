//! In-process contract between session ownership and its HTTP adapters.

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;

use crate::boundary::{
    CancellationToken, Document, Result, ResultStream,
    config::AgentOverrides,
    event::{ActivateSubscription, ConnectionKey, ConnectionRegistry, SocketSubscription},
    message::RequestContext,
    session::{SessionPort, SessionStatus, SessionSubscription},
};

#[derive(Default)]
pub struct CreateSession {
    pub template_name: Option<String>,
    pub workspace: Option<String>,
    pub agent: Option<AgentOverrides>,
    pub thinking: Option<bool>,
    pub backend: Option<String>,
    pub tags: Vec<String>,
    pub title: Option<String>,
    pub session_id: Option<String>,
    pub parent_session_id: Option<String>,
}

/// Persisted identity read back after creation, adoption, or hydration.
pub struct SessionIdentity {
    pub session_id: String,
    pub template_name: Option<String>,
    pub workspace: Option<String>,
    pub backend: String,
    pub parent_session_id: Option<String>,
    pub title: Option<String>,
}

#[derive(Default)]
pub struct SessionUpdate {
    pub model_id: Option<String>,
    pub agent: Option<String>,
    pub title: Option<String>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub yolo: Option<bool>,
    pub workspace: Option<String>,
    pub tools: Option<Vec<String>>,
}

pub struct SessionStatusView {
    pub session_id: String,
    pub status: SessionStatus,
    pub last_turn_end: Option<String>,
    pub last_turn_subtype: Option<String>,
}

#[derive(Default)]
pub struct SessionListFilter {
    /// None matches all states, while Some(empty) matches none.
    pub statuses: Option<Vec<SessionStatus>>,
    pub tags: Vec<String>,
    pub parent: Option<String>,
}

pub struct SessionListRow {
    pub id: String,
    /// BASE sorting timestamp in epoch seconds.
    pub sort_time: f64,
    /// BASE SessionInfo fields other than id. The HTTP adapter adds sort_time for watches.
    pub fields: Document,
}

#[derive(Clone)]
pub enum SessionListChange {
    Changed(String),
    ArchiveChanged,
    Reset,
}

pub struct SessionListWatch {
    /// Unfiltered, sorted live-area list, including cold sessions.
    pub rows: Vec<SessionListRow>,
    /// Invalidations starting at the snapshot cut. Drop unregisters the watch.
    pub changes: ResultStream<SessionListChange>,
}

#[async_trait]
pub trait SessionHttp: SessionPort {
    async fn subscribe_socket(
        &self,
        request: SessionSubscription,
        _key: ConnectionKey,
        _registry: Arc<dyn ConnectionRegistry>,
        _private_assistant: bool,
        cancel: CancellationToken,
    ) -> Result<(SocketSubscription, ActivateSubscription)> {
        let subscription = self.subscribe(request, cancel).await?;
        let events = Box::pin(subscription.events.map(|item| item.map(Into::into)));
        Ok((
            SocketSubscription {
                session_id: subscription.session_id,
                events,
            },
            Box::new(|| (None, None)),
        ))
    }

    async fn create(
        &self,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<SessionIdentity>;
    async fn resume(
        &self,
        session_id: &str,
        agent: Option<AgentOverrides>,
        cancel: &CancellationToken,
    ) -> Result<SessionIdentity>;
    /// Returns the child's canonical ID and the draft from the fork point.
    async fn fork(
        &self,
        source_session_id: &str,
        target_uuid: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<String>)>;
    /// Resolves a live-area ID for unbinding without hydrating an agent.
    async fn canonical_session_id(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>>;

    async fn get(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<crate::boundary::storage::HistoryRecord>;
    async fn info(&self, session_id: &str, cancel: &CancellationToken) -> Result<Document>;
    async fn status(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionStatusView>;
    async fn branches(&self, session_id: &str, cancel: &CancellationToken) -> Result<Document>;
    async fn cache(
        &self,
        session_id: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Document>;

    async fn list(
        &self,
        filter: SessionListFilter,
        cancel: &CancellationToken,
    ) -> Result<Vec<SessionListRow>>;
    fn list_configuration_current(&self) -> Result<bool> {
        Ok(true)
    }

    async fn watch_list(&self, cancel: CancellationToken) -> Result<SessionListWatch>;
    /// None means absent or invisible. Read failures remain errors.
    async fn list_row(
        &self,
        canonical_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>>;
    async fn list_archived(&self, cancel: &CancellationToken) -> Result<Vec<Document>>;

    async fn update(
        &self,
        context: RequestContext,
        update: SessionUpdate,
        cancel: &CancellationToken,
    ) -> Result<()>;
    async fn tag(
        &self,
        session_id: &str,
        add: Vec<String>,
        remove: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Document>;
    /// Returns whether a live owner was released, with the BASE detail.
    async fn release(&self, session_id: &str, cancel: &CancellationToken)
    -> Result<(bool, String)>;
    async fn rewind(
        &self,
        context: RequestContext,
        target_uuid: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>>;
    async fn set_archived(
        &self,
        session_id: &str,
        archived: bool,
        cancel: &CancellationToken,
    ) -> Result<Document>;
    /// Returns the original and compressed token counts.
    async fn compact(
        &self,
        context: RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Document>;
    async fn aside(
        &self,
        context: RequestContext,
        content: String,
        cancel: CancellationToken,
    ) -> Result<Document>;

    async fn aside_socket(
        &self,
        context: RequestContext,
        content: String,
        cancel: CancellationToken,
        _connections: Arc<dyn ConnectionRegistry>,
    ) -> Result<Document> {
        self.aside(context, content, cancel).await
    }
}
