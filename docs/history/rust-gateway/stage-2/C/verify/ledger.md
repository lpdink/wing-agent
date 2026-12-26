> 来源 `T/C/verify/ledger.md`，原件第 1–69 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C/verify 首轮台账

| 时刻（+08:00） | SID / 模型 / 工作树 | 事件与证据 | 下一步 |
|---|---|---|---|
| 2026-12-25 03:34:11 | `〔会话标识〕` · `〔执行身份〕` · `〔本地路径〕` | 直接上级 `〔会话标识〕`；产品起点 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。工具 `AskUserQuestion,Bash,Edit,Read,ReadImage,Write`，测试用 Bash、Cargo、Python/aiohttp、C 编译器、unshare、ip、addr2line、Git。会话信息（`info.json`） | 源码对照、隔离构建及 R0 实测 |
| 2026-12-25 03:38–03:48 | 同上；独立 `C/verify/facility` | 初始 `d8d96b25df5f2a670d7d376a9b0a75baab3262b8`，审前设施 `3151a77ffb3dbe1fd3d490332d18ba59adb30417`。原构建（`evidence/r0-build.log`） 审前冻结 R0（`evidence/r0-frozen/wire.jsonl`） | 唯一独立正确性评审 |
| 2026-12-25 03:49:08 | `〔会话标识〕` · `〔执行身份〕` · `〔本地路径〕` | 审查树起点 R0。直接上级 `〔会话标识〕`，工具 `AskUserQuestion,Bash,Edit,Read,ReadImage,Write`，通知 `〔本地编号〕` `done,ask` 指向直接上级。审查书逐字保留 prefix，范围为设施 `d8d96b25..3151a77`。[任务书](reviewer-task.md) 收据（`evidence/reviewer-receipt.json`） 起始信息（`evidence/reviewer-info.json`） | 立即一次 `wing wait`，网关等待 1800 秒，Bash 1950 秒 |
| 2026-12-25 03:56:55 | 同一审查 SID | 长等退出 0，终态 idle/success 晚于派发；默认整支静息 done 收到，用同 SID 与同轮结论归并。3 B、3 S、3 N。[报告](review.md) 长等（`evidence/reviewer-wait.json`） 终态（`evidence/reviewer-final-info.json`） | 逐条处置并补测，同轮不复审 |
| 2026-12-25 04:05–04:08 | 验收 `〔会话标识〕` · `〔执行身份〕` · 原产品树及独立设施仓 | 交付设施 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`；产品仍为 R0。六项正式正对照 0，三项候选门禁对 R0 退出 1。正负四轮已回收，三树 Git 状态干净。复算（`evidence/final-audit.json`） [交接与 B/S 闭环](handoff-01.md) | 结束首轮。原 SID 收到明确合并 SHA 的续派后，快进本树并跑候选验收 |

## R1 原 SID 续派

| 时刻（+08:00） | SID / 模型 / 工作树 | 事件与证据 | 下一步 |
|---|---|---|---|
| 2026-12-25 06:13:23 | `〔会话标识〕` · `〔执行身份〕` · `〔本地路径〕` | 上次 R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 与设施 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8` 都干净。仅本树快进到 `4d9534c2b315c00529343730eea2c127db4f4007`。工具 `Bash,Read`，本轮用 Cargo、unshare、git、Python、C 编译器、addr2line、setpriv；沿用首轮通知和审查收据，本轮无子派发或复审。快进原件（`evidence/r1/fast-forward.log`） | 用同一冻结设施复验 |
| 2026-12-25 06:14 | 原 SID、原产品树 | `cargo build --locked --bin wing-gateway` 退出 0。设施冻结 SHA 原样六项首次通过，退出 0，验证进程回收。产品 ELF `f241fe8605c2e6499bd7c354b5f60ef132b900a909d86fc5f8ad7048f97d63e6`。构建（`evidence/r1/build.log`） · 原始日志（`evidence/r1/frozen/wire.jsonl`） · 内容审计（`evidence/r1/audit.json`） | 关联合并后静态及单包检查 |
| 2026-12-25 06:15–06:23 | 原 SID、原产品树 | fmt 与 diff 退出 0。Clippy 退出 101，四处遗留生产符号。去 capabilities 后全包 1000 正常、1 失败、4 ignored；原时限定向归档同样超时；bin 4/4。带 syscall 计数在门限内完成 600 次真实移动，原失败保留，隔离进程残留零。Clippy（`evidence/r1/clippy.log`） · 全包（`evidence/r1/cargo-test.log.final`） · 定向（`evidence/r1/cargo-test-diagnostic.log`） · 计数（`evidence/r1/archive-probe.log`） | C/storage 移交压力时限，B/D 移交失去生产引用的符号 |
| 2026-12-25 06:24 | 原 SID、原产品树及独立设施库 | 交付验证产品 SHA `4d9534c2b315c00529343730eea2c127db4f4007`、设施 SHA `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`。没有产品或设施改动，工作树干净。[交接](handoff-01.md) · [决策](decisions.md) | 六项现场验收通过，单包和 Clippy 红项随结果保留 |

