> 来源 `T/B/phase4/join/decisions.md`，原件第 1–25 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 第四阶段合并裁决

冻结行为样本 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，Rust R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，阶段三共同合流 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。保留原 [B 台账](../../decisions-01.md)、B 三阶段处置（`../../phase3/join/eligible/decisions.md`） 与 [Xdeep × Xvalues 台账](../../../Xdeep/join/decisions.md)。

## 五处真实冲突

|文件和原编号|裁决及理由|
|---|---|
|`boundary/event.rs`，B-join-G03/G04，Xdeep B5|合并两边 imports。保留第一亲对 `Event` 的栈安全克隆、析构和 Debug。保留第二亲发布序号、精确物理实例、待准入句柄和绑定结果。Rust 自有释放不会递归消费 9986 层历史。|
|`platform/ws/wire.rs`，E-A2-07/08，Xvalues 标量|普通编码和源端预准入共用 `WireEvent`，按 kind 共用 formatter。`notice` 使用 `RetryNotice`，宽 `max_attempts` 与非有限 backoff 在同一 wire 入口保留原字面。深快照、工具实参继续用 Xdeep 的 `JsonValue`/`PydanticValue` 和持久报告字段处理。|
|`session/http/budget.rs`，C B3/B5|按第二亲删除无调用者的旧 HTTP 预算。深文档是否可编码由原 `history_wire` 入口判定。按连接账由 WS 实际分片决定。|
|`session/http/budget/tests.rs`，C B3/B5|随孤立模块删除其旧测试。真实大 GET、首回放、刷新、ACK 与错误原断言继续执行。|
|`session/http/routes.rs`，B-join-G03/G04、C S2、Xdeep B5|以 `SocketEvent` 接贯穿 turns、已收费写入与接入 cut 的新签名。保留实际历史快照的入口校验，即使 `replay:false` 也校验刷新。无合法快照时，HTTP 的 pairing cut 和 owner 的事实 UUID 状态均不因未送数据改变。|

自动合入接缝检查了 `session/http/{mod,binding}.rs`、`session/api.rs`、`session/owner/{mod,operations}.rs` 与 `platform/ws/{queue,registry,connection,tests}.rs`。owner 创建初始资格时校验同一快照。一个被跳过的刷新依原 owner 选取次序恢复上一状态，再判断已选后继。绑定完成前仍由 HTTP 代次、候选 claim、物理 `Client` 与取消令牌约束。旧活跃代已选工作由原 `PublicationTurn` 排到前缀之前。 三方原件（`merge/`） · 解决差异（`merge/resolved.diff`） · 精确父链（`merge/parents.sha`）

## 持久化工具事实 B-join-G04、C B3/S2

|执行链、单位与持有期|PY/R0 与修复前实证|本轮处置和验收|
|---|---|---|
|`Invocation::emit` → `Journal::publish_fact` → `EventSink::prepare_tool_fact` → owner 选取 → `Registry::admit_live_event`。tip 仅持久确认并选定本次发布、物理实例、每连接顺序。慢端持有的实际帧字节贯穿已准备、待 FIFO 与写入中。|PY `event_bus.emit` 按白名单选一次，真实 `_event_frames` 后 `_schedule_send` 在每物理连接待发队列扣真实帧长，原 128 MiB。上一轮真实 33 次 4 MiB Write 各有声称和磁盘事实，物理慢端在第一投影门内待发为 0。R0 此处的历史和入口限制见原组表。|`diff_content` 持 tip 选取，释放后由已存在的独立 C tool task 直接 await 现有原生 offload，真实帧准入即返回。保持同步 `Ask`/`ask_settled` 和原 append/取消语义。费率、写截止、业务超时均沿原值。真实 EAGAIN 或编码错误区分于磁盘写确认，落盘事实保持真实。 原负例（`../../phase3/join/eligible/resume/external-tool-pressure.log`） · 本轮 33×4 MiB（`resume/integration-fact-pressure.log`） · tip 交错（`resume/integration-fact-tip.log`） · UUID 去重（`resume/integration-fact-uuid.log`） |

其它原验收按编号继续记录。E-A2-07/08 的首版 `rcvd=None`、真实 Close 和两个健康流核验以 A 原栈（`../../../A/early/control/r1-probes/run.log`） 和新三轮为准。B-join-P01/P02 的 529、256+256 与默认 512 实测以及 C 大历史、独立 ACK 和 Xdeep 全包计时风险见 [交接](handoff.md)。

Xdeep B5 合并专测。254 层工具历史导致首快照与刷新真实未发送，两条不同物理连接都收到已落盘而晚发的同一事实及终态。初始和刷新 HTTP 均为 200。 深切点事实（`resume/integration-deep-cut.log`）
