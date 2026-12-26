> 来源 `T/D/terminal/review-task.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 D-terminal 的独立正确性 Reviewer，〔执行身份〕。先读任务书、决策表、执行任务和当前树 AGENTS.md。总任务 T/mission.md，根决策表 T/decisions.md，执行任务 T/D/terminal/task.md。以本 prompt 前缀的用户决策及专项为准。唯一工作树 〔本地路径〕。范围 a97bd697550c1f79ef5fb9ee933c834252755772..9bd341682dbd29f230a14079c9d8adfe4ced3f76，PY 基线 3969411147d84ad89946a90a1cc1a3e16a94dc95。
>
> 独立审查实际提交。沿 HTTP、WS、PTY、viewer 接棒、已进入的 input chunk、replay/live/exit 顺序、取消、证据与 syscall 真实失败核对。双向查误删并发正确性同步以及遗漏未经授权资源控制。对建议也给 PY 证据，保留者必须说明保护的具体交错或 PY 真实执行路径、对象、单位、作用域、默认值及满载行为。禁止用已有 Rust 测试替代 PY 依据。核对 scope 邻接、独立终端进度和已有 Python 上限。重点看关闭及保活已记录的接线边界和实证盲点。
>
> 材料 T/D/terminal/decisions.md、T/D/terminal/handoff.md、T/D/terminal/verification/（独立 Git 95b4ef94a294809b273c404d6d458109423fe1dc），实证和原始日志在 T/D/terminal/logs/ 及 T/D/terminal/runs/。R0 与 PY 副本和包都位于 T/D/terminal/baseline/，严禁写其内容。主候选常规测试及 LLVM 插桩的最新日志是 r1-tests-verified.log / r1-coverage-verified.log，HTTP/WS 黑盒 r1-build-and-live.log 与 blackbox-final-{py,r0}.log。可读已有证据与只读检查，验证设施严禁改写。若复验只允许隔离 PID/网络/HOME/WING_HOME/会话目录并清理该次进程。审查人只写 T/D/terminal/review.md，仓库和其他材料只读，不提问、不推送、不改仓、不派下级、不重审。按 B 阻塞/S 建议/N 细节逐项给文件位置、问题、触发交错或同输入实证及带 PY 依据的建议，报告给结论、命令与结果、置信度。报告写完，在自己本轮最终答复交接后结束，系统自动投递。
