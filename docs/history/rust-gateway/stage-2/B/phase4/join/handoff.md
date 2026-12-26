> 来源 `T/B/phase4/join/handoff.md`，原件第 1–36 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 第四阶段真实双亲合并与工具事实准入

唯一产品树 `〔本地路径〕`，`refactor/rp-B-merge`。双亲 merge `4c79c33d6e0788b13b1b2bb492aaeb6eff25573c`。父序 `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`、`9cca8103bc218f2910c521a83451aaed8e4742d2`。工具正文预准入提交 `d0941683c53ecc11a9d3904b7496767dca10c9d3`。锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。 [五处逐项裁决](decisions.md) · 原合并（`merge/merge.log`） · 旧阶段证据（`../../phase3/join/eligible/handoff.md`）

## 接线契约

`EventSink::prepare_tool_fact` 同步确定持久事实的唯一发布与物理收件人，返回内部 `EventAdmission` 给调用方等待。`Journal::publish_fact` 在 tip 临界段成功追加记录并完成顺序选择，退出后才 await。`Invocation::emit` 保留已存在的子任务生命周期、已确认工具修改与失败映射。既有投影守护、内容/事实去重和 writer 顺序不变量继续由 B 的 `ReplayEligibility`、`PublicationTurn` 与 outbox 承担。完成准入需要真实性能工作，等待写完成由独立物理连接承担。跨 SID 的正常收件人继续用各自连接的真实预算，无新增资源策略。

深历史路径花费与传输控制拆分。未通过原 Pydantic 入口快照校验的 `sync_session` 或 `session_history_refreshed` 不进 outbox，也不替换已发送快照的 UUID 或工具 pair cut。`notice` 与真实源端增量共用序列器，其宽整数和非有限值继续遵循 Xvalues。 [原深历史](../../../Xdeep/join/handoff.md) · 应用差异（`merge/resolved.diff`）

## 实际验收

