> 来源 `T/A/formal/cap/handoff.md`，原件第 1–79 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式独占容量验收

本轮容量材料根为 `T/A/formal/cap`。行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，旧交付 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，正式候选 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，Go 性能参照 `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf`。

## 真实执行与复跑

已审工装 `99bcd1a203831ea30d5283766c4816a4cc40b96a` 在 `frozen/` 以提交字节冻结。正式观察器使用同一个原 `run.py`、假的 Provider、驱动、原判据、PCAP 源与进程采样函数。外部观察入口将测试进程继承的 FD 软硬限设为 16384/16384，再记录网关实际值。`WING_GATEWAY_BIN` 为按锁构建的真实 release ELF 或指定 PY 包安装入口。`/proc/exe`、启动 argv、端口、实际 FD、SHA256 逐个留证。所有编译早于第一场容量。 构建（`build/run-builds.sh`） · 实际二进制（`setup/bindings.txt`） · 实际 FD（`fd.tsv`）

主测每个版本串行运行 `pure_stream` 和 `mixed` 1/50/100/200/300/500，以及无预置和 20,000 token 长历史的 `hydration` 1/100/500。测量订阅为 per-session，长历史预置用原内部 per-shard 流程。文件后端、50 Hz、单字符、5 秒预热、20 秒采样、4 分片默认，Provider 连接配置缺省。TCP 只走私有回环。各版实际负载参数与原自动节奏校准见 `run.json`。随后关键 500 档交错，R1/Go 各有反序相邻对，PY/R0 各有独立对照。最后运行独立性能采样和单独 syscall 观测，分析再读封包。 主测排程（`runs/primary/series.tsv`） · 交错排程（`runs/interleaved/series.tsv`） · CPU 诊断（`runs/diagnostics/series.tsv`） · syscall 诊断（`runs/syscalls/series.tsv`）

```text
CAP=T/A/formal/cap
BIN=〔本地路径〕

# 每条用尚未存在的输出目录，以串行方式运行。
"$CAP/observer/replay" "$CAP/py-env/bin/python" "$BIN" "$CAP/runs/new-r1-pure" main \
  --scenario pure_stream --levels 1,50,100,200,300,500 --subscribers per-session
"$CAP/observer/replay" "$CAP/py-env/bin/python" "$BIN" "$CAP/runs/new-r1-long" main \
  --scenario hydration --levels 1,100,500 --subscribers per-session --history-tokens 20000

# 所有实测完成后，用原件做离线取证。
RUN="$CAP/runs/new-r1-long"
python3 -B "$CAP/observer/trace.py" "$RUN"
python3 -B "$CAP/frozen/tools/summarize.py" "$RUN"
python3 -B "$CAP/observer/aggregate.py" "$RUN"
```

每场 `command.txt` 保留实际冻结入口，`observer.sha256` 保留运行观察入口。`run.json` 原 verdict 与原数据保留。`wire.jsonl`、`tcp-connections.jsonl`、`provider-requests.jsonl` 可按包号返回送线原件。`request-audit.jsonl` 用同流 SID/RID 关联业务请求、`delivered`、`turn_started`、正文和终帧，并记录所见磁盘行和正文摘要。`history-receipt.json` 列只读打开的历史 inode 与归档长度。该归档支持实际内容与顺序对账，对相同 RID 提取用户到终帧之间的 assistant 文本，对字节和 SHA-256。保存最终 inode 内容不能为 fsync 动作提供时间戳，未看到的短命记录保持缺失。 [正式总表](overview.tsv.md) · [500 档对照](high-500.tsv.md) · R1 和 Go 相邻对（`go-r1-pairs.json`）

## 业务推进、首错与集中完成

