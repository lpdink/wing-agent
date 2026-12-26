> 来源 `T/D/global/background/ledger.md`，原件第 1–33 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 全局返修台账

父 SID `〔会话标识〕`、原执行 SID `〔会话标识〕`。原 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，精确冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。产品树 `〔本地路径〕`。本页相对路径根 `T/D/global/background`。
产品 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`，本轮外部独立设施 `3ed3e75bd68b173b807a9e6baf036291d7f0fc7f`。

## 设施和证据

- C 阶段二 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 独立 Git 副本位于 `c-phase2`。本轮设施在 `facility`，起点为已冻结 round4/background `c5acc5d4a80e8ce86000f27f2809a09f9b49922a`。工具尾闸通过只读复制到 `facility/members`，来源清单及逐文件哈希见 `logs/member-fixture-source.sha`、`logs/member-source.sha256`、`logs/member-copy.log`。复制时工具的成员夹具尚在其独占仓工作树，当前冻结提交未含新增文件。全套复制和本轮修改冻结在本轮独立仓。
- `python` 来自唯一 PY 的 `git archive` 与同锁定位 `.venv` 副本。`runtime/{frozen,r0}` 从原工具设施已有的真实观察归档 ELF 独立复制，同本次执行的哈希见 `logs/copied-elf.sha256`。`frozen-stock` 由精确冻结 SHA 原样归档编译，`observed-final` 的本轮插入只观察，不进入产品。普通产物为产品树 `target/debug/wing-gateway`。
- C 旧 R0 真实 512 默认池阶段重跑 `r0-matrix/wire.jsonl`、`r0-services/wire.jsonl`。普通冻结真实 Memory 66/40 同程序对照 `logs/frozen-wal.log`。CPU 公式和 LWP 范围见 `logs/cpu-python.log`，精确 PY 调用点见 `logs/python-members.log`。

| 场景 | 原始证据 |
| --- | --- |
| 真实 SQLite 尾闸。同输入 PY、冻结、修后 | `python-shared-atomic/{wire.jsonl,gateway.log}`、`frozen-shared/{wire.jsonl,gateway.log}`、`product-shared-cancel/{wire.jsonl,gateway.log}`。`combined-shared-first` 保留初次修后结果。字段 `members.real-held`、`members.before-release`、`members.combined-single-release`、`members.shared.pass` |
| 排队取消、已提交 FILE 在途取消及同 SID / 跨 SID | `product-shared-cancel/wire.jsonl` 中 `members.rust-file-cancel-queued`、`members.rust-file-cancel-active`、`members.same-sid-order`。PY 原有 shielded Memory 与 FILE 两种取消结算在 `python-shared-atomic/wire.jsonl`，实际释放仍持有 19 个其他物理读 |
| 实际 OS 错误 | `product-shared-cancel/wire.jsonl` 的 `fleet-thread-eagain` 与 `fleet-recovered`。`product-shared-cancel/gateway.log` 的底层线程创建 `code: 11` |
| 活跃 FILE 的真实关停 | `python-physical-shutdown/wire.jsonl`、`product-shared-shutdown/wire.jsonl`，核对 shutdown ACK 后进程仍在，`members.shutdown.pass` 核对 HTTP 回执、原文件和真实退出 |
| 原 66/40、Trace 故障和重启、HTTP/WS | `logs/frozen-wal.log`、`logs/final-wire-{wal,background,http,ws}.log` 及对应 gateway 原日志 |
| 审计、停机和共享 executor | `logs/audit-pressure-exact.log`、`logs/related-product-exact.log`。含 4096 条 FIFO、独立 writer/witness、WAL、真实 SQLITE_BUSY、队列取消、运行任务物理归还和独立 Tokio runtime |

最终产物 SHA256 绑定 `logs/final-elf.sha256`，产品及源树 `logs/product-identity.log`。`observed-product-exact` 从产品提交独立归档后仅插观察与 Audit 集成试验。冻结/修后同输入普通网关 WS 在第六轮后、Dream notice 之前同样报 1011 `session subscription ended`。独立诊断 `ws-diagnostic` 只在既有失败点增加 detail，定位 `session/owner/stream.rs:570` 的 `live publication admission stopped`，由 `platform/ws/connection.rs:1080` 转成可见关闭。其它真实 WS 成功 `done`、有序终态与账本都由三档共享矩阵直接验证。保留原失败为 B/C 交界，组合时沿相同输入回归。见 `logs/{final-wire-ws,frozen-wire-ws,ws-diagnostic,ws-diagnostic-gateway}.log`。

锁定构建 `logs/build-product-exact.log`，355 项精确相关测试 `logs/related-product-exact.log`，严格 Clippy `logs/clippy-final.log`，fmt、注释预算与精确 `git diff --check HEAD^ HEAD` 见 `logs/{fmt-final,comments-final,diff-product}.log`，全部通过。Clippy 仍有四条既有 Cargo manifest unused dependency 提示。`logs/list-wire.log` 独立确认列表订阅全部 10 项，最终相关集已包含。全包、生产覆盖及最后组合协议问题由集成版统一结算。

隔离证据 `logs/isolation.log`、各 `wire.jsonl` 的 `gateway`、`gateway.reaped` 与 `cleanup`。所有测试网关采用独立 loopback 和 PID、HOME/WING_HOME/会话根，短 Unix socket 有既有私有 mount 路径或独占 cwd。命令及观察接线复验见 `facility/GLOBAL-B2.md`。

## 首败原件

- `logs/check-first.log` 记录 Fleet 原停止测试仍引用旧 helper。迁到实际发现入口后保留 stop 后物理 join 和 Unavailable 断言。
- `logs/related-first.log` 记录原 Memory 32+1 测试还期望全部占进独立读端。按确证的真实共享池重验证，32+1 个原负载和写后回执丢失断言保留。原 Glob 压力测试的 OS 线程依赖 `Handle::current()`，测试钩子改为捕获原 Runtime，保留体量、次序与独立 Read。
- `logs/python-shared.log` 和 `python-shared/gateway.log` 记录多 PY 线程的输出发生同行粘连。观察记录改为一次 pipe write，原物理取消和 Trace/历史断言在 `python-shared-atomic` 通过。
- `logs/member-source-first.log` 记录工具原仓新增夹具在复制时尚未包含在工具方 HEAD 的事实。本轮使用只读独立文件副本和逐文件哈希。
- `logs/clippy.log` 初次报告 runtime 注册表的 type complexity，改具名别名后严检通过。普通网关 WS 与诊断失败保留上述三套原件，判定范围仍属于发布接纳。
