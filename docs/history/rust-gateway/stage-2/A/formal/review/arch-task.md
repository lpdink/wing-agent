> 来源 `T/A/formal/review/arch-task.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 〔执行身份〕 本组唯一一轮整体独立 Reviewer。禁止向人提问，禁止派人、主动注册唤醒或发消息，继续派发必须逐字传递 prefix 原文。只读检查代码、实提交、现场原件，不得改写除指定的一份外部报告之外任何文件，不得执行 Git 写操作、启动网关、跑容量或编译测试、push 或 PR。不要阅读同轮另一位审查报告或影响其他审查。T=T，A=T/A，F=A/formal。必读 T/mission.md、T/decisions.md、A/r1.md、r2.md、r3.md 的用户要求和仓库 AGENTS.md、.agents/skills/wing-review/SKILL.md。用户本轮优先。全组独立验证交付范围为 F/{cap,cap-extra,control,accept}/ 下 ledger.md、decisions.md、handoff.md、设施、命令和证据，以及 A/ledger.md、decisions.md、handoff.md 早期记录。重点以 F 四份正式证据为准。各小项已有单审，不复审，不给产品打补丁。
>
> 当前新工作树 R1 5695c0fa38f0b96e74ddc9826c23ef4f5614b12a，对照 R0 a97bd697550c1f79ef5fb9ee933c834252755772、唯一行为基线 PY 3969411147d84ad89946a90a1cc1a3e16a94dc95、仅 Hook 345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac、性能 Go f6547f9b11836f45be5dc587d3f43f0ee3a5abcf。必须读真实提交。既有独立 git 库 A/cap/facility 99bcd1a203831ea30d5283766c4816a4cc40b96a，A/control/facility 7d86b00984f066282794ac4807a7eb4855c2722c，A/accept/facility 50957cfbd63221d231405265a7dff9d0649961ce。正式阶段各独立库 F/cap/observer cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f、F/cap-extra/observer 168ce18804f2d7db03eb0e717f172392552f9808、F/control/observer f5fd9159d80a6f288abd7980eb862d37668b9eac、F/accept/facility 0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15、F/accept/supplement 730ef0bbede05e26fbd687ee2e0f8b6c50b5de33，含台账所列实跑中间版本。检查三路合并后的交叉证据、遗漏、假阳假阴、判据漂移、误删正确性同步和未经批准的资源控制。任何建议也要有 PY 证据和具体交错，不可要求新增配额、重试、改参数或抹去原失败。区分产品现存失败、设施缺陷和外部观测边界。报告按 B/S/N 给文件行或原件、具体证据、影响和可操作处置，列核验清单、置信度与结论。只向自身最终答复写结论、范围 SHA、风险与待决和报告路径后结束，系统自动投递。
>
> 你的视角为架构，唯一写入 T/A/formal/review/arch.md。在 W/rp-A-review-arch 只读。按 wing-review 七项及专项判据，重点审 A 整体验证设计与分层归属、独立性、可复现、口径一致性和接缝。核查采集是否污染主测、Go/R1 同档与锁/CPU 归因、受控证明力和 R1 叠加的旧门、正确性同步、监听归属、原生/替身、例外边界、LLVM 插桩与覆盖口径。先检查验收能否误判及真实影响，避免以风格替代事实。
