> 来源 `T/D/tools/ledger.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-tools 台账

| 角色 | 工作区 | 基线或提交 | SID | 时刻 | 模型和工具 | 通知 |
|---|---|---|---|---|---|---|
| 直接 Executor | `〔本地路径〕` | `a97bd697550c1f79ef5fb9ee933c834252755772` → `3927f32e17c515a44c0c273a2d2e658b7db3bbd7` | `〔会话标识〕` | 启动约 03:33，初次提交 03:59:59 +08:00 | `codex/〔执行身份〕`，AskUserQuestion/Bash/Edit/Read/ReadImage/Write | 系统的 done/ask |

构建使用工作树自己的源和材料目录的独占工件缓存。系统的修订 Cargo 默认将工作树间中间工件锁放在同一目录，后续显式调用 `/usr/bin/cargo.arch-1.100.1`。本轮停止了自己过时的排队检查，不操作其它工作树或编排环境。真实网关三端的所有持有型探针均在 PID/网络隔离中，脚本核实 HTTP 优雅退出。证据与具体 B/C 接线需求见 [handoff.md](handoff.md)。验证设施仓库 `b96db5ced9561f012712e714dd7017c6bd55d6ba`。

唯一直接 Reviewer `〔会话标识〕`，2026-12-25T04:04:35+08:00 派发。审查独立树 `〔本地路径〕`，基点/HEAD 与稿面已核 `a97bd697550c1f79ef5fb9ee933c834252755772..3927f32e17c515a44c0c273a2d2e658b7db3bbd7`。上级 `〔会话标识〕`，模型 `codex/〔执行身份〕`，工具 AskUserQuestion, Bash, Edit, Read, ReadImage, Write。通知 ID 424，默认 `done,ask` 指向直属 Executor。已保留原 run/info 回执。

Reviewer 整支静息 done 已收，按 `〔会话标识〕` 与派发时刻去重。最终 info `last_turn_end=2026-12-25T04:16:09.684325`，workdir 与派发回执一致。交付报告 [review.md](review.md)，结论需返修。审查树干净，不复审。

审后产品 `6a8dbb71a6029b712ae1b7887b4af49e394c4b25`，验证设施 `77306fa6cc620b072e959eb08eb0c32f6a9d147e`。工具完整测试 161 过、1 败，失败归属为 C 同 SID 存储额度。B/C/D 根接线项与实证在 handoff，不恢复已删配额来遮蔽集成失败。

收口证据为最终 ELF 实测、161 过/1 败、映射行覆盖率 95.09%、两棵工作树与验证库干净。

原 Executor SID `〔会话标识〕` 按返修继续。起始 `6a8dbb71a6029b712ae1b7887b4af49e394c4b25`，追加 `a7c53d4532b333468aba04d10ebdc48484f63fcf`，验证设施 `04591508dc803fdbcd8f245e3978127ac0f425ba`。组装的 C 源只取 `ae4b18b65193e5a93522a102ad4d485ba5e5ad51` 的 agent 目录，写到 D 材料下两个独立 archive 副本，不写 C 或产品主树。唯一 Reviewer `〔会话标识〕` 已在上一轮整支静息。续修没有派审。build/fmt/Clippy/diff/comments 通过，工具 166/1，覆盖率 95.15%。该轮验证 C `ae4b18b6` + D 的入场后顺序。正则无编译上限的 API 及新 C 异步准备与 B/C 合并待决。

## 整组返修第三轮

直接 Executor `〔会话标识〕`，父 `〔会话标识〕`。审查基线 `b601787adb3258bf5029fb66f7e43a089d69e12d` → 产品 `767ee0502c5133045dca4397e823b18d960bf213`。已读两份整组报告及验证交接，既有唯一审查保留，本轮无新增审查和派发。

冻结验证设施 `6821e324c79d28f0460418f2302261b2b55bf020`。产品提交仅三条 `tools/host/` 路径。C `5eca2f59` 的测试改动仅位于材料区 Git archive，使用独立工件目录和真实隔离 HTTP/WS。检测到旧共享中间目录把夹具 ELF 放进普通构建输出，最终复验使用干净的独占 build/target，保留早期日志供溯源。旧工具负例 ELF 标记为 `a7c53d45`。

逐项证据、状态和待接线边界见 [group-fixes.md](group-fixes.md)。

干净构建生成产品 ELF `3dc28b85e6d588bce4ed9d227318eddfdeb9aed6290c99a5611daec51d427bbf`。build/fmt/Clippy/diff/comments 全通过，工具测试 173 过、1 败（C 存储准入），最终真实探针退出 0。
插桩生产行覆盖 5,492/5,778（95.05%）。夹具和依赖探针均退出 0，插桩测试仍为同一 C 失败。
