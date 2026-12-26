> 来源 `T/B/decisions.md`，原件第 199–228 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)
>
> 原件分段 [1](decisions-01.md) · [2](decisions-02.md) · [3](decisions-03.md) · **4**

## 第四阶段真实合并与 C 工具事实最小接线

本轮 `d0941683c53ecc11a9d3904b7496767dca10c9d3` 更新上轮 B-join-G04 未决。行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，同轮负对照为 B 第三阶段 `9cca8103` 及首亲 `09fe92d1` 的实际证据。逐文件裁决、原命令和失败记录见 [执行表](phase4/join/decisions.md)、[交接](phase4/join/handoff.md) 及 五处冲突原件（`phase4/join/merge/merge.log`）。R0 控制项逐项基线继续使用第一至三阶段记录，未给新合流交错虚构 R0 同输入结果。

|编号和执行路径|对象、原边界及不变量|合并处置和本轮实证|
|---|---|---|
|B-join-G04、C B3/S2。`Invocation::emit` → `Journal::publish_fact` → `EventSink::prepare_tool_fact` → owner → outbox|PY `_schedule_send` 按每物理连接实际帧长持有至写完，等于 128 MiB 可入。R0 的其它预算不能替代此账。上轮 33 次 4 MiB Write 计 0（`phase3/join/eligible/resume/external-tool-pressure.log`）|保留 tip 内成功持久确认与按序选择，释放 tip 后仅等帧准入，Ask 同步不变。31 帧 130034626 字节加 4194666 字节越界，首投影门内即收到 1013。健康端 UUID 盘序和其它 SID 独立 ACK、正文及终态核实。压力（`phase4/join/resume/integration-fact-pressure.log`）、tip 交错（`phase4/join/resume/integration-fact-tip.log`）、EAGAIN（`phase4/join/resume/integration-fact-errno.log`）|
|B-join-G03/G04、Xdeep B5、Xvalues，Event、WS wire、HTTP routes 及两处旧 budget|R0 有额外 HTTP 拒绝，PY 真实分片和连接顺序按原规则。未送快照不能充当去重切点|删除旧 budget 与对应旧测试，保留栈安全 Event、宽标量、物理序号、激活资格。首快照和刷新都未发送的 254 层交错，两个实例均收到真实 UUID 和终态。深切点（`phase4/join/resume/integration-deep-cut.log`）、9986 原件（`phase4/join/resume/integration-deep-9986.log`）、重订及饱和门（`phase4/join/resume/integration-tcp.log`）|
|E-A2-07/08、B 正确 B2/B3、C B3，HTTP ACK、初始回放及 WS 回收|R0 原分片测试通过，前一合流慢端未收到 Close。首亲超大首回放曾在整包 HTTP 时限失败|未动截止或负载。两条原回放独立和两整包均通过，134218621 字节原生历史另见 HTTP 200、WS 1013、健康 ACK（`phase4/join/resume/integration-real-oversized.log`）。原版三轮（`phase4/join/resume/integration-frames-audit.log`） 核每轮两个健康端各 120 片段和终态|
|B-join-P01/P02、E-A2-01/02/04，独立入场与真正失败|R0 第五、第三、129/257 与并发 Aside 曾提前拒绝。PY 无该工位，真实系统失败继续暴露|A 八项（`phase4/join/resume/integration-a-controls/summary.json`） 与 529、256+256、默认 512 通过。每个有资格的并发事实可能触发一次原生编码工作，未增加共享限额。普通整包 1025 steer 及归档轮转时限失败保留，LLVM 整包（`phase4/join/logs/integration-suite-coverage-tests.log`） 单独记账|

## 全局审后 B 处置

冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8` → `0f9a20163a1558b4072417d070f754c212c19220`。沿用 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`、R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。[逐编号四端处置与能力边界](global-disposition.md) 为本表最新组成部分，覆盖早期临时方案。[原件与执行命令](global/cut/handoff.md)。

|审查项|原差异与 PY 对照|裁决及复验|
|---|---|---|
|正 B1、B-join-G03/G04|R0 双发，冻结版已交终态后用旧快照覆盖。PY 同步快照入队无挂起|同实例同 SID 在切点交接，成功后按原顺位投唯一前缀和后继。失败恢复旧流。仅候选不预扣，共同必收只收费一次。最终五案（`global/cut/resume/fixed-cut.status`）|
|正 S5、B-join-P01/P02|PY 同步和 R0 旧 worker 均无冻结版的未认领交接槽。冻结版成功通知后取消在 Tokio 析构，任务计数已清|原生 worker 持结果至认领或析构完成。真实 12583371 字节与关停（`global/cut/logs/fixed-codec.log`）|
|架 B3、B 正确 B2|PY 直发排在 0 帧后，R0 共队列排在 120 帧后。冻结版首帧已有工具机会|保留实际 writer 和业务截止。新增持续 240 条单帧的回归。最终实测第 1 帧后收到工具（`global/cut/logs/fixed-tools.log`）|
|架 S1、B-join-G03/G04|R0 和冻结版将设置与列表写在早选事实之前。PY 真实 FIFO|已获资格的普通发布共用物理顺位，候选新独有在成功前只记前序。取消和写弃置结算。重订下 33×4 MiB 旧独有、交集、成功、取消、纯候选五组均实测。五项压力（`global/cut/resume/exact-pressure.status`） · 满额回执（`global/cut/logs/cut-settings-full.log`）|

## R7 全域合流 B/C Dream 1011

唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`、R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 沿用原表。新增反例使用 D 已存 `44562e4b` 和 `577af613` 及标准合流 `431cbc7b27f281bf9551df0f1ecd6971433a4373`，本轮未给 PY/R0 新增同案运行。最终 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。 [D 原诊断](../D/global/verify/diagnose/global-disposition.md) · [接线逐项表](dream/join/decisions.md)

|编号与调用链|依据和旧行为|处置、实测及边界|
|---|---|---|
|B/C Dream 1011、B-join-G04。`DreamEvents` → `Bus` → `Hub` → 原 WS writer|PY Dream 生成后发布终态与通知，沿原逐连接帧账。Rust 直接 Bus 丢弃专用 AsideTerminal 的 settle，已选收件人等不到准入，触发真实订阅失败。D 原脚本在合流标准网关 首次复现（`dream/join/logs/base-original.log`）|仅专用 AsideEvents 使用原结算回执。后台 Dream 经弱引用转发，由原任务在锁外等待实际帧准入，不等网络写完。保留通知顺位和真实失败。六普通轮次和第七次 Dream、落盘、重启、无订阅、独立 Aside 及取消关停见 原版（`dream/join/logs/joined-original.log`） 和 强化六案（`dream/join/resume/joined-matrix.status`）|
|正 S5、架 S1 邻接。实际准入失败与物理实例|工作线程启动失败必须可见，不能靠屏蔽 1011 通过|中间版曾因生产弱引用走默认路径而未实际进入原生派发。最终 注入 EAGAIN（`dream/join/logs/joined-admission-fault-gateway.log`） 留下发布与订阅失败，故障端 1011，独立端收 notice 并 Pong。原 TCP 精确 128 MiB 与 +1 通过，未额外生成同体积 Dream。无额度、业务时限或公开协议变更。|
