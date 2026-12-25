use std::sync::Arc;

use chrono::NaiveDate;
use rusqlite::{OptionalExtension, TransactionBehavior, named_params, params};
use tokio::sync::{Mutex, Notify};

use crate::boundary::{CancellationToken, Result, storage::Database};

use super::{cancelled, query, sql, sqlite_count};

const PAGE: i64 = 128;
const COLUMNS: &str = "day, session_id, provider, model, tool_name, llm_calls, tool_calls,
    tool_errors, user_messages, human_messages, prompt_tokens, completion_tokens, cached_tokens,
    llm_time_ms, tool_time_ms";
const MERGE: &str = "ON CONFLICT (day, session_id, provider, model, tool_name) DO UPDATE SET
    llm_calls = llm_calls + excluded.llm_calls, tool_calls = tool_calls + excluded.tool_calls,
    tool_errors = tool_errors + excluded.tool_errors, user_messages = user_messages + excluded.user_messages,
    human_messages = human_messages + excluded.human_messages, prompt_tokens = prompt_tokens + excluded.prompt_tokens,
    completion_tokens = completion_tokens + excluded.completion_tokens, cached_tokens = cached_tokens + excluded.cached_tokens,
    llm_time_ms = llm_time_ms + excluded.llm_time_ms, tool_time_ms = tool_time_ms + excluded.tool_time_ms";

fn insert(source: &str) -> String {
    format!("INSERT INTO usage_rollup ({COLUMNS}) {source} {MERGE}")
}

#[derive(Default)]
pub(super) struct Cell<'a> {
    pub day: NaiveDate,
    pub session_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub tool_name: &'a str,
    pub llm_calls: i64,
    pub tool_calls: i64,
    pub tool_errors: i64,
    pub user_messages: i64,
    pub human_messages: i64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub llm_time_ms: u64,
    pub tool_time_ms: u64,
}

pub(super) fn upsert_values() -> String {
    insert(
        "VALUES (:day, :sid, :provider, :model, :tool, :llm_calls, :tool_calls, :tool_errors,
        :messages, :humans, :prompt, :completion, :cached, :llm_time, :tool_time)",
    )
}

impl Cell<'_> {
    pub fn write(&self, statement: &mut rusqlite::Statement<'_>) -> rusqlite::Result<()> {
        let changed = statement.execute(named_params! {
            ":day": self.day.to_string(), ":sid": self.session_id, ":provider": self.provider,
            ":model": self.model, ":tool": self.tool_name, ":llm_calls": self.llm_calls,
            ":tool_calls": self.tool_calls, ":tool_errors": self.tool_errors,
            ":messages": self.user_messages, ":humans": self.human_messages,
            ":prompt": sqlite_count(self.prompt_tokens)?, ":completion": sqlite_count(self.completion_tokens)?,
            ":cached": sqlite_count(self.cached_tokens)?, ":llm_time": sqlite_count(self.llm_time_ms)?, ":tool_time": sqlite_count(self.tool_time_ms)?,
        })?;
        if changed != 1 {
            return Err(rusqlite::Error::StatementChangedRows(changed));
        }
        Ok(())
    }
}

pub(super) struct Source {
    pub table: &'static str,
    pub projection: &'static str,
    pub filter: &'static str,
}

pub(super) const SOURCES: [Source; 3] = [
    Source {
        table: "audit_llm_call",
        projection: "COALESCE(provider, ''), model, '', 1, 0, 0, 0, 0,
            prompt_tokens, completion_tokens, cached_tokens, COALESCE(duration_ms, 0), 0",
        filter: "",
    },
    Source {
        table: "audit_tool_call",
        projection: "'', '', tool_name, 0, 1, success = 0, 0, 0, 0, 0, 0, 0, COALESCE(duration_ms, 0)",
        filter: "",
    },
    Source {
        table: "audit_user_message",
        projection: "'', '', '', 0, 0, 0, 1, CASE WHEN sender_kind = 'user' THEN 1 ELSE 0 END, 0, 0, 0, 0, 0",
        filter: " AND tool_call_id IS NULL",
    },
];

pub(super) fn built(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT built FROM usage_rollup_meta WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        == Some(1))
}

#[derive(Default)]
enum Cursor {
    #[default]
    Clear,
    Replay([Option<i64>; SOURCES.len()]),
    Ready,
}

pub(super) struct Rollup {
    database: Arc<dyn Database>,
    cursor: Mutex<Cursor>,
    pub(super) requested: Notify,
}

impl Rollup {
    pub fn new(database: Arc<dyn Database>) -> Self {
        Self {
            database,
            cursor: Mutex::default(),
            requested: Notify::new(),
        }
    }

