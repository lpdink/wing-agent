> 来源 `T/A/formal/fix-cap/handoff.md`，原件第 1–80 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式容量双审退修交接

正式 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf`。已审原设施 `99bcd1a203831ea30d5283766c4816a4cc40b96a`，正式观察 `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f`，补采观察 `168ce18804f2d7db03eb0e717f172392552f9808`，退修独立设施 `cbbd3c9a46dff3030f56fa5d3a057c5cb6ff496c`。两批旧清单逐项验证，四个检出干净。退修采用旧原件离线复算和合成反例，实际 PID、环境、命令、ELF 采用原现场收据。正式总准入结果沿用组审红点。 [一页分档](matrix.md) · [逐项处置](decisions.md) · 原件及 SHA 复核（`setup/provenance.log`）

## 勘误及替代引用

| 旧引用 | 后续采用 |
|---|---|
| `cap/handoff.md:37` 的 mixed「500 条长流」和 `review/arch.md` 容量段相同说法 | 下节的 350/140/10 逐类账。 逐 RID（`analysis/recheck/mixed-lifecycle.tsv`） |
| `cap/handoff.md:37` 的 pure 500「482,612 个正文帧」 | 482,612 为客户端冻结窗读数，均配对。近似 PCAP 窗是 482,613，一帧时钟／纳入差额保留。500 个 SID 窗内有正文，终态未观察。 [90 档](analysis/recheck/outcomes.tsv.md) · 原窗口指标（`../cap/runs/primary/all-r1-pure_stream/run.json`） |
| `cap/handoff.md` 交错尾延迟表及 `review/correctness.md`「CPU/配对事件」 | 原每事件 CPU 采用冻结驱动的实际收到增量率。采用补表同时给实际增量和配对增量两个口径、投递和整轮的三个分位。 [12 个交错档](analysis/recheck/interleaved.tsv.md) · 500 主档（`analysis/recheck/primary-500.tsv`） |
| `cap-extra/handoff.md` 的锁复现示例 | 本页独立输入／输出命令。 重放验收（`setup/verify.log`） |

## correctness S1 · mixed 500 生命周期

R1 正式主档共有 1,536 个请求。按同连接、SID/RID 和关联 Provider 模型核下表。工具循环里 1,036 个终态与磁盘对上，其中 108 发生在预热、928 在窗内。终帧未观察的 500 个是冻结窗口截点的在途总数。 原阶段和对账（`../cap/runs/primary/all-r1-mixed/extra-evidence.json`） · [分类汇总](analysis/recheck/mixed-counts.tsv.md)

| R1 类别 | 数量 | 逐条核验 |
|---|---:|---|
| 设计长流 | 350 | 预热发送，350 个 `delivered`、线上 started 和正文。未见同 RID 线上或盘上终态。 |
| 工具循环，线上 started | 140 | 发送在窗末前 194.386–2,899.747 ms。140 个 `delivered`、线上 started、盘上 started、客户端 Close 1000。每轮恰有一个 Provider POST，均在客户端 Close 之前 123.574–2,832.334 ms 发出，200 头也在关闭前。均缺完整 SSE 响应、该 RID 的正文、线上及盘上终态。 |
| 工具循环，仅盘上 started | 10 | 发送在窗末前 9.657–29.454 ms，十个 `delivered`、盘上 started、客户端 Close 1000。十个 POST 均在 Close 后 37.728–57.500 ms，收到 200 头。未见该 RID 线上 started、正文或线上及盘上终态。 |

140 条与 10 条有不同上游先后，不能共用一条关闭解释。流 4854 的 ACK 3977509、客户端 Close 3982381、同 RID queued 3982383、服务端 Close 3982395 均在原 PCAP。该轮磁盘事件创建早 2.043 ms，余九轮创建晚于客户端关闭，实际 WS 转发位置仍待证。Go 主档同样 350 长流和 150 循环缺线上终帧，其中 30 循环仅盘上 started，120 有线上 started。PY 长流 274 条线路和磁盘均有终态，76 条只有磁盘终态。冻结驱动 `close_window` 与客户端 Close 以及 PY `gateway/server.py:750–782` 的断连后路由和出站清理均应分层读。 140 条逐流（`analysis/mixed-140-upstream.tsv`） · 10 条原包复核（`../cap-extra/analysis/started-audit.json`）

## correctness S2 · 工具进度与每事件 CPU

用正式封存 PCAP、同一冻结重组器复核八场可比 mixed 500，直接读取工具参数、空终标及业务事件。`06-r1-mixed` 包 394492／394494 同一 RID 的 `call_2_0` 先送 `{"path": "note.txt"}` 且 `is_final=false`，后送空参数且 `is_final=true`。PY 主档包 2209054 的对应类型仅有带参数的流进度。R0 源 `provider/decode.rs:107–118,849–858` 已允许空 final，R1 同文件 `77–87,115–125,660–668` 仍生成，`agent/stream.rs:424–434` 发布给 WS。PY `provider/openai/stream.py:83–119` 只在有未发参数时生成进度，独立的 `finish_reason=tool_calls` 仍产生最终 `ToolCall`。R0 同档主测建会话已失败，故 R0 的依据是源代码。 复核工具原字段（`analysis/wire-tools/06-r1-mixed-tools.jsonl`） · PY 原字段（`analysis/wire-tools/all-py-mixed-tools.jsonl`） · R0 原失败（`analysis/recheck/primary-500.tsv`）

| 场 | PCAP 窗内文本 | 工具进度带参数 / 空终标 | 最终工具调用 / 结果事件 | 全部服务端 WS JSON 业务消息 |
|---|---:|---:|---:|---:|
| R1 mixed 主档 | 336,808 | 910 / 910 | 910 / 910 | 351,462 |
| Go mixed 主档 | 340,863 | 901 / 0 | 901 / 901 | 354,536 |
| PY mixed 主档 | 166,380 | 150 / 0 | 150 / 150 | 169,989 |
| 06 R1 / 05 Go mixed | 337,227 / 337,716 | 900 / 900 与 900 / 0 | 两端均 900 / 900 | 351,699 / 351,216 |
| 11 R1 / 12 Go mixed | 337,243 / 337,704 | 900 / 900 与 900 / 0 | 两端均 900 / 900 | 351,643 / 351,204 |

这是重组后的应用消息数。WS 控制帧、传输分片及 TCP 段各有不同单位。两 R1 交错场每个空终标均有同连接、SID/RID、调用 ID 的先行参数片。真实线上调用和结果数均为 900，没有显示额外执行。客户端冻结窗口与 PCAP 近似窗分开，12 Go 的客户端正文为 337,703，PCAP 为 337,704。R1 主场工具窗口为 1,820 收到、910 配对，PCAP 证实 910 个窗内空终标。原工具余量 `unexpected_events=928` 是冻结配对过程保留的逐轮样本账，配对代码将到达超前缀的余量计入而未按测量窗再次过滤，因此它和窗内 910 同时成立。两 R1 交错档各 1,800 收到、900 配对、900 `unexpected_events`。两 Go 档各 900 收到、900 配对、0 `unexpected_events`。 主档配对和余量（`analysis/recheck/primary-500.tsv`） · 原包阶段与工作量（`analysis/wire-tools/06-r1-mixed-summary.json`） · [交错详细采样](analysis/recheck/interleaved.tsv.md)

原 `high-level` 的 CPU/事件是进程核除以 `events_per_second_actual`。冻结 `orchestrator.py:1019–1065` 先按驱动收到的 content、thinking、tool_call 三类增量计事件率，实际包含额外工具终标。随后 `metrics.py:268–333` 的配对仅供投递分布及配对／缺额账。R1 mixed 两交错的每收到增量 CPU 为 71.029/72.330 µs，每配对增量约 71.219/72.521 µs。Go 分别为 58.420/57.358 和约 58.420/57.359 µs。两 R1 的正文配对均 100%，工具进度 50%，总配对 99.734534%/99.734547%。每配对 CPU 用原已取整 CPU 和 `wall_s` 重推，微小尾差保留。两分母均只计增量。实际编码、唤醒和写出还包括其他业务消息。 冻结装配（`../cap/frozen/frozen/scripts/capacity/orchestrator.py`） · 冻结配对（`../cap/frozen/frozen/scripts/capacity/metrics.py`） · [交错两种 CPU 口径](analysis/recheck/interleaved.tsv.md)

## arch S2/S3 · 尾延迟、观察成本与归因

投递 p50/p99/p99.9 采用冻结配对分布。整轮读取原分片 `sent_us/result_us`，nearest rank 重算 p50/p99 并与原字段逐项匹配，补原先未导出的 p99.9。每档同时列全部驱动已结算和按分片时钟仅窗内已结算两组数，逐键成功另有线路账。四个 Go/R1 对的事件率接近，Go CPU 较少。R1 投递 p99 四对较低，p99.9 四对较高。mixed 首对整轮 p99 为 3,597.102/3,501.442 ms，反序 3,400.099/3,461.389 ms，各 900 个窗内成功。R1/Go 的整轮 p99.9 首对 3,598.600/3,533.655 ms，反序 3,560.087/3,492.295 ms。pure 交错未见整轮终点，保留空值。四个 mixed Go/R1 交错的原 `capped` 因 CPU ≥0.9，主测 R1 mixed 500 还因整轮 p99 超 3,799.71 ms 触发 `degraded`。原 1.176 核时宿主约余 13.43 个逻辑核。 [完整交错表](analysis/recheck/interleaved.tsv.md) · 原 mixed 500（`../cap/runs/primary/all-r1-mixed/run.json`）

原输入目标 50 Hz、20 s 窗、5 s 预热、4 分片，逐场 sleep overshoot 和实校准延迟在表。无首 POST RST 的 pure 反序 R1/Go 都是 500 个新物理连接，实际节奏 19.557/19.803 ms，每驱动增量 CPU 仍差 7.177 µs。Go/R1 八个交错场按进程窗内 CPU 增量核得扫描器 0.0311–0.0326 核、捕包 0.0081–0.0117 核，整场 PCAP 302.85–398.95 MB，回环双向包账相符，报告丢包均 0。表内另有分片和 Provider 核、宿主 load/idle。本轮无法给捕包的内核成本和同盘写回影响定界。读取 900 个额外终标和上游物理连接 churn 有直接证据。把差额用于无观察器产品成本需要另有同参对照。 [同场观察账](analysis/recheck/interleaved.tsv.md)

Go mixed 的两对 2,600 上游请求复用 1,739／1,681 次，实际只新建 861／919 条连接。R1 两场各新建 2,600，保留 Go SSE 末端消费后的独立排空行为证据。PY 的行为基线是 `provider/transport.py:40–51` 及锁定 HTTPcore `connection_pool.py:199–341,409` 的排队、分配、收尾状态，Go 复用数据只作性能参照。R1 `http_client.rs:269–324` 在 `acquire` 中入队和 `assign`，锁释放后等 receiver；本次 R1 锁命中的是 `Lease::drop` 归还路径上的同一 `Pool.state`，其中也调用 `assign`。采样没有覆盖请求方所有获取点、池许可排队、WS 锁或完整调用栈。Go 采 `tryPutIdleConn` 的 `idleMu`，接受归还和队列移交，和 R1 的临界区职责有差异。R1 16 个选定核心 Tokio TID，Go 48 个候选 TID 中 29 个有锁样本，GDB 全停的时序另列。物理连接差额、终标成本、运行时/WS 和 I/O 均有可查观察，**主要 CPU 差额的因果份额仍待证**。158 个 Provider 首尝试中断与同 RID 后继 200 均保留，监听／SYN 证据尚无法拆到每条 accept 的内核分支。 原首尝试（`../cap/provider-resets.jsonl`） · [原 CPU 与 I/O](../cap-extra/handoff.md) · Rust 锁机器指令（`../cap-extra/setup/r1-pool-lease-disassembly.txt`） · Go 锁机器指令（`../cap-extra/setup/go-pool-return-disassembly.txt`）

## arch S5 / N1 / N2 · 统一旁路判定

每个请求按服务端口、WS 流、SID、RID 建键。一个请求且一个原包顺序后到的同键服务端 `turn_result`，`is_error` 必须为明确布尔值。`false` 计成功，`true` 计失败；缺失或 `null`、非布尔、重复请求、重复终帧、异状态冲突、孤儿终帧和结果先到均独立记账。ACK、Close 和 `done` 分别是接收、关闭和事件，不提供明确业务结果。集中完成直接消费同一成功集合，按近似 PCAP 窗过滤，滚动一秒为半开区间。五项合成回归覆盖上述反例及同微秒跨来源物理顺序。90 档均得到和原旁路相同的窗内成功计数，R1 主测和交错的 10,613 个请求键中 6,311 有明确成功结果。R1 冷／长历史 500 的跨度分别 207.840/224.089 ms，最密滚动一秒各 500。归档记录可核正文与阶段顺序，独立 syscall 场的 `fsync` 与正常批 RID 属不同场。 [终态与密度](analysis/recheck/outcomes.tsv.md) · 回归（`setup/regression.log`）

网关完整错误帧与 Provider RST 同用 `(epoch_us, packet)` 排序，成功创建前缀也沿该顺序只计唯一 SID。22 条正式首错包号和创建前缀全保持。R0 纯流 50 首个创建 503 包 5233，创建前缀 0。R1 主纯流 500 首个 Provider RST 包 3143792，没有 HTTP 头或正文，前缀 500 个创建、167 个 Provider 200 头。正式 106 个联合映像都实采 FD 16384/16384。原 Go 40425、59855，R0 50143，R1 56431 各缺当时联合 `/proc` 证据，另八个新冷启动映像提供独立形态对照。 [首错与同微秒候选](analysis/recheck/first-errors.tsv.md) · 正式进程（`../cap/fd.tsv`） · 短命启动缺样（`../cap-extra/analysis/cold-identities.json`）

## arch S6 · 从独立目录重放被动锁

副本目录内只读输入 `extra/pool-perf.data`、站点、现场日志和映像收据、`raw/500/shard-*.samples.json` 及现场观察 SHA。旧 `evidence.json` 可选，若存在则交叉验证单调钟窗口。输出目录必须全新。入口核对应观察提交内五个运行文件的 SHA、实际 PID/ELF/FD、perf 摘要与输入哈希。三个各异名输入及输出的离线演示，逐次记录、分位和标记与旧封存 JSON 相等。 重放验收（`setup/verify.log`）

| 源场 | 原现场观察提交 | 完整配对 / 获取无释放 / 尝试无获取 | 获取 / 持有 p50 与 p99，µs |
|---|---|---:|---|
| R1 `09` | `7e3b2ec2357cf9fb652583a8b2235c79a094fd89` | 1801 / 0 / 0 | 1.360、3.880 / 1.410、3.160 |
| Go 全进程 `10` | `348ddb997b5c5afe4684be5d62983ccff3bdaad9` | 0 / 1802 / 0 | 1.250、3.980 / — |
| Go 选定 `11` | `5c38208b985281828b2d29f5f6e80c7141e9d5dd` | 961 / 0 / 1 | 1.410、3.780 / 1.840、3.730 |

分位采用 nearest rank，无插值。Go `11` 获锁 p99 若改用线性插值为 3.624 µs。`10` 的探针挂载错误原样留存。获取是 CAS 尝试前到已有 guard 的指令时点，持有到释放指令之后，含探针扰动。全停调试样本与被动断点均不能推出自然态持有界。 Go 缺释放（`analysis/lock-demo/outputs/verified-10-go-mixed/pool-perf-summary.json`） · Go 完整批（`analysis/lock-demo/outputs/verified-11-go-mixed/pool-perf-summary.json`） · R1 完整批（`analysis/lock-demo/outputs/verified-09-r1-mixed/pool-perf-summary.json`）

```text
F=T/A/formal
R="$F/fix-cap"
D="$R/analysis/lock-demo"
cd "$D"
python3 -B "$R/observer/lock-replay.py" \
  --input inputs/copied-09-r1-mixed --output outputs/new-r1-lock-replay \
  --perf "$F/cap/build/perf/usr/bin/perf" --capture-observer "$F/cap-extra/observer"
python3 -B "$R/observer/recheck.py" "$F/cap" "$R/analysis/new-recheck"
python3 -B "$R/observer/wire-tools.py" "$F/cap" "$R/analysis/new-wire-tools"
```

[台账](ledger.md) · [逐项处置](decisions.md) · [一页分档](matrix.md) · 校验清单（`evidence.sha256`）