## 最终返修组复验

| 时刻（+08:00） | SID / 模型 / 工作树 | 事件与证据 | 收口 |
|---|---|---|---|
| 2026-12-25 08:43 | `〔会话标识〕` · `〔执行身份〕` · `〔本地路径〕` | 收直接上级续派，从干净 `4d9534c2b315c00529343730eea2c127db4f4007` 快进到 `799ac0264302c6fe1f68ace4c996f8040a8467d5`。冻结设施 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8` 不变。工具 Bash、Read；实测使用 Cargo、Python、C 编译器、unshare 与 addr2line。快进（`evidence/final-799ac026/fast-forward.log`） | 无子派发、通知注册或复审 |
| 2026-12-25 08:44–08:47 | 同一 SID 和工作树 | 锁定构建 0，ELF `e894d573d5cd63e8f0b7f437fbc5cdd393a90367aa83c5ae3267515e75f7f727`。六项首次 0，独立复算完成。Gateway -15，实际 wait 回收，PID namespace 无残留。构建（`evidence/final-799ac026/build.log`） · 业务原件（`evidence/final-799ac026/frozen/wire.jsonl`） · 复算（`evidence/final-799ac026/audit.json`） | 两仓干净；遗留构建告警与覆盖范围记入交接。join 负责整包、覆盖与静态 |

## 第二阶段断点恢复前证据

| 时刻（+08:00） | SID / 模型 / 树 | 事件与证据 | 下一步 |
|---|---|---|---|
| 2026-12-25 08:54–09:22 | `〔会话标识〕` · `〔执行身份〕` · `rp-C-verify` | UID 〔本地编号〕，本树由 `799ac026` 快进 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。实测夹具无产品提交，独立设施 `28816e6ad6f2f65fa73338e1a129973d01ce0d44`。工具 Bash/Read、Git、Cargo、Python/uv、unshare 和 cc。本轮无派工、通知注册或复审。启动（`phase2/records/start.txt`） · 五类矩阵（`phase2/records/summary.json`） | 当时 Provider 中断。原始结果已完成；交接、决策与台账在同 SID 恢复补记 |
| 2026-12-25 23:19 | 同上 | 续派后核为干净 `561420da`，设施干净且旧复算一致。已补记原矩阵及外域待决，原实验未重复。 | 快进并执行 `0052d747` 最终组验收 |

## 中断恢复后最终组验收

| 时刻（+08:00） | SID / 模型 / 工作树 | 证据与结果 | 收口 |
|---|---|---|---|
| 2026-12-25 23:21 | `〔会话标识〕` · `〔执行身份〕` · `〔本地路径〕` | UID 〔本地编号〕，`561420da5f8169442d797e7aaa53b6e5924cf6f5` 干净快进 `0052d747dc7ffeaac4af65863fa02047d3ad5170`。复验隔离器 `c748f4a77fb0e8a6b6e8efa3f9d261125cfbaa76`，设施复算最终 `2ae6836b24b82443b028e7863964df8e1361e5d1`。工具 Bash、Read、Cargo、Python/uv、unshare、setpriv、LLVM 工具；新缓存只在 phase2。沿原 SID 自动完成，零派发或新通知注册。双亲（`phase2/final-0052d747/identity.txt`） | 独立构建、原盘、插桩和 wire |
| 23:23–23:36 | 原 SID 和工作树 | 锁定构建 0，原盘 1158/1/5，入口 4/4、doc 0，Agent 大样本 5/5；Clippy 101，B 文件九条 lib 诊断；插桩 92.3933%，库 1157/2/5，收集器 1。真 64 Todo 32/32，原六项 6/6，最终两套池复验 0。ELF `54c370b052c69a005a72c6519694bbbb8ba55c4f2f9e0142c7298f21013bedf8`。原盘（`phase2/final-0052d747/standard.log`） · 覆盖（`phase2/final-0052d747/coverage/report.json`） · [交接](handoff-01.md) | 全部进程回收、两树干净。已复现阻断按 B/C/D 原归属留单，整体验收仍有红项 |

## 1024/1025 steer 合法控制帧定因续验

| 时刻（+08:00） | SID / 模型 / 树 | 证据与结果 | 待决 |
|---|---|---|---|
| 2026-12-25 23:39–23:43 | `〔会话标识〕` · `〔执行身份〕` · `rp-C-verify` | UID 〔本地编号〕，工作树产品 `0052d747dc7ffeaac4af65863fa02047d3ad5170`，独立设施 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。Bash/Read、Git、Cargo、Python、unshare、setpriv；唯一诊断运行 `--exact`。三次 Ping/Pong；1024 批完整闭环；1025 在既有总时限处失败，退出 101；无残留进程。原盘和插桩原件校验一致，无派发、复审或新通知注册。补丁（`phase2/steer-ping-0052d747/test-only.patch`） · 诊断（`phase2/steer-ping-0052d747/diagnostic.log`） | 树与设施干净。1025 在全量 ACK 检查点前超时，剩余业务断言未证，不改原总限。 |

## 第三阶段独立终验 · B1 steer

| 时刻（+08:00） | 执行身份与 SHA | 门禁结果 | 原件与回收 |
|---|---|---|---|
| 2026-12-26 01:27–01:48 | UID `〔本地编号〕`，SID `〔会话标识〕`，父 `〔会话标识〕`，`codex/〔执行身份〕`，`rp-C-verify`。`0052d747dc7ffeaac4af65863fa02047d3ad5170` 快进 `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce`，直接父 `d614cd81f22a50078d127a76540f1d6036296096`，入口父 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。隔离 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`，冻结六项 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`。 | 普通、LLVM 的两批 steer 分别在 80.17、56.62 秒完整通过。两次 lib 各 1173 过、1 败、5 忽略，唯一失败为 B 的回放订阅 HTTP 超时。生产映射 58930/63785 行，92.39%，覆盖命令退出 1。五项单跑、六项、锁定构建、fmt、diff、注释通过，严格 Clippy 仍报 B budget。 | Bash、Read、Git、Cargo、Rustfmt、Clippy、LLVM、Python、unshare、setpriv。默认 done/ask，零派发和复审。时序（`phase3/timestamps.log`） · 身份（`phase3/identity.log`） · 首跑校验清单（`phase3/primary-evidence.sha256`） · 回收（`phase3/process-cleanup.log`） · 干净状态（`phase3/git-cleanup.log`） |

## 第四阶段独立终验 · 新生成工具实参

| 时刻（+08:00） | 执行身份与 SHA | 首跑和待决 | 原件与回收 |
|---|---|---|---|
| 2026-12-26 02:26–02:49 | UID `〔本地编号〕`，SID `〔会话标识〕`，父 `〔会话标识〕`，`codex/〔执行身份〕`，`rp-C-verify`。从 `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce` 快进 `831de151f223ce6222a5e30c42f018a64cc0be7d`，直接父 `1635e1ab62ebc44050dd69021dcf9437c56deee5`。隔离设施 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`，工具设施 `e1d9a7a8a17991d57e5903471c901d41117065f8`。 | 普通全包通过，LLVM 唯一失败为 B 回放订阅超时。两批 steer 普通 57.51 秒、插桩 58.44 秒，六个生成参数节点都通过。生产映射 92.19%，覆盖门禁因 B 测试失败退出 1。Agent 重样本 5/5，静态门禁通过。19 个独立工具场景通过，另复算 5 份 Python 原件。Rust 远端宽数明确失败且宿主零调用。 | Bash、Read、Git、Cargo、Rustfmt、Clippy、LLVM、Python、CC、unshare、setpriv。默认 done/ask，零派发和复审。身份（`phase4/identity.log`） · 时序（`phase4/timestamps.log`） · 运行总表（`phase4/effects-runtime.tsv`） · 封存清单（`phase4/primary-evidence.sha256`） · 回收（`phase4/process-cleanup.log`） · Git（`phase4/git-cleanup.log`） |

