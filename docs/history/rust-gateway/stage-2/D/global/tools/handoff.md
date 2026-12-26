> 来源 `T/D/global/tools/handoff.md`，原件第 1–17 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 全局审查后验证交接

本轮交付**独立实证**。产品仍为 `44562e4b166291e3ea8d2415332e04e8a989cde8`，工作树干净。设施 SHA `48f87ea6fdcae18db4c3c03516b863211a506451`，父为 D 第四轮 `35aec7afd9db08023f7bedd1723a3353e3522ae9`，C 阶段二 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 另有原样独立复制。原件保留。 [架 B2 第二条逐项处置](global-disposition.md) · [台账](ledger.md) · 复验命令（`facility/GLOBAL-B2.md`）

| 20 个真实 Memory 读闭包尾部全部持有时 | 锁定 PY | 冻结 Rust |
| --- | --- | --- |
| Glob、最终 FILE 写、列表、cache report、健康 Usage、后续 Memory 读、Fleet discovery | 进入共享等待。Glob 已完成 rg，FILE 已收体 | 均完成 |
| 带 usage 的真实 Provider 账本 | 正文已到，账本等待，回合未 `done` | 记账与 `done` 完成 |
| Trace | 已提交目录版本探测，等待。放闸后物理读并推进实际游标 | 同 SID 新增历史的实际游标在释放前已推进至 JSONL 末尾 |
| 读完设置及保存后置 | 设置读取先完成。新配置和 `.bak` 已落盘，保存回执等 discovery | 设置读与完整保存均先完成 |
| Read、workspace、普通 Metrics、Memory writer、异 SID 无 usage 回合 | 独立先完成 | 独立先完成 |

PY 与冻结复算（`logs/member-readout.json`）按读闭包入口和尾部逐工位核了不同线程。PY 只放行一个读者后，同一 TID 执行 FILE。取消已完成物理写但仍留在闭包内的请求，后继继续等待。闭包退出后，该 TID 可进入另一个 SID 的 FILE，并执行先前已取消等待但受 shield 保护的 Memory 任务。排队取消的 FILE 从未执行。另一个真实 FILE 关停用例证明收到 shutdown HTTP 200 后网关仍活着，物理闭包释放后原请求 200 且进程回收。 PY 原件（`pfinal/wire.jsonl`） · 线程进退（`pfinal/gateway.log`） · 冻结原件（`f3/wire.jsonl`） · 真实关停（`ps/wire.jsonl`）

同一冻结 ELF 按 C 原判据占满 **512** 个 Tokio blocking 线程并证实额外工作未进入。此时 Glob 后排序、cache report、真实 cache record 和 settings GET 等待，而 FILE、列表、Memory、Usage、workspace 继续完成。旧 R0 正常/负对照单独复跑。真实 FILE 父路径冲突的公开映射为 PY 500、冻结 409，两端均保持独立 SID 和恢复后实际写入。 Tokio 负对照（`fs/wire.jsonl`） · R0 工具（`r0m/wire.jsonl`） · R0 服务（`r0s/wire.jsonl`） · PY 错误（`pe/wire.jsonl`） · 冻结错误（`fe/wire.jsonl`）

标准冻结 ELF 的 locked build、工具测试 **182/182**、fmt、严格 Clippy、diff 和注释检查均通过。当前无返修产品，组合版实测和整包覆盖待统一验收。组合接线须用运行时的真实默认作用域和闭包退出规则，保留 C/SQLite 正确性、异类独立路径与真实失败原件。 门禁（`logs/stock-checks.log`）
