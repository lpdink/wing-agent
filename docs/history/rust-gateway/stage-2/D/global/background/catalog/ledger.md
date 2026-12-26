> 来源 `T/D/global/background/catalog/ledger.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 · 目录节拍末次台账

产品 `386e614a20fb82297e03fea187a5ef388fb2bfeb`，直接父 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`。命令统一在 FINAL-CATALOG.md（`facility/FINAL-CATALOG.md`），阶段时间见 sequence-times.txt（`logs/sequence-times.txt`），最初冻结、前次合流、直接父、PY 和 R0 的独立来源在命令页。所用工具链 LLVM 23.1.5，锁定构建 jobs 2。标准 ELF 的哈希和 section 保留，LLVM 两个执行产物、入口、LCOV 与 profiles 不覆盖标准档。标准 ELF（`logs/standard-elf.sha256`） · 插桩原件哈希（`logs/coverage-artifacts.sha256`）
独立设施 `aa1c86c86ad6a78d2e10b9dbf7b915a4a403f07c`。

| 项 | 首轮结果及原件 |
|---|---|
| 标准工程检查 | `logs/standard.log` 退出 0。`logs/standard/{build,tests,fmt,clippy,diff,comments,comment-selftest}.log`，另 `logs/diff-increment.exit` 0。 |
| 标准全包和入口 | `logs/standard/tests.log` 库 1209 过、5 忽略、0 败，入口 4/4。 |
| 插桩全包和入口 | `logs/d-production/tests.log` 1208 过、5 忽略、0 败，冻结口径因设置断连而单列的 1 项 `logs/d-production/settings-separate.log` 通过。`logs/overall/entry.log` 入口 4/4。`logs/coverage.exit` 0。 |
| D 覆盖 | `logs/d-production/{summary.log,production.lcov,combined.lcov}`。30,519 / 33,022，92.42%，background 7,577 / 8,120，93.31%。 |
| 整体覆盖 | `logs/overall/{report.json,production-zero.lcov,unit.lcov}`。61,515 / 66,817，92.06%。48 份 profiles。 |
| 直接父历史首败 | `logs/prior-evidence.sha256` 对账原标准、插桩、整体报告。`logs/prior-failure-extract.txt` 记录 steer 1025 受原 90 秒约束、归档读移受原 30 秒约束。本轮两套均保持这些断言并通过，各跑一轮。 |

| 物理验收 | 首轮结果及原件 |
|---|---|
| 同输入时钟五档 | `evidence/clock-{python,upstream,frozen,parent,combined}/{wire.jsonl,gateway.log}` 全 0。`upstream` 是 44562，`frozen` 是 577af，`parent` 是 8654。第一轮和跨成功后第二轮的真实 SQLite 故障、移除触发器后的无提前写与下一正常周期推进均对账。Python 降到回填零行并有真实 SQLite warning，Rust 两次指标递增。 |
| 同批顺位和单工位 | `evidence/{python,frozen,combined}-periodic/` 与 `evidence/{python,combined}-periodic-single/` 全 0。目录尾下冻结 spill 实际消失；PY、修后保留。后续回填、gzip 字节、spill、rollup 以及单工位 generation 1 三 SID 快照均为当场事实。 |
| 目录关停/共享取消 | `evidence/{catalog-shutdown,shared-cancel,shared-shutdown}/` 全 0。实体 SQL 尾折返、ACK 先返、后续回调取消、进程退出、无插入迟写。共享原案例保留路径与原工位物理退出。 |
| Usage 与 R0 | `evidence/{phase,audit,queue-time,r0-matrix,r0-services}/` 全 0。公开 Usage shape/语义/Audit 顺序及真实排队计时，同输入原 R0 mixed/services。 |
| 普通 DB 和独立 Audit | `logs/{stock-wal,stock-background,audit-pressure}.log` 全 0。66/40、106 行、Trace 失败、确认前缀及重启、Audit 4096 独立 FIFO。 |

本轮各执行退出见 physical.tsv（`logs/physical.tsv`），观察 ELF 对照 observed-elf.sha256（`logs/observed-elf.sha256`），代码观察点 observed-source.sha256（`logs/observed-source.sha256`）。18 个保留公开矩阵均正常退出且 `residual=[]`，原件仅从独占短路径搬移到 `evidence/`，保留日志内的原短路径。机器复算见 catalog-readout.json（`logs/catalog-readout.json`）。本轮标准、LLVM、观察构建和公开验收均无首败。原失败沿历史日志单列，无复跑。
