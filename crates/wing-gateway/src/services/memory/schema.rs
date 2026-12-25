use rusqlite::{Connection, OptionalExtension, params};

use crate::boundary::Result;

use super::{
    analyzer::index_text,
    schema_sql::{FTS_SHADOWS, INDEX_VERSION, SCHEMA, TRACE_PROJECTION},
    sql::{insert_terms, sqlite, transaction},
    {Memory, schema_error, unavailable},
};

const REBUILD_BATCH: i64 = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Versions {
    index: i64,
    trace: i64,
}

const CURRENT: Versions = Versions {
    index: INDEX_VERSION,
    trace: TRACE_PROJECTION,
};

fn versions(db: &Connection) -> Result<Versions> {
    let index = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sqlite)?;
    let trace = db
        .query_row(
            "SELECT trace_projection FROM memory_metadata WHERE id = 1 AND typeof(trace_projection) = 'integer'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite)?
        .ok_or_else(schema_error)?;
    Ok(Versions { index, trace })
}

pub(super) fn check_current(db: &Connection) -> Result<()> {
    if versions(db)? != CURRENT {
        return Err(schema_error());
    }
    Ok(())
}

fn inspect(db: &Connection) -> Result<Option<Versions>> {
    let count: i64 = db
        .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
        .map_err(sqlite)?;
    if count == 0 {
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sqlite)?;
        return if version == 0 {
            Ok(None)
        } else {
            Err(schema_error())
        };
    }
    let has_trigger: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'trigger' AND
        (lower(tbl_name) IN ('memory_documents', 'memory_fts', 'memory_metadata', 'trace_cursors')
        OR lower(tbl_name) GLOB 'memory_fts_*'))",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite)?;
    if has_trigger {
        return Err(schema_error());
    }
    let mut statement = db
        .prepare("SELECT type, sql FROM sqlite_schema WHERE name = ?")
        .map_err(sqlite)?;
    for &(name, kind, expected) in SCHEMA.iter().chain(FTS_SHADOWS) {
        let definition = statement
            .query_row([name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .optional()
            .map_err(sqlite)?;
        if !definition.is_some_and(|(actual_kind, sql)| {
            actual_kind == kind && sql.as_deref() == Some(expected)
        }) {
            return Err(schema_error());
        }
    }
    let version = versions(db)?;
    if version.index < 0
        || (version.index >> 24) > (INDEX_VERSION >> 24)
        || version.trace != TRACE_PROJECTION
    {
        return Err(schema_error());
    }
    Ok(Some(version))
}

const REBUILDING: Versions = Versions {
    index: 0,
    trace: TRACE_PROJECTION,
};

fn prepare(db: &mut Connection) -> Result<bool> {
    let previous = transaction(db, false, inspect)?;
    let journal: String = db
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(sqlite)?;
    if journal != "wal" {
        let journal: String = db
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .map_err(sqlite)?;
        if journal != "wal" {
            return Err(unavailable());
        }
    }
    if previous == Some(CURRENT) {
        return Ok(false);
    }
    transaction(db, true, |tx| match inspect(tx)? {
        Some(CURRENT) => Ok(false),
        Some(_) => {
            tx.execute(
                "INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')",
                [],
            )
            .map_err(sqlite)?;
            // Publish the dirty marker with the reset so every BASE runtime rebuilds after interruption.
            tx.pragma_update(None, "user_version", REBUILDING.index)
                .map_err(sqlite)?;
            Ok(true)
        }
        None => {
            for &(_, _, definition) in SCHEMA {
                tx.execute(definition, []).map_err(sqlite)?;
            }
            tx.execute(
                "INSERT INTO memory_metadata (id, trace_projection) VALUES (1, ?)",
                [TRACE_PROJECTION],
            )
            .map_err(sqlite)?;
            tx.pragma_update(None, "user_version", INDEX_VERSION)
                .map_err(sqlite)?;
            Ok(false)
        }
    })
}

fn rebuild(db: &mut Connection, after: i64) -> Result<Option<i64>> {
    transaction(db, true, |tx| {
        if versions(tx)? != REBUILDING {
            return Err(schema_error());
        }
        let mut statement = tx.prepare(
            "SELECT id, summary, content FROM memory_documents WHERE id > ? ORDER BY id LIMIT ?",
        ).map_err(sqlite)?;
        let mut rows = statement
            .query(params![after, REBUILD_BATCH])
            .map_err(sqlite)?;
        let mut last = None;
        while let Some(row) = rows.next().map_err(sqlite)? {
            let id: i64 = row.get(0).map_err(sqlite)?;
            let summary: Option<String> = row.get(1).map_err(sqlite)?;
            let content: String = row.get(2).map_err(sqlite)?;
            let terms = index_text(summary.as_deref(), &content);
            insert_terms(tx, id, &terms)?;
            last = Some(id);
        }
        if last.is_none() {
            tx.pragma_update(None, "user_version", INDEX_VERSION)
                .map_err(sqlite)?;
        }
        Ok(last)
    })
}

pub(super) async fn initialize(
    memory: &Memory,
    cancel: &crate::boundary::CancellationToken,
) -> Result<()> {
    if !memory.execute(cancel, true, prepare).await? {
        return Ok(());
    }
    let mut cursor = 0;
    while let Some(last) = memory
        .execute(cancel, true, move |db| rebuild(db, cursor))
        .await?
    {
        cursor = last;
    }
    Ok(())
}
