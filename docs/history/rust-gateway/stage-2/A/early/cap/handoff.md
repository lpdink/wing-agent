> 来源 `T/A/early/cap/handoff.md`，原件第 1–57 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 早期 R1 容量验证交接

**8 档全部执行。** 三条冻结入口均退出 0。创建、订阅 200 和同流同 SID 的关联快照分别为 2,300、2,300、2,300。未见网关 HTTP 错误响应、容量拒绝、WS 错误终帧或窗口内提前断开的客户端。两个 500 档有已证实的假 Provider 侧 TCP reset，须与网关成功账分开。 [逐档矩阵](matrix.tsv.md) · 阶段推进（`milestones.tsv`） · 首错（`upstream-first-failure.tsv`）

## 受验身份和可重跑方法

- **早期 R1** `561420da5f8169442d797e7aaa53b6e5924cf6f5`，专属新树 `〔本地路径〕`。锁定 release `cargo build --offline --locked --release --jobs 2 --bin wing-gateway`，退出 0，用时 4 分 30 秒，有 10 条 dead-code 告警。实际 ELF SHA-256 `ddcc69a9e1c26f5cfc0dc261b5079514f6c655a2195d57d7c1f56b1c5dded8c8`，Build ID `413ab0d76ef07234888944f318ad8993cb10709c`。三场每次启动和两次冷恢复重启共 10 个进程的 `/proc/exe`、命令行、监听端口及 `WING_GATEWAY_BIN` 全部核上。十个实际进程的 FD 软/硬值均为 16384/524288。 构建命令（`build/command.txt`） · 日志（`build/build.log`） · 发布绑定（`provenance/release.txt`） · FD 和进程映像（`fd.tsv`）
- **设施** `99bcd1a203831ea30d5283766c4816a4cc40b96a`。提交归档 70 个文件原样复查，其中 54 个冻结文件来自 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。Python 3.12.13 使用按原锁安装的包的本轮私有副本，只重绑私有副本的三个 editable 路径。实际导入源分别是本轮的 PY core 归档、原样 Probe 和 SDK。五个已审离线单测通过。 文件校验（`provenance/frozen-bytes.txt`） · Python 运行身份（`provenance/python.txt`） · 单测（`provenance/facility-unit.log`）
- **场景** `pure_stream`、`mixed` 各 50/300/500，再跑无预置 `hydration` 100/500。每场的回环、PID、HOME、临时目录、WING_HOME 和会话树独立，冻结入口清除原编排环境。默认 per-session、file、50 事件/s、1 字符、5 秒预热、20 秒采样、4 分片保持原样。实际约 19.90–19.94 ms 帧延时由原脚本单次自动校准给出。冷恢复保留宿主页缓存，表示已创建会话跨进程重启。 串行台账（`runs/series.tsv`） · 隔离检查（`provenance/isolation-preflight.txt`）

```text
CAP=T/A/early/cap
BIN=〔本地路径〕

# 使用新目录。逐条运行，保留每场的退出值。
"$CAP/facility/tools/replay" "$CAP/.venv/bin/python" "$BIN" "$CAP/runs/new-pure" \
    --scenario pure_stream --levels 50,300,500 --subscribers per-session
"$CAP/facility/tools/replay" "$CAP/.venv/bin/python" "$BIN" "$CAP/runs/new-mixed" \
    --scenario mixed --levels 50,300,500 --subscribers per-session
"$CAP/facility/tools/replay" "$CAP/.venv/bin/python" "$BIN" "$CAP/runs/new-hydration" \
    --scenario hydration --levels 100,500 --subscribers per-session

RUN="$CAP/runs/new-hydration"
python3 -B "$CAP/facility/tools/wire.py" "$RUN"
python3 -B "$CAP/facility/tools/summarize.py" "$RUN"
python3 -B "$CAP/analysis/sid-rid.py" "$RUN"
```

