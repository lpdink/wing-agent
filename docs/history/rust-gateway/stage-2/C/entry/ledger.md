> 来源 `T/C/entry/ledger.md`，原件第 1–42 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C-entry 执行台账

统一时区 `+08:00`，任务 `〔阶段代号〕`，Python 参照 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。

| 时刻 | 动作 | SID、模型、工作树与 SHA | 回执、工具与证据 | 下一步 |
|---|---|---|---|---|
| 2026-12-25 03:34:11 | 执行派发 | `〔会话标识〕`，上级 `〔会话标识〕`，`codex/〔执行身份〕`，`〔本地路径〕`，起点 `a97bd697550c1f79ef5fb9ee933c834252755772` | 默认 done,ask，通知 〔本地编号〕，工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write。用户指令下全程无问答或旁路通知。派发（`C/entry/r1.json`） · info（`C/entry/info.json`） | 核对 PY/R0 机制并跑原版本 |
| 2026-12-25 03:37:59 | R0 原测试 | 同 entry SID，未提交改动，R0 | `bwrap` 私有 PID、loopback、HOME、WING_HOME 和 Cargo，jobs 2。137 owner 测试通过并保留旧拒绝验证。日志（`C/entry/logs/r0-owner.log`） | 实施并对照同一真实输入 |
| 2026-12-25 04:10:24 | 首次提交 | `b42e072a40f2d77ee906b2da2832172df358e119`，`refactor/rp-C-entry` | 普通库测试 950、入口测试 4，锁定 build、Clippy、fmt、diff、注释预算通过。全包（`C/entry/logs/r1-package-final.log`） | 从真实 SHA 生成独立树，单审 |
| 2026-12-25 04:10:55 | 唯一 reviewer 派发 | `〔会话标识〕`，上级 `〔会话标识〕`，`codex/〔执行身份〕`，`〔本地路径〕`，HEAD `b42e072a40f2d77ee906b2da2832172df358e119` | `WING_WORKTREE_ROOT=〔本地路径〕 scripts/dev/new-worktree.sh rp-C-entry-review b42e072a40f2d77ee906b2da2832172df358e119`。默认 done,ask 通知 〔本地编号〕，工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write。任务书完整前缀字节 cmp 通过。`info` 使用 `workdir` 字段且不返回 SID，首次核对脚本对字段的假设失败，按查询 SID、派发回执和 wait 结果交叉核实。[任务书](review-task.md) · 收据（`C/entry/review-receipt.json`） · info（`C/entry/review-info.json`） · 复核（`C/entry/review-receipt-verification.txt`） | 紧接 `wing wait 〔会话标识〕 --timeout 1800 --json`，Bash 超时 1950，未轮询 |
| 2026-12-25 04:19:21–04:19:37 | reviewer 报告并收口 | 同直接 reviewer SID，真实范围 R0..`b42e072a`，独立树干净 | wait 为 idle/success，同 SID 的默认整支完成信封为 success、34 turn、521.9s，依派发时刻去重。独立审查不通过，B1–B3、S1–S2。独立构建和修正 DAC 测试隔离后的 145 owner 测试通过。[报告](review.md) · 长等（`C/entry/review-wait-01.json`） | B2 修复，S2 补证，B1、B3、S1 留真实跨域交接 |
| 2026-12-25 04:31:43 | 插桩全包与覆盖率复算 | entry 的最终生产源码，追加提交前 | 库 952、入口 4 全通过，生产映射 `58305/63164 = 92.3073%`。覆盖率（`C/entry/isolated/cov/report.json`） · 库输出（`C/entry/isolated/cov/unit-lib.log`） | 终审项追加测试及最终提交 |
| 2026-12-25 04:36:15 | 交付提交 | `e0735f27a25c2df658ca4fcc1944ecbd6c9af403`，`〔本地路径〕` | 最终追加 Aside 7 项、锁定 build、Clippy、fmt、范围 diff、注释预算通过，entry 工作树干净。审查 B2 真实 R0/R1 差分 503/200，S2 补同输入 R0 拒绝和覆盖率。B1、B3、S1 保留阻断并明确接线。未发第二审、未推送、未开 PR、无测试或审查后台进程由 entry 遗留。[验收交接](handoff.md) · SHA（`C/entry/delivery-sha`） | 系统自动投递最终答复，集成者按 handoff 解决 B1、B3、S1 并复验公开链 |

## 整组唯一退修

