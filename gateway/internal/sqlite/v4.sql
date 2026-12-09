CREATE TABLE audit_user_message (
    id INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    ts TEXT NOT NULL,
    session_id TEXT NOT NULL
);
CREATE INDEX idx_audit_user_message_ts ON audit_user_message(ts_ms);
CREATE INDEX idx_audit_user_message_session ON audit_user_message(session_id, ts_ms);

CREATE TABLE session_catalog (
    session_id TEXT PRIMARY KEY,
    created_at_ms INTEGER NOT NULL,
    created_ts TEXT NOT NULL,
    created_source TEXT NOT NULL,
    parent_session_id TEXT,
    forked_from TEXT,
    workspace TEXT,
    template_name TEXT,
    model_id TEXT
);
CREATE INDEX idx_session_catalog_parent ON session_catalog(parent_session_id);
CREATE INDEX idx_session_catalog_created ON session_catalog(created_at_ms);
