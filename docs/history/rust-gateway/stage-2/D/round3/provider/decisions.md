> 来源 `T/D/round3/provider/decisions.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第三轮增量决策

## 保留的物理约束

- **24（正 B6、架 B2、原 16）** `Transport::new` 只解码配置并建立一代独占 HTTP Client。`Client::post` 在 `Pool::acquire` 领取与连接所有权绑定的租约，排队状态只在短同步内登记，等待发生在锁外。默认 2000 和等待是锁定 HTTPX/HTTPcore 的每客户端物理池语义。公开证据由 2000 个互异的 TCP socket、每 SID 的 WS 正文前缀、2001 个 Provider in-flight、异池先行以及真实归还前后观测构成。组件单测另直接断言实际 pool waiting 长度、队首取消、物理槽总数、跨代独立和释放后授予。供压 HTTP 预置最多同时 40 个控制请求，测量窗持有全部目标 socket。 时序复算（`logs/physical-audit.json`） · 冻结产品实网（`logs/final-physical-default/run.log`）
- **25（正 B6、架 B2/B7）** 配置缺省 2000，null 沿用 HTTPX 100，显式 1、23 分别实际占满。客户端归还时 HTTPcore 以全池物理连接数和 `min(20, max)` 裁决闲置，不按每主机 idle 数计。`Pool::assign` 活动进退时处理过期及闲置，闲置时没有巡检任务。正 `2^64` 由合流具名值接线按原配保留并超出可表达的连接租约空间，实际持有 2001 时第 2002 条不等待。 显式 23（`logs/final-pool23/run.log`） · 空闲（`logs/final-idle/run.log`） · 超宽（`logs/final-physical-wide/run.log`）
- **26（正 B6、原 18）** 正常正文终止、取消、实际断流和重载各自归连接租约与 generation。握手成功或模型终止事件尚不代表 Anthropic HTTP 实体已结算。101 个附加报头以真实 wire 解析验证，普通响应及含 101 个附加短头的响应均一次模型请求。保留 GET/WS/API 与既有业务钟。 101 响应头（`logs/final-response-headers/run.log`） · EOF 正反例（`logs/final-anthropic-eof/run.log`） · 两代和真实 401/429（`logs/final-lifecycle/run.log`）
- **27（正 B10、架 B5/B7，C 正 S3）** `rg` 核对 C 最后调用已消失，仅删 `TokenCount::storage_bytes`。严格 lint 从原 Provider 一项和 B 九项缩为 B 九项。`TokenCount` 的解析、显示、序列化和值转换继续由原调用使用。 基线严格 Clippy（`logs/base-clippy.log`） · 候选严格 Clippy（`logs/current-gates/clippy.log`）

## 跨域失败和接线

| 现象 | 实证与位置 | 待归属处理 |
| --- | --- | --- |
| Aside 真实 loopback 仍期待旧拒绝 | `agent/aside/tests.rs:908` 对成功值 `unwrap_err()`。固定合流和候选均复现。输入、正文和退出原件保留 | C 更新旧容量断言，保留真请求、长内容和结果顺序。Provider 连接租约正向断言维持 |
| Compaction 等待未消费的 Retry | `agent/compact/tests.rs:3719` 在首个文本后等待 `discarded_attempt`，实际 Provider 需继续拉帧到截断和 Retry。固定合流已捕获 `Elapsed` | C 夹具继续驱动到实际 `RetryDelivery`，在交给事件消费者或确认前挂原屏障。保留 SSE 有序消费、草稿丢弃、无重复调用及真实取消 |
| 1024/1025 steer 装配测试误将 Ping 当成业务 TEXT | `session/owner/tests/composed/wire.rs:158` 的共享辅助拿到真实控制帧 Ping 后 panic，固定合流单项同样复现，发生约 20 秒。首轮全包也捕获该 wire 原件 | C/B 按共享 peer 归属在测试 helper 处理实际 Ping/Pong 再做原 TEXT、所有 RID、交付和历史强断言。保持现有业务窗口和 B 心跳 |
| 两项 B 大回放在最终全包发生 HTTP 超时 | `session/http/tests/resources.rs:309/766` 对真实 `/api/session/subscribe` 的请求超时在 `session/http/tests/mod.rs:152` 暴露。首轮两项原断言通过，两次重叠全包均失败。保留首败和对照 | B 定位实际初始投影、检查 ACK 与编码耗时。保持原 payload、HTTP 请求时间和 WS 业务断言。本轮只登记所见条件 |
| 九处严格 Clippy 阻塞 | `session/http/budget.rs` 的五个旧常量、`charge`/`charge_event`、`check_replay_event`、`WsEvent`、`event_resident_bytes`。因 lib/test 构建重叠，报告按诊断行归并 | B 核实投影有无用户后处理旧定义。本域清除唯一 Provider 诊断 |
| 首轮权限用例未发生应有的 EACCES | `unshare -Ur` 子进程有 `CAP_DAC_OVERRIDE`。`native_metadata_permission_fault_allows_reclaim` 首轮拿到 Ok。冻结 runner 建隔离环境之后去掉两项 DAC 绕过能力，原用例恢复真失败与重建断言 | 仅验证隔离修正。原首败 `logs/current-gates/full.log`，修正的单项 `logs/real-permission.log`，全包原件 `logs/full-standard-permissions.log` |

Xvalues 的深配置、宽重试与自由值表示，Xdeep 深历史，Fleet、入站 HTTP 和真实业务超时按原归属。当前宽连接字段行为经公开实证，未扩大其分工。Xhttp 原锁定 PY 默认 certifi 与平台根库差异在本轮 TCP loopback 之外。 [Xhttp 原交接](../../../Xhttp/handoff.md)
