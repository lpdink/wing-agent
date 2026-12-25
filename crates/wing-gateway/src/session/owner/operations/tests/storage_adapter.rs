use super::*;
use crate::boundary::{
    ResultStream,
    storage::{SessionFiles, StoredSummary},
};

pub(super) struct TestStore(
    pub(super) Arc<dyn SessionStore>,
    pub(super) Arc<std::sync::atomic::AtomicU8>,
);

#[async_trait]
impl SessionStore for TestStore {
    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<StoredSession>> {
        if self
            .1
            .compare_exchange(2, 3, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Err(error(
                ErrorKind::Overloaded,
                "post-archive read temporarily unavailable",
            ));
        }
        self.0.resolve(id, cancel).await
    }
    async fn claim(&self, id: &str, cancel: &CancellationToken) -> Result<StoredSession> {
        self.0.claim(id, cancel).await
    }
    async fn metadata(
        &self,
        entry: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>> {
        self.0.metadata(entry, cancel).await
    }
    async fn save_metadata(
        &self,
        entry: &StoredSession,
        data: Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self
            .1
            .compare_exchange(5, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Err(error(
                ErrorKind::Unavailable,
                "metadata write rejected before commit",
            ));
        }
        self.0.save_metadata(entry, data, cancel).await?;
        if self
            .1
            .compare_exchange(4, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "metadata commit acknowledgement lost",
            ));
        }
        Ok(())
    }
    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        self.0.summaries(area, cancel).await
    }
    async fn open_log(
        &self,
        entry: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>> {
        let log = self.0.open_log(entry, cancel).await?;
        Ok(Arc::new(TestLog {
            log,
            fault: self.1.clone(),
        }))
    }
    async fn files(
        &self,
        entry: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn SessionFiles>> {
        self.0.files(entry, cancel).await
    }
    async fn archive(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        self.0.archive(id, cancel).await?;
        let _ = self
            .1
            .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire);
        Ok(())
    }
    async fn restore(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        self.0.restore(id, cancel).await?;
        if self
            .1
            .compare_exchange(6, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "restore acknowledgement lost",
            ));
        }
        Ok(())
    }
    async fn compress_archived(
        &self,
        budget: ArchiveBudget,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.0.compress_archived(budget, cancel).await
    }
}

struct TestLog {
    log: Arc<dyn HistoryLog>,
    fault: Arc<std::sync::atomic::AtomicU8>,
}

#[async_trait]
impl HistoryLog for TestLog {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        self.log.records(cancel).await
    }
    async fn append_records(
        &self,
        records: Vec<crate::boundary::storage::HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.log.append_records(records, cancel).await?;
        if self
            .fault
            .compare_exchange(7, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "history batch acknowledgement lost",
            ));
        }
        Ok(())
    }
    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        self.log.read_aux(key, cancel).await
    }
    async fn write_aux_owned(
        &self,
        key: &str,
        doc: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.log.write_aux_owned(key, doc, cancel).await
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.log.delete_aux(key, cancel).await
    }
    async fn seal(&self) -> Result<()> {
        self.log.seal().await
    }
}
