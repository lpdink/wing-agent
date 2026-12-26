> 来源 `T/D/tools/review-request.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 〔阶段代号〕 D-tools 的唯一直接正确性 Reviewer，指定 〔执行身份〕。被审工作树 `〔本地路径〕`，提交范围 `a97bd697550c1f79ef5fb9ee933c834252755772..3927f32e17c515a44c0c273a2d2e658b7db3bbd7`，Python 基准 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。必读 `T/mission.md`、`T/decisions.md` 与工作树 `AGENTS.md`。只审 `crates/wing-gateway/src/tools/` 除 `terminal/` 的实际变更及调用边界。读对应材料 `T/D/tools/{decisions.md,handoff.md,ledger.md}` 和独立验证设施 `verification/` 提交 `b96db5ced9561f012712e714dd7017c6bd55d6ba`。生产命令和原日志在该目录的 `logs/`，每份 wire 总控日志头部给出隔离环境原始 gateway.log 的位置。`logs/committed-checks.log`、`logs/committed-coverage.log` 给出最后提交的门禁目录，执行者已启动，若暂时执行中，可先检查前序 `checks.Tk42wz5A`、`coverage.LVTG8VdK` 及修正测试的提交。
>
> 依据上文原样纪律，双向检查误删 Python 限制或并发正确性同步，以及残留未授权资源控制。优先检查真实需求路径中同目标写入顺序、老会话代际、任意请求取消、close 等待、媒体持久化、远程收到后的回执以及阈值大小和作用域。逐项比较 Python 真实执行链与 Rust、测试是否越过旧阈值并核对前置仍挂起、结果内容/顺序/真实故障和磁盘。排查 Git 变更中的实际正确性回归，包括 removed-cap tests 剩余断言、CPU 工作线程、临时文件、EOF UTF-8、Linux 进程见证、有界时间或锁的证据。跨域的已知 B WS `WebSocket input queue full`、C `SESSION_ADMITTED=8` 和批次 `buffer_unordered(16)` 仍需接线，定位依据在 handoff。区分本树可修与跨域事项。任何建议，包括资源默认策略，必须有 PY 对应或具体不变量证据，禁止以既有 Rust 测试替用户决策。复验给命令和实测数据，使用隔离环境和只读工件，不触碰在用网关、真实数据、旧迁移树和其他工位。
>
> 唯一可持久写入 `T/D/tools/review.md`，保持审查树干净，不写产品和其他材料，不做 Git 修改，不提问，不再派任何人，不推送，不开 PR，不主动报进度，不注册/发送旁路唤醒。报告按 [B] 阻塞、[S] 建议、[N] nit 分级，每条给文件行号、具体交错或 R0/PY 证据、最小复现、建议（含 Python 依据）、置信度。末尾写通过或需返修、已实证命令/结果、最大未验证风险。写完报告后仅在本轮最终答复给出 SHA、报告路径、结论和风险并结束，系统自动投递。
