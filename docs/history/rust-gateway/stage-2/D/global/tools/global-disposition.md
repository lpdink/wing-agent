> 来源 `T/D/global/tools/global-disposition.md`，原件第 1–38 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 全局审查处置 · 架 B2 第二条

本轮只提交独立验证设施。产品冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。

## 已确认的首个交错

冻结候选用 20 个真实 `GET /api/memory/{id}` 进入 SQL 闭包尾部，记录 20 个不同的 Rust 工作线程。门位于实际查询返回后、物理闭包退出前。保持全部尾闸时，后继 Memory GET、Usage、FILE 最终写、列表、cache report、真实 Provider cache record、Glob、Fleet refresh 均完成。真实局部写、Read、workspace、metrics、设置也完成。放闸后持有者逐个核对同一条原 note，两个 SID 的实际上传文件逐字节核对，真实账本读回 91 prompt token，历史唯一 `done` 且排在 `turn_result` 后，网关退出 -15，隔离进程为空。这个闸门只占真实 Memory 读路径，不占 Tokio 或其它非成员。 冻结原件（`f2/wire.jsonl`）

PY 对照使用相同的真实 Memory 读作为持有者。锁定运行时以 `loop.run_in_executor(None, _checked, partial(SQLiteKernel._read_memory, ...))` 提交真实只读连接查询。该尾闸和专有 SQLite writer 分开，`None` 执行器为一个运行中 uvloop 的 CPython 默认 `ThreadPoolExecutor`，实测 16 CPU、20 个 worker。在冻结产品中 `services/memory/mod.rs` 的读实际经 C SQLite 专有路径，Glob 和账本仍走 Tokio。接线目标是只按真正消费闭包构造共享作用域，文件最终提交和账本写必须保持已有的代际/WAL/错误确认。

## 目前明确的成员与排除路径

| 生产链 | 锁定 PY 的物理边界 |
| --- | --- |
| Glob | `tools/builtin/glob.py:56` 的 `_newest_first`。之前路径检查和真实 rg 子进程不占默认池 |
| FILE | `gateway/routes/session.py:451` 的 `runtime.upload_file`，收完整 body 后开始。媒体和收包阶段独立 |
| 列表及缓存报告 | `gateway/routes/session.py:587,743` 的 `list_sessions` 与 `_cache_report_response`，`gateway/session_list.py:109` 另有订阅快照调用 |
| Memory | `memory/sqlite.py:678–737` 读在默认池。写、建库和关闭连接走专有 writer，随后 `writer.shutdown` 的线程 join 才提交默认池 |
| Usage | `gateway/routes/usage.py:66–87` 的数据库读及聚合工作闭包。普通 `/metrics` 与 `/api/health` 不按此门 |
| 缓存记账 | `context/manager.py:419–453` 的 `CacheLedger.record`，有 probe 分段的调用才进入，事务放行后再有对应终态 |
| Trace | `memory/trace.py` 的目录版本/发现、历史打开、物理读和清理，另有只读 cursor 经 SQLite 默认执行器。保留实际 SQLite 写者、每格式 reader 等策略 |
| Fleet/Settings | `gateway/fleet/supervisor.py:138` 的真实 SSH config discovery。`runtime.py::apply_settings` 的指纹、磁盘读、备份及原子写在 reload await 前完成。公开事务的最终回执可能在磁盘写完后等待 discovery |
| 邻接后台作业 | `runtime.py:559,567,581` 的目录 backfill、归档压缩、Usage rollup，`session/manager.py:1386` 的 eviction 候选扫描，`background/{db_reclaim,spill_retention}.py` 的数据库回收和 spill 扫描。现有源码证明其提交点，未把周期性后台全部改造成公开压测 |

独立 Read 4、workspace/FileResponse 的 AnyIO 40 和 Starlette 大块 gzip 的独立 40 已由 C/D 原件和设施重新核定。DEFAULT 20 为该运行进程的实测值。DNS 的原生 libuv 调度另属 Xhttp，B 编解码、C metadata/idle、Fleet HTTP/WS 内容不在本次处置范围。

## 正式四类放行判据与交接

