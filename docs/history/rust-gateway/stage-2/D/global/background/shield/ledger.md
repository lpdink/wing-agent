> 来源 `T/D/global/background/shield/ledger.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 追加证据台账

产品 `c02276f0d2311afbff9ef439bc51afbf70c17317`，父 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`，独立设施 `77391cab4e3e4a7b90c0b00d03dcd07e656a510a`。命令、软件来源和物理闸见 GLOBAL-SHIELD.md（`facility/GLOBAL-SHIELD.md`）。普通返修、两档观测和 R0 的 ELF 见 `logs/delivery-elf.sha256`。R0 的本轮复制和上轮归档逐文件哈希一致，见 `logs/r0-elf.sha256`。

| 验收 | 原始材料 | 退出及实证 |
|---|---|---|
| 同输入真实 TCP 与跨成员取消 | `{python,frozen,combined}-shield-cross/{wire.jsonl,gateway.log}` | 0/0/0。PY 四个 handler 在真正断连后仍执行，Rust 原提交四个均跳过，修后只保留已接 Memory。实际 FILE 字节、有权限的正常 GET、无效 ID 400 和有效不存在 ID 404。 |
| 同输入 Memory 业务时限 | `{python,frozen,combined}-shield-timeout/{wire.jsonl,gateway.log}` | 0/0/0。三档真实 504。PY 外核 waiter 取消后，队中读仍结算。原 Rust 队中读未执行。修后同 PY 执行。 |
| 同输入关闭前已接读 | `{python,frozen,combined}-shield-shutdown/{wire.jsonl,gateway.log}` | 0/0/0。公开 ACK 在物理闸内。释放单一工位后，PY/返修实体读到尾闸时另外 19 个依然被扣。原提交无此读。各档正常退出，`cleanup.residual=[]`。 |
| 调用者显式取消 | `logs/related.log` 的 `accepted_memory_read_survives_caller_cancellation_and_drains`，上轮 `../python-shared-atomic/{wire.jsonl,gateway.log}` 的 `cancel-http` 和 `waiter-cancelled` | Rust 显式 token 取消，新调用被拒绝，已接任务在真实只读 SQLite 上完成且 join。PY ASGI task 取消时 Memory shield 保持，FILE 排队 future 取消且无写。两种入口各自明示，真实 TCP 另列。 |
| 活动和跨 SID 顺序 | `combined-shared-cancel/{wire.jsonl,gateway.log}`，`combined-shared-shutdown/wire.jsonl`，`logs/related.log` | 0。原活动 Memory `OperationInterrupted` 和后继读仍通过。真实 Usage 读断连中止、复用读端、deadline 清理 progress handler；原组合还覆盖 FILE 活动尾部占位、FIFO 后继、同 SID 幂等/冲突命名、跨 SID 真字节、Fleet 真 errno 11/恢复及真实 WS 有序终态。 |
| R0 路径 | `r0-matrix/wire.jsonl`，`r0-services/wire.jsonl` | 两档退出 0，沿既有 R0 检验旧路径，夹具的 512 压力与新产品工位公式分开。 |
| 普通产品网关 | `logs/product-{wal,background,http-normal,http-setup}.log` | 全 0。真实 WAL 66/40、106 行重启，触发器回滚/断连。公开 Trace 失败、已确认前缀、重启去重。正常/setup 的 EIO 可见，Usage 和 Memory 真读写与响应并发。 |
| 独立 Audit 和相关 | `logs/audit-pressure.log`，`logs/related.log` | 全 0。真实端口 4096 FIFO、独立读在闸内完成，保留 witness 证据。356 项相关测试通过，含 Memory 无效输入、活动 SQLite 中断、Trace、Maintenance、列表 generation 和快照。 |
| 构建和静态 | `logs/{build-product,clippy,fmt,comments,diff,diff-product}.log` | 全 0。jobs 2、locked，严格 Clippy 仍打印原有的 Cargo 未用依赖 manifest 提示。 |

## 首败原件

- `logs/related-first.log` 的新 unit fixture 引用了错误的 `open`，转到实际 `open_memory_with_handle` 后保留所有断言。
- `logs/observed-{frozen,final}-first.{log,exit}` 是独立观察代码的 `E0505`，只给 acquire 的诊断轮询另外保有 token 引用。产品未变。
- `python-shield-cross-first/{wire.jsonl,gateway.log}` 和 `logs/python-shield-cross-first.log` 已确认单工位受保护读和真实四路退出，但负 ID 真返回 400。保留该断言并另加合法不存在 ID 404。此轮 shell 在错误退出后未写 exit 文件，原 traceback 保留。
- `{frozen,combined}-shield-*-first-stock/` 以及 `combined-shared-*-first-stock/` 保留选错 ELF 的首轮原件。该环境 cargo 忽略 `CARGO_TARGET_DIR`，生成二进制在各归档目录的 target，初次读了产品树无观察的 ELF，因不存在控制 socket 失败。`logs/observed-elf.sha256` 记录错拷相同哈希，`logs/observed-elf-exact.sha256` 绑定修正后的两档。
- 上轮普通 Dream WS 1011 原件仍在 `../logs/{frozen-wire-ws,final-wire-ws,ws-diagnostic-gateway}.log`，本轮公开 WS 按组合矩阵核对。B/C 的 `live publication admission stopped` 留待整合。
