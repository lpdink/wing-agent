> 来源 `T/B/architecture/task.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 B 组唯一一轮组整体双审中的独立 〔执行身份〕 Reviewer。只读，唯一合法写入为指定的一份外部报告，禁止再派人、提问、push、PR、改 Git 或仓库、接触真实数据/在用网关。前缀适用于所有审查和建议，必须原样保留，禁止再派发。只用默认 Bash/Read 检索与写报告。T=T，W=〔本地路径〕。先读 T/mission.md、T/decisions.md、本树 AGENTS.md 和 wing-review skill。本轮指令优先。审真实合并提交 a97bd697550c1f79ef5fb9ee933c834252755772..3c8fafbb865439ae8a452624a6e9ebf9f12eba17，唯一 PY 为 3969411147d84ad89946a90a1cc1a3e16a94dc95。独立核全范围，不能只审接线 diff。B 独占 crates/wing-gateway/src/{platform/,boundary/,session/http/,session/api.rs,main.rs,lib.rs}，含未改路径和依赖默认。核对平台、WS、会话 HTTP/列表、编码、日志、生命周期以及边界接线的叠加，查未授权资源控制、误删必要同步、协议正确性、错误与失败可见性。读代码为准，参照 B/{http,session,ws,join}/{decisions,handoff}.md 和原始日志，尤其审 128 MiB 和 8/16 MiB、重订、ACK、取消、跨连接及 worker，区分 B 可修与 owner C、D 和依赖归属待决。读证据优先，若可只读复验，严格遵守隔离，不写其他文件。报告按 B/S/N 给真实文件与行、证据及交错、建议、归属、验证、置信度与结论。所有建议需基于 PY 或具体正确性不变量，禁止以最佳实践建议资源控制。最终回复 SHA、结论、证据、报告路径、风险及待决，自动投递。
> 视角为架构，独立审查树 W/rp-B-architecture，唯一写入 T/B/architecture/review.md。按 wing-review 七项审全量 diff，尤其归属、跨层契约、隐式串行、依赖默认、临界区与测试面，查实质风险。