|场景|结果|
|---|---|
|前轮 33 次各 4 MiB Write，首投影门控|同一物理慢端接受 31 帧，账 `130034626` 字节，下一实际帧 `4194666`，合计 `134229292` 大于 `134217728`。门内收到真正 `1013 slow consumer`。健康端按磁盘 UUID 顺序收到 33 份逐字完整的事实和 `turn_result`、`done`，并核先入 HTTP ACK。同门内独立 SID 真实取得 HTTP ACK、Provider 文本及持久 `done`。 压力原件（`resume/integration-fact-pressure.log`）|
|同 SID tip、重放及错误|同 SID 第一项 native 准入扣住，第二真实事实已经持久并完成准入，独立 SID 完成，第一条放行后健康端按相同 UUID 盘序收到两条。已在正确快照出现的 UUID 晚发未对新接入连接收费。`pthread_create` 实际 errno 11 保留已写文件与事实。仅该订阅 1011，健康端继续收到已 ACK 轮次的错误终态及持久 `done`。 tip（`resume/integration-fact-tip.log`） · 有效快照 UUID（`resume/integration-fact-uuid.log`） · 故障（`resume/integration-fact-errno.log`）|
|原版 E-A2-07/08|锁定 `test_frame_chunking.py` 三整轮每轮 3/3，同轮两个健康流各 120 个准确有序段及唯一终态、内容、ACK 与释放。 三轮审计（`resume/integration-frames-audit.log`）|
|首次超限回放与完整刷新|Xdeep 保留原 5 秒逐请求截止的 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket` 单跑通过，2.70 s。`session_http_large_replay_and_refresh_ack_and_keep_wire_order` 单跑通过，8.34 s，包含 HTTP ACK、完整初始/刷新分片及后继。额外真实 native 盘样本 134,218,621 字节，冷 GET 核 8 条完整消息、HTTP subscribe 200、无未完整数据帧即真正 1013、独立健康端 ACK/正文/终态、同名替换通过。 原首次回放（`resume/integration-first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket.log`） · 原初始刷新（`resume/integration-session_http_large_replay_and_refresh_ack_and_keep_wire_order.log`） · 原生盘（`resume/integration-real-oversized.log`）|
|深历史、标量和大输入|9986 层原样嵌套对象字节 SHA `fcf71f4e138c5d49372ee906c2b237e05ab969af095d81a961f399ba8b9182a1`，真实冷扫、resume、branches、两种 fork、release、重启和两个子会话重开通过。OpenAI 和 Anthropic 原真实请求精确保留 1100 层和 `18446744073709551617`。Xvalues 真实 RetryNotice 宽整数与非有限值、旧实际接收器、旧 CLI、取消后同/跨 SID 继续。C 原盘大历史和 50001 分支、68 MiB 及更大分片、17 MiB HTTP 输入整行落盘、合法/拒绝快照的同物理 WS 循环通过。 9986（`resume/integration-deep-9986.log`） · OpenAI（`resume/integration-provider-openai.log`） · Anthropic（`resume/integration-provider-anthropic.log`） · 宽值 notice（`resume/integration-value-notice.log`） · 取消（`resume/integration-value-cancel.log`） · 实际历史（`resume/integration-large-history.log`） · 深回放（`resume/integration-repaired-ws.log`）|
|原组合|真实入场、普通活跃同/跨 SID、同物理重订旧/新独有和交集、候选成功/取消、同名替换、65 个工具事实旧批与新批、独立 Aside、529/529、256+256、默认 512、关停及 EAGAIN 通过。A 五项对照和 Aside 9/65、取消均通过。 组合状态（`resume/integration-tcp.log`） · A 对照（`resume/integration-a-controls/summary.json`）|

发布工件 SHA-256 `4e5f53bbfa66dd62e1eb6992258003999fa74744e5330260be7cf9c94229d073`。普通生产和 LLVM 套件顺序执行。启动器在编排进程执行期间加入 fact-errno 条目，导致已完成 TCP 与四项 errno 后的 shell 续行解析失败。原记录保留，续跑只执行剩余项。 启动原件（`resume/delivery.status`） · 续跑（`resume/delivery-tail.status`）

## 风险与范围

- 已提交工具事实由已有 `Invocation` 任务等待准入，一个符合实际接收资格的并发发布可触发一个原生编码工作。任务回执回来前该调用仍被原 toolkit 管理。仅有候选或尚无法判断 replay cut 的接收者沿既有等待资格路径处理。
- 保留 Xdeep / Xvalues 的原边界。9988 层空对象的冷热标题差异，aux/metadata 深值生命周期，新生成工具参数的校验接线仍属原交接范围。此轮实证为原装深历史、已有工具实参、真实 Provider 和 WS 编码。 [Xdeep 剩余](../../../Xdeep/join/handoff.md)
- 合并树的 steer 结果与 Xdeep 父树已留存的组合结果分别记录，steer 仍由 C 负责。两条最重回放原用例的全包结果与独立运行分别保留，以区分 5 秒 HTTP 截止内的真实数据路径与并发套件计时。 旧全包（`../../../Xdeep/join/logs/full-suite.log`）

## 普通包与基线失败

普通库 **1183 通过、2 失败、5 忽略**，入口 4 通过，doc 0 项。两条原大回放在普通全包也通过。1024 steer 完成，第二档触及原 90 秒截止。第一亲已有同名 steer 失败，原栈是业务读取遇 Ping，本次普通包栈是 `Elapsed`，未把两者归为同一直接原因。B 前轮 LLVM 同样记录过第二档 90 秒截止。归档旋转在完成 600 次 resolve/open 后触及 30 秒，历史 B 前轮普通和 LLVM 全包已有同名失败。第一亲的全包没有记录该失败，本次保留普通与 LLVM 的实际结果。未改 steer 或存储。 普通包（`logs/integration-suite-lib.log`） · 首亲（`../../../Xdeep/join/logs/control-suite.log`） · 旧 B 归档（`../../phase3/join/logs/delivery-lib.log`）

串行 LLVM 全包 **1185 通过、0 失败、5 忽略**。两条重回放、两档 steer 与归档轮转都通过。B 库生产行 **7620/8446（90.22%）**，主入口 **54/55（98.18%）**。独立普通域测试 **123/123**，包括 B、边界 JSON 和工具调用。锁定构建、fmt、Clippy `-D warnings`、注释预算和相对两个父的 `diff --check` 通过。Clippy 保留四条已有 Cargo manifest 提示。 LLVM（`logs/integration-suite-coverage-tests.log`） · 行分母（`logs/integration-suite-coverage.log`） · 入口覆盖（`resume/integration-suite-main-coverage.log`） · 独立域（`resume/integration-domain.log`） · Clippy（`resume/integration-suite-clippy.log`） · 退出码（`resume/delivery-tail.status`）

深快照补充分离实测使用真实 254 层工具实参与实际 Write。事实落盘后停住发布，在同一个 SID 进行新的 replay 和已有订阅刷新。首回放和刷新 HTTP 均为 200，无法序列化的快照被跳过。放门后两个物理连接均收到同一个持久 UUID 的 `diff_content` 和 `done`。 原件（`resume/integration-deep-cut.log`）
