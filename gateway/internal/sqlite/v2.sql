CREATE TABLE wake_trigger (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('session','timer')),
    target_session_id TEXT NOT NULL,
    source_session_id TEXT,
    on_events TEXT NOT NULL DEFAULT 'done,ask',
    spec TEXT,
    next_fire_at_ms INTEGER,
    remaining_done INTEGER,
    prompt TEXT,
    state TEXT NOT NULL DEFAULT 'active',
    fire_count INTEGER NOT NULL DEFAULT 0,
    last_fire_at_ms INTEGER,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    created_by TEXT
);
CREATE INDEX idx_wake_source ON wake_trigger(source_session_id, state);
CREATE INDEX idx_wake_next ON wake_trigger(state, next_fire_at_ms);
