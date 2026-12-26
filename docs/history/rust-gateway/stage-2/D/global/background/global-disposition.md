> 来源 `T/D/global/background/global-disposition.md`，原件第 1–17 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background · 全局架 B2 第二条

原始 Rust R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，精确审查冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。沿用 C 正架 S1、D 正 S3、D 正 B9/架 B6 和下列原项。所有本轮路径相对 `T/D/global/background`。
产品 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`，本轮外部独立设施 `3ed3e75bd68b173b807a9e6baf036291d7f0fc7f`。

| 原编号 | PY 物理工作与本轮处置 | 同输入验证与剩余接缝 |
| --- | --- | --- |
| 架 B2.2、C 正架 S1、D 正 S3，默认作用域 | CPython 3.12.13 `ThreadPoolExecutor` 缺省按 `min(32, (os.cpu_count() or 1) + 4)`。线上同核 CPU 16、默认 20；单核 affinity 的同解释器仍报告在线 CPU 16 和池 20。Rust 用 POSIX 在线 CPU，从同一个 Tokio runtime ID 取同一 executor，网关进程 owner 跨配置/连接代际保有它。同步闭包交原生 worker，异步端口借持有工位的物理回执，队列可取消。 | 实际 Memory 查询末段扣住全部物理工位，PY 及修后后继共同等待，冻结版都先行。只释放一项后，其余 19 项仍在闸，后继共用一条工位。两个 Runtime 独立、关停等待物理结算由单测验证。Rust 继续用现有 SQLite/文件所有者以及瞬态原生闭包，操作系统线程复用形态与 CPython 有差异。见 `logs/cpu-python.log`、`python-shared-atomic/wire.jsonl`、`frozen-shared/wire.jsonl`、`product-shared-cancel/wire.jsonl`。 |
| D-background-2/3/6/12/13，正 B9/架 B6，Memory/Trace | `memory/sqlite.py:678–737` 的只读连接、GET/browse/游标用默认池；初始化和写用专有 writer。`memory/trace.py` 的发现、打开、读取及 projection 是真实默认工作。已投影段的预备以及事务维持原分工。 | 三档真实 20 条 SQL 尾闸保持同输入，后继 Memory GET 在 PY/修后等待，冻结提前。Memory 独立 POST、Metrics、Read、workspace 在三档都前进。PY `_submit` 屏蔽外层取消，已提交但还在排队的 Memory 读会迟到执行；本轮保留 Rust 原可中断快照及撤销未启动读的语义，活跃底层已启动则等待物理退出。Trace 灰度、确认及重启和真实 SQLite 66/40 通过。C 读对象已有物理关闭归属，Rust 在 Trace 异步端口不存在单独的默认池 close 作业。 |
| D-background-7/8/9/11，Usage/Audit 和周期作业 | `gateway/routes/usage.py:66–105` 实际默认工作包括等 Audit 前缀、查库与聚合，序列化在 async 响应阶段。Rust 健康与降级各真实工作共享池，JSON 编码用原生路径。数据库回收、spill 扫描、目录 backfill、归档压缩、rollup 有独立 PY `to_thread` 证据，接现有实体 owner。 | SQL 超时和请求取消由原 owner 中断，外层超时时物理未结算仍占工位。Audit 专用写与 witness、真实 BUSY、半载、4096/128/50ms、五秒前缀与 WAL 关闭通过。Python Audit/Memory 的阻塞 join 提交默认池；Rust 等现有异步回执与存储 join owner，保留已验证物理关停。C 归档候选扫描是 Python 单独 `to_thread` 阶段，Rust `SessionMaintenance::archive_stale` 还包含候选终检和物理移动，扫描拆点归 C。 |
| C 架 S1、D 正 S3，普通列表及订阅初始快照 | `gateway/routes/session.py:587`、`gateway/session_list.py:109`。将实际查询与投影的 port await 变成共享操作，初始快照完成即可归还工位；保留流取消代次与发布。Python `_flush` 增量和 wire 编码仍有原独立语义。 | 档内正常列表等待；放闸会话集合按原断言核对。现有订阅及增量测试保留；观察只接归档。 |
| D-tools-18/19，FILE | `gateway/routes/session.py:451` 完整 body 后的 `runtime.upload_file`。Rust 在已取得原 generation-bound 端口、体已暂存及验证后提交实际最终盘写；media/体暂存独立。 | 冻结先成，PY/修后等待。两个 SID 上传字节全对账。队列取消无盘文件；已提交最终持久文件时断连，工位到实际退出才归还。原名重传幂等，不同同名正文获得 `-2`。停机在实际 FILE 尾闸持有时保留进程和回执，释放后完成。 |
| D-tools-22，Glob | 实际只有 `glob.py:56` 末段 `_newest_first` 在默认池。路径准备与真实 rg 子进程仍独立，同一个工具回报保持 stdout、排序和总数。 | 闸内 `rg-exited:0:2`，冻结排序先行，PY/修后等待。解除后 `newest.p2glob` 在前；Read 专有工位不受牵连。旧负载测试仍用 9 个完整 Glob、160 条实文件及独立 Read。 |
| D-provider-31，CacheLedger | `context/manager.py:444` 和 `gateway/routes/session.py:743` 真记账/查报进入默认池。Rust 一个共享工位覆盖各阶段直到 SQLite 回执，保留已有同 SID 顺序。无 cache parts 的调用和显式清账各有原语义。 | 带 cache 的回合收到正文后仍等账本，独立无 usage 回合先 `done`；放闸后账本 91 prompt tokens，原始 `turn_result` 在唯一 `done` 之前。报表在冻结提前，在 PY/修后等待。 |
| 架 B2.2，Fleet discovery | `gateway/fleet/supervisor.py:138` 实际 SSH config discovery 默认池。消费端按配置代次交接，公开 refresh 的等待者撤销会取消该次排队扫描并等已进物理扫描结算。已发布的配置登记独立。 | 公开 refresh 冻结提前，PY/修后等待。一条工位放行后各请求完成。配置已写新指纹及旧备份的时点早于仍等待的 discovery 回执。真实线程创建失败通过公开 Fleet 500 和 `os error 11`，恢复后同操作 200。 |

独立的 Memory body、Metrics、Usage JSON、Dream、WS/HTTP codec、Read 专有 4、workspace AnyIO 40、gzip 与 DNS 保持各自已验证归属。正审 C idle 和 B codec 各由原归属处理。本轮范围是架 B2 第二条，设置同步 I/O 仍依其原分工。受控验证的原始命令、首败与布线见 [台账](ledger.md)。