## 第五阶段 · 最终双亲合流独立终验

| 时刻（+08:00） | 执行身份与 SHA | 首跑结果 | 原件与回收 |
|---|---|---|---|
| 2026-12-26 03:14 起 | UID `〔本地编号〕`，SID `〔会话标识〕`，父 `〔会话标识〕`，`codex/〔执行身份〕`，`rp-C-verify`。`831de151f223ce6222a5e30c42f018a64cc0be7d` 快进 `b903071aa789558e7da4205fe176a073fe834d96`，直接父 `82fa09652293462f863481d47a061d3bdfd36520`，合流第一、第二亲分别 `c512e28c61e93eee1083fa05e5ebefea12fb2e57` 和 `d0941683c53ecc11a9d3904b7496767dca10c9d3`。 | 普通与 LLVM 库各 1198 过、5 忽略，入口各 4/4，独立五项 5/5。普通、LLVM steer 各 58.14、59.36 秒，大回放及归档轮转均过。完整生产映射 92.08%。B 四项观测与真实盘回放全过，双协议远端 12/12，另只读复算五版共 52 行。 | Bash、Read、Git、Cargo、Rustfmt、Clippy、LLVM、Python、CC、unshare、setpriv。默认 done/ask，零派发和复审。提交链（`phase5/identity.log`） · 时序（`phase5/timestamps.log`） · 门禁（`phase5/gate-readout.json`） · 原件（`phase5/primary-evidence.sha256`） · 回收（`phase5/process-cleanup.log`） |