    pub(super) async fn rebuild(&self, cancel: &CancellationToken) -> Result<()> {
        let mut cursor = tokio::select! {
            biased;
            () = cancel.cancelled() => return cancelled(cancel),
            cursor = self.cursor.lock() => cursor,
        };
        let _work = crate::platform::default_executor::borrow(cancel).await?;
        while !self.advance_pages(&mut cursor, 16, cancel).await? {
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn advance(&self, budget: usize, cancel: &CancellationToken) -> Result<bool> {
        let Ok(mut cursor) = self.cursor.try_lock() else {
            return Ok(false);
        };
        self.advance_pages(&mut cursor, budget, cancel).await
    }

    /// Uses short, interruptible pages. Readers can use audit until the final built marker commits.
    async fn advance_pages(
        &self,
        cursor: &mut Cursor,
        budget: usize,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        for _ in 0..budget {
            cancelled(cancel)?;
            let prior = std::mem::take(cursor);
            let accepted = cancel.clone();
            *cursor = query(self.database.as_ref(), cancel, move |conn| {
                cancelled(&accepted)?;
                step(conn, prior)
            })
            .await?;
            if matches!(*cursor, Cursor::Ready) {
                return Ok(true);
            }
            tokio::task::yield_now().await;
        }
        Ok(false)
    }
}

fn step(conn: &mut rusqlite::Connection, cursor: Cursor) -> Result<Cursor> {
    if built(conn).map_err(sql)? {
        return Ok(Cursor::Ready);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let next = match cursor {
        Cursor::Clear | Cursor::Ready => {
            let deleted = tx
                .execute(
                    "DELETE FROM usage_rollup WHERE (day, session_id, provider, model, tool_name)
                IN (SELECT day, session_id, provider, model, tool_name FROM usage_rollup LIMIT ?)",
                    [PAGE],
                )
                .map_err(sql)?;
            if deleted == 0 {
                let remaining: bool = tx
                    .query_row("SELECT EXISTS(SELECT 1 FROM usage_rollup)", [], |row| {
                        row.get(0)
                    })
                    .map_err(sql)?;
                if remaining {
                    return Err(sql(rusqlite::Error::StatementChangedRows(deleted)));
                }
                Cursor::Replay(Default::default())
            } else {
                Cursor::Clear
            }
        }
        Cursor::Replay(mut offsets) => {
            let mut advanced = false;
            for (source, offset) in SOURCES.iter().zip(&mut offsets) {
                advanced |= replay(&tx, source, offset).map_err(sql)?;
            }
            if advanced {
                Cursor::Replay(offsets)
            } else {
                let changed = tx
                    .execute(
                        "INSERT OR REPLACE INTO usage_rollup_meta (id, built) VALUES (1, 1)",
                        [],
                    )
                    .map_err(sql)?;
                if changed != 1 || !built(&tx).map_err(sql)? {
                    return Err(sql(rusqlite::Error::StatementChangedRows(changed)));
                }
                Cursor::Ready
            }
        }
    };
    super::commit_write(tx)?;
    Ok(next)
}

fn replay(
    conn: &rusqlite::Connection,
    source: &Source,
    offset: &mut Option<i64>,
) -> rusqlite::Result<bool> {
    let Source {
        table,
        projection,
        filter,
    } = source;
    let bound = if offset.is_some() {
        "id > ?1"
    } else {
        "?1 IS NULL"
    };
    let end = conn.query_row(
        &format!(
            "SELECT MAX(id) FROM (SELECT id FROM {table}
        WHERE {bound} ORDER BY id LIMIT ?2)"
        ),
        params![*offset, PAGE],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    let Some(end) = end else {
        return Ok(false);
    };
    let statement = insert(&format!(
        "SELECT substr(ts, 1, 10), COALESCE(session_id, ''), {projection}
        FROM {table} WHERE {bound} AND id <= ?2{filter}"
    ));
    let expected = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {bound} AND id <= ?2{filter}"),
        params![*offset, end],
        |row| row.get::<_, i64>(0),
    )?;
    let changed = conn.execute(&statement, params![*offset, end])?;
    if changed as i64 != expected {
        return Err(rusqlite::Error::StatementChangedRows(changed));
    }
    *offset = Some(end);
    Ok(true)
}

pub(super) fn source_sql(built: bool, scope: &str) -> String {
    if built {
        return format!("SELECT {COLUMNS} FROM usage_rollup WHERE day BETWEEN ?1 AND ?2 {scope}");
    }
    let union = SOURCES
        .iter()
        .map(
            |Source {
                 table,
                 projection,
                 filter,
             }| {
                format!(
                    "SELECT substr(ts, 1, 10), COALESCE(session_id, ''), {projection} FROM {table}
         WHERE ts_ms BETWEEN ?4 AND ?5 AND substr(ts, 1, 10) BETWEEN ?1 AND ?2 {scope}{filter}"
                )
            },
        )
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    format!("WITH raw({COLUMNS}) AS ({union}) SELECT * FROM raw")
}
