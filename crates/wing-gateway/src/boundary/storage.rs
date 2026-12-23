use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use super::{CancellationToken, Document, Result, ResultStream};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MediaRef {
    pub id: String,
    pub mime: String,
    pub bytes: i64,
    pub width: i64,
    pub height: i64,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug)]
pub struct FileRef {
    pub name: String,
    pub path: Option<PathBuf>,
    pub bytes: u64,
}

#[async_trait]
pub trait MediaReader: Send + Sync {
    async fn read(&self, id: &str, cancel: &CancellationToken) -> Result<Option<Bytes>>;
    async fn path(&self, id: &str, cancel: &CancellationToken) -> Result<Option<PathBuf>>;
}

/// A generation-bound capability. Writes validate the live generation at storage admission.
#[async_trait]
pub trait SessionFiles: MediaReader {
    async fn media_exists(&self, id: &str, cancel: &CancellationToken) -> Result<bool>;
    async fn write_media(&self, id: &str, bytes: Bytes, cancel: &CancellationToken) -> Result<()>;
    async fn write_file(
        &self,
        name: &str,
        bytes: Bytes,
        cancel: &CancellationToken,
    ) -> Result<FileRef>;
}

pub struct SpillReport {
    pub path: PathBuf,
    pub capped: bool,
}

#[async_trait]
pub trait SpillWriter: Send {
    /// Appends text up to the storage cap and leaves the caller free to keep draining output.
    async fn write(&mut self, text: &str, cancel: &CancellationToken) -> Result<()>;
    async fn finish(self: Box<Self>) -> Result<SpillReport>;
    async fn discard(self: Box<Self>) -> Result<()>;
}

#[async_trait]
pub trait SpillStore: Send + Sync {
    async fn open(&self, cancel: &CancellationToken) -> Result<Box<dyn SpillWriter>>;
}

/// Write-ahead input checkpoint retained only while a batch or earlier input is unresolved.
pub(crate) const INBOX_CHECKPOINT: &str = "owner_inbox";

#[async_trait]
pub trait HistoryLog: Send + Sync {
    /// Streams object records in disk order, with bounded read-ahead.
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>>;

    /// Acknowledges the entire batch at the backend's commit boundary.
    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()>;
    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>>;
    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()>;
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()>;

    /// Rejects future writes through this handle and waits for outstanding writes to settle.
    async fn seal(&self) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageArea {
    Live,
    Archived,
}

pub struct StoredSession {
    pub id: String,
    pub area: StorageArea,
    pub generation: u64,
}

pub struct ArchiveBudget {
    pub max_files: usize,
    pub source_bytes: u64,
}

impl Default for ArchiveBudget {
    fn default() -> Self {
        Self {
            max_files: 256,
            source_bytes: 256 * 1024 * 1024,
        }
    }
}

impl ArchiveBudget {
    /// The byte budget is checked before starting each archive file.
    pub fn allows_next(&self, committed_files: usize, committed_source_bytes: u64) -> bool {
        committed_files < self.max_files && committed_source_bytes < self.source_bytes
    }
}

pub struct StoredSummary {
    pub session: StoredSession,
    pub metadata: Document,
    pub first_user_message: Option<String>,
}

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<StoredSession>>;
    async fn claim(&self, id: &str, cancel: &CancellationToken) -> Result<StoredSession>;
    async fn metadata(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>>;
    async fn save_metadata(
        &self,
        session: &StoredSession,
        data: Document,
        cancel: &CancellationToken,
    ) -> Result<()>;
    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>>;
    async fn open_log(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>>;
    async fn files(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn SessionFiles>>;
    async fn archive(&self, id: &str, cancel: &CancellationToken) -> Result<()>;
    async fn restore(&self, id: &str, cancel: &CancellationToken) -> Result<()>;
    async fn compress_archived(
        &self,
        budget: ArchiveBudget,
        cancel: &CancellationToken,
    ) -> Result<usize>;
}

pub struct HistoryCheckpoint {
    pub offset: u64,
    pub prefix: Option<Vec<u8>>,
    pub version: Option<String>,
    pub lineage: Option<String>,
}

pub struct HistoryVersion {
    pub key: String,
    pub lineage: Option<String>,
    pub upper: Option<u64>,
    pub compressed: bool,
}

pub struct HistoryLine {
    pub end: u64,
    pub prefix: Vec<u8>,
    pub record: Option<Document>,
    pub blank: bool,
}

pub struct HistoryBatch {
    pub lines: Vec<HistoryLine>,
    pub eof: bool,
    pub partial: bool,
    pub damaged_tail: bool,
}

#[async_trait]
pub trait HistoryReader: Send {
    fn version(&self) -> &HistoryVersion;
    fn resume(&mut self, checkpoint: HistoryCheckpoint);
    /// True once the checkpoint has been verified and the cursor is still at the offset.
    fn at_offset(&self, offset: u64) -> bool;

    async fn read(
        &mut self,
        max_bytes: usize,
        max_lines: usize,
        cancel: &CancellationToken,
    ) -> Result<HistoryBatch>;
}

/// Read-only scanning for indexing. Never hydrates a session or opens a write handle.
#[async_trait]
pub trait HistorySource: Send + Sync {
    async fn directory_version(
        &self,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<String>>;
    async fn sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<String>>;
    async fn open_reader(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn HistoryReader>>>;
}

pub type SqliteJob = Box<dyn FnOnce(&mut rusqlite::Connection) -> Result<()> + Send>;

#[async_trait]
pub trait Database: Send + Sync {
    /// Reports owner readiness without submitting SQL. Lazy ports may have no known state.
    fn readiness(&self) -> Option<bool> {
        None
    }

    /// Runs one accepted job on the connection owner and returns the job's outcome.
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_budget_stops_at_either_base_limit() {
        let budget = ArchiveBudget::default();
        assert!(budget.allows_next(255, 256 * 1024 * 1024 - 1));
        assert!(!budget.allows_next(256, 0));
        assert!(!budget.allows_next(1, 256 * 1024 * 1024));
    }
}
