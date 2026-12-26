> 来源 `T/B/dream/join/handoff.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Dream 1011 最终交接

**交付产品 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`**，基于全域合流 `431cbc7b27f281bf9551df0f1ecd6971433a4373`。修复提交 `cbc98c9001e55b007ecdbab4766c9a1577c9965c` 引入 Dream 原任务负责终态准入，`05ad4646958ff62cad040415510514f5fda80e24` 保持普通与专用路径区分且加真实 Hub 回归，最终提交接通生产 `DreamEvents` 的弱引用转发。 [处置](decisions.md) · 产品 SHA（`logs/joined.sha`）

## 复现及最终验收

- D 标准用例 `gateway_ws.py` 本地独立副本与原文件同 SHA-256 `133c4c454f2e6de55c62e0c44363a0e3450149098c061c81a97169aee3049164`。同 `minimal.yaml`、同 D 外部 `background-gate.so` 和原 `facility/isolate.sh`。`verify.sh base` 使用精确合流的锁定标准开发 ELF，首次退出 1，六轮原成功断言及前六次普通 Provider 完成，第七次 200 后 WS 1011。`verify.sh joined` 在最终标准 ELF 同原断言和 4 秒收帧时限下退出 0，报告 note ID 1 和六条审计。 首次（`logs/base-original.log`） · 首次服务日志（`logs/base-gateway.log`） · 最终原版（`logs/joined-original.log`） · 最终 ELF SHA（`logs/joined-binary.sha256`）
- `DREAM_BIN=joined ./matrix.sh joined subscribed unsubscribed provider-error cancel shutdown admission-fault` 补测 **6/6**。默认六轮每个 HTTP 200 ACK，对订阅端逐轮核 `user_message_accepted`、精确正文、`turn_result success`、唯一 `done`，并将终态 UUID 和请求次序逐条对账真实 `history.jsonl`。前六次 Provider 为普通，第七次为 Dream。成功时同 Dream 请求的 `aside_started`、增量、`aside_done`、保存 notice 顺序正确，原连接仍 Pong。查询内存后，实际 SQLite 核摘要、正文及来源 UUID，重启仍为同一个 ID。六条审计直接读 `audit_llm_call` 并核每条 RID、用量和终止原因。重启后会话重新打开，后继连接真实 ACK、正文、终态。真实专用 Aside 同时验 HTTP 和 WS。 六项状态（`resume/joined-matrix.status`） · 完整成功（`logs/joined-subscribed.log`） · 无订阅（`logs/joined-unsubscribed.log`） · 故障与独立保存（`logs/joined-admission-fault.log`）
- 原始外部注入工具来自既有 B 真 errno 设施，在独立 `dream_fault.c` 中只对最终 ELF 的真实原生终态派发返回一次 EAGAIN。原 Provider 仍完成且正常 note 入盘，只有选到故障终态的连接 1011。没有降低、绕过或吞掉真实传输失败。 注入与关闭（`logs/joined-admission-fault-gateway.log`）

## 试验身份、保留的首败与范围

隔离 PID、网络、HOME、WING_HOME、会话根、端口及假 Provider。Gateway 子进程环境从白名单构建。Cargo jobs 2。D 的仓库副本和旧运行日志未写入，D 原失败拷贝及哈希保留于本设施。原脚本和同配置的执行命令由 verify.sh 固化，正式源码锁定验证由 gates.sh 固化。

新强化脚本首个中间版在查询摘要时误读 `content` 公共字段，且关停分支在 Memory 尚未初始化时直接打开 DB。原文件分别显示 KeyError 与 DB 尚未打开。后续只按真实 API 改为摘要验收、在实际 SQLite 核内容，并为关停建立明确的空 Memory 口径，输入、断言产品目标和时限保留。前两份 EAGAIN 装夹显示终态仍通过，最终修正的是真生产弱引用转发，并非调整测试期限或重试求绿。 强化首轮（`resume/strict.status`） · 中间真派发诊断（`logs/native-contract-admission-fault.log`）

## 锁定门禁和剩余边界

`./gates.sh joined` 全部成功。Dream **17/17**，owner stream **10/10**，WS **68/68**，HTTP 原资源与 Aside **19/19**，合计 **114** 个关键测试。包含原 128 MiB 精确与 +1、跨连接计费、真写错、回执关停、重订和慢 Aside。锁定构建、fmt、严格 Clippy、注释预算与相对合流 `diff --check` 通过。Clippy 留有四条已有 Cargo manifest 未使用依赖提示。按本轮单项范围执行关键回归，A 的完整独占验收使用上述产品 SHA。128 MiB 精确与 +1 由既有真实 TCP 用例覆盖，未生成超过 128 MiB 的 Dream 内容。记录的所有验证进程已退出，产品树及设施树干净。 门禁状态（`resume/joined-gates.status`） · 精确阈值（`logs/joined-ws-domain.log`） · 证据清单（`evidence.sha256`）
