"""wing/db/migrations.py — 进程级 SQLite 的迁移脚本。

形状是**可追加的 tuple**：新版本一律「在末尾加一项」`(version, sql)`，版本号严格递增。
不要改成 dict / list 或其它形状——`Database` 只认这个契约。

`sql` 是一段**可以含多条语句**的脚本，由 :func:`wing.db.database.split_statements` 切开后
在同一事务里逐条执行，事务尾写回 `PRAGMA user_version`。因此单条迁移要么整体生效，
要么整体回滚——半截 schema 会让下一次启动重跑同一迁移并再次失败（永久降级）。

**迁移要保持短**（毫秒级，当前 v1 实测 p50 0.5ms）：库可能被多个进程同时首开，输家只有
「整个打开」的时间预算（`_OPEN_DEADLINE_S`，2 秒）等赢家迁完；迁移耗时逼近这个预算就会把
输家逼进降级（实测 1.5s 的迁移仍 0 降级，2.5s 开始出现降级；丢的只是那个进程的审计行）。
大搬迁请拆成多条小迁移，或挪到运行期后台任务里。
"""

from __future__ import annotations

#: 迁移列表：(目标 user_version, SQL 脚本)。版本号从 1 起、严格递增。
MIGRATIONS: tuple[tuple[int, str], ...] = (
    (
        1,
        """
        -- 审计：一次 LLM 调用一行（append-only）。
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

        -- 审计：一次**真实执行**的工具调用一行（中断合成结果不写，见 audit/recorder.py）。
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

        -- 审计：一次上下文压缩一行。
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
        """,
    ),
    (
        2,
        """
        -- 唤醒触发器（03_wake）：一条行 = 一个「什么事实/时刻该叫醒谁」的登记。
        -- kind='session' 由事件驱动（source_session_id 是订阅对象），kind='timer' 由
        -- next_fire_at_ms 驱动；remaining_done 对前者是 done 配额、对后者是剩余触发数。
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
        """,
    ),
    (
        3,
        """
        -- 缓存账本（KV 前缀缓存）：一次 LLM 调用一行。与会话目录里的
        -- cache_ledger.json 无关——该文件不读、不写。
        --
        -- 与 audit_* 的区别：审计是「发生过什么」的流水（只追加、永不裁）；这里是
        -- 「最近 MAX_CALLS 次调用」的**滚动窗口**——按会话裁剪，段落行随指纹回收。
        --
        -- 分叉事实（fork_*）与调用同生共死：要么四列非空，要么全空。
        -- fork_index = 与上一次调用的最长公共前缀长度；fork_tokens_lost 是估算值，
        -- 无参照时可为 NULL。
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
            fork_tokens_lost INTEGER,
            CHECK (
                (fork_kind IS NULL AND fork_index IS NULL AND fork_label IS NULL
                 AND fork_segments_affected IS NULL)
                OR (fork_kind IS NOT NULL AND fork_index IS NOT NULL
                    AND fork_label IS NOT NULL AND fork_segments_affected IS NOT NULL)
            )
        );
        -- id 是 rowid：索引项的隐式尾键就是它——「会话内新→旧」与环形裁剪都走这条。
        CREATE INDEX idx_cache_call_session ON cache_call(session_id, id);

        -- 一次调用的前缀被切成有序段（label / sha / chars / src）。主键
        -- (session_id, fp, idx)：fp 是整份段列表的指纹（内容寻址，同一份段列表在
        -- 会话内只存一遍），会话维度让「裁剪 / 归属 / 回收」都缩成一条 DELETE 说得清。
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
        """,
    ),
    (
        4,
        """
        -- 用户消息流水：一次被接受的用户输入一行（UserMessageAcceptedEvent 驱动）。
        -- 与 audit_llm_call / audit_tool_call 同一口径：只追加、永不裁，ts 是写盘机
        -- 本地墙钟的冻结值（按天分桶用 substr(ts,1,10)，不用 ts_ms 换时区）。
        CREATE TABLE audit_user_message (
            id INTEGER PRIMARY KEY,
            ts_ms INTEGER NOT NULL,
            ts TEXT NOT NULL,
            session_id TEXT NOT NULL
        );
        CREATE INDEX idx_audit_user_message_ts ON audit_user_message(ts_ms);
        CREATE INDEX idx_audit_user_message_session ON audit_user_message(session_id, ts_ms);

        -- 会话目录：磁盘会话元数据的**派生投影**（磁盘是事实源，可随时重建）。
        -- 在显式创建或 fork 时写一次——model_id 是创建
        -- 时刻的绑定，不是当前模型；标题由前端 join（目录不存名字）。created_* 三列是
        -- 目录自己的溯源事实（不再投影成任何产品度量）。created_source 标注创建时刻的
        -- 精度来源：create（实况创建）/ id（id 前缀）/ log（history 首条）/ meta（last_interaction）。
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
        """,
    ),
    (
        5,
        """
        -- 用户消息流水带上发送方（谁发的）：`wing run` 在 agent 的 shell 里声明
        -- origin_session_id，人工消息 / 存量行为 NULL。只为将来的「Agent 与 Agent
        -- 之间」流量统计留列，现有聚合一个都不读它。
        ALTER TABLE audit_user_message ADD COLUMN origin_session_id TEXT;
        """,
    ),
    (
        6,
        """
        ALTER TABLE cache_call ADD COLUMN fork_sha_before TEXT;
        ALTER TABLE cache_call ADD COLUMN fork_sha_after TEXT;
        ALTER TABLE cache_call ADD COLUMN fork_ref_ts TEXT;
        ALTER TABLE cache_call ADD COLUMN fork_src_path TEXT;
        ALTER TABLE cache_call ADD COLUMN fork_src_mtime TEXT;
        ALTER TABLE cache_call ADD COLUMN fork_src_size INTEGER;

        -- 账本是可重建的旁路数据。
        DELETE FROM cache_call;
        DROP TABLE cache_segment;

        -- 与同会话最新一条调用在同一事务中替换。
        CREATE TABLE cache_head (
            session_id TEXT PRIMARY KEY,
            fp TEXT NOT NULL,
            segments BLOB NOT NULL
        ) WITHOUT ROWID;
        """,
    ),
    (
        7,
        """
        -- sender_kind 记录发送方种类（origin_session_id 为 NULL 不再等于人工）；
        -- tool_call_id 仅由定向 Ask 答复填写，用量聚合只读它为 NULL 的行。
        ALTER TABLE audit_user_message ADD COLUMN sender_kind TEXT;
        ALTER TABLE audit_user_message ADD COLUMN tool_call_id TEXT;
        """,
    ),
    (
        8,
        """
        -- 用量卷：三张 audit_* 的派生投影，粒度 (day, session_id, provider, model,
        -- tool_name)。一格 = 「某天某会话的某模型调用」/「某工具调用」/「用户消息」，
        -- 与调用次数无关（20.8 万行流水 → 5.7k 行）；读侧 wing/metrics/store.py 按它
        -- 聚合，写侧 audit/recorder.py 同事务维护，回填见 wing/metrics/usage_rollup.py。
        --
        -- 事实源是审计流水：本表随时可以 DELETE 后重建（不变量见
        -- test_usage_rollup.py）。迁移里**不回填**——冷回填 ~0.55 s，会让并发首开的
        -- 输家掉进降级（本模块头的「迁移要保持短」）。
        --
        -- 空值口径：可空列落 ''（session_id / provider）。session_id 读出时用
        -- NULLIF(session_id, '') 还原成 NULL（sessions 去重不计空会话，与并集上
        -- COUNT(DISTINCT session_id) 同值）；model / tool_name 在审计表里 NOT NULL，
        -- 格子里落 '' 表示「这一格没有这一侧的事实」（只有 LLM / 工具 / 消息格）。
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

        -- 卷建好了吗（单行；缺行 = built=0 = 还没建）。只有建成才置 1，
        -- 与回填的三条 INSERT 在同一事务里。
        CREATE TABLE usage_rollup_meta (
            id    INTEGER PRIMARY KEY CHECK (id = 1),
            built INTEGER NOT NULL DEFAULT 0
        );
        """,
    ),
)

#: 代码认识的最高 schema 版本（= 最后一个迁移的目标版本）。
SCHEMA_VERSION: int = MIGRATIONS[-1][0]
