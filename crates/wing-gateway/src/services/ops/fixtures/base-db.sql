BEGIN TRANSACTION;
CREATE TABLE audit_compaction (
            id INTEGER PRIMARY KEY,
            ts_ms INTEGER NOT NULL,
            ts TEXT NOT NULL,
            session_id TEXT NOT NULL,
            model TEXT,
            original_tokens INTEGER,
            compressed_tokens INTEGER
        );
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
INSERT INTO "audit_llm_call" VALUES(1,1769918706654,'2026-02-01T04:05:06.654321','root','request','model-one','provider-one',20,3,2,10.5,12.5,31,NULL);
INSERT INTO "audit_llm_call" VALUES(2,1769918706654,'2026-02-01T04:05:06.654321','child','request','model-two','provider-one',105,3,2,10.5,12.5,31,NULL);
INSERT INTO "audit_llm_call" VALUES(3,1770005106654,'2026-02-02T04:05:06.654321',NULL,'request','','provider-one',6,3,2,10.5,12.5,31,NULL);
INSERT INTO "audit_llm_call" VALUES(4,1770005106654,'2026-02-02T04:05:06.654321','root','request','model-two','provider-one',7,3,2,10.5,12.5,31,NULL);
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
INSERT INTO "audit_tool_call" VALUES(1,1769918706654,'2026-02-01T04:05:06.654321','child','request','Bash','tool-1',0,5);
INSERT INTO "audit_tool_call" VALUES(2,1769918706654,'2026-02-01T04:05:06.654321','root','request','Read','tool-1',1,9);
CREATE TABLE audit_user_message (
            id INTEGER PRIMARY KEY,
            ts_ms INTEGER NOT NULL,
            ts TEXT NOT NULL,
            session_id TEXT NOT NULL
        , origin_session_id TEXT, sender_kind TEXT, tool_call_id TEXT);
INSERT INTO "audit_user_message" VALUES(1,1769918706654,'2026-02-01T04:05:06.654321','root',NULL,'user',NULL);
INSERT INTO "audit_user_message" VALUES(2,1769918706654,'2026-02-01T04:05:06.654321','child','root','agent',NULL);
INSERT INTO "audit_user_message" VALUES(3,1769918706654,'2026-02-01T04:05:06.654321','child',NULL,'user','ask-1');
INSERT INTO "audit_user_message" VALUES(4,1769918706654,'2026-02-01T04:05:06.654321','root',NULL,NULL,NULL);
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
            -- 该调用前缀的段数（= 它那份段列表的长度）。前缀比较的边界：比本次
            -- 更长的候选连指纹都不必算。
            segment_count INTEGER NOT NULL,
            fork_kind TEXT,
            fork_index INTEGER,
            fork_label TEXT,
            fork_segments_affected INTEGER,
            fork_tokens_lost INTEGER, fork_sha_before TEXT, fork_sha_after TEXT, fork_ref_ts TEXT, fork_src_path TEXT, fork_src_mtime TEXT, fork_src_size INTEGER,
            CHECK (
                (fork_kind IS NULL AND fork_index IS NULL AND fork_label IS NULL
                 AND fork_segments_affected IS NULL)
                OR (fork_kind IS NOT NULL AND fork_index IS NOT NULL
                    AND fork_label IS NOT NULL AND fork_segments_affected IS NOT NULL)
            )
        );
CREATE TABLE cache_head (
            session_id TEXT PRIMARY KEY,
            fp TEXT NOT NULL,
            segments BLOB NOT NULL
        ) WITHOUT ROWID;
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
INSERT INTO "session_catalog" VALUES('root',1769918706654,'2026-02-01T04:05:06.654321','create',NULL,NULL,'/fixture/root','default','model-one');
INSERT INTO "session_catalog" VALUES('child',1769918706654,'2026-02-01T04:05:06.654321','create','root',NULL,'/fixture/root','default',NULL);
INSERT INTO "session_catalog" VALUES('empty',1769918706654,'2026-02-01T04:05:06.654321','create',NULL,NULL,NULL,'empty',NULL);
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
INSERT INTO "usage_rollup" VALUES('2026-02-01','child','','','',0,0,0,1,0,0,0,0,0,0);
INSERT INTO "usage_rollup" VALUES('2026-02-01','child','','','Bash',0,1,1,0,0,0,0,0,0,5);
INSERT INTO "usage_rollup" VALUES('2026-02-01','child','provider-one','model-two','',1,0,0,0,0,105,3,2,31,0);
INSERT INTO "usage_rollup" VALUES('2026-02-01','root','','','',0,0,0,2,1,0,0,0,0,0);
INSERT INTO "usage_rollup" VALUES('2026-02-01','root','','','Read',0,1,0,0,0,0,0,0,0,9);
INSERT INTO "usage_rollup" VALUES('2026-02-01','root','provider-one','model-one','',1,0,0,0,0,20,3,2,31,0);
INSERT INTO "usage_rollup" VALUES('2026-02-02','','provider-one','','',1,0,0,0,0,6,3,2,31,0);
INSERT INTO "usage_rollup" VALUES('2026-02-02','root','provider-one','model-two','',1,0,0,0,0,7,3,2,31,0);
CREATE TABLE usage_rollup_meta (
            id    INTEGER PRIMARY KEY CHECK (id = 1),
            built INTEGER NOT NULL DEFAULT 0
        );
INSERT INTO "usage_rollup_meta" VALUES(1,1);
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
CREATE INDEX idx_audit_llm_call_ts ON audit_llm_call(ts_ms);
CREATE INDEX idx_audit_llm_call_session ON audit_llm_call(session_id, ts_ms);
CREATE INDEX idx_audit_tool_call_ts ON audit_tool_call(ts_ms);
CREATE INDEX idx_audit_tool_call_session ON audit_tool_call(session_id, ts_ms);
CREATE INDEX idx_audit_compaction_session ON audit_compaction(session_id, ts_ms);
CREATE INDEX idx_wake_source ON wake_trigger(source_session_id, state);
CREATE INDEX idx_wake_next ON wake_trigger(state, next_fire_at_ms);
CREATE INDEX idx_cache_call_session ON cache_call(session_id, id);
CREATE INDEX idx_audit_user_message_ts ON audit_user_message(ts_ms);
CREATE INDEX idx_audit_user_message_session ON audit_user_message(session_id, ts_ms);
CREATE INDEX idx_session_catalog_parent ON session_catalog(parent_session_id);
CREATE INDEX idx_session_catalog_created ON session_catalog(created_at_ms);
COMMIT;
PRAGMA user_version=8;
