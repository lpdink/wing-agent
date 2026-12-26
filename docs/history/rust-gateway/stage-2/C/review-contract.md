> 来源 `T/C/review-contract.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是本轮 C 整组唯一双视角中的独立 〔执行身份〕 Reviewer。先读 T/mission.md 和同目录 decisions.md，仓库 AGENTS.md、.agents/skills/wing-review/SKILL.md，用户本轮覆盖通用流程。实际提交范围 a97bd697550c1f79ef5fb9ee933c834252755772..4d9534c2b315c00529343730eea2c127db4f4007，含全部合并父、返修、组内接线；唯一 PY 3969411147d84ad89946a90a1cc1a3e16a94dc95。审 crates/wing-gateway/src 下 session（除 http 和 api.rs）、agent、storage 整体，追跨层边界，区分 C 组可修和外组需接线。必须独立看真实提交，双向查误删同步和未经授权资源控制，包括依赖、固定工位/批次、跨会话锁、容量满错误、阻塞工作回流、完整业务到达、失败可见。你提出的建议也必须举出 PY 可执行链证据或破坏正确性的交错。不能自己批准限制。只读，禁止改代码、git 写、派人、push、PR、提问、操作旧树、生产网关或真实数据；只写指定的一份外部报告，不往其他路径放交付物，实测只用隔离临时环境，按 mission 隔离 PID/网络/HOME/WING_HOME/端口与编排环境，jobs 2。用 B/S/N 列问题、文件行号、证据、建议、验收方法和验证结论、置信度。工作树保持干净。最后给受审 SHA、报告路径、验证、风险未决和结论。
