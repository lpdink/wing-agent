> 来源 `T/D/round4/background/ledger.md`，原件第 1–22 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第四轮台账

原父 SID `〔会话标识〕`，原执行 SID `〔会话标识〕`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，产品 `cb0480b472e4264026a542f1bd1a51e129302abb`。
独立验证设施 `c5acc5d4a80e8ce86000f27f2809a09f9b49922a`。

以下路径以 `T/D/round4/background` 为根。产品树 `〔本地路径〕`。观察接线在 `rust-upstream-v2` 和 `rust-final-observed` 两个独立归档内，候选无观察二进制在产品树构建。真实 R0 观察二进制从阶段二独立 R0 归档复制，本轮重新执行。`logs/binaries.sha256` 绑定产物。`python` 归档产品源与本轮复制的独立 `.venv`。依赖版本、执行文件与框架实证见 `logs/python-{inventory,source-stages,framework-stages}.log`。

| 验收 | 结果 | 原始路径 |
| --- | --- | --- |
| C services 四端原输入 | R0 六项均等释放。PY 闸内 POST、Metrics、Audit WS 完成，GET 和 Usage 等。入场闸内 Memory GET 和 Audit send 可达。候选 GET、POST、Usage、Metrics、Audit send 均完成，同 SID 两个审计事实已通过 Usage 读回，Provider 实际请求在释放后才抵达。四端释放后均核对业务和实库审计计数 1/2/1 | `r0-services-real/wire.jsonl`、`python-services-real/wire.jsonl`、`upstream-services-real/wire.jsonl`、`final-audit-prefix/wire.jsonl`，各有 `gateway.log` 与 `logs/*.exit` |
| 物理分层 | Memory body 停在解析，其他同 SID/跨 SID 完成，断连无迟写。Usage SQL 停住时 Audit/Memory 继续。Usage 编码停住时独立报表一致。Metrics 停住时独立采集完成。真实 OS EAGAIN 使 body 503、Metrics 500，恢复后 200。实际锁在 Memory COMMIT 前时 HTTP shutdown 已应答，释放后收 201 且进程退出前持久 | `final-stages/wire.jsonl`、`final-stages/gateway.log` |
| Trace / Dream | 真 Trace 在物理段准备释放后持久并读回，Tokio 默认池额外闭包仍排队且游标 pending。普通公开 Trace 触发器错误、前缀和重启去重通过。真实 WS 六主回合和单 Dream 保存、Audit 六事实重启通过。隔离 Dream 同一已就绪回复入场在旧池等待失败，产品已确认保存 | `final-trace/wire.jsonl`、`logs/final-wire-background.log`、`logs/final-wire-ws.log`、`logs/baseline-dream-negative.log`、`logs/related-product.log` |
| 原真实 SQLite 66/40 | 入场、候选均在锁内 66/66，40 个独立 origin SID 进件且锁内不提前确认，放闸后全部落盘，断连及触发器回滚，重启 106 行 | `logs/baseline-wal.log`、`logs/final-wire-wal.log` 和对应 `*-gateway.log` |
| Audit 实库与关停 | 4096 含在途 FIFO，第 4097 条拒绝，真 Main/Usage/witness 在压力下先读。相关套件含真实 BUSY、五秒 flush、回落半载、双端口同时在途、丢回执、断连接着读、双 writer WAL 关闭及 cutback | `logs/final-audit-pressure.log`、`logs/related-product.log` |
| HTTP 旧断言 | 八个截住的上传与跨 2 MiB 的合法体、Metrics 的真实 EIO、未消费的 Usage 报表与第三条完整日范围均通过 | `logs/final-wire-http.log` |
| 本域门禁 | locked build 通过。实际 `cargo test --locked -p wing-gateway --lib -- services:: storage::database:: storage::cutback:: --test-threads=4` 250 通过。fmt、注释、diff 通过。严格 Clippy 剩 B `session/http/budget.rs` 九项，精确入场同源。另一次 `-D warnings -A dead_code` 通过，保留严格失败 | `logs/{build-final,related-product,fmt,comments,diff,strict-product,upstream-clippy,clippy-dead-code-only}.log` |

运行命令见 冻结设施（`facility/ROUND4-background.md`）。Cargo jobs 2 和 locked，真实网关与测试隔离 PID、loopback、HOME/WING_HOME、会话目录及编排身份。观察 Unix sockets 在隔离进程以短相对路径绑定。C 场景 `wire.jsonl` 末尾有实际 child 收口和 PID 列表。`facility/isolate.sh` 的私有 mount 与 TMPDIR 另用于普通网关和 Cargo runner。

锁定 PY 的真实停机对照使用 `run.sh python NEW_DIR python-stop`。已初始化 Memory 专用 writer 后，占住默认执行器的 20 个物理线程，HTTP shutdown 返回 200。`ThreadPoolExecutor.shutdown` 已提交、仍未执行，额外见证任务也还在等。放行后 Memory join 和 `AuditRecorder.stop` 实际进入并完成，库内仅预置行，进程回收。见 `python-stop-held/wire.jsonl`、`python-stop-held/gateway.log`。普通候选隔离自检见 `logs/isolation.log`。

首败原件按原因保留。`logs/py-services.log` 和 `logs/up-services.log` 是旧 venv 缺 `aiohttp`，本轮独立复制锁定依赖后恢复。`logs/related-first.log` 的新增 Dream 测试误用计数标签。`logs/related.log` 保留修正该标签时误改两条既有断言的失败，恰好两处都按入场原文恢复。`logs/related-final.log` 和 `logs/related-exact.log` 保留 Cargo 参数分隔错误，精确命令用 libtest 参数分隔后通过。`logs/upstream-wal.log` 与 `logs/upstream-wal-gateway.log` 保留观察 socket 重启时已存在的首败，随后用普通精确入场二进制独立通过。`logs/python-stop.log` 和 `python-stop/wire.jsonl` 保留 C 旧夹具的 shutdown 自动开闸及清理竞态，专门的停机对照保留显式开闸。`logs/baseline-dream-negative.log` 是同一新增 Dream 断言对入场生产调度的预期负例。`logs/strict-product.log` 和 `logs/upstream-clippy.log` 保留 B 原九项 Clippy。首败和成功结果均留原件。
