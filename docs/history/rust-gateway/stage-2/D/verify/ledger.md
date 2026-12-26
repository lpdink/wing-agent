> 来源 `T/D/verify/ledger.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-verify 台账

- 验证执行 SID 〔会话标识〕，模型 codex/〔执行身份〕。产品验证树 〔本地路径〕。材料 T/D/verify。
- D 产品基线 c97a381b164b085a689eeb27b7c870d478adb842，原分支 feature/rp-D-verify 仍指该提交。
- 叠加分支 verify/rp-D-overlays HEAD 5eca2f590511662bdf6613a476cdd0d49b238323。B、C-history、C-storage、C-agent 各为独立 merge commit。C-entry 触碰六处同一 owner 文件，真实 merge 已 abort。
- 独立 C-entry 补测树 T/D/verify/runtime/entry-source，HEAD 3e1af015e8ea3cc4c48121aa5449341c84e2a548。组合 D+B+C-storage+C-agent+C-entry。
- 时刻 2026-12-25T05:10:59+08:00。标准验证、插桩及 PID/网络隔离重测记录在 logs。主叠加有 Todo 顺序、旧订阅限制、Audit 接线和静态/全包阻塞。
- 唯一独立 Reviewer 〔会话标识〕，直接上级 〔会话标识〕，工作区 〔本地路径〕，模型 codex/〔执行身份〕，工具 AskUserQuestion, Bash, Edit, Read, ReadImage, Write，默认通知 done,ask。派发 2026-12-25T05:11:47+08:00，审查产品 5eca2f590511662bdf6613a476cdd0d49b238323，设施 63a515d60290b0aab5e823c54eac4a0e38124b38。
- Reviewer 〔会话标识〕 的 wait 返回 idle/success，与收到的整支 done 去重。最后收口 2026-12-25T05:19:57.328503。报告需返修。验证范围内 S2 已修，S1/S3 作为补证与接线交接，B1–B6 的产品缺口留指定接线方，未返派。
- 设施终态 bddecfe1c5bf29ebf97cf6994f1883457a065820，审后全包和 Clippy 复现已知失败，定向日志 9 项、Audit 7 项、ReadImage 1 项通过。stock Wake 30/30。审后 entry 同树 1c4b24bfe7270d13554eb9016ca3994652523155，严格入口如期退出 1。时刻 2026-12-25T05:26:54+08:00。验收结果、风险和复验条件见 handoff.md。

## 最终 D 候选同 SID 终验

- SID 〔会话标识〕，模型 codex/〔执行身份〕，原工作树 〔本地路径〕。开始于既有首轮叠加，另建 verify/rp-D-final-candidate 指向 c8d85cc0ded818ab77f460deb45829c722764291。标准门禁退出 1，D 行覆盖最终 93.65%。候选构建与插桩均有 ELF SHA256 和日志。
- 从同一候选分别真实合并 B 3c8fafbb865439ae8a452624a6e9ebf9f12eba17 与 C-join 4d9534c2b315c00529343730eea2c127db4f4007，验证分支 verify/rp-D-final-integrated 到 cbe0dc166ccb048c85589887904875161e325251。独立复验 D 546 项组件通过。整体验收仍阻于全包、Clippy、Todo、Memory、Audit 和依赖项，详见 handoff.md。
- 最终设施 7c4f6665bcbbdefd48058e3293c801c22e26f7c1。仅原审查 SID 〔会话标识〕，前轮已静息，终验无派发或新复审。已完成观察时刻 2026-12-25T06:17:09+08:00。测试进程均退出，首轮及终验原始记录分别保留。
