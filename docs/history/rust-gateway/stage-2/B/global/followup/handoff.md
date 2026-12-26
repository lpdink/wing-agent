> 来源 `T/B/global/followup/handoff.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 全局退修补充交接

产品从 `b04fb8719343f0890d6e40ef35671aca4bb70016` 继续，最终 `a664cde0a07330a322ea33537bbc386457a3066f`。`7498233a` 修正真实 Hub 的取消激活、共用帧和 Aside 的顺位与准入。`889e00c8` 增加真实 Hub 代次及物理顺位寿命回归。`726f3257` 把旧刷新尚未判定的事实留给赢家，并增加旧刷新冲突的回归。`a664cde0` 让真正的替代返回 409，同时保留普通绑定失败原 400。未重新设计 B3 或 S5，未更动握手、普通 HTTP 入站、客户端、Cargo、C/D 或发布。 [逐项裁决](global-disposition.md)

## 命令与原件

- `probe/followup-export.sh` 从目标 Git 对象导出。`probe/run-followup.sh` 执行双候选、真实 Aside，`probe/run-pressure.sh` 执行 33 次实际工具 Write，`probe/followup-extra.sh` 执行过滤/取消/旧独有 Aside 及设置和跨 SID 顺位。每案隔离网络、PID、HOME、WING_HOME、临时目录与假 Provider。 最终端点原件（`resume/checked.status`）
- `probe/global-matrix.sh checked-matrix` 延续上轮门控与 `LD_PRELOAD` 实际 errno，使用最终源码导出。`probe/final-originals.sh` 保留原版 pytest 原断言和时限。 传输状态（`resume/checked-matrix.status`） · 原版（`resume/followup-originals.status`）
- `probe/closure.sh` 早期锁定和普通包从 `889e00c8` 编译。LLVM 阶段在最终 `a664cde0` 提交后开始，入场的源 SHA 已记录。`probe/exact-gates.sh` 在该套件退出后对最终 SHA 单独运行锁定编译、完整普通包、域测试、fmt、严格 Clippy、注释预算及基线差异检查。Cargo jobs 2。 LLVM 源身份（`logs/shared-coverage-source.sha`） · 早期普通及最终 LLVM（`resume/closure.status`） · 最终普通（`resume/exact-gates.status`）

## 原件和边界

- 上轮 facility 和所有工作树原件保留，补充验证只写本目录。上下游成功态、真实失败及逐实例账继续按原规则，不增加额度、工位、期限或外部重试。
- 首批负例装夹的 codec 锚点不匹配、第一次同锁登记 B 超时、Aside 选错假模型，以及把冻结版 400 当作 409 的断言错误全部保留。精确复现改用 B 先取得请求序号、独立 FIFO 释放 A、真实 B 准备故障，并按实际 HTTP 结果断言。首个修后交错在读取正文前给 `max_queue=1` 的接收器发 Ping，收到业务帧造成暂停而 Pong 超时。改为先完整读后继再查 Pong，成功和失败原件分列。 首批错误（`resume/baseline3.status`） · 第一次修后（`logs/candidate-race.log`） · 冻结精确交错（`logs/fifo-status-race.log`）
- 一个活动物理订阅的可用帧已占顺位时，同物理实例较晚的普通发布按真实 FIFO 等待这个位置。只有尚无资格的 replay 准备环节不占位置。锁定 Python 在同一无挂起区间完成快照与开始入队，不公开 Rust 的 native 装夹窗口。

早期 `889e00c8` 普通完整库 **1203 通过、1 失败、5 忽略**。还没有限定到真正替代的 409 映射误分类了原仿真 registry 的普通 400 拒绝，首栈为原 `session_http_subscription_races_and_idempotent_unbind` 第 652 行。修后依据内部替代错误身份保留两条外部状态。没有删改或重跑原版断言求绿，最终 SHA 独立运行。 普通首败（`logs/final-suite-lib.log`） · 修后实网 409（`logs/checked-race.log`）

最终串行 LLVM **1205 通过、0 失败、5 忽略**。其中原物理 128 MiB 与 +1、首回放和完整刷新、原绑定拒绝、真实 Hub 代次、旧刷新未决回归均通过。B 生产库 **7665/8473（90.46%）**，全 Gateway 生产库 **62202/67809（91.73%）**，`owner/stream.rs` **692/849（81.51%）**，主入口 **54/55（98.18%）**。早期域使用 `889e00c8` 工件，同样留下原 400 被错译的失败。最终严格 Clippy 仅见原有 Cargo manifest 提示。 LLVM 全包（`logs/final-suite-coverage-tests.log`） · B 覆盖（`logs/final-suite-coverage.log`） · 整体覆盖（`logs/overall-coverage.log`） · 早期域首败（`resume/final-domain.log`）

最终源码已过 14 个私有门控实网组合，原运输矩阵 20 个 TCP 子项 + 五个真错误回归全部通过。有实际 33 次 Write、UUID/磁盘一致、tip 独立放行、慢 Aside、65 工具回放、跨 SID/重订、529、256+256/默认 512 以及 EAGAIN 原件。 实网（`resume/checked.status`） · 运输子项（`resume/checked-matrix-tcp.log`） · 真错误与阶段状态（`resume/checked-matrix.status`）

最终锁定二进制的原 `test_frame_chunking.py` 三轮各 3/3，六条健康流各核 120 个有序分片、终态与实际释放。真实原生 134,218,621 字节首回放 HTTP 200、慢端 1013、健康端完整 ACK 与 `done`。旧工具真实回环 4/4，A 八项全过。同物理 replay 已含 UUID 的晚发零额外收费。真实 9986 层原文件按摘要复验冷开、两类 fork、释放与重开。初次 9986 的同级索引文件漏拷为夹具失败，保留并补拷原索引。OpenAI、Anthropic、宽 Notice、取消、深 WS 与原大历史均通过。 最终原版（`resume/followup-originals.status`） · 9986 首次装夹（`resume/final-deep-9986.log`） · 9986 正式（`resume/final-9986-frozen.log`） · 其余原件（`resume/final-deep.status`）

最终普通库 **1203 通过、2 失败、5 忽略**，入口 **4/4**，doc 0 项，独立域 **133/133**。两项普通失败分别为 C steer 的 1025 档原 90 秒截止和归档轮转原 30 秒截止，历史同名失败见前阶段 B 原件。此次冻结起点上一轮普通包两项均通过。最终 LLVM 两项均通过，普通首败未重跑，未改 C 或存储。最终普通包原绑定 400 和两条大回放已通过。最终锁定构建、fmt、严格 Clippy、注释预算及对 R0、全局审查冻结和本轮输入的差异检查退出 0。 普通全包（`logs/exact-suite-lib.log`） · 历史同名失败（`../../phase4/join/logs/integration-suite-lib.log`） · 域（`resume/exact-domain.log`） · 静检和退出码（`resume/exact-gates.status`）

产品树与增量设施树干净，本轮记录的全部验收进程已退出。 证据哈希（`evidence.sha256`）
