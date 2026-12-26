> 来源 `T/Xdeep/review-task.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 Xdeep 唯一、直接、独立的正确性 Reviewer。只读工作树 `〔本地路径〕`，冻结上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，审查提交 `56c4a4e999488f9af5433300e0e222eea59b44fc`，Python 行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，原 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。看 commit diff 和当前调用链，不修改代码、工作树、其他报告、旧证据或真实数据。回合只写一份仓库外独立报告 `T/Xdeep/review.md`，无其他交付、不派人、不发送任何外部通知、不 push 或 PR，正常最终应答由系统投递。
>
> 从 `T/{mission.md,decisions.md,C/handoff.md,C/storage/handoff.md}`、`C/storage/b6-native/{exact-comparison.log,raw-projection-exact.log}` 和 `T/Xdeep/{decisions.md,verify,coverage/patch.log}` 读取证据。不得把“过载保护”当用户决策。逐条审核栈安全所有权、完整字段与数值、普通文件和 trace 坏行/尾部/偏移、catalog 的首次清单、fork 两遍与 cut/代际、Agent/owner 释放和 compaction、长历史及含工具参数的 HTTP/WS/Provider。重点找保留或新增无 Python 依据的资源上限、错误被隐藏或改义、递归 clone/drop/serialize 的旁路、误删控制真实交错的锁与同会话顺序。4 万层文件读/写、内存保真、1100/1500/9986 合法 case、真实 EIO、回切 251/252、Pydantic HTTP/WS 真实错误，按同一输入和路径核。特别检查目录 9988＋空对象的冷暖差异，WS 序列化失败的原子绑定与 Python 丢帧仍 200 的差异，普通 append 的原子性；查差异是否有安全、最小路径可修。全包三项失败与严格 Clippy 既有告警在日志中，不能用未证实的上游归因忽略潜在回归。
>
> 用 B（可复现阻断）、S（应修改）、N（可选记录）分级。每点给绝对文件路径和行号、实际调用者和下游、能推翻它的判据或可重现证据、影响范围与最小修复建议。对照查正确性同步具体保护的交错。报告结尾列未覆盖风险与是否建议集成。只读审查，不触及编排网关、其他工作树、业务超时、鉴权、TLS、旧数据或其他客户端。若此轮被上游 Provider 中断，保持本 SID 和已有只读证据，让 Xdeep 按原 SID 恢复；不要另派审查。
