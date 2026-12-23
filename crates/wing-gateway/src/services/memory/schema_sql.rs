//! Canonical SQLite definitions from BASE `wing.memory.sqlite`.

pub(super) const INDEX_VERSION: i64 = 0x010f0000;
pub(super) const TRACE_PROJECTION: i64 = 1;

pub(super) const SCHEMA: &[(&str, &str, &str)] = &[
    (
        "memory_documents",
        "table",
        r#"CREATE TABLE memory_documents (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    source TEXT NOT NULL CHECK (source IN ('explicit', 'dream', 'trace')),
    content TEXT NOT NULL,
    summary TEXT CHECK ((source = 'trace') = (summary IS NULL)),
    ts TEXT,
    ts_us INTEGER,
    updated_at TEXT,
    session_id TEXT,
    workspace TEXT,
    model_name TEXT,
    message_uuid TEXT,
    history_root TEXT,
    segment INTEGER,
    CHECK (CASE WHEN source = 'trace' THEN
        history_root IS NOT NULL AND session_id IS NOT NULL AND message_uuid IS NOT NULL
        AND typeof(segment) = 'integer' AND segment > 0 AND updated_at IS NULL
        ELSE history_root IS NULL AND segment IS NULL AND ts IS NOT NULL AND ts_us IS NOT NULL
    END)
)"#,
    ),
    (
        "memory_fts",
        "table",
        r#"CREATE VIRTUAL TABLE memory_fts USING fts5(exact, words, content='')"#,
    ),
    (
        "memory_metadata",
        "table",
        r#"CREATE TABLE memory_metadata (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    trace_projection INTEGER NOT NULL CHECK (typeof(trace_projection) = 'integer' AND trace_projection > 0)
)"#,
    ),
    (
        "trace_cursors",
        "table",
        r#"CREATE TABLE trace_cursors (
    root TEXT NOT NULL CHECK (root <> ''), session_id TEXT NOT NULL,
    offset INTEGER NOT NULL, prefix BLOB, version TEXT, lineage TEXT,
    settled INTEGER NOT NULL, paused INTEGER NOT NULL, rejected_version TEXT,
    bad INTEGER NOT NULL, unmatched INTEGER NOT NULL,
    model_known INTEGER NOT NULL, model_total INTEGER NOT NULL,
    workspace_known INTEGER NOT NULL, workspace_total INTEGER NOT NULL,
    pending_offset INTEGER NOT NULL DEFAULT 0 CHECK (typeof(pending_offset) = 'integer' AND pending_offset >= 0),
    pending_prefix BLOB,
    CHECK ((pending_offset = 0 AND pending_prefix IS NULL) OR
           (pending_offset > 0 AND typeof(pending_prefix) = 'blob')),
    PRIMARY KEY (root, session_id)
) WITHOUT ROWID"#,
    ),
    (
        "trace_cursor_paused",
        "index",
        r#"CREATE INDEX trace_cursor_paused
ON trace_cursors (root, session_id) WHERE paused = 1"#,
    ),
    (
        "memory_trace_origin",
        "index",
        r#"CREATE UNIQUE INDEX memory_trace_origin
ON memory_documents (history_root, session_id, message_uuid, segment) WHERE source = 'trace'"#,
    ),
    (
        "memory_document_time",
        "index",
        r#"CREATE INDEX memory_document_time ON memory_documents (ts_us)"#,
    ),
    (
        "memory_document_session",
        "index",
        r#"CREATE INDEX memory_document_session
ON memory_documents (session_id, ts_us)"#,
    ),
    (
        "memory_document_workspace",
        "index",
        r#"CREATE INDEX memory_document_workspace
ON memory_documents (workspace, ts_us)"#,
    ),
    (
        "memory_document_source",
        "index",
        r#"CREATE INDEX memory_document_source
ON memory_documents (source, ts_us)"#,
    ),
    (
        "memory_document_rank",
        "index",
        r#"CREATE INDEX memory_document_rank
ON memory_documents (id, source, ts_us, session_id, workspace)"#,
    ),
];

// FTS5 shadow definitions emitted by BASE SQLite for the contentless index.
pub(super) const FTS_SHADOWS: &[(&str, &str, &str)] = &[
    (
        "memory_fts_data",
        "table",
        "CREATE TABLE 'memory_fts_data'(id INTEGER PRIMARY KEY, block BLOB)",
    ),
    (
        "memory_fts_idx",
        "table",
        "CREATE TABLE 'memory_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
    ),
    (
        "memory_fts_docsize",
        "table",
        "CREATE TABLE 'memory_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)",
    ),
    (
        "memory_fts_config",
        "table",
        "CREATE TABLE 'memory_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID",
    ),
];
