CREATE TABLE cache_call (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    ts TEXT NOT NULL,
    ts_ms INTEGER,
    fp TEXT NOT NULL,
    purpose TEXT NOT NULL,
    model TEXT NOT NULL,
    provider TEXT NOT NULL,
    prompt INTEGER NOT NULL,
    cached INTEGER NOT NULL,
    expected INTEGER,
    ref_fp TEXT,
    verdict TEXT NOT NULL,
    segment_count INTEGER NOT NULL,
    fork_kind TEXT,
    fork_index INTEGER,
    fork_label TEXT,
    fork_segments_affected INTEGER,
    fork_tokens_lost INTEGER,
    CHECK (
        (fork_kind IS NULL AND fork_index IS NULL AND fork_label IS NULL
         AND fork_segments_affected IS NULL)
        OR (fork_kind IS NOT NULL AND fork_index IS NOT NULL
            AND fork_label IS NOT NULL AND fork_segments_affected IS NOT NULL)
    )
);
CREATE INDEX idx_cache_call_session ON cache_call(session_id, id);

CREATE TABLE cache_segment (
    session_id TEXT NOT NULL,
    fp TEXT NOT NULL,
    idx INTEGER NOT NULL,
    label TEXT NOT NULL,
    sha TEXT NOT NULL,
    chars INTEGER NOT NULL,
    src_path TEXT,
    src_mtime TEXT,
    src_size INTEGER,
    PRIMARY KEY (session_id, fp, idx)
) WITHOUT ROWID;
