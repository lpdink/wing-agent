use futures_util::StreamExt;

use crate::boundary::{CancellationToken, ErrorKind, Result};

use super::{HistoryRecord, message, str_field};
use super::{ObservedLog, error};

pub(in crate::session::owner) struct ForkHistory {
    pub(in crate::session::owner) records: Vec<HistoryRecord>,
    pub(in crate::session::owner) draft: String,
}

impl ObservedLog {
    /// Reads a confirmed physical prefix for the fork cut tests.
    pub(in crate::session::owner) async fn read_fork_history(
        &self,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<ForkHistory> {
        let _writer = self.writer.lock().await;
        let history = {
            let state = self.state()?;
            let state = state.lock().unwrap();
            state.require_open()?;
            state.history.clone()
        };
        if let Some(tracked) = &self.tracked {
            tracked.verify_physical(cancel).await?;
        }
        let cut = history.cut();
        let mut source = self.physical_records(cancel.child_token()).await?;
        let mut result = ForkHistory {
            records: Vec::new(),
            draft: String::new(),
        };
        let mut row = 0;
        while let Some(record) = source.next().await {
            let record = record?;
            row += 1;
            if cancel.is_cancelled() {
                return Err(error(
                    ErrorKind::Cancelled,
                    "fork history reading cancelled",
                ));
            }
            let Some(id) = str_field(&record, "uuid") else {
                continue;
            };
            let visible = history.visibility_at(cut, row, id);
            if id == target && target != "current" {
                if visible == Some(false) || str_field(&record, "role") == Some("event") {
                    break;
                }
                if visible == Some(true) {
                    result.draft = str_field(&message(&record), "content")
                        .unwrap_or_default()
                        .to_owned();
                }
                if let Some(tracked) = &self.tracked {
                    tracked.verify_physical(cancel).await?;
                }
                return Ok(result);
            }
            if visible == Some(true) {
                result.records.push(record);
            }
        }
        if target == "current" {
            if let Some(tracked) = &self.tracked {
                tracked.verify_physical(cancel).await?;
            }
            return Ok(result);
        }
        Err(error(
            ErrorKind::NotFound,
            "fork target is not a visible message",
        ))
    }
}
