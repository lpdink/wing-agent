use futures_util::StreamExt;
use tokio::sync::OwnedSemaphorePermit;

use crate::boundary::{CancellationToken, Document, ErrorKind, Result};

use super::{ObservedLog, error, message, str_field, topology::merge};

pub(in crate::session::owner) struct ForkHistory {
    pub(in crate::session::owner) records: Vec<Document>,
    pub(in crate::session::owner) draft: String,
    pub(in crate::session::owner) _budget: Option<OwnedSemaphorePermit>,
}

impl ObservedLog {
    /// Called with the SID gate and a fork slot. The returned lease covers remapping and staging.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "C connects this fork path after owner integration"
        )
    )]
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
        let mut source = self.physical_records(cancel.child_token()).await?;
        let mut result = ForkHistory {
            records: Vec::new(),
            draft: String::new(),
            _budget: None,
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
            let visible = history.visibility_at(row, id);
            if id == target && target != "current" {
                if visible == Some(false) || str_field(&record, "role") == Some("event") {
                    break;
                }
                if visible == Some(true) {
                    let budget = history.reserve_fork(&result._budget, &record)?;
                    merge(&mut result._budget, budget);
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
                let budget = history.reserve_fork(&result._budget, &record)?;
                merge(&mut result._budget, budget);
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

    /// Called before C derives a rewind node. A rejected or absent target cannot be materialized.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "C connects this rewind path after owner integration"
        )
    )]
    pub(in crate::session::owner) async fn load_rewind_payloads(
        &self,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _writer = self.writer.lock().await;
        let history = {
            let state = self.state()?;
            let state = state.lock().unwrap();
            state.require_open()?;
            state.history.clone()
        };
        if history.needs_payloads(Some(target)) {
            if let Some(tracked) = &self.tracked {
                tracked.verify_physical(cancel).await?;
            }
            let records = self.physical_records(cancel.child_token()).await?;
            history.restore_payloads(Some(target), records).await?;
            if let Some(tracked) = &self.tracked {
                tracked.verify_physical(cancel).await?;
            }
        }
        if history.get(target).is_none() {
            return Err(error(ErrorKind::NotFound, "rewind target is not visible"));
        }
        Ok(())
    }
}
