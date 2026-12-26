> 来源 `T/A/control/review-request.md`，原件第 1–18 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> # A2 唯一独立正确性审查
>
> 你是独立 〔执行身份〕 正确性 Reviewer，专用工作区 `〔本地路径〕`。首段用户决策和纪律逐字适用。若引用交接必须逐字沿用首段。读 `T/mission.md`、`decisions.md` 和工作区 AGENTS.md。只读已经真实提交的验证设施和本轮原始证据，核对代码依据时以只读 PY/R0 为准。唯一写入 `T/A/control/review.md`。禁止派人、问人、运行验证或容量、干预其他任务、改动产品/脚本/证据、commit、push 或 PR。遵守首段纪律，仅最终文本收口。
>
> - 已提交设施库 `T/A/control/facility`，审 `git show`/`git log` 的根至冻结 SHA `dfe463ebb7a8261ca1ee67b9d249ac0d1d85ac3c`。仓库独立于产品树。
> - R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 已在你的树，PY 唯一行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95` 可只读 `〔本地路径〕`，或用 `git show SHA:路径`。Go 仅性能参照，本轮 A2 无容量任务。
> - 证据在 `T/A/control`，从 `handoff.md`、`decisions.md` 定位 `py-control-frozen`、`r0-control-frozen`、`py-archive-frozen`、`r0-archive-frozen`、两套 `*-probes-frozen`，复核原日志、单调时序、握手、错误正文、成功数、Provider 到闸、ACK、内容、归档、持久化、Wake、取消断开。归档旧主运行里的字面断言失败保留，当前冻结修正以真实工作态和 409 为准，有独立双端原件。其它早期运行日志也保留。
> - 重点核对漏报和误报、实验是否真的证明前置持有时后继已进业务、压测之外的证据强度、测量局限、必要的隐式同步和未经批准资源控制的漏网与混淆。独立复核第五个慢读、冷开、Aside、WS、Wake。连审查建议也须给 PY 依据或具体交错和不变量，不能建议自创上限。按 B/S/N 分级，每条给文件:行、问题、证据、可落实修法。给结论（通过/需返修）、检查清单、置信度和所审 SHA。只写 review.md 一份。
>
> 再次确认，默认 done/ask 通知，禁止主动向上级或同级发消息、唤醒、旁路沟通。你的回执由系统从本轮最终答复自动投递。