- 锁定 PY 混合闸（`pfinal/wire.jsonl`） 中 20 个真实 Memory SELECT 已执行、闭包尾部仍占 20 个不同 native TID。Glob 的 rg 已退出，实际排序、FILE 最终写、列表、缓存报告、健康 Usage、Memory 后续读、Trace 目录版本和 Fleet discovery 已提交但未进入默认工位。带 usage 的真实 Provider 回合已交付正文，`CacheLedger.record` 等待，`done` 仍未到；异 SID 无 usage 回合先完成。Memory writer、Read、workspace、普通 Metrics 和设置读先完成。设置保存的备份和替换已生效，最终 HTTP 回执仍等真实的 Fleet discovery。
- 物理归还（`pfinal/gateway.log`） 中仅放行一个 Memory 读，其线程进入已收完整正文的 FILE 持久化，成功持久化 39,721 字节后暂停在物理闭包尾部。取消 HTTP awaiter 后返回 500，持有的线程还未退出，异 SID FILE 和后继 Memory 仍在等。放开该尾闸后同一 TID 才执行异类后继，其余 19 个 Memory 持有者仍占住。取消排队 FILE 后无物理进入和文件，已被取消的 Memory HTTP awaiter 由于 `asyncio.shield` 仍有真实查询进入并退出。两条取消是控制 socket 对真实 ASGI task 的取消，普通半体断连另走原始 socket，且无迟写。
- Trace（`pfinal/wire.jsonl`） 在放闸后有实际 reader 打开、`_Work.read`、独立 writer 提交与物理 SQLite `trace_cursors` offset 追上对应真实 JSONL 字节。冻结版的同类 Trace 游标在真实 Memory 尾闸仍持有时已追上已完成的 `pool-b` 文件。本轮没有改变 Trace cadence，以 WAL 写事件观察完成。方法保留各自产生的历史字节长度。 冻结游标（`f3/wire.jsonl`）
- 冻结 Tokio 负对照（`fs/wire.jsonl`） 专门占满 C 原 512 个实际 Tokio 工位及等待见证，`Glob` 排序、缓存报告、带 usage 账本和设置 GET 等待。FILE、列表、Memory、健康 Usage 和 workspace 仍完成，放闸后实际账本读回 91 prompt token。它与 同一冻结 ELF 真实 Memory 持有者（`f3/wire.jsonl`） 混合输入下所有成员先完成，是两套执行作用域的交错证据。
- 关停（`ps/wire.jsonl`） 中同一 PY 真 FILE 已持久、物理尾部未退出时 `/api/shutdown` 200，网关进入真实 shutdown 且仍活着。放行后原请求 200、进程 -15、残留为空。真实 `files` 父路径为普通文件时，PY 500（`pe/wire.jsonl`）、冻结 409（`fe/wire.jsonl`），错误可见，跨 SID 同时成功。移除现场障碍后同 SID 另一次写成功。该真实错误映射差异与架 B2 的执行器归属分开记录。
- R0 路径采用 C 原冻结负对照工位，按新隔离环境重跑 工具矩阵（`r0m/wire.jsonl`） 与 服务矩阵（`r0s/wire.jsonl`）。原普通成败、落盘、有效 HTTP/WS 及取消保持。R0 并非在真实 Memory SQL 尾部做 20 同工位主矩阵，旧 Rust 固定配额与共享 Tokio 证明限于对应原路径。 早期 PY 原场景重跑（`pold/wire.jsonl`）

## 最终合流验收边界

单个与正常后台同作用域的真实工作占用才计作借用。启动等候与闭包物理归还必须分别跟踪，确认/通知和各接口响应编码不能按整条路由占工位。保留 `SQLiteKernel._submit` shield 所表达的真实已接受任务归属、同文件身份串行、事务和 WAL，FILE 排队取消只有在真实闭包未被取得才撤销。缓存读报表、写记账的完成与协议帧需分别对账。共享组合应验证同一个释放事件实际唤醒异类后继，尚未归还时仍能由独立作用域先行。冻结源和组合接线均需测此条件以及真实 halt。当前无返修产品 SHA，验收待父提供实际合流版，设施附有 `combined` 复验入口。 复算（`logs/member-readout.json`） · 命令（`facility/GLOBAL-B2.md`）
