use std::sync::Arc;

use chrono::{DateTime, Utc};
use rusqlite::params;
use serde::Deserialize;

use crate::boundary::{CancellationToken, Result};

use super::{Memory, analyzer, cancelled, request, schema, sql, unconfirmed};

/// Internal write capability created alongside the ordinary Memory port.
pub struct DreamMemory(pub(super) Arc<Memory>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::services) struct NoteText {
    pub summary: String,
    pub content: String,
}

impl NoteText {
    pub fn validate(&self) -> Result<()> {
        request::check_text("summary", &self.summary, Some(request::SUMMARY_LIMIT))?;
        request::check_text("content", &self.content, Some(request::CONTENT_LIMIT))
    }

    pub fn prepare(self) -> DreamNote {
        let terms = analyzer::index_text(Some(&self.summary), &self.content);
        DreamNote { text: self, terms }
    }
}

pub(in crate::services) struct DreamNote {
    text: NoteText,
    terms: (String, String),
}

pub(in crate::services) struct DreamOrigin {
    pub time: DateTime<Utc>,
    pub session_id: String,
    pub model_name: String,
    pub message_uuid: String,
    pub workspace: Option<String>,
}

impl DreamOrigin {
    pub fn validate(&self) -> Result<()> {
        if !request::session_id(&self.session_id) {
            return Err(request::invalid("Invalid origin session_id."));
        }
        request::check_text("model_name", &self.model_name, None)?;
        request::check_text("message_uuid", &self.message_uuid, None)?;
        if let Some(workspace) = &self.workspace {
            request::check_text("workspace", workspace, None)?;
        }
        Ok(())
    }
}

impl DreamMemory {
    pub(in crate::services) async fn create(
        &self,
        origin: Arc<DreamOrigin>,
        note: DreamNote,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let stop = cancel.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let task = self
            .0
            .admit(stop, "create_dream", true, move |db, cancel| {
                sql::transaction(db, true, |tx| {
                    if cancel.is_cancelled() {
                        return Err(cancelled());
                    }
                    schema::check_current(tx)?;
                    let id = tx
                        .query_row(
                            "INSERT INTO memory_documents (source, summary, content, ts, ts_us, \
                             session_id, workspace, model_name, message_uuid) \
                             VALUES ('dream', ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                            params![
                                note.text.summary,
                                note.text.content,
                                request::stamp(origin.time),
                                origin.time.timestamp_micros(),
                                origin.session_id,
                                origin.workspace,
                                origin.model_name,
                                origin.message_uuid,
                            ],
                            |row| row.get::<_, i64>(0),
                        )
                        .map_err(sql::sqlite)?;
                    sql::insert_terms(tx, id, &note.terms)
                })
            })
            .await?;
        task.await.map_err(|_| unconfirmed())?
    }
}
