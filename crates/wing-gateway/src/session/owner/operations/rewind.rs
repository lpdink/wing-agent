use crate::boundary::{json::OwnedDocument, storage::HistoryRecord};
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use tokio::sync::RwLock;

use crate::boundary::{CancellationToken, ErrorKind, Result, ResultStream, storage::HistoryLog};

use super::error;

pub(super) struct PreparedRewind {
    history: Arc<dyn HistoryLog>,
    pending: RwLock<Option<Preparation>>,
}

struct Preparation {
    node: HistoryRecord,
    aux: Vec<(String, Option<OwnedDocument>)>,
}

pub(super) struct RewindCleanup {
    history: Arc<dyn HistoryLog>,
    aux: Vec<(String, Option<OwnedDocument>)>,
}

impl RewindCleanup {
    pub(super) async fn finish(self) -> Result<()> {
        let commit = CancellationToken::new();
        for (key, data) in self.aux {
            let result = match data {
                Some(data) => self.history.write_aux_owned(&key, data, &commit).await,
                None => match self.history.delete_aux(&key, &commit).await {
                    Err(_) if key == "pending_compact" => {
                        let discarded = super::object(serde_json::json!({"discarded":"rewind"}));
                        self.history.write_aux(&key, discarded, &commit).await
                    }
                    result => result,
                },
            };
            if let Err(error) = result {
                let discarded = super::object(serde_json::json!({"discarded":"rewind"}));
                if let Err(guard) = self
                    .history
                    .write_aux("pending_compact_write", discarded, &commit)
                    .await
                {
                    tracing::warn!(%guard, "could not persist compaction guard after rewind cleanup failure");
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

impl PreparedRewind {
    pub(super) fn new(history: Arc<dyn HistoryLog>, node: HistoryRecord) -> Self {
        Self {
            history,
            pending: RwLock::new(Some(Preparation {
                node,
                aux: Vec::new(),
            })),
        }
    }

    pub(super) async fn commit(&self) -> Result<RewindCleanup> {
        let mut pending = self.pending.write().await;
        let preparation = pending.as_ref().expect("rewind committed once");
        self.history
            .append_records(vec![preparation.node.clone()], &CancellationToken::new())
            .await?;
        Ok(RewindCleanup {
            history: self.history.clone(),
            aux: pending.take().unwrap().aux,
        })
    }

    async fn defer_aux(&self, key: &str, data: Option<&OwnedDocument>) -> Result<bool> {
        let mut pending = self.pending.write().await;
        let Some(preparation) = pending.as_mut() else {
            return Ok(false);
        };
        if !matches!(key, "pending_compact" | "pending_compact_write") {
            return Err(error(ErrorKind::Conflict, "rewind is not committed"));
        }
        preparation.aux.push((key.to_owned(), data.cloned()));
        Ok(true)
    }

    async fn records_with_tip(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<HistoryRecord>> {
        let pending = self.pending.read().await;
        let records = self.history.records(cancel).await?;
        if let Some(preparation) = pending.as_ref() {
            Ok(Box::pin(
                records.chain(stream::iter([Ok(preparation.node.clone())])),
            ))
        } else {
            Ok(records)
        }
    }

    async fn aux_with_pending_writes(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<OwnedDocument>> {
        let pending = self.pending.read().await;
        if let Some(preparation) = pending.as_ref()
            && let Some((_, data)) = preparation.aux.iter().rev().find(|(entry, _)| entry == key)
        {
            return Ok(data.clone());
        }
        self.history.read_aux(key, cancel).await
    }

    async fn update_aux(
        &self,
        key: &str,
        value: Option<OwnedDocument>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self.defer_aux(key, value.as_ref()).await? {
            return Ok(());
        }
        match value {
            Some(value) => self.history.write_aux_owned(key, value, cancel).await,
            None => self.history.delete_aux(key, cancel).await,
        }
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
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<HistoryRecord>> {
        self.records_with_tip(cancel).await
    }

    async fn append_records(
        &self,
        records: Vec<HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.require_committed().await?;
        self.history.append_records(records, cancel).await
    }

    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<OwnedDocument>> {
        self.aux_with_pending_writes(key, cancel).await
    }

    async fn write_aux_owned(
        &self,
        key: &str,
        value: OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.update_aux(key, Some(value), cancel).await
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.update_aux(key, None, cancel).await
    }

    async fn seal(&self) -> Result<()> {
        self.require_committed().await?;
        self.history.seal().await
    }
}
