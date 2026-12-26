> 来源 `T/D/round4/background/decisions.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第四轮决策

原 Rust R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，产品 `cb0480b472e4264026a542f1bd1a51e129302abb`。C 阶段二设施起点 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。对照 ID 为 C 正架 S1、D 正 S3、D 正 B9/架 B6，沿用 D-background 子编号。
独立验证设施 `c5acc5d4a80e8ce86000f27f2809a09f9b49922a`。

| 原编号及入口 | 锁定 PY 的实际阶段 | 本轮处置与实证 |
| --- | --- | --- |
| D-background-1/2/3，C 正架 S1、D 正 S3。`memory/routes.rs::body`，`Memory::execute` | FastAPI 0.165.0 async route 内消费字节和 `request.json()`，Pydantic 验证没有共享默认池交接。`memory/sqlite.py:725–737` 的首次初始化和写操作走专用 `_writer`，只读 `run_in_executor(None, …)`。读连接 `mode=ro`、deferred transaction，写者 FULL。 | Memory body 解析复用已有可取消 native worker，SQLite 写者和只读端口延用原接线。真网关 PY 默认池满时 POST 先成、GET 等；入场 Rust GET 先成、POST 等；候选 Rust GET/POST 都在旧共享池释放前完成。物理 body 闸内同 SID 和跨 SID 分别提交，第一条断连无迟写。真实 EAGAIN 为 503，原 SQLite 锁中 66/40、重启 106 行双版对账。共享读的差异定位在现有 `Storage.memory_reads` owner。 |
| D-background-7/8，C 正架 S1、D 正 S3。`ops/routes.rs::usage` | `gateway/routes/usage.py:66,78–105` 整笔 `_usage_response` 进实际 `asyncio.to_thread`。`runtime.py:543` 在其内等待 Audit prefix，再读库、聚合、建 Pydantic 响应对象。FastAPI 0.165 async 响应序列化随后在原协程执行，Starlette gzip 单列。 | 保留降级报告构建的真实默认池工作、既有 Usage read owner、五秒 Audit 前缀屏障和 SQL deadline。释放 SQL owner 后 JSON 编码交已有 native worker。物理 SQL 闸内 Memory 与 Audit 进展。编码闸内下一报表完整且一致，SQL owner 已释放。默认池饱和，PY Usage 等，入场 Rust Usage 等，候选健康 Usage 完成。候选健康 SQL 共享成员差异保留给跨域归属。 |
| D-background-7/10，C 正架 S1。`ops/routes.rs::metrics` 与 setup route | `gateway/routes/metrics.py` async handler 直接 `render` 并构造文本 Response，本机 CPython 共享池满时仍 200。真实 statvfs 等系统调用是阻塞采集。 | `scrape` 复用已有 native worker，采集与文本生成仍离开 Tokio worker。候选饱和闸内 Metrics 先成，单采集闭包被扣时下一采集先交付。系统真实 EAGAIN 500，恢复后 200。原采集 panic 与 EIO 可见性仍检验。 |
| D-background-12/13，正 B9/架 B6。`memory/trace/worker.rs` | `memory/trace.py:423` 把 projection 随 `work.read` 交默认池，读指纹及关闭读者也走真实默认执行。`memory/sqlite.py:598–629` 的 `index_trace` 中分段索引经 `_write` 转入 Memory 专用 writer。 | 保留 projection 对真实共享闭包的依赖。已投影的分段准备和索引词生成走 native worker，事务、分段/游标和丢确认重读仍归原 owner。投递失败能找回尚未被物理 worker 领取的 batch，正常停止等待实际工作结算。物理 Trace prepare 闸先于池饱和，放开 prepare 后真实片段在池仍满时提交，pending cursor 可读。真实故障后前缀保留，重启补齐并去重。 |
| D-background-5，D 正 S3。`dream/generation.rs` | `agent/dream.py:125–142,317` 在协程中处理 notes，Provider 阶段另有自己的归属。Memory save 仍走专用 writer。 | 使用 native worker 执行中大型回复整形及 JSON notes 解析。保持原 Dream 谁在栅栏内、取消、事务后确认、业务期限与 Provider 归还。定向用同一已就绪假的 Provider 回应隔离前置，唯一真实 Tokio blocking worker 仍被扣时候选写成功，入场超出原等待失败。真 TCP/WS 的六主回合和一 Dream 保存重启读回。 |
| D-background-9/11，正 B9、架 B6。Audit 与关闭 | `audit/writer.py:56–64,98–102,122` 专用线程，`gateway/app.py:127` 把 `AuditRecorder.stop` 放入默认池以 join；`memory/sqlite.py:780–785` 的 Memory writer join 也放默认池。真实事实推进阶段和 join 分开。 | 维持 round3 独立 Audit writer、只读 witness、4096 含在途、128/50ms、半载恢复、实际 BUSY、原关闭次序。原双 writer 关闭互斥及 WAL cutback 回归通过。新实测健康报告在池仍满时读到同 SID 两个事实，第一批实际写口在飞时其他端口仍可用，4096 个回执顺序落盘。真实 Memory pre-COMMIT 闸内 shutdown 已应答但进程和写未结算，释放后写和退出均完成。 |

健康 Memory/Trace SQL 与 Usage SQL 的 Python 共享默认池成员身份已证实。Rust 实际连接打开、执行与取消属于 C `Storage.memory_reads` 和专用 `UsageReads`，涉及 `storage/database/worker.rs`。候选实测在 Tokio 512 个 holder 内仍可读。要对齐这些真实阶段，需要组合根与 C 的实体执行接线裁决。当前服务调度保留上述快照与两个 Audit 专用端口，避免用无工作的排队点仿造共享成员。

公开 Audit 回合在候选闸内到达 `turn_started` 且审计事实已读回，同回合在释放后才抵达 Provider。前置位置见 `provider/mod.rs:339,345` 的请求准备及 `provider/transport.rs:475` 的处理接缝。该交界与隔离的 Dream 回复解析分别判定。全包和生产覆盖按本轮分工留给真实组合。

PY 停机的默认池成员身份也已动态核准。20 个实际 holders 仍未放行时，Memory 专用 writer join 的默认池闭包仅提交、尚未进入。解闸后 Audit stop 的闭包实际执行并完成对专用线程的 join。独立停机闸（`python-stop-held/wire.jsonl`） · 执行线程原始记录（`python-stop-held/gateway.log`）
