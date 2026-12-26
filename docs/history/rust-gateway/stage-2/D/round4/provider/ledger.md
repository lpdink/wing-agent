> 来源 `T/D/round4/provider/ledger.md`，原件第 1–22 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第四轮台账

| 身份 | SHA |
| --- | --- |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772` |
| 锁定 Python | `3969411147d84ad89946a90a1cc1a3e16a94dc95` |
| 指定入场 | `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` |
| 新产品 | `1f059066ad8a7eba6a93f9b7f9b7f7e19cbe69ed` |
| C 观察设施原件 | `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` |

最终设施 SHA 见 `logs/facility.sha`，ELF 哈希和编译原件分别保存在 `logs/binaries.sha256` 和 `logs/*build.log`。归档候选的全部变更文件与提交逐字节核对。观察 socket 只在 `*-observed` 归档；`candidate-source` 运行正式 build、Provider、关停和物理池测试。原件位于 C 和 D 的旧目录，未用旧结果替代本轮测量。

| 编号及原项 | R0 / 入场 | 新结果与原始证据 |
| --- | --- | --- |
| 28，C 正架 S1、D 正 S3 | 合成默认池关闭时 R0 两 SID 未到上游；入场有业务启动无 `done` | 候选两个 SID 在仍确认额外作业待等时均 `done`，并验证活跃取消上游连接在放闸前结束及同 SID 后继。`logs/{r0,upstream,candidate}-matrix/wire.jsonl` |
| 29，C 正架 S1、D 正 S3 | R0/入场普通终态、gzip、大 SSE、截断均未在闸内完成 | 候选/PY 四路与两个新 SID 共六路完成，真实截断只按原策略再一次，草稿不落盘，`done` 与原字节确认。`logs/{r0-evidence,upstream-evidence,python-final,candidate-final}-provider/` |
| 30，C 正架 S1、D 正 S3 | Rust 热更公开入口仍有配置侧前置。PY Fleet 主机发现显式等待默认工位 | 直接构建满池时进展，旧 getter 物理挂起之际替代票据可完成，取消后不访问后续 provider，shutdown 等物理退出。`logs/provider-tests.log` |
| 31，D 正 S3 | 两代 cache 报告与 cache 写仍属共享 | PY/候选带 usage turn 等默认，放闸后 HTTP 报告核对 91。`logs/{python,candidate}-final-provider/` |
| 32，C 正架 S1、D 正 S3 | R0 到 `turn_started`，入场到 `tool_call_stream` | 候选闸中到 `tool_call`，原 Read 的真实打开在 release 后，释放文件后工具正文、第二 Provider、历史与 `done` 顺序正确。`logs/{r0-evidence,upstream-evidence,python-final,candidate-final}-toolflow/` |
| 33，C 正架 S1 | 名字解析在 Tokio 默认池上 | `localhost` 同 SID 新连接 Python 闸内完成，候选须放闸。`logs/{python,candidate}-final-dns/` |

门禁命令和余项见 [交接](handoff.md) 与 [决策](decisions.md)。
