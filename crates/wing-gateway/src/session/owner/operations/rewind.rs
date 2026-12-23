use std::sync::Arc;

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use tokio::sync::RwLock;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream, storage::HistoryLog,
};

use super::error;

pub(super) struct PreparedRewind {
    history: Arc<dyn HistoryLog>,
    pending: RwLock<Option<Document>>,
}

impl PreparedRewind {
    pub(super) fn new(history: Arc<dyn HistoryLog>, node: Document) -> Self {
        Self {
            history,
            pending: RwLock::new(Some(node)),
        }
    }

    pub(super) async fn commit(&self) -> Result<()> {
        let mut pending = self.pending.write().await;
        let node = pending.as_ref().expect("rewind committed once").clone();
        self.history
            .append(vec![node], &CancellationToken::new())
            .await?;
        pending.take();
        Ok(())
    }

    async fn require_committed(&self) -> Result<()> {
        if self.pending.read().await.is_some() {
            return Err(error(ErrorKind::Conflict, "rewind is not committed"));
        }
        Ok(())
    }
}

#[async_trait]
impl HistoryLog for PreparedRewind {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        let pending = self.pending.read().await;
        let records = self.history.records(cancel).await?;
        if let Some(node) = pending.as_ref() {
            Ok(Box::pin(records.chain(stream::iter([Ok(node.clone())]))))
        } else {
            Ok(records)
        }
    }

    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        self.require_committed().await?;
        self.history.append(records, cancel).await
    }

    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        self.history.read_aux(key, cancel).await
    }

    async fn write_aux(
        &self,
        key: &str,
        value: Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.require_committed().await?;
        self.history.write_aux(key, value, cancel).await
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.require_committed().await?;
        self.history.delete_aux(key, cancel).await
    }

    async fn seal(&self) -> Result<()> {
        self.require_committed().await?;
        self.history.seal().await
    }
}