- **R0** 正式纯流式最小失败档仍为 50。抓包第 5233 包确认首个完整创建错误为 `POST /api/session/create` 503，正文 `{"error":"service_unavailable","detail":"configuration I/O capacity exhausted"}`。此前本档创建成功 0 个，全档 46/50。300/500 纯流式和 mixed 最终各只创建 256 个。无预置 100 档这次创建 99/100，先在配置 I/O 阶段中止。先前 98 个冷订阅拒绝的分布来自首轮，未并入本轮。 [正式首错](first-errors.tsv.md) · R0 原包索引（`runs/primary/all-r0-pure_stream/evidence.json`）
- **R1** 正式四条冻结入口均退出 0。无预置及长历史 500 档各在窗口内获得 500 个同流成功 `turn_result`，观察到首末完成跨度分别 207.840 和 224.089 ms，两者最密滚动一秒都是 500 个。两档分别 500 个后继正文与归档历史同 RID 区间内的 assistant 文本 SHA 一致。长历史另核对 500 个预置 RID 的成功记录及 66,667 字符正文与线上一致。 无预置 R1（`runs/primary/all-r1-hydration/extra-evidence.json`） · 长历史 R1（`runs/primary/all-r1-hydration-long/extra-evidence.json`）
- **PY** 500 无预置与长历史分别观察到窗内 425/423 个成功终帧，窗外各另有 15 个。原冻结轮次字段分别为 440/438，按原义保留。500 档长历史种子共 500，预置及测量 RID 正文各按原包与磁盘核对。 PY 冷恢复（`runs/primary/all-py-hydration/extra-evidence.json`） · PY 长历史（`runs/primary/all-py-hydration-long/extra-evidence.json`）
- **Go** 无预置冷恢复仍返回实际 404，虽然冻结脚本场退出 0。带历史 500 档可对账预置与重启后分别 500 个，窗内首末完成跨度 264.508 ms，最密滚动一秒 500 个，两个阶段的保存正文各 500 个与线路同 RID 匹配。此差异不作为正式候选的行为基线。 Go 无预置（`runs/primary/all-go-hydration/evidence.json`） · Go 长历史（`runs/primary/all-go-hydration-long/extra-evidence.json`）

R1 主测纯流式 500 档的 500 个 RID 均在预热期已投递并 started，窗口内 500 个 SID 合计收到 482,612 个正文帧。原长流脚本用单轮覆盖测量窗，至抓取结束尚未见这 500 轮终帧，磁盘已查到请求 RID，保留终态缺失。mixed 500 档共 1,536 请求，预热和窗内分别投递 608 和 928，分别观察到 108 和 928 个成功终帧，1,036 个终态正文全部与磁盘同 RID 匹配。500 条长流的终帧未见，另有 10 个请求缺逐 RID 的 `turn_started` 标记。无预置和长历史 500 档的创建、订阅响应和相关初始快照各为 500，窗内各 500 个 `delivered`、`turn_started`、`turn_result` 及 `done`，排空无新增终帧。 纯流式逐请求（`runs/primary/all-r1-pure_stream/request-audit.jsonl`） · mixed 阶段计数（`runs/primary/all-r1-mixed/extra-evidence.json`） · [全部分档](overview.tsv.md)

## Provider 首尝试、后继及监听压力

正式 R1 的网关公开端点未见独立拒绝或错误终帧。R1 主测 `pure_stream` 500 的最早上游错误是 `POST /v1/chat/completions` 请求 4402，第 3,143,792 个包记录 Provider 侧裸 RST，时间 `1798239236574387` 微秒。此前完整网关创建／订阅 200 各 500，已见 167 个上游 200 头。该首请求没有 HTTP 响应正文，同 SID/RID 的网关日志为 `upstream HTTP transport interrupted`。主测 mixed 500 首次 RST 前为 144 个上游 200 头。后继 200 单独列示。 [全部首错](first-errors.tsv.md) · 上游逐流、逐包和 RID（`provider-resets.jsonl`）

| R1 500 档 | 上游请求 | 首尝试 RST | 同 RID 后继 200 | Provider 监听 Recv-Q 峰值 | 命名空间 ListenOverflows／SyncookiesFailed |
|---|---:|---:|---:|---:|---:|
| 主测纯流式 | 504 | 4 | 4 | 129 | 458/4 |
| 主测 mixed | 2619 | 47 | 47 | 129 | 632/47 |
| 交错纯流式首对 | 607 | 107 | 107 | 129 | 503/107 |
| 交错纯流式反序 | 500 | 0 | 0 | 129 | 491/0 |
| 交错 mixed 首对 | 2600 | 0 | 0 | 129 | 252/0 |
| 交错 mixed 反序 | 2600 | 0 | 0 | 105 | 28/0 |