| 时刻（+08:00） | 动作 | SID、工作树、模型与 SHA | 证据与下一步 |
|---|---|---|---|
| 2026-12-25 07:26 起 | 原 SID 收到整组退修，核干净并快进 | `〔会话标识〕`，`codex/〔执行身份〕`，`〔本地路径〕`。`e0735f27a25c2df658ca4fcc1944ecbd6c9af403` → `06c564bb009141dad30050cfe552b6d0cca729e3` | 沿用原工具、默认通知 〔本地编号〕 和先前单审。只读整组两份报告及 history 最新交接，无新派工、复审或另发通知。 |
| 2026-12-25 07:32:57 | B1 同输入负对照 | `06c564bb` 产品代码，仅补测试装置 | 1024 正常，1025 已确认数据却错报未确认，第二次生产 Provider 请求未进入。原始日志（`C/entry/logs/b1-revision-baseline.log`） |
| 2026-12-25 07:42:38 | S1 同输入负对照 | `06c564bb` 私有导出，仅补 test-only 复制门闩 | 同输入复制了统计分配。默认池唯一工位持有时，大事件复制未开始。原始日志（`C/entry/logs/s1-entry-copy-baseline.log`） |
| 2026-12-25 07:49:12 | 追加提交 | `242f1dc34898f3a2f5d609484be3399bf6f71379`，仅十个 `session/owner` 实现与测试文件 | 实测 1024/1025 ACK 和完整持久化及真实 Provider、工具与终帧，S1 同 SID 新切点、peer 工具进展和及时错误通过。普通全包 1008+4 通过，4 项既有 ignored。build、fmt、diff、注释预算通过。严格 Clippy 只剩基线 B5 四项。交付 SHA（`C/entry/revision-sha`） |
| 2026-12-25 07:54:42 | 最终覆盖率与交接 | 同提交，工作树干净 | 插桩 1008+4 通过，生产映射 57372/62014，92.5146%。B1 和 S1 entry 部分结案。B 传输接线和 B/D 基线 Clippy 诊断留给合流，系统自动投递最终答复。覆盖率（`C/entry/isolated/revision-coverage/report.json`） · [最终交接](handoff.md) |

## Phase3 集成 B1 退修

| 时刻（+08:00） | 动作 | SID、SHA 与证据 |
|---|---|---|
| 2026-12-25 23:49 | 沿原 〔执行身份〕 快进 | `〔会话标识〕`，`codex/〔执行身份〕`，原工具与通知 〔本地编号〕，`rp-C-entry` `242f1dc3` → `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。未派人、未复审。 |
| 2026-12-25 23:56 | 同 SHA 原 disk / LLVM 首错 | 合法 Ping 均约在 20 秒被旧测试读者误拒。首次阶段诊断在本步骤隔离副本执行，并补 TCP 反事实。 |
| 2026-12-26 00:15:59 | 跨域存储诊断 | 两个临时文件 fsync 并行，保留其他屏障。两批真实端到端 70.063 秒，跨域改动仅在外部诊断副本，证据待原归属执行器与 verifier。 |
| 2026-12-26 00:21:20 | 交付本域修复 | `d614cd81f22a50078d127a76540f1d6036296096`，三项 owner 文件，树干净。相关 161/161，锁定构建、fmt、diff、注释通过，Clippy 边界见报告。 |
| 2026-12-26 00:24:32 | 最终无采样原盘门槛 | 普通 81.276 秒通过，LLVM 90.020 秒失败。高水位仍受存储每 ACK 持久化拖尾，正式验收保留阻断。通过系统最终答复回传。[Phase3](phase3/report.md) |

## 全局正确性 S6 退修

| 时刻（+08:00） | 动作 | SID、SHA 与证据 |
|---|---|---|
| 2026-12-26 04:12 | 核对全局退修范围 | 原 `〔会话标识〕`、原独占 `rp-C-entry`，起点精确 `44562e4b166291e3ea8d2415332e04e8a989cde8`。全局双报告、mission、决策、C/A 交接与前阶段交接已读。 |
| 2026-12-26 04:20–04:21 | 同输入实网独立对照 | 设施 `2bff50c26d2ef051c59d7e9530be777d23627301`，锁定 PY、R0、冻结运行均退出 0，确认故障时 PY `delivered` 1/500、Rust 两基线 `delivered` 0/503。四端矩阵（`global-s6/matrix.json`） |
| 2026-12-26 04:23:07 | 交付产品提交 | `9f1841587b42a8ba45a0fe5462bd7d081ce097df`，仅三个 `session/owner` 文件。修后同输入 `delivered` 1/503，故障 Provider 0，批次和定向分支验收见报告。SHA（`global-s6/build/fix.sha`） · 修后实网（`global-s6/results/fix/timeline.jsonl`） |
| 2026-12-26 04:24–04:29 | 门禁结算 | 锁定构建、161 个 owner、原盘 1024/1025 steer 86.98 秒、fmt、diff、注释预算、严格 Clippy 均退出 0。两工作树干净，隔离进程清零。按原分工转合流全包/插桩。[门禁](global-s6/report.md) · [S6 处置](global-disposition.md) |
