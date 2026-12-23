use std::{
    fs::{self, File},
    path::Path,
    sync::Arc,
    time::SystemTime,
};

use crate::boundary::storage::StoredSession;
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{Capability, State, Store, append, disk};

#[derive(Clone)]
pub struct HistoryBoundary {
    cap: Capability,
    version: Version,
}

#[derive(Clone, Eq, PartialEq)]
enum Version {
    Absent,
    File {
        inode: String,
        size: u64,
        modified: SystemTime,
    },
    Memory(usize),
}

impl HistoryBoundary {
    pub fn confirmed_bytes(&self) -> Option<u64> {
        match self.version {
            Version::Absent => Some(0),
            Version::File { size, .. } => Some(size),
            Version::Memory(_) => None,
        }
    }

    pub(super) fn open_checked(&self, path: &Path) -> Result<File> {
        let history = path.join(disk::HISTORY);
        let expected = &self.version;
        if &logical_version(path)? != expected {
            return Err(changed());
        }
        let new = *expected == Version::Absent;
        if new {
            let captured = version_on_disk(path)?;
            let file = match captured {
                Version::Absent => match append::create_initial(path) {
                    Ok(file) => file,
                    Err(_) if version_on_disk(path)? != Version::Absent => return Err(changed()),
                    Err(error) => return Err(error),
                },
                Version::File { size: 0, .. } if append::initial_hidden(path)? => {
                    let file = disk::append_at(&history, false)?.ok_or_else(changed)?;
                    if version_for(&file.metadata().map_err(disk::io)?)? != captured {
                        return Err(changed());
                    }
                    file
                }
                _ => return Err(changed()),
            };
            let opened = version_for(&file.metadata().map_err(disk::io)?)?;
            if !matches!(opened, Version::File { size: 0, .. }) || version_on_disk(path)? != opened
            {
                return Err(changed());
            }
            return Ok(file);
        }
        let file = match disk::append_at(&history, false) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(changed()),
            Err(error) => return Err(error),
        };
        let opened = version_for(&file.metadata().map_err(disk::io)?)?;
        if &opened != expected || version_on_disk(path)? != opened {
            return Err(changed());
        }
        Ok(file)
    }

    pub(super) fn check_scope(&self, cap: &Capability) -> Result<()> {
        if self.cap.id == cap.id
            && self.cap.generation == cap.generation
            && self.cap.area == cap.area
            && Arc::ptr_eq(&self.cap.store.lanes, &cap.store.lanes)
            && !cap.staging
        {
            Ok(())
        } else {
            Err(changed())
        }
    }

    pub(super) fn check_memory(&self, state: &State) -> Result<()> {
        if self.version == Version::Memory(state.memory.log.len()) {
            Ok(())
        } else {
            Err(changed())
        }
    }
}

fn version_for(info: &fs::Metadata) -> Result<Version> {
    Ok(Version::File {
        inode: disk::entry_id(info),
        size: info.len(),
        modified: info.modified().map_err(disk::io)?,
    })
}

fn version_on_disk(path: &Path) -> Result<Version> {
    if let Some(file) = disk::regular(&path.join(disk::HISTORY), false)? {
        return version_for(&file.metadata().map_err(disk::io)?);
    }
    if disk::regular(&path.join(disk::GZIP), false)?.is_some() {
        return Err(changed());
    }
    Ok(Version::Absent)
}

fn logical_version(path: &Path) -> Result<Version> {
    if append::initial_hidden(path)? {
        Ok(Version::Absent)
    } else {
        version_on_disk(path)
    }
}

fn changed() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryChanged,
        "physical history differs from the append boundary",
    )
}

impl Store {
    pub async fn history_boundary(
        &self,
        entry: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<HistoryBoundary> {
        let cap = self.cap(entry)?;
        let scope = cap.clone();
        let version = cap
            .run(cancel, true, move |state, path| {
                check_available(state, path)?;
                match path {
                    Some(path) => version_on_disk(path),
                    None => Ok(Version::Memory(state.memory.log.len())),
                }
            })
            .await?;
        Ok(HistoryBoundary {
            cap: scope,
            version,
        })
    }

    pub async fn compare_and_append(
        &self,
        entry: &StoredSession,
        expected: &HistoryBoundary,
        records: Vec<Document>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let cap = self.cap(entry)?;
        expected.check_scope(&cap)?;
        let expected = expected.clone();
        let jobs = self.jobs.clone();
        let admission = jobs.charge_history(&records, cancel).await?;
        cap.run(cancel, true, move |state, path| {
            let _bytes = admission;
            check_available(state, path)?;
            if records.is_empty() {
                return Err(disk::invalid(
                    "compare-and-append requires a nonempty batch",
                ));
            }
            for record in &records {
                super::super::json::check_depth(record)?;
            }
            if let Some(path) = path {
                let bytes = disk::encode_history(&records, Some(jobs.append_bytes.clone()))?;
                let mut file = expected.open_checked(path)?;
                append::write_live(state, path, &records, bytes, &mut file)?;
            } else {
                expected.check_memory(state)?;
                state.memory.append(records, &jobs)?;
            }
            Ok(())
        })
        .await
    }
}

pub(super) fn check_available(state: &State, path: Option<&Path>) -> Result<()> {
    append::check_writable(state, path)?;
    if state.confirmed.is_some() {
        return Err(append::fenced("earlier history write requires recovery"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