158 次失败都出现在该 TCP 流首个 HTTP 请求上，首 SYN 到同序号重传约 1000.535–1027.911 ms，RST 不带 ACK。Provider 的监听 `Send-Q` 保持 128。以上同时支持监听压力与 TCP 状态接续的归因，和早期 Xhttp 七包证据相符。监听瞬时峰值可能在采样间隔中遗漏。TcpExt 是该测试命名空间的累计差，混有同档网关和 Provider TCP，无法逐包拆内核分支。Go 主测 pure/mixed 500 也有 594/418 次 ListenOverflows，但未观察到同型首次 POST RST。正式保留网络重试前失败，原产品默认策略后的成功不抵销它。 R1 纯流式网络（`runs/primary/all-r1-pure_stream/extra-evidence.json`） · R1 mixed 网络（`runs/primary/all-r1-mixed/extra-evidence.json`） · 交错原样网络（`runs/interleaved/01-r1-pure_stream/extra-evidence.json`）

## R1 与 Go 相邻交错及性能归因

下表所有值按 R1 / Go 排列。比较使用真实网关进程 CPU 与冻结驱动实际事件数。纯流式首对窗口一分钟负载约 1.1–1.6。反序及 mixed 各自记录原宿主负载区间，曾有较高历史负载读数。对应窗口依 `/proc/stat` 仍约 13.59–14.54 个逻辑核空闲，保留这两种环境读数。主测和交错期间没有同时运行本任务的编译、测试或离线解码。

| 500 档相邻对 | 投递事件/s | 网关核 | 网关 CPU µs/事件 | 投递 p99 ms |
|---|---:|---:|---:|---:|
| pure 第一对 | 24212.9 / 24179.8 | 0.857 / 0.652 | 35.394 / 26.965 | 0.225 / 0.239 |
| pure 反序 | 24169.2 / 23902.6 | 0.857 / 0.676 | 35.458 / 28.281 | 0.218 / 0.260 |
| mixed 第一对 | 16950.8 / 16929.0 | 1.204 / 0.989 | 71.029 / 58.420 | 0.625 / 1.920 |
| mixed 反序 | 16950.1 / 16928.8 | 1.226 / 0.971 | 72.330 / 57.358 | 0.567 / 2.398 |

Go 在四对均使用较少 CPU 完成相近事件数。R1 四对投递 p99 均较低，未出现一致的 Go 吞吐优势。mixed 的一个可确认差异是物理连接复用。Go 两轮对 2600 个请求复用 1739 与 1681 次，R1 两轮均 0 次。原 Go `gateway/internal/provider/transport.go:202–229` 会有界排空终止 SSE 的响应尾部。R1 两轮分别送出 2600 个首次上游连接请求，连接建立和关闭路径有额外工作。纯流式反序两端均 500 个首次上游连接、无复用、无首个 POST RST，仍有 7.177 CPU µs/事件差，连接复用无法解释稳态差值。 交错配对数据（`go-r1-pairs.json`） · [连接与 CPU 各档](high-500.tsv.md)

独立诊断使用同一个未改 release。Go mixed/pure 窗内分别有 778/944 个 CPU 叶样本，JSON 解析或序列化组 129/183，内存、分配、GC 组 96/110。R1 pure 有 301 个叶样本，其中 Tokio 运行时 68、WS 或帧 57、事件投影或 dispatch 38、JSON 11、未知 45。`NotifiedProject::poll_notified`、`AtomicWaker::register_by_ref`、WS 订阅转发在可见热叶中。它将稳态差值的调查入口收窄到运行时调度、唤醒和 WS 交付路径。R1 mixed 只保留 7 个窗口叶样本，另存 perf 原报告和样本计数，此档不足以分配具体函数的成本。叶样本无栈，比例也不可替换进程总 CPU。 R1 pure 样本（`runs/diagnostics/03-r1-pure_stream/diagnostic-evidence.json`） · R1 mixed 覆盖（`runs/diagnostics/02-r1-mixed/diagnostics/6.report.stdout`） · Go mixed 样本（`runs/diagnostics/01-go-mixed/diagnostic-evidence.json`） · Go pure 样本（`runs/diagnostics/04-go-pure_stream/diagnostic-evidence.json`）

