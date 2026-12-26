> 来源 `T/A/formal/fix-cap/decisions.md`，原件第 1–14 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 双审退修逐项处置

本轮基于锁定 PY 行为与原冻结工作负载，使用新旁路做只读复算。原 verdict 与原始失败继续引用各自批次。

| 审查编号 | 处置与验证 | 待决及边界 |
|---|---|---|
| correctness S1 | 勘误 R1 mixed 的 500 个缺终帧，按 Provider 模型和同流 RID 复算为 350 长流、140 线上已 started 工具轮、10 仅盘上 started 工具轮。140 全有上游 200 头在 close 前，10 全在 close 后取得对应 POST。Go 与 PY 生命周期独列。 | 500 个终帧缺口维持。流 4854 的 `turn_started` 事件创建早于 close 2.043 ms，实际转发位置待证。 逐 RID（`analysis/recheck/mixed-lifecycle.tsv`） · 140 条上游时点（`analysis/mixed-140-upstream.tsv`） · 十条原包及磁盘（`../cap-extra/analysis/started-audit.json`） |
| correctness S2 | 八场 mixed 原包重组，核 `args_fragment`、`is_final`、同 `tool_call_id` 与实际工具事件。R0/R1 源码都会产生空 final，PY 分开的 finish SSE 仍生成最终调用。R1 工具进度配对率交错均 50%，内容 100%，全增量约 99.735%。冻结 CPU 源码显示每事件分母是驱动收到的增量，已并列重算每配对增量。 | 候选与 PY 的线路进度差异保留，R0 500 在创建阶段失败，缺同档线路样本。当前没有额外工具执行的证据。 原包摘录（`analysis/wire-tools/06-r1-mixed-tools.jsonl`） · [对账](analysis/recheck/interleaved.tsv.md) |
| correctness N | pure 500 正文驱动 482,612、原包近似窗 482,613，独列一帧差。锁使用 nearest rank。进程和历史同步边界保留。 | 正常批次逐 RID 文件字节证据无法定出 `fsync` 时点，短启动原缺口仍在。 [观测结果](handoff.md) |
| arch S2 | 全 12 交错档给投递、整轮 p50/p99/p99.9，补实际节奏、观察开销、主机、网关/驱动 CPU、触发原判因素。R1 投递 p99 与 p99.9 方向相反。整轮 p99 随配对换向。 | 观察器内核、写回和测量期无采集对照待证。 [交错逐档](analysis/recheck/interleaved.tsv.md) · [速查](matrix.md) |
| arch S3 | 复核原指令和同地址锁区间，R1 1,801 与 Go 961 个完整配对。两端已实测的 Go mixed 复用差额按新连接数记账，158 次 R1 首尝试失败仍可查。 | 未测入池许可排队或全路径无探针时间，未证主要 CPU 缺口的因果份额。 R1 锁（`analysis/lock-demo/outputs/verified-09-r1-mixed/pool-perf-summary.json`） · Go 锁（`analysis/lock-demo/outputs/verified-11-go-mixed/pool-perf-summary.json`） |
| arch S5 | 同一明确布尔判据用在逐键终态与集中完成，5 项合成回归通过。90 档窗内成功计数与封存相同。R1 主测和交错 10,613 个请求键中 6,311 个有明确成功。 | 同键冲突、不明、重复和缺失单列，冻结原计数保持引用原义。 [复算全表](analysis/recheck/outcomes.tsv.md) · 反例（`setup/regression.log`） |
| arch S6 容量锁 | 入口显式接受独立输入及新输出路径，依现场收据验证采集提交与 ELF；在异名新目录离线重放三场并对逐次值。R1 无未配对，Go 选定场有 1 个未获配对的尝试，Go 全进程场有 1,802 个获取缺释放观测。 | 真实遗留未采事件不补值。该入口从现场 `perf.data` 读入，并记录当场观察提交。 [独立重放与验收](handoff.md) · 复核（`setup/verify.log`） |
| arch N1 / N2 | 首错以 `(at_us, packet)` 合并，合成同微秒反例与 22 个正式首错复核通过。实采 106 个正式映像与另八个冷启动补批映像分开。 | 正式 40425、59855、50143、56431 的活体联合 PID/ELF/FD 缺口保留。 [按包序首错](analysis/recheck/first-errors.tsv.md) · 原缺口和补采（`../cap-extra/analysis/cold-identities.json`） |
