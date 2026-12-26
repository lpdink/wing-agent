> 来源 `T/D/global/tools/ledger.md`，原件第 1–17 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 全局验证台账

| 项 | 绑定 |
| --- | --- |
| 执行者 / 父 | `〔会话标识〕` / `〔会话标识〕` |
| 产品工作树及提交 | `〔本地路径〕`，`44562e4b166291e3ea8d2415332e04e8a989cde8`，本轮无产品提交 |
| PY / R0 | `3969411147d84ad89946a90a1cc1a3e16a94dc95` / `a97bd697550c1f79ef5fb9ee933c834252755772` |
| 独立设施 SHA | `48f87ea6fdcae18db4c3c03516b863211a506451` |
| 标准冻结 ELF SHA-256 | `7bd172c69158aa5477eccce25ad4de855322456f561abf778adf144b0356d9e0` |
| 观察冻结 ELF SHA-256 | `e49dcc264f53337a6b023e5239b597c937e9bbfb01c0ef2ca3c24d6b87d0b2fc` |
| C 原观察 R0 ELF SHA-256 | `31dc876c563773817a99b22cd762e421ee3a5202a7b2a07dc86a506319705f0a` |

独立复制 D/round4/verify 仓、C/verify/phase2 设施和 R0 ELF。本轮锁定 PY 源来自 Git archive，Python venv 副本和绝对源路径在本材料根。观察冻结版和正常冻结版在分别独占的编译目录构建，jobs 2。验证进程置独占 user、mount、PID、network、HOME/WING_HOME、TMPDIR、会话目录和短 socket，无在用网关或编排身份。观察只安装到私有归档或 Python 进程设施中。

首件全部保留。`p1/f1` 在公共健康通过后因为设施模块导入二次进入 `asyncio.run`，没有运行混合断言。`p2` 核到真实 `SQLiteKernel._read_memory`，旧判据误写为 `_read`。`p3` 发现 `asyncio.to_thread` 实际把 `Context.run` 封在 `functools.partial` 中，原观察名称漏透传。`p4` 基本混合首次成功。`p5` 新增强 Trace 断言错误取到启动阶段同名作业，`p6` 按实际 trace tick 的作用域关联，扩入 shield 取消和 SQLite 游标并通过。独立复算发现 stdout 多线程行尾与其它日志拼接，正式以单次 pipe write 输出观察记录，`pfinal` 同一 PY 输入重放并验证增强断言。`f2` 是最初冻结正交结果，`f3` 另核真实 Trace 游标追到对应 JSONL 字节。旧文件与首败均在本轮目录。 正式复算（`logs/member-readout.json`）

组合 SHA 仍待父提供，当前交付只证明锁定 PY、冻结和 R0 路径差异。没有派发、复审、推送或开 PR。 门禁（`logs/stock-checks.log`） · 复验入口（`facility/GLOBAL-B2.md`）
