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
CREATE TABLE audit_user_message (
            id INTEGER PRIMARY KEY,
            ts_ms INTEGER NOT NULL,
            ts TEXT NOT NULL,
            session_id TEXT NOT NULL
        , origin_session_id TEXT);
INSERT INTO "audit_user_message" VALUES(1,1796829219515,'2026-12-09T23:13:39.515444','Team-V',NULL);
INSERT INTO "audit_user_message" VALUES(2,1796829219539,'2026-12-09T23:13:39.539580','Parent-V',NULL);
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
INSERT INTO "session_catalog" VALUES('Team-V',1796829219514,'2026-12-09T23:13:39.514945','create',NULL,NULL,NULL,'default','probe/alias');
INSERT INTO "session_catalog" VALUES('Parent-V',1796829219539,'2026-12-09T23:13:39.539256','create',NULL,NULL,NULL,'default','probe/alias');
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
INSERT INTO "wake_trigger" VALUES(1,'session','parent-v','team-v','done,ask',NULL,NULL,2,'old handoff','active',0,NULL,NULL,1796829219543,'gateway');
INSERT INTO "wake_trigger" VALUES(2,'session','Parent-V','Team-V','done,ask',NULL,NULL,3,'newer handoff','active',0,NULL,NULL,1796829219545,'gateway');
INSERT INTO "wake_trigger" VALUES(3,'timer','parent-v',NULL,'done,ask','in:1d',1796915619546,1,'old timer','active',0,NULL,NULL,1796829219546,'gateway');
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
PRAGMA user_version = 6;