本轮实际入口和分析命令分别记在 `run-round.sh`、`decode-round.sh`，每场 `command.txt` 是冻结入口的实际参数。原件包括 PCAP、未改写的冻脚本 `run.json`、网关日志、分片样本、`process.jsonl` 和 `host.jsonl`。逐条 `sid-rid.jsonl` 从封存包离线生成，记录 ACK、首次及末次增量、阶段、Provider、终帧和原始包号。 真实调用（`run-round.sh`） · 离线分析入口（`decode-round.sh`） · 实际运行检查（`analysis/verify-inputs.log`）

## 八档观测

`delivered` 是网关按同 SID/RID 发出的应用接收回执，本批没有额外名为 `ack` 的事件。下表的窗内成功使用同一 WS 流的 SID/RID 加完整 `turn_result`，并核对分片 `result_us`。消息和完成读数使用原冻结形态，不将纯流式长响应在正常收尾时仍在途记为业务失败。

| 场景 | N | 建成／订阅／关联快照 | 应用 ACK／本窗有正文的 SID | 冻结轮次样本有终点 | 同流窗内成功 | 事件/s | 投递 p50/p99 ms | 原轮次或水合 p50/p99 ms | 网关核／RSS MiB／FD | 原判 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| pure_stream | 50 | 50/50/50 | 50/50 | 0 | 0 | 2,417.6 | 0.109/0.607 | — | 0.173/45.7/120 | ok |
| pure_stream | 300 | 300/300/300 | 300/300 | 0 | 0 | 14,550.7 | 0.182/5.861 | — | 1.188/105.7/668 | capped |
| pure_stream | 500 | 500/500/500 | 500/500 | 0 | 0 | 23,829.9 | 0.168/24.390 | — | 1.792/150.4/1057 | capped |
| mixed | 50 | 50/50/50 | 155/50 | 90 | 90 | 1,712.5 | 0.116/0.476 | 3292.358/3339.570 轮次 | 0.164/54.7/133 | ok |
| mixed | 300 | 300/300/300 | 930/300 | 540 | 540 | 10,167.6 | 0.247/3.665 | 3301.326/3332.902 轮次 | 1.105/137.7/663 | capped |
| mixed | 500 | 500/500/500 | 1471/500 | 914 | 914 | 16,616.6 | 0.181/2.524 | 3300.292/6101.774 轮次 | 1.791/198.1/1074 | capped |
| hydration | 100 | 100/100/100 | 100/100 | 100 | 100 | 5.0 | 0.272/2.062 | 35.995/54.207 水合 | 0.036/56.5/252 | ok |
| hydration | 500 | 500/500/500 | 500/500 | 500 | 500 | 25.0 | 15.324/92.378 | 148.248/241.940 水合 | 0.167/155.8/1568 | degraded |

原判在各场用最小档作基线，0.9 核仅按原样记录。冷恢复 500 原轮次 p50/p99 为 1023.310/1707.349 ms，100 为 290.525/302.178 ms。mixed 窗前另有 15/90/62 个已匹配成功终帧，三档的窗后终帧均为 0。与单轮纯流不同，mixed 同时包含不会在窗口内结束的流式轮次和反复完成的工具轮次。三场、八档的冻结 `errors`、`slow_client_recycles` 和线上的网关未响应 HTTP 请求数均为 0。WS 关闭均在排空，抓包双方关闭码为 1000。 [原判和指标](matrix.tsv.md) · 同流阶段账（`milestones.tsv`）

## 首错、推进和观测边界

