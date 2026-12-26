CREATE TABLE audit_llm_call (
    id INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    ts TEXT NOT NULL,
    session_id TEXT,
    request_id TEXT,
    model TEXT NOT NULL,
    provider TEXT,
    prompt_tokens INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    cached_tokens INTEGER NOT NULL DEFAULT 0,
    first_chunk_rt_ms REAL,
    tokens_per_sec REAL,
    duration_ms INTEGER,
    stop_reason TEXT
);
CREATE INDEX idx_audit_llm_call_ts ON audit_llm_call(ts_ms);
CREATE INDEX idx_audit_llm_call_session ON audit_llm_call(session_id, ts_ms);

CREATE TABLE audit_tool_call (
    id INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    ts TEXT NOT NULL,
    session_id TEXT,
    request_id TEXT,
    tool_name TEXT NOT NULL,
    tool_call_id TEXT,
    success INTEGER NOT NULL,
    duration_ms INTEGER
);
CREATE INDEX idx_audit_tool_call_ts ON audit_tool_call(ts_ms);
CREATE INDEX idx_audit_tool_call_session ON audit_tool_call(session_id, ts_ms);

CREATE TABLE audit_compaction (
    id INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    ts TEXT NOT NULL,
    session_id TEXT NOT NULL,
    model TEXT,
    original_tokens INTEGER,
    compressed_tokens INTEGER
);
CREATE INDEX idx_audit_compaction_session ON audit_compaction(session_id, ts_ms);