## 全局退修正 S1 与 S6 · 合流独立验证

| 时刻（+08:00） | 身份与提交 | 首跑实证 | 证据与回收 |
|---|---|---|---|
| 2026-12-26 04:31–04:55 | UID 〔本地编号〕，SID `〔会话标识〕`，父 `〔会话标识〕`，`codex/〔执行身份〕`，`rp-C-verify`。干净 `b903071aa789558e7da4205fe176a073fe834d96` 快进 `33a3340870ec4e1e0f5632ae627df0403db27362`。双亲 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`、`9f1841587b42a8ba45a0fe5462bd7d081ce097df` 同父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。 | 两套库各 1202 过、0 败、5 忽略，普通/LLVM 入口各 4/4，doc 通过，原五项 5/5。覆盖 61131/66405 行（92.06%），门禁通过，入口测试映射报告一处函数数据不匹配。普通/LLVM steer 71.84/67.00 秒，归档 20.02/27.85 秒。S1 六 TID 在活网关退场、真实 errno 11、恢复；S6 普通届达先于 metadata 闸入场、EIO 503、Provider 0、同 RID 恢复一次，Ask 和 Wake 原差异保留。六项 6/6。 | Bash、Read、Git、Cargo、Rustfmt、Clippy、LLVM、Python、CC、addr2line、unshare、Bwrap、setpriv。默认 done/ask，零派发、零复审。身份（`global/identity.log`） · 时序（`global/timestamps.log`） · 门禁（`global/gate-readout.json`） · 探针复算（`global/probe-readout.json`） · 六项（`global/six-audit.json`） · 回收（`global/process-cleanup.log`） |