- **最早的真实中断在上游。** pure_stream 500 的假 Provider `POST /v1/chat/completions` 请求 3283，发出头时间 `1798160334815386` 微秒，随后第 1670160 个包在 `1798160334815393` 微秒记录 Provider 端发出的 RST。此前网关创建 500、订阅 500 已成功，已有 217 个 Provider 200 响应头，完整 SSE HTTP 响应为 0。该次传输没有 HTTP 错误正文。网关同 SID/RID 记载 `upstream HTTP transport interrupted`，按原默认策略完成下一次尝试并取得 200 头。pure 和 mixed 500 分别有 7 和 42 次相同首尝试中断，每次都有同 RID 日志和后继 200。本轮入口与工装未增加重试。mixed 500 首次 RST 前有 157 个 Provider 200 响应头、0 个完整 SSE。RST 的成因未从本轮判定。 [网关首错索引](first-failure.tsv.md) · 上游首错索引（`upstream-first-failure.tsv`） · pure 追踪（`analysis/pure_stream-500-upstream-interruptions.json`） · mixed 追踪（`analysis/mixed-500-upstream-interruptions.json`）
- **跨旧阈值的推进。** 各档在线观察到 32 个同时已发而未返回的创建请求，与冻结创建闸一致。纯流式 500 从首个至第 500 个 `turn_started` 跨 237.555 ms，均在预热，且全部先于任何观察到的终帧。第 256 与 257 个启动相差约 0.005 ms，500 个 SID 均有窗内正文。mixed 500 在 185.663 ms 内出现首批 500 个 `turn_started`，全部 500 SID 窗内收到正文，工具组持续收口。冷恢复 500 最多 495 个订阅已发且尚未观察到完整响应，最终 500 个进入同流正文并窗内成功。此账支持这些档没有在旧的 4、2 或 256 个单位处因拒绝或整批等待而停止业务推进。自然负载时间线不能把网络在途量当作具体 worker 占用量。 阶段与并发（`milestones.tsv`） · [R0 原限制证据](../../cap/decisions.md)
- **两个窗沿现象。** mixed 500 共观察到 1,476 个业务请求、1,471 个 `delivered`、1,463 个 `turn_started`。有 5 个请求未观察到 `delivered`，13 个未观察到 `turn_started`，这些请求均在名义窗末前约 22.8–43.4 ms 发出，另有 8 个 `delivered` 在窗后。它们有关联的上游请求且未出现错误终帧，客户端随后按脚本关闭。保留观测截止后的状态未知。冷恢复 500 有两次 `sync_session → 客户端发业务请求 → session_init → 同 RID delivered → turn_started`，驱动收到 sync 即发请求，两个都成功收口。其余 498 次的两个初始化帧均早于首发。 mixed 窗沿（`analysis/mixed-500-late-gateway-events.json`） · 冷恢复初始化交错（`analysis/hydration-order-boundary.json`）
- **CPU、工装和原包。** 网关、协调者/假 Provider、驱动、主机和旁路分别对账。pure 500 的稳定线程最高平均约 0.063 核，短采样区间最高约 0.099 核。各档冻结 Provider/协调者均不高于 0.301 核，单分片不高于 0.155 核，原低置信判据无触发。现场并行编译，主机一分钟负载的窗口首样约 5.31–12.66。CPU 窗内峰值不能由离散样本完全还原，回环时钟按锚点近似对齐，临界计数另与驱动相对时钟核对。三份 PCAP 共 6,653,009 包，均与 Linux 回环接收双向计数归一一致，零报告丢包，结构解码问题为空。已发流式 HTTP 在关闭时可能缺完整 SSE 终结，单独列示。 CPU 按 PID/TID（`cpu.tsv`） · 离线解码日志（`analysis/launcher.log`）

**待决。** 本轮为早期合流的指定容量验证，仍需在正式候选上做安静交错复测。具体存储调用点、Provider reset 成因、同 SID、历史确认和取消的受控交错仍待验证。容量行为仅支持本轮路径与档位。产品源码、已审设施和首轮原件保持原状。 [决策](decisions.md) · [台账](ledger.md)

证据摘要在本目录执行 `sha256sum --quiet --strict -c evidence-raw.sha256` 和 `sha256sum --quiet --strict -c evidence-derived.sha256`。原始清单 178 项，派生清单 38 项，均已校验。 原始摘要（`evidence-raw.sha256`） · 派生摘要（`evidence-derived.sha256`） · 实证回归（`analysis/verify-results.log`）
