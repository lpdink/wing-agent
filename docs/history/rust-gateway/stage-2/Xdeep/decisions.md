> 来源 `T/Xdeep/decisions.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xdeep 机制决策

| ID | Rust 位置与执行链 | 作用域及生命周期 | 冻结上游行为 | Python 对照或不变量 | 处置与本轮验证 |
|---|---|---|---|---|---|
| B6.1 | `storage/json.rs` → `storage/scan.rs` → `HistoryLog::records` 和 `HistoryLine` | 单物理 JSONL 记录，普通流、标题、归档和增量 trace 读取 | 超过 1000 层整单失败，候选只放开会在消费端递归释放 | `store/history.py::parse_history_line` 捕捉原生 `_json` 的 `RecursionError`。锁定 CPython 3.12.13 的余量随实际调用栈变化。1100、1500、9986 合法，40,000 层坏行略过，增量保留物理偏移和 prefix。原 trace 32 MiB 单行仍成立 | 迭代处理已验证 JSON，按照实测入口区分 native 上限及失败行为。五个固定 SHA 真实对照通过法定目标，9988＋空对象的目录首扫有冷暖偏差，保留证据 `verify/python-warm-title.log` |
| B6.2 | `storage/disk.rs::encode_history` → 普通、tracked、compare-and-append、fork staging | 整批在接触日志前编码。普通文件原生编码和内存后端分开 | 1000 层拒绝，整个文件批次拒绝 | `FileMessageLog.append` 整批编码先于打开与写入。原生 40,000 层拒绝，合法前缀零追加，健康后继可写；Memory 没有相应限制 | 迭代编码和迭代析构。原有锁、代际、ACK、proof、回滚和真实 EIO 保持。普通/tracked/CAS 先测拒绝后逐字节比盘，内存普通/tracked/fork 40,000 层逐层核，`verify/storage-regression.log`、`verify/rust-final-eio.log` |
| B6.3 | `boundary/storage.rs`、`boundary/json/tree.rs`、`services/ops/catalog.rs`、`services/memory/trace/projection.rs`、Agent Window、owner History | 跨流、后台取消、被替换的字段、错误、被拒行、关闭释放 | 放开解码后裸 `Document` 在目录、fork、Agent 释放递归崩溃 | 同字节工作原件 `../C/storage/b6-native`。按已有 owner/cut 语义，掉接收方也必须安全释放，不能提前发布 | `HistoryRecord` 持有已解码字段并栈安全复制、比较和释放。catalog/trace 消费保留字段与偏移。512 KiB 栈用例复制、编码和释放四万层，真实走目录/释放/冷开，见 `verify/full-two.log` |
| B6.4 | `session/owner/operations/fork.rs` 两遍、history/topology、`operations.rs` rewind、Agent compaction | 同冻结物理切面。搬迁保留字段，生成型断点在提交前确认 | 固定 1000 层拒绝，独立候选 9986 在 index_source 崩溃 | Python 定点/current 的读取余量不同，原始行 fork 不过模型转储。rewind/compaction 的 `Message.dump_for_history` 对 tool input 的 Pydantic 边界 251，252 拒绝前零写入 | 保持物理序号与同一冻结切面、重映射、确认和清理次序。真实 fork 核深字段、两种 UUID、原盘不动；251 成功且冷开，252 HTTP 400 前盘不动。`verify/{python,rust}-rewind-{251,252}.log` |
| B6.5 | HTTP `/api/session/get`、WS `sync_session`/`session_history_refreshed`、provider 历史参数 | 历史投影里的实体参数。WS 帧长度、顺序和连接状态沿现有路径 | 合法深输入在存储先被拒，旧投影克隆与序列化递归 | 锁定 Pydantic-core 2.50.5 `HistoryToolCall.arguments` 下非空容器，HTTP 最深 254、WS 253。HTTP 原生序列化错误 500，Python WS 在 EventBus 记录错误、跳过快照但 HTTP 仍 200 | 深复制和编码不靠增大栈；本范围保留 HTTP 500 和无深快照。Rust 预编码的原子订阅显式 HTTP 500。WS 边缘响应不同，见实际 `verify/{python,rust-final}-wire-limits.log`。业务帧外形和其他客户端未改 |

## 冻结审查后的处置

| 条目 | 修订、实测及边界 |
|---|---|
| B1/B2 | 普通历史全值扫描以 Python 4300 位和原生入口为判据，保留宽整数、非有限字面量和需原样保留的代理字符。以受管 JSON 在各实际出口按原语义编码。重复键覆盖前参与深度和数字校验。实际同字节数据使后继健康行照常读、fork 整数精确、`Infinity`/`NaN` 保真，孤立代理 fork 500 且原文件未改。锁定 Python 对端相同。四万层被重复键覆盖的回执仍跳过。见 `verify/{r3-py,final}-history-scalars.log`、`verify/delivery-domain-storage__.log`。 |
| B3 | 预编码及刷新仅跳过已知同 Python Pydantic 深度失败的快照，诊断显式记录。其它错误仍走原失败通道。保留连接代、初始可发送前缀、事件顺序和原子绑定。坏快照不推进客户端去重切面。Python/Rust 253、254、255、1500 同 WS 绑定、刷新、重绑定实测相同，HTTP GET 仍 200/200/500/500。见 `verify/{r3-py,final}-repaired-ws.log`。 |
| B4 | 已确认 Python 中同一 SHA 的 9988 层＋空叶第一次列 `shallow anchor`、随后列 `legal history`。Rust 目前两次均取后者。该行为已见于 Python 暖扫，仍未证实触发条件。没有把请求次数做成资源策略。当前范围最小残差是这类临界层的冷目录标题和超临界上下文边界，主用例 9986 通过。 |
| B5 | 上游独立对跑同样失败 Aside 的旧规则容量断言、Compaction loopback 的既定等待和 Steer 首个 Ping。保持原超时、负载和断言。用终版单域、实际协议和全包插桩日志区分失败。 |
| S1 | `--check-cutback` 现走严格历史解码。真实 9986 目录通过，四万层坏行、损坏和凭证保护仍拒绝。通用 aux/元数据 1000 限制继承上游，相关返回仍是裸 `Document`，不能单独去掉。待另行贯通 aux 所有权及计账，未触及 active memory/audit。 |
| S2 | 第一次 fork 在 `bad_calls` 和 compaction 判据之前排除超 `current` 读取余量的行，保留两遍核对的物理序号。保留源行最大深度供重复键场景使用。`operations/fork.rs` 的 cut/代际检查沿用。 |
| S3 | 已存 1100 层工具输入带宽整数经真实 OpenAI/Anthropic HTTP 到达，被动记录的两组请求体分别与 Python SHA 相同。Provider 新生成参数的原生 Rust 限制、工具调用所有权及工具调度超出历史回放修订，保留为独立待决。 |
| S4 | 末条记录缺换行时分隔符和批正文用一个连续写入，proof 的分隔符长度、指纹、短写和回滚不变。单元注入同步失败后盘字节恢复，健康后继只写一块；真实 EIO 仍返回原 OS error。 |
| S5 | 清掉遗留未接线的预算检查、重复 WS encoder 和计数字节死入口。只保留已使用的 inline clone 估算，超过即下沉 worker。严格 Clippy 无放行已过。 |

最终 catalog 与标题分开。用合成真实网关 catalog 回填查询验证时间来源，9984–9997 的 14 个输入取相同日志时间。C 原生递归诊断确认相同 Python 线程和栈名链在标题首扫、暖扫有不同计数，故标题边缘仍单列。见 `verify/catalog-depth-equality.log` 和 `verify/delivery-native-diagnostic/first.log`。

B5 补证完整。第四项大回放首次订阅在冻结上游开启同样插桩时独立复现 5 秒超时。无插桩上游和终版均通过，保留原断言。最终增量覆盖 93.0%，严格门禁通过，四条全包失败记录供全局复验。[终版与原件](handoff.md)