另开两条 mixed 50 诊断用 `strace -T` 对实际测试网关 TID 采真实耗时。窗口内从 syscall 入口计，有正常返回的 `FUTEX_WAIT` 在 R1 为 72,806 次，p50/p99 19.663/39.223 ms，在 Go 为 34,663 次、0.851/82.746 ms。两端混有 runtime 停等、队列和可能的锁等待，线程耗时重叠。`fsync` R1 228 次、p50/p99 9.478/9.848 ms，Go 2433 次、11.425/13.680 ms。另有 `wait_log_commit`、`btrfs_tree_read_lock_nested` 真实阻塞占用样本。strace 改变运行间的调度和 I/O 相位，该子批只用于实际等待与保存路径观察。tracefs、锁 probe、内核栈与 off-CPU BPF 在当前权限下分别遇权限拒绝。没有观测到用户态锁 guard 的持有期，也不能将 futex 的进入退出直接归给 Provider 池锁。混合差值中 socket churn 是明确的重复工作，纯流稳态样本主要落在运行时和 WS 路径，I/O 与某个特定锁的因果贡献仍待有权限的同负载验证。 R1 syscall（`runs/syscalls/01-r1-mixed/diagnostic-evidence.json`） · Go syscall（`runs/syscalls/02-go-mixed/diagnostic-evidence.json`） · 权限原件（`setup/perf-variants.log`）

## 溯源缺项和原判

主测 R1 pure/mixed 500 分别为 24,126.8/16,930.6 事件/s，0.855/1.176 核，RSS 197.0/238.7 MiB，实采 FD 峰值 1,039/1,059。mixed 的进程区间 CPU 均值 1.1755 核，首尾都能对账的 73 个活跃 TID 累计约 0.5388 核，最大单 TID 平均约 0.0427 核。该 TID 累计只纳入两端均有可比较活动的线程。采样窗宿主仍剩约 13.43 个逻辑核，假 Provider 与 runner 合占 0.25 核，驱动四分片分别 0.103/0.106/0.106/0.105 核。mixed 500 的冻结 verdict 为 `capped`，依据 1.176 ≥ 0.9 核，同时因整轮 p99 5,461.96 ms 超本轮冻结阈值 3,799.71 ms 标记 `degraded`。该 0.9 核标记无法判定多核封顶。 逐档 CPU（`analysis/primary/cpu.tsv`） · [原判和宿主读数](overview.tsv.md) · 宿主环境（`runs/primary/all-r1-pure_stream/machine.json`）

实采 106 个正式、交错及诊断网关进程，全部为 16384/16384。四个短暂监听时期没有独立 `/proc/exe` 采样，保留实际启动日志与包观察。Go 新构建的独立测试启动验证了当前统一硬限下不自升，也复现了宽硬限下从 16384/524288 自升为 524287/524288，未替代正式容量结果。冻结 0.9 核 `capped` 是原判记录。多核承载由进程用核、稳定 TID 和短区间采样、主机剩余核与真实业务推进解释。PY 慢档、Go cold 404、R0 容量拒绝、R1 首尝试传输失败和第一轮历史证据分别保留。 FD 逐进程（`fd.tsv`） · 快退进程缺项（`unsampled-images.json`） · Go 独立自升实证（`setup/go-fd-origin.log`） · 矩阵和边界检查（`analysis/post-process.log`）

## 原件校验

独立运行观察入口在 `534a18f58d2bf8ccaab894794c0133e06dee4b0a` 冻结。最终设施 `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f` 包含离线解析、汇总和封存，34 场运行收据的观察入口与原捕获源哈希仍匹配。环境见每场 `machine.json`、`network.txt`，进程和端口见 `process.jsonl`、`gateway-entry.*`。根目录双清单分别覆盖冻结源与现场原件、派生证据与报告。可在本目录运行 `sha256sum --quiet --strict -c evidence-raw.sha256` 和 `sha256sum --quiet --strict -c evidence-derived.sha256`。 收口复核（`setup/closure-check.txt`） · 原件校验清单（`evidence-raw.sha256`） · 派生与报告校验清单（`evidence-derived.sha256`）
