ALTER TABLE cache_call ADD COLUMN fork_sha_before TEXT;
ALTER TABLE cache_call ADD COLUMN fork_sha_after TEXT;
ALTER TABLE cache_call ADD COLUMN fork_ref_ts TEXT;
ALTER TABLE cache_call ADD COLUMN fork_src_path TEXT;
ALTER TABLE cache_call ADD COLUMN fork_src_mtime TEXT;
ALTER TABLE cache_call ADD COLUMN fork_src_size INTEGER;

DELETE FROM cache_call;
DROP TABLE cache_segment;

CREATE TABLE cache_head (
    session_id TEXT PRIMARY KEY,
    fp TEXT NOT NULL,
    segments BLOB NOT NULL
) WITHOUT ROWID;
