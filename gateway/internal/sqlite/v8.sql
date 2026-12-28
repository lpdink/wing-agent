CREATE TABLE usage_rollup (
    day               TEXT    NOT NULL,
    session_id        TEXT    NOT NULL DEFAULT '',
    provider          TEXT    NOT NULL DEFAULT '',
    model             TEXT    NOT NULL DEFAULT '',
    tool_name         TEXT    NOT NULL DEFAULT '',
    llm_calls         INTEGER NOT NULL DEFAULT 0,
    tool_calls        INTEGER NOT NULL DEFAULT 0,
    tool_errors       INTEGER NOT NULL DEFAULT 0,
    user_messages     INTEGER NOT NULL DEFAULT 0,
    human_messages    INTEGER NOT NULL DEFAULT 0,
    prompt_tokens     INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    cached_tokens     INTEGER NOT NULL DEFAULT 0,
    llm_time_ms       INTEGER NOT NULL DEFAULT 0,
    tool_time_ms      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, session_id, provider, model, tool_name)
) WITHOUT ROWID;

CREATE TABLE usage_rollup_meta (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    built INTEGER NOT NULL DEFAULT 0
);
