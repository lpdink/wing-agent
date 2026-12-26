> 来源 `T/A/handoff.md`，原件第 1–78 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# A 第一轮独立验证交接

三路执行和三次单审已静息。组树 `rp-A` 及三执行树均干净，产品保持 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，性能参照 Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf`，仅 Hook 另用 `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`。三份 SHA 分属以下仓库外独立设施库，无产品提交。详见 [台账](ledger.md)、[分域决策](decisions.md)。

|库、复跑与原件|交付 SHA|审查与闭环|
|---|---|---|
|[cap/facility](cap/handoff.md)|`99bcd1a203831ea30d5283766c4816a4cc40b96a`|[审查](cap/review.md) · [闭环](cap/review-closure.md)|
|[control/facility](control/handoff.md)|`7d86b00984f066282794ac4807a7eb4855c2722c`|[审查](control/review.md) · [闭环](control/ledger.md)|
|[accept/facility](accept/handoff.md)|`50957cfbd63221d231405265a7dff9d0649961ce`|[审查](accept/review.md) · [闭环](accept/ledger.md)|

## 首错和并发对照

首轮 R0 `pure_stream` 50 档首个完整失败为 `POST /api/session/create` 503，`{"error":"service_unavailable","detail":"configuration I/O capacity exhausted"}`。同微秒按物理包序，流 15，包 5185 请求头、5249 请求体、5305 完整响应，相隔 70.007 ms，此前成功创建 0，整档 45/50。PY 同档创建及订阅各 50/50。R0 同参补抓 50 档创建全过，随后订阅发生读投影拒绝。首轮档位仅说明这次观察顺序。R0 两次 pure 500 均只创建 256。冷恢复 100 档创建全过，重启后订阅 2/100，98 个 503 包含存储 36、冷开 60、读投影 2，原判分仍 `ok`。存储 36 个具体拒绝调用点不能仅据正文定位。详见 [首错](cap/first-failure.tsv.md)、完整请求时序（`cap/runs/01-r0-pure/wire.jsonl`）、[分档表](cap/matrix.tsv.md)、冷恢复（`cap/runs/02-r0/cold/evidence.json`）。

受控交错 PY（`control/py-control-final/summary.json`） 10/10，R0（`control/r0-control-final/summary.json`） 2/10。R0 四条慢响应零窗口时第五条 503，同 SID 两条零窗口时第三条 503，PY 均完整返回。四个独立冷开卡在文件打开时 R0 第五个 503，PY 同步打开占用事件循环，释放后 5/5。长 Aside 同 SID 和跨 SID，PY 分别 9/9、65/65 放行前到达，R0 各仅四条。R0 匿名第 257 条握手 503，具名第 129 条欢迎前 1011。大 Wake 源已成功持久化，R0 触发器 failed/0，PY 大小各一次。独立取消和活跃归档竞态双端通过。原版 Probe 选定 20 项两端各 20 过，含慢端、大帧、工具、Wake 等。R0 构建、25 项 HTTP 单测、fmt 和 clippy 通过，clippy 有三个既有未使用依赖警告。相邻配额、内部归档移动窗口及全量 OS 故障范围详见 [证据边界](control/decisions.md)。

## 方法、缺口和下一批

容量未找到可复用的现场阶梯命令，使用冻结 PY 默认参数。每版本 per-session 的 pure_stream、mixed 各 1/50/100/200/300/500，冷恢复和 20000 估算 token 长历史各 1/100/500。冷指进程重启，未清宿主页缓存。原装预置阶段单 WS，测量阶段每会话订阅。主档 54，另补抓 R0 纯流式 6 档。未进入业务窗的档位无吞吐或时延可比值。原 0.9 核判分单列，另见 多核与驱动（`cap/cpu.tsv`）、进程 FD（`cap/fd.tsv`）、构建身份（`cap/setup/bindings.txt`）。

首轮有并行开发负载，自检与 PY mixed 部分重叠，后另做隔离自检。PY mixed 500 的 500 个上游请求头均在窗后。PY 冷恢复及长历史 500 窗内分别成功 229、224，窗后另各 15。R0 首轮纯流和长历史 500 各缺 6、7 个尾部响应正文，原缺失保留未知；另一次 pure 500 补抓有全部创建状态。共同启动软 FD 为 16384，Go 自行变至 524287，Go 无历史冷恢复订阅全为 404，仅作带条件性能参照。R0、Go 冷恢复 1 档各有一代启动太快，未捕获进程映像，留有启动日志。数据不用于判定正式性能胜负。

验收准备已核对原版及仅 Hook 各 1067 个同序节点，原入口、实例退出和恢复烟测、LLVM 分母与失败 harness 反例均有记录。正式全量、真实 Rust FIFO 及生产覆盖率尚无本轮成绩。后批明确 R1 SHA 后，沿 [原三 SID](ledger.md) 使用新独占树同法复验。安排无并发编译和自检干扰的关键档交错对照，正式执行双树全量、make check、make test 和生产后端单测覆盖率至少 90% 的门槛。完整接齐后只做一次组级正确性和架构双审。此次没有派组级审查。

## 第二轮早期 R1 合流冒烟

受验 SHA `561420da5f8169442d797e7aaa53b6e5924cf6f5`。各自全新独占树以锁定 release 构建。A1 设施 `99bcd1a203831ea30d5283766c4816a4cc40b96a`，A2 设施 `7d86b00984f066282794ac4807a7eb4855c2722c`。本轮只续派这两个原 SID，未改产品、冻结脚本或已有设施。各自 release 构建均记 10 条 dead-code 告警。两路已静息，组核 422 条证据摘要通过。

**交 B 域的慢端协议回归**。原 Probe 19/20。`libs/wing-probe/scenarios/test_frame_chunking.py::test_slow_connection_is_recycled_while_live_streams_continue` 首次失败于第 296 行。16 次慢端订阅成功，第 17 次已回收并按预期返回 400 `client not connected`，但恢复读取时 `ConnectionClosedError(None, None, None)`，没有 `1013 slow consumer` Close。两个健康流已收到 ACK、提交与正文，失败后续终态断言未执行。PY、R0 上批同节点通过。需定位在途普通帧被取消后的 Close 处理，并保留已取消工具帧不得迟发的正确性同步。内部精确分支待证。原栈（`early/control/r1-probes/run.log`） · 慢端原件摘录（`early/control/slow-peer-readout.json`） · [E-A2-08](early/control/decisions.md)

十项受控（`early/control/r1-control/summary.json`） 10/10。四条慢读仍零窗口时第五条、同 SID 两条仍零窗口时第三条完整返回，四条冷开未释放时第五条先读回历史。长 Aside 同 SID 9/9、跨 SID 65/65 在放行前均到 Provider，放行后均完成。独立取消、归档、匿名 257、具名 129 及边界工具归属、大 Wake 双目标各一发并重启复读通过。单会话顺序（`early/control/same-session-readout.json`） · [复跑与范围](early/control/handoff.md)

[8 档默认容量](early/cap/matrix.tsv.md) 各 50/300/500 纯流、混合与冷恢复 100/500。2300 个会话全部创建、订阅并有同流快照和窗内正文。未见网关 HTTP 容量拒绝、WS 错误终帧或窗内提前断开。纯流 500 在首个结果前全部启动，按原负载跨窗。混合窗内成功终帧依次 90、540、914，冷恢复 100、500。混合 500 共 1476 请求，1471 个 delivered、1463 个 turn_started，其余为窗沿观测截止后未知。阶段账（`early/cap/milestones.tsv`） · [运行与复算](early/cap/handoff.md)

首个传输错误（`early/cap/upstream-first-failure.tsv`） 为 pure_stream 500 的 `POST /v1/chat/completions`，包 1670160 来自假 Provider 的 RST，无 HTTP 错误正文，网关记录 `upstream HTTP transport interrupted`。此前创建和订阅各 500 成功，上游已有 217 个 200 头。pure/mixed 500 各 7/42 次 reset，原有产品重试均取得同 RID 后续 200，根因待证。并行开发现场仅判推进与失败。正式批待单独派发，保留本轮实采 FD 16384/524288，后续同机各版本可统一测试进程软硬 16384 以防 Go 自升。安静全档、交错、双树及覆盖率与唯一组级双审仍待正式批。

## 第三轮正式验收 · 5695c0fa38f0b96e74ddc9826c23ef4f5614b12a

**正式准入未通过。** 此节为最终结果。首轮与早期合流的数字保留作历史对照。A 未改产品、客户端、原基准、原判据或时限，未推送。独占时段依次执行容量、受控、全量，其后一次组双审和原会话退修。五个直接下级均已静息。所有验证设施为外部独立提交。完整提交、回执、时间、角色及测试树见[台账](ledger.md)。[正式决策与逐项处置](decisions.md)对应[正确性](formal/review/correctness.md)及[架构](formal/review/arch.md)。无复审。

### 正式门禁与失败处置

|门禁|实跑结果和证据|
|---|---|
|独立 release、静态检查|锁定 release、`make check`、单包普通测试、fmt、clippy 均退出 0。普通 lib 1222 过、5 ignored，bin 4 过，五个重样本另外以 `--ignored --exact` 逐项 5/5，不并入覆盖率|
|原版 PY 测 R1|1032 过、34 败、1 跳过。654 次候选监听。Make 退出 2|
|仅 Hook 测 R1|1062 过、4 败、1 跳过。657 次候选监听。Make 退出 2|
|默认 `make test`|退出 2。Core/SDK 5919 过、5 跳。默认 Python Probe 1065/1/1，Rust 测试池 5630 过、1 败、11 ignored|
|生产后端单测行|`cargo llvm-cov` 环境中仅 lib/bin harness。61,719/67,061 行，92.0341%，漏 5,342；lib 101、bin 0，严格评分 1。`main.rs` 55/57，入口第 9–11 行各命中一次，67、74 零命中。4,338 行无映射 Rust 单列，若全部加入为 86.4424%。8 个 SQL 文件 150 行另列|
|严格准入|原批判定（`formal/fix-accept/evidence/strict-original.json`） `passed=false`，外层实退 1。旧 `series.sh` 只负责排程。完整运行及离线复核命令见[修正入口](formal/fix-accept/handoff.md)|

两树均 24 worker、1067 同序节点，使用同一 R1 release ELF `9bd66b8446e705fdd0918a5c360142fa4929106af37385aad4d2da87c0a00cce`。与 R0 计数一致。30 条仅原版失败（`formal/accept/evidence/hook-disposition-final.tsv`）均对应指定 Hook 差异，同 ELF 定向 12/12，七处 FIFO 闸点已核 PID、线程、release 和 ack。四条共失败（`formal/accept/evidence/failure-dossiers/matrix.tsv`）为三项 `.py` 日志路径及一项 SIGUSR1 后 Python coverage 断言，全部保留，未追加例外。每树唯一跳过由文件系统大小写语义触发。固定 Python Fleet/gzip 仍归 Python。同 ELF 原生 hub/remote 的鉴权、gzip、Range、应用 WS、会话、媒体、PTY、退避和断开等有独立证据。初次 SSH 路径、第二次回收超时、原生修证和 Python 特有注入路径界限见[完整 A3 交接](formal/accept/handoff.md)。初版监听审计误标与 LLVM 评分器兼容错误保留，复算用同批原件。

**优先定位 Rust 大压缩候选。** `compact_node_and_json_aux_can_independently_exceed_old_byte_limits` 为 R0 没有的用例。两次正式红均为第二个大转义样本，在 `crates/wing-gateway/src/agent/compact/tests.rs:95–97,4409–4463` 等 `aux_written` 超时 10 秒。默认原迹见 `pending_compact_write.json` 文件关闭，未见候选回读。单包及两件原 ELF 单项诊断均过，诊断第二份候选 37,749,153 字节，默认夹具编码及写出 3205.679 ms。建议继续核 `agent/tests.rs:225–270` 夹具写出、fsync、persist、回读、guard 删除和通知，区分提前错误或调度迟延。原迹无法证明生产存储必现或丢通知。[两份原迹和诊断](formal/fix-accept/handoff.md)

**默认 Python Wake。** `test_wake_restart.py:125` 首次读取要求周期计数 0。原定到期 08:16:47.985，普通周期在 08:16:48.033 发出，早于首次 GET。恢复只见一次性补偿。原失败保留，时间线（`formal/fix-accept/evidence/wake-chronology.json`）未显示 Rust 错误补发。

### 受控业务与必要同步

[独立受控](formal/control/handoff.md) 10/10、原版 Probe（`formal/control/r1-probes/junit.xml`） 20/20 均首跑通过。早期失败的慢连接已收 `1013 slow consumer`，两个健康流各 120 段完整正文、ACK、提交、started、结果、Done 和历史顺序核实。四条慢读仍为 TCP 零窗口时第五条完整返回，同 SID 两条受阻时第三条完整返回。四个独立冷开未放闸时第五个先完成恢复和读取。长 Aside 同 SID 9/9、独立 65/65 放闸前到达，随后均完成；重复 ID、独立取消、归档、匿名 257、具名 129、工具归属、大小 Wake 各一次及重启对账均通过。受控实采峰值 82 线程、284 FD，未观察 cgroup PID 限额命中。

[组审后交叉实证](formal/fix-control/handoff.md) PY、R1 均在四条慢历史与 16 个大块 gzip 未释放时完成第 17 项。实占锁定 Starlette 有依据的 40 个工作后，只释放一项，第 41 个进入并完成，期间 identity、小 gzip、列表和冷恢复先完成。R1 另用 20 条上传在 fsync 前持闸时验证独立 gzip 和冷开，放一条后第 21 条进入，最终 21/21 落盘。PY 上传试验首跑第二条未到闸即超时，FileStore 实例写锁在前，无法用同一路径对比默认执行器 20 的实占。该观察不授权放宽写入及归档同步。尚未覆盖所有同 SID 冷安装和归档内部窗口。

### 容量与性能

[订正后分档速查](formal/fix-cap/matrix.md) · [逐档资源及原判](formal/cap/overview.tsv.md) · [90 档终态](formal/fix-cap/analysis/recheck/outcomes.tsv.md) · [首错](formal/fix-cap/analysis/recheck/first-errors.tsv.md) · [交错](formal/fix-cap/analysis/recheck/interleaved.tsv.md) · [命令与原件](formal/cap/handoff.md) · [补采](formal/cap-extra/handoff.md) · [勘误与锁重放](formal/fix-cap/handoff.md)

固定 PY 入口、假 Provider、驱动和原参数；四版同机串行、统一测试进程 FD 16384/16384。主测 72 档、500 会话交错 12 档、诊断 6 档，另开 14 场补证。主测及交错期间无并行编译或测试。实采 106 份进程 FD 全相同，原四次极短启动缺活体联合采样，另八次新启动快采不回填。Go 宽硬限自行提软限的历史证据保留。A2 活体直接核对 33/34，快速 Wake 重启由日志、PID、端口和 HTTP 旁证。A3 默认 Python 一次退出后由原流程另选端口，原因未证。

- R0 pure 50 首个 `POST /api/session/create` 503 正文 `{"error":"service_unavailable","detail":"configuration I/O capacity exhausted"}`，此前成功创建 0，整档 46/50。纯流和 mixed 300/500 均只创建 256。R1 主测 18 档均全量创建、订阅且关联窗口快照。纯流 500 全部 ACK、启动及正文，设计长流跨窗未见终态。
- R1 冷恢复和 20000 token 长历史 500 均窗内完成 500/500，首末跨度 207.840 和 224.089 ms，已与存储正文按 SID/RID 对账。PY 对应为 425 和 423，窗后各另 15。Go 冷恢复订阅 404，长历史 500 完成 500。
- R1 mixed 500 共 1536 请求，1036 个工具轮有终态且正文与落盘相符，其中 928 个在窗内。**其余 500 个未见终态**包括 350 条设计长流、140 个线上已启动的工具轮和 10 个只在磁盘看到启动的工具轮。最后十个均已 ACK，上游 POST 晚于客户端关闭，其中一个 started 的实际转发位置未知。以逐 RID 分类（`formal/fix-cap/analysis/recheck/mixed-lifecycle.tsv`）为准。
- R1 首次传输错误在假 Provider `POST /v1/chat/completions`，纯流 500 已建成和订阅各 500、上游已有 167 个 200 头后遇裸 RST，无 HTTP 错误正文。主测纯流 4、mixed 47、交错纯流首对 107，合计 158 次首尝试 RST，全部在同 RID 经既有策略获得后继 200 头。监听队列、SYN 重传及 TcpExt 指向假 Provider 监听压力，未能锁定每条连接内核分支。逐流原件（`formal/cap/provider-resets.jsonl`）
- 交错四对事件率接近，Go 每驱动增量 CPU 低约 18%–24%。R1 投递 p99 较低，p99.9 较高，mixed 整轮 p99 随配对方向改变。R1 mixed 主档 1.176 核，保留 `capped` 及整轮 `degraded`，0.9 核本身无从判定多核封顶。Go 两次 2600 请求复用 1739/1681 次，R1 均 0。R1 两场各多发 900 个工具进度空终标，R0 已有对应生成路径，未见重复工具执行。对比 CPU 须注意帧工作量。补采 R1 连接归还锁 1801 对，获取/持有 p99 为 3.880/3.160 µs，Go 选定线程 961 对为 3.780/3.730 µs。采样有扰动且锁职责与覆盖不同。连接额外工作、工具帧与运行时唤醒可定位，尚无法划分自然条件下各路径的 CPU 差额或用归还样本推断入池排队。

### 复现及交付

三路正式 R1 构建相互独立。仅双树验收使用 A3 同一个 ELF，不混用不同构建的 PID 或摘要。正式原命令见各路 `handoff.md`，后续新目录复现以 [A1](formal/fix-cap/handoff.md)、[A2](formal/fix-control/handoff.md)、[A3](formal/fix-accept/handoff.md) 为准。A1 退修设施 `cbbd3c9a46dff3030f56fa5d3a057c5cb6ff496c`，A2 `20f51f84a6127a7fdbacdbcc49d937867f3cbd13`，A3 `db5aea5b4caba02618b1d242477cfe7fbc78fdfd`。A3 新批绑定 `7345a5ec6637d0072230d1a634af0ad3f85d64b6` 只核绑定，未重跑全量。九份正式及退修设施提交、全部原件清单与静息时刻见台账。以上实证未改变资源策略或授予新的例外。
