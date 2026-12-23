use super::*;
use crate::boundary::{
    ResultStream,
    storage::{SessionFiles, StoredSummary},
};

pub(super) struct TestStore(
    pub(super) Arc<dyn SessionStore>,
    pub(super) Arc<std::sync::atomic::AtomicU8>,
);

struct TestLog(Arc<dyn HistoryLog>);

fn aux_key(key: &str) -> &str {
    // The frozen owner passes a filename, while S2 accepts a key and adds the extension.
    key.strip_suffix(".json").unwrap_or(key)
}

#[async_trait]
impl HistoryLog for TestLog {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        self.0.records(cancel).await
    }
    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        self.0.append(records, cancel).await
    }
    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        self.0.read_aux(aux_key(key), cancel).await
    }
    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()> {
        self.0.write_aux(aux_key(key), data, cancel).await
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.0.delete_aux(aux_key(key), cancel).await
    }
    async fn seal(&self) -> Result<()> {
        self.0.seal().await
    }
}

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
        self.0.save_metadata(entry, data, cancel).await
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
        Ok(Arc::new(TestLog(self.0.open_log(entry, cancel).await?)))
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
        self.0.restore(id, cancel).await
    }
    async fn compress_archived(
        &self,
        budget: ArchiveBudget,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.0.compress_archived(budget, cancel).await
    }
}
