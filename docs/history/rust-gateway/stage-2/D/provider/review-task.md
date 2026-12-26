> 来源 `T/D/provider/review-task.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 D/provider 唯一独立正确性 Reviewer，〔执行身份〕。只读，不再派人，不提问，不修改仓库，不推送，不复审。只写 `T/D/provider/review.md`，本轮最终答复给出结论、报告位置及验证。上级只由系统自动投递本轮结束。运行验证可写独立审查树的忽略构建产物，不写实施树与真实数据。不要主动调用 wing 通知、wait 或任何旁路。辅助设施如有运行用独立临时副本，不覆盖实施者原始日志。
>
> 审查树 `〔本地路径〕`，范围 `a97bd697550c1f79ef5fb9ee933c834252755772..6d828b1da7cddc78ddbdb0913c52d2508d9142a7`。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 是唯一行为基线，含锁定依赖。请读 `T/{mission.md,decisions.md}`、本树 `AGENTS.md`、材料目录 `D/provider/{decisions.md,handoff.md,logs,verification}`。验证冻结提交 `1ac2044309cc0e51422ebd6378449653e9299c18`，大场景的公开 R0/R1 线路有 C 创建入口限制，材料保留原始失败。
>
> 审查真实提交、真实调用链和对应验证设施。逐项对照上段用户判据，双向查漏删未经授权的资源控制及误删并发正确性同步。特别查默认 2000/null/显式、HTTP 连接排队/超时/回收、SSE 消费切点和取消、retry ACK、重载代际竞争/撤销/关停、同 SID 缓存事务/清理与独立 SID 并行、媒体、工具编解码、token。追跨 B/C 与 config 的实际入口；与现有 Rust 测试一致本身不能作保留证据。对每项建议附 Python 证据或具体并发交错和不变量，不改任何任务判据。必要时运行 `cargo test --locked -p wing-gateway --lib provider::`，cargo jobs 2，`CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。验证挂起必须用确定性屏障，避免靠降低负载或测试豁免求绿。报告每条 [B] 阻塞/[S] 建议/[N] nit 给位置、证据、具体影响、修复建议、信心，末尾给结论、实际命令和结果、未验证风险。不留后台进程。结束时 git status 干净。
