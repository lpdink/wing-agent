> 来源 `T/Xdeep/global-aux/ledger.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# S4 验收台账

- 独占 `rp-Xdeep` 从 `aa26842c` 快进到精确 `44562e4b166291e3ea8d2415332e04e8a989cde8`，提交 `0ca9fb28`，父亲为该快进点。最终 `ff51ba3126cb967cbac1111123cd5e05b57c6c4f` 追加首轮询前拥有写入输入。代码变化限 aux 所有权、guard 恢复和对应测试。 快进（`logs/fast-forward.log`） · 提交（`delivery.sha`）
- 新进程 PID、网络、HOME、WING_HOME、会话根隔离，Cargo `jobs=2`。锁定 Python 源码从 `3969411147d84ad89946a90a1cc1a3e16a94dc95` 归档重建。 隔离入口（`isolated.sh`） · 锁定域入口（`run-rust.sh`） · 四路探针（`run-guards.sh`）
- 锁定 build、fmt、注释预算和 diff check 通过。Storage 146 项通过，含 128 KiB 冷线程、深对象写盘与内存所有权、回切、坏证据保留与 pending 既有回归。真实 R0、快进父版与修复版十案使用相同字节，Python 实际读取同输入。留有修前 synthetic fence 的正常 shutdown 非零结果。 构建（`logs/build.log`） · 域原件（`logs/test-storage_.log`） · 三端矩阵（`logs/guard-comparison.tsv`） · Python（`logs/python-aux.log`）
- 真实最终网关复验原 130 层 pending 应用、1500 层 metadata 更新、归档恢复和二次冷开。 回归状态（`logs/regression.status`） · 产物散列（`gateway.sha256`）
- 严格 Clippy 通过，Cargo 仍列出四项既有 manifest 未用依赖提示。普通 owner 域 160 过、1 项 steer 失败，compact 5 项全过。 Clippy（`logs/clippy.log`） · owner（`logs/test-session_owner_.log`） · compact（`logs/test-agent_compact_.log`）
- 首提交插桩全包 1196 过、5 失败、5 忽略。失败为两条订阅回放超时、WS 慢端积压断言、owner 长事件超时、archive 并发解析/打开超时，最后一项未插桩 storage 域通过。插桩 steer 通过。增量覆盖 96.3%（207/215），排除专用测试文件的网关行覆盖 91.83%（含内联单测）。LLVM 提示一个函数映射不一致。 插桩套件（`coverage/suite.log`） · 增量（`coverage/patch.log`） · 总体口径（`coverage/gateway-lines.log`）
- 最终 `ff51ba31` 插桩全包 1196 过、5 失败、5 忽略。两条订阅回放和 archive 并发超时再次出现，另两条工具回收/写入用例未插桩单跑均通过。增量覆盖 96.5%（222/230），LLVM 仍报告一处函数映射不一致。锁定最终 storage 146 和 compact 5 项均通过。最终网关三项复验通过，十案守卫输入和输出与先前合成对照一致。 最终套件（`release-coverage/suite.log`） · 增量（`release-coverage/patch.log`） · 网关行统计（`release-coverage/gateway-lines.log`） · 最终构建和实测（`logs/release-probes.status`） · 最终 storage（`logs/release-test-storage_.log`） · 工具单跑（`logs/tool-controls.status`）
- 最终 owner 域 161 项全过，严格 Clippy 通过。精确父版和交付版各 6 条单跑全过，含 steer、两条回放、WS 慢端、owner 长事件和 archive 并发。两个最终插桩工具失败另做最终非插桩单跑，也通过。 最终 owner（`logs/release-test-session_owner_.log`） · 最终 Clippy（`logs/release-clippy.log`） · 父子单跑（`logs/controls.status`） · 工具单跑（`logs/tool-controls.status`）
