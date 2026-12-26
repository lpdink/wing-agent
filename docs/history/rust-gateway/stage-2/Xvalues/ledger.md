> 来源 `T/Xvalues/ledger.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xvalues 台账

- 直接上游 561420da5f8169442d797e7aaa53b6e5924cf6f5。行为基线 PY 3969411147d84ad89946a90a1cc1a3e16a94dc95。原 Rust 基线 a97bd697550c1f79ef5fb9ee933c834252755772。
- Executor 会话 〔会话标识〕，工作树 〔本地路径〕。冻结交付 01f6d0944a30fe27ef9fd09c161a9d4f35f6cea4。
- 验证入口 gate（`verify/gate`）、实际 HTTP/WS 与上游（`verify/run-tcp`）、覆盖（`verify/coverage`）。初次验证和修正后验证均保留原件。
- 唯一 Reviewer 〔会话标识〕，模型 〔执行身份〕，原工作区只读，默认 done/ask 登记见 reviewer-run.json。
- 首轮 Reviewer 终态 error_during_execution，自动 done 到达，未落报告。保留 tail 与同一 SID 恢复回执，冻结差异没有变化。
- 首次恢复遇上游 Provider 中断，零条消息，错误 done 已收，用户确认后沿原 SID 恢复未完报告。

- 用户确认后同一 Reviewer 恢复仍为 error_during_execution、零条消息，自动 done 已收。追加验证提交 e0011b93c2e161ca066ce365c6d7fe4bd3159dc1。完整工件在 handoff.md。
- 末端仅消除 Clippy 的多余 unit，最终提交 df8219e3397586fa6dfcd81918cce5a7042c2c3e。使用其锁定构建二进制复测矩阵、非法边界和旧客户端。行为修复 SHA 保留在 verified-behavior.sha。

- 12 月 26 日只恢复原 Reviewer 〔会话标识〕。先封存 45 条尾部及既有观察。同模型同 Provider 的 Executor 正常运行，模型端收到压缩请求后返回 HTTP 400 `cyber_policy`，Gateway 将压缩报为 HTTP 500，原上下文无变化。按原冻结 SHA 与原唯一报告路径续派已接纳，默认 done/ask 登记 533。长等与自动 done 均确认该轮 0 条消息、`error_during_execution`、会话已静息。报告缺失，产品交付仍为 df8219e3397586fa6dfcd81918cce5a7042c2c3e。 恢复结论（`reviewer-recovery/outcome.json`） · 实际压缩错误（`reviewer-recovery/compact.stderr`） · 续派收口（`reviewer-recovery/wait.json`）
