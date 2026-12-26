> 来源 `T/A/accept/decisions.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A3 验收设施决策记录

行为裁决只用固定 PY 对照。A3 准备设施，无 Rust 产品资源策略改动。以下各项按任务根 `decisions.md` 字段记录。覆盖率和并发工位是验收方法，Cargo jobs=2 是编译约定。

| ID | Rust 位置和执行链 | 对象、单位、作用域、生命周期 | R0 满载行为 | PY 路径和证据，或交错及不变量 | 处置及理由 | R0/R1 验证与风险 |
|---|---|---|---|---|---|---|
| A3-ENTRY | `Makefile` 的 `test-probe` 和两套冻结树，候选 `crates/wing-gateway/src/main.rs` | 一次正式运行、完整节点、每次独占 PID 和网络 | 未测容量，沿原 gate | 固定 PY Make 构建本树 CLI、`wing_probe/env.py` 启动原网关；固定 Hook 仅场景改动 | 设施保持原选择、时间和并行。双树同一 release ELF，默认套件定位实际 Python launcher | 双树收集各 1067 同序，固定 Fleet 来源与 CLI 入口已核对。正式 Rust 候选等待 R1 |
| A3-PROCESS | 入口参数到 socket bind/listen，`crates/wing-gateway/src/config/mod.rs`、实例锁和故障恢复 | 每次启动、每 case、进程终态、单监听端口 | 未作 Rust 运行结论 | 固定 PY `config/loader.py` 保留空 sessions 路径回落；`wing_probe/env.py` 有端口预留释放竞态；`test_gateway_single_instance.py` 保持同数据根单写者 | 保留 PY 路径解析、拒绝结果和出错信号。用 worker TID、子 PID、socket inode 和终态取证。旁路地址拒绝只用于设施隔离 | Hook Python 具名故障及同根实例锁两项实跑通过。离线同端口反序样本通过。R1 每一真实监听和诊断时序待正式联读 |
| A3-HOOK | Probe 断言到 Rust release；`_steer_prepare_gate.py` 的真实闸点 | 单 selector、启动、FIFO ready/release/ack、原 teardown | R0 上轮仅作判据参考，无本轮结果 | 固定 PY 原断言、固定 Hook 原件和与 PY 的冻结差异；三项日志路径和一项 coverage 断言保留 | 只将原版 call 首败且 Hook 完整通过列为归因候选；逐项审源码、原栈和混合保留断言。有歧义依同绑定复跑。正式 dump 保持原 on-fail | 固定差异 `1e7626c1e3afaa0b6ed393b72bf4f78eeb6d5143a07827d76c41ab2ce89e5ce1`。定向命令参数已预检，Rust 闸点待 R1 |
| A3-COV | `wing-gateway` 自身 lib/bin 单测，生产 bin 与 rlib 的 LLVM 映射 | 每 SHA、每生产 Rust 源行、单独 instrument target | 只做 R0 生产源和测试归属静态核对 | 单测命中、生产零映射和来源范围沿前次方法；注释、测试、失活范围必须分别有代码或映射依据 | 映射并集减有证据的测试行，整数门槛 90%，生产可执行未映射和 SQL 另报。双 harness 成功方可过门槛 | R0 静态列出 201 生产文件、76 测试专属，未导出生产覆盖。迷你分母 12/22、生产独有行和测试字段跨度通过；100% 失败 harness 拒绝。R1 正式结果待得 |
| A3-POLICY | 产品各域资源路径与正确性同步在 R1 域报告裁决 | 全局或每对象的具体阈值、同步区间、释放和并发交错 | 本轮任务无容量验证 | PY 每连接待发 128 MiB、8/16 MiB 帧边界和同数据根实例锁由原代码支持，其他保留项需逐域举证 | 本设施不修改产品配额与同步。审查要求同连接顺序、历史和 Wake 正确性在域报告给出交错证据 | 待 R1 与分域真实 HTTP/WS 并发证据联读。全量和覆盖率不单独证明资源对齐 |
