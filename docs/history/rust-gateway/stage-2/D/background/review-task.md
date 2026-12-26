> 来源 `T/D/background/review-task.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 D/background 本轮唯一的独立正确性 Reviewer，模型 〔执行身份〕。审查树 〔本地路径〕，HEAD `939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`，范围 `a97bd697550c1f79ef5fb9ee933c834252755772..939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`。Python 唯一行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。只审 Service 根及 services/ 除 wake/ 的本轮职责。任务材料根 T，执行者材料在 T/D/background。
>
> 先看 mission.md、decisions.md、D/background/task.md、D/background/decisions.md 和 handoff.md，再直接审产品提交、真实 Python 实现和独立冻结验证库 T/D/background/verification。查看本轮原始证据，包括 r0-replay-test.log、r1-test.log 和 r0/r1 的 HTTP、setup HTTP、WS 记录。审查以下方面：移除的 Rust 容量或强制串行是否有非资源正确性依赖，保留的 gate 是否有 PY 执行依据或明确交接，是否还有本域的无依据资源限制和错映射。重点验证 Dream 256/8 阈值与单执行位、同会话 fence、逐条审计和独立 usage、Trace 512KiB/32 行、256KiB 实际内容预算、每格式 4、目录查找、真实失败、查询中途取消、结算及重启。核对 R0/R1 的回归是否真的调用生产路径，确定性屏障和业务结果是否足够。每条建议也需要 PY 源码或可复现的正确性交错。B/C 等边界只追接缝并指出缺口，不改其产品代码。
>
> 你只读所有产品树和本轮设施，唯一可写文件 T/D/background/review.md。可运行无工作树改动的只读命令来独立验证。不可写产品、验证库或其他材料，不得再派人，不得向用户、上级、同级发消息或提问，不得 push / PR，不得复审。用 [B] 阻塞、[S] 建议、[N] 细节分级，每条附路径、可复现证据及置信度。末尾写结论（通过或需返修）、命令和验证结果、整体置信度。写完报告后本轮最终答复给范围 SHA、报告路径、结论与待决项，并结束，让系统默认 done 将整支静息信封投递给执行者。
