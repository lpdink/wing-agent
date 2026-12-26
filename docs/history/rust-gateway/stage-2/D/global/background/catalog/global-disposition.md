> 来源 `T/D/global/background/catalog/global-disposition.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 · 目录回填节拍处置

产品 `386e614a20fb82297e03fea187a5ef388fb2bfeb`，直接父 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，前次合流对照 `577af613db231ad9c7f9c870487549c2d2e97de9`，最初冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。
独立设施 `aa1c86c86ad6a78d2e10b9dbf7b915a4a403f07c`。

## 架 B2.2 同一个 scheduler 的目录失败节拍

- 锁定 PY `libs/core/wing/background/session_catalog.py:15–30` 注册首个 tick、之后每 86,400 秒。`background/__init__.py:49–61,64–75` 把它注册在压缩、回收、spill、rollup 之前。`background/scheduler.py:96–115,168–203` 以当轮采样计算 `next_run = now + interval`，结束当前回调后按注册顺位走下一项。即使 callback 抛错，也沿已经计算的正常周期。Python 源码（`logs/python-catalog-source.txt`）
- `runtime.py:553–559` 到 `session/manager.py:500–508` 的 `to_thread` 只覆盖真实用量目录补齐。`metrics/catalog.py:100–136,151–168` 的事务失败由既有 SQL 层折为零，原 `db/database.py:359–377,676–680,718–726` 标记不可提交并报告真实写失败。Rust 原有的错误和确认保留。受控数据库触发器在两端见证未写事实，Rust 另检 job failure 指标。锁定代码（`logs/python-catalog-source.txt`）
- `maintenance.rs:278–314,352–354` 保留同一实例的注册顺位、真实工位与 stop 路径。下一次到期以当轮采样加原周期计算。移除快速重投和累计计数。最初冻结和前次合流在成功后清计数，因此第二轮失败仍是 1 秒后提前投递。直接父跨成功保留计数，第二轮失败变为 2 秒。本轮新增测试保留旧 `RAISE(IGNORE)`、真实失败指标、成功恢复两行与初始 workspace/model、额外幂等检查和关停，并验证两轮故障后均不提前写。Rust 调度对照（`logs/catalog-schedule-diff.txt`） · 标准测试（`logs/standard/tests.log`）

## 末次工程验收

- 标准 locked build、严格 Clippy、fmt、R0 范围与精确父增量 diff、注释检查和注释自检通过。标准库首轮 1209 过、5 忽略，入口 4/4。LLVM 主库 1208 过、5 忽略，断连设置原口径单独 1/1，入口 4/4。标准（`logs/standard.log`） · 插桩（`logs/d-production/tests.log`） · 入口（`logs/overall/entry.log`）
- 生产覆盖 D 30,519/33,022，92.42%；D/background 7,577/8,120，93.31%；整体 61,515/66,817，92.06%。标准 ELF 固定于插桩前，标准、LLVM、物理三阶段串行。覆盖（`logs/coverage.log`） · 总体映射（`logs/overall/report.json`） · 阶段（`logs/sequence-times.txt`）
- 直接父的标准与 LLVM 各含旧 `integrated_steer_uses_durable_receipts_past_recent_window` 和 `resolve_and_history_open_are_stable_during_archive_moves` 超时。本轮准确 SHA 两套首轮均通过这两项。历史事实保留，当前结果不对外域历史超时机制作因果结论。旧失败摘录（`logs/prior-failure-extract.txt`） · 原件哈希（`logs/prior-evidence.sha256`）

## 真实 DB、工位与关停

| 原编号 | 已验证事实 | 原件 |
|---|---|---|
| 架 B2.2 故障节拍 | 五档同输入。首次回填触发 SQLite `RAISE(ABORT)`，事务无两条候选行。锁定 PY 与返修在第 65 秒仍无写，到正常日周期恢复二行。成功一轮后再次施加触发器，提前检查仍无新写，下一个正常周期恢复，并验证原 initial 字段及幂等。历史两档（最初冻结、前次合流）排 1 秒快速重投，直接父第二轮错留跨成功计数，排 2 秒。 | PY（`evidence/clock-python/wire.jsonl`） · 最初冻结（`evidence/clock-upstream/wire.jsonl`） · 前次合流（`evidence/clock-frozen/wire.jsonl`） · 父（`evidence/clock-parent/wire.jsonl`） · 修后（`evidence/clock-combined/wire.jsonl`） |
| 架 B2.2 同批与物理 | 冻结目录 SQL 持住时过期 spill 已删除。PY 和修后仍依序等前序，独立 Memory 请求继续。修后和 PY 只放一个真实 SQLite 工位、其余 19 位仍占用，合法 WS 首快照与五回调均完成，核 gzip 原文、真实目录、spill、rollup `built` 与四条用量。 | 冻结（`evidence/frozen-periodic/wire.jsonl`） · 修后（`evidence/combined-periodic/wire.jsonl`） · 单工位（`evidence/combined-periodic-single/wire.jsonl`） |
| 架 B2.2 取消/关停 | 目录读实体尾被扣时 `/api/shutdown` 已返回 200，进程与工位仍在。放闸后真实读退出、同批后继不启动、目录行不迟写，进程自然退出。共享排队、活动 FILE、Memory 取消、同 SID 次序与跨 SID 字节原矩阵继续通过。 | 目录关停（`evidence/catalog-shutdown/wire.jsonl`） · 真实回执（`evidence/catalog-shutdown/gateway.log`） · 共享取消（`evidence/shared-cancel/wire.jsonl`） |
| 架 B2.2 物理数据库锚点 | 普通产品 WAL 66 GET、40 POST、106 重启行，真实触发器回滚与 TCP 断连；独立 Audit 4096 FIFO；真实 Trace 确认前缀和重启修复；R0 原混合和服务路径均完成。 | WAL（`logs/stock-wal.log`） · Audit（`logs/audit-pressure.log`） · Trace（`logs/stock-background.log`） · R0 mixed（`evidence/r0-matrix/wire.jsonl`） · R0 services（`evidence/r0-services/wire.jsonl`） |

本次时钟回放采用受控采样而非等待几个自然日。原维护域以外的 C 混合归档候选、Dream WS 1011 和其它协议接缝仍沿组合原交接。此轮物理验收不重新归因这些接缝。旧超时及原覆盖证据保留，当前两套独立首轮均通过。
