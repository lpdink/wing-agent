> 来源 `T/A/cap/handoff.md`，原件第 1–62 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A1 独立容量基线交接

## 方法和身份

唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf` 仅性能参照。三者用同一组 PY 文件、驱动、假 Provider 和依赖。54 个冻结文件逐字节校验通过。现场只读索引未找到旧容量阶梯的命令或原输出，因此纯流式和混合沿用冻结入口的原始默认值，仅指定实验所需档位和 per-session。

主测以文件后端、50 事件/s、每事件 1 字符、5 秒预热加 20 秒采样、默认 4 分片按会话数收缩，Provider 连接池配置键保持缺省。速率的实际帧间隔由脚本原有校准给出，完整数值见每条 `run.json`。冷与长历史选 1/100/500，长历史使用原装配代码举例的 20,000 估算 tokens。长历史在冻脚本固定的 per-shard 种历史阶段预制一轮，实测恢复阶段按 per-session 订阅。没有清宿主页缓存，所以冷只表示网关进程重启。

独占同机 8 物理核、16 逻辑 CPU、93.9 GiB，主盘 NVMe/Btrfs。每条阶梯自己的 PID 和网络 namespace、HOME、TMPDIR、WING_HOME、会话目录，网络只有 IPv4 回环。启动器继承 FD 软/硬值 16384/524288。实采 26 个 R0 和 24 个 PY 网关仍为 16384/524288，23 个 Go 网关自行调整为 524287/524288。Go 峰值远低于 16384，本轮 Go 仍只作带此条件的性能参照。R0 和 Go 的无历史 N=1 各有一代重启前进程快于侧采间隔，启动日志保留入口和监听，`/proc` 映像未采到。 实际 FD（`fd.tsv`）R0 用 `cargo build --offline --locked --release --jobs 2 --bin wing-gateway` 在自有树全编成功，用 ELF SHA-256 `a68f834db88d9059e3314df2df26f66aeec9fa8c9f281f41bfdeb5c78bc58c4d`，Build ID `3148ed4f1586d3bfd159a158805b541a74f8701e`。Go 用 `go build -mod=readonly -p 2 -trimpath`，离线缓存缺包、常规 proxy 超时后使用镜像取得原锁依赖，ELF SHA-256 `b2f3287e375dff2097305c42ff3bd691c3f6c3671fa56410e389757f64891d2c`，VCS revision 已读取。PY 模块、venv 和实际映像另有记录。启动身份和实际 port 保留在每档网关日志及命令行。 构建与运行身份（`setup/bindings.txt`） · R0 release 日志（`setup/r0-build.log`） · Go 构建日志（`setup/go-build-mirror.log`） · PY 依赖日志（`setup/py-sync.log`）

## 重跑

从任一专属工作树用显式 `WING_WORKTREE_ROOT` 调仓库脚本开新树，名字以 `rp-A-cap-` 开头。R1 取正式候选提交，在独占新树里按上面的 release 构建命令编译。禁止复用旧产品树上的运行进程、会话或日志。先确认机器和 FD 设置，再按原形态交错复测正式关键档。

```text
CAP=T/A/cap
PY=〔本地路径〕
R0=〔本地路径〕
GO=〔本地路径〕

"$CAP/facility/tools/series" "$PY" "$CAP/runs/new-series" \
    "py=$(dirname "$PY")/wing-gateway" "r0=$R0" "go=$GO"
```

在现机原阶梯指定目录复采或增加单条候选形态，用 `replay` 接收相同的前三个位置参数，后面传 `--scenario pure_stream --levels 1,50,100,200,300,500 --subscribers per-session`。每条调用需要新目录。分析不会启动任何网关。

```text
RUN="$CAP/runs/new-series/r0-pure_stream"
python3 -B "$CAP/facility/tools/wire.py" "$RUN"
python3 -B "$CAP/facility/tools/summarize.py" "$RUN"
python3 -B "$CAP/facility/tools/matrix.py" "r0=pure_stream=$RUN/evidence.json"
```

`stdout.json`、`stderr.log`、`run.json`、`raw/*/gateway.log`、shard 样本是冻结入口原件。`loopback.pcap` 提供完整包字节，`wire.jsonl` 提供 HTTP、WS 及 TCP 关键时序。首错以 wire 中首个完整错误响应为准，`run.json` 按输入下标列出的首三条与它各有用途。`process.jsonl` 和 `host.jsonl` 提供侧采样。`matrix.tsv` 给 64 个逐档字段，详细例外和完整响应体在各 `evidence.json`。遇原脚本做过的清理，以留存的网络字节、归档后驱动样本及日志对账。初版捕获可能在整条阶梯结束时提前截掉尾部，跨层计数差异另列，整批原件均保留。

## 首处失败及判分偏差

R0 `pure_stream` 第一条失败档为 50。抓包的首个完整失败是 `POST /api/session/create`，HTTP 503。请求 15 和 14 在同一微秒收齐，物理包序先记录请求 15。其请求头至完整报文 70.007 ms，完整正文 `{"error":"service_unavailable","detail":"configuration I/O capacity exhausted"}`。在该响应之前抓包中的同档创建 200 为 0，整档 45 成功、5 失败。100、200、300 的首错是同一正文。500 的首错是 `agent history live window capacity exhausted`，此前 242 个创建成功，整档 256 成功、244 失败。首轮 500 末尾缺 6 份线上响应正文，冻结脚本计账仍完整。后续原参复验独立保存。 [首错逐档](first-failure.tsv.md) · 首轮包解码时序（`runs/01-r0-pure/wire.jsonl`）

R0 冷恢复 100 档初始建会话 100/100，重启后订阅 2 个 200、98 个 503。其中 36 个 `storage queue is full`、60 个 `too many histories are being opened`、2 个 `session read projection is busy`。首个错误来自存储队列，当时 100 个带唯一 SID 的创建 200 已收齐，订阅 200 尚未出现。两份成功订阅各通过 ConnectResponse 的 client ID、同 SID 的快照与同一 WS 流的 SID/RID 成功终帧对上。原脚本该档有 `hydration_failed=98`、`metrics.errors=0`，仍给 `ok`。这个 verdict 按冻结脚本原封报告，实际失败看线路与分片计数。 原 run.json（`runs/02-r0/cold/run.json`） · 线路证据（`runs/02-r0/cold/evidence.json`）

## 读数边界

PY mixed 500 创建 500/500，四个样本文件各记 125 个在途轮次，窗口内配对投递和记录的完成均为 0。原 verdict `ok` 同时列 `delivery` 未判。采样开始的一分钟负载是 22.64。PY 纯流式和 Go 纯流式的 500 档分别约 9,501 和 21,796 事件/s，投递 p99 分别 2,949.067 和 16.571 ms。Go 本轮纯流式 500 的一分钟负载 60.95。Go mixed 500 原 gateway CPU 0.97 核，触发原 0.9 判据，原错误计数为 0，事件吞吐约 16,469/s。对比按各自实测窗口解释。

整批现场有并行开发及主机压力，且主测使用回环观察器。PY 高档尾重与挂起的请求不能直接作为产品策略阈值。样本窗口的 p99 只覆盖已配对、已到达的样本，明显右删失的档位同时给出失败、未结算与缺项。正式关键档需要留给安静时段做交错对照，并在原会话接收 R1 后按同法复验。现有证据只归因到实际拒绝的接口与已验证的错误链。有关具体 storage permit、状态确认、历史一致性与正确性同步，仍要用对应实现组的受控交错验证。 [逐项决策](decisions.md)

Go 冷恢复三档均创建成功，重启后订阅分别 1/1、100/100、500/500 返回 404 `session not found`，没有取得无历史冷恢复的可比性能。Go `gateway/internal/session/service.go:176,231,568` 的新建路径会发布 draft，订阅依赖重新找到会话。保留该源路径与带历史的对照。原样运行的 Go 长历史 500 档记录 500 个快照和 500 个窗口内收口，说明冻入口能够测使用了预置历史的数据。Go 本体仍仅用作性能参照。 Go 无历史冷恢复原输出（`runs/03-py-go/go-cold/run.json`） · Go 长历史原输出（`runs/03-py-go/go-long/run.json`）

## 原参补抓和多核证据

R0 原参复跑 50 档创建 50/50，随后 `/api/session/subscribe` 首个 503 为 `session read projection is busy`。抓到 29 个订阅 200、18 个 503，另有 3 个已发请求未观察到完整响应。200 档创建 200/200，共 200 个 WS 握手，观察到 76 个订阅请求头。已见 27 个 200、43 个投影容量 503、2 个请求体不完整时返回的 400、4 个完整响应未观测、124 个订阅请求未观测。27 个 200 有 26 个能关联快照。50 与 200 档都在就绪阶段中止，未开业务窗口。在 300 和 500 档再次捕获全量创建状态，分别 256/300 与 256/500 成功。捕获进程结束前排空末块后，500 档 500 个请求的状态均可核对，首轮 6 个创建缺尾响应保持原样。R0 长历史 500 档另有 7 个创建响应缺尾。补抓 16,753 包与 Linux 回环双向归一计数一致。首轮和 R0 长历史的实际包数小于各自计数器归一值，未观测正文保留未知。对早于请求正文到齐发送的响应，修正解码按 HTTP 头匹配，原包和修正前派生文件均保留。所有最终解码的结构异常计数为空。 R0 复跑（`runs/04-r0-pure-capture-drain/evidence.json`） · [逐档表](matrix.tsv.md)

PY mixed 500 订阅 500 个 200，500 个 WS 业务请求均在预热发出。观察到的 500 个 Provider 请求头和 200 响应头都在窗后，最早请求比名义窗末约晚 0.231 秒。线路观察到 500 个 `delivered`、497 个 `turn_started`，没有观察到完整 SSE 收尾、下行正文增量或成功终帧。PY 纯流式 500 窗内成功终帧 0，尾部另外观察到 452 个成功终帧，另 48 个最终结果未观测。线路观察只计网关发送到回环的字节。

PY 冷恢复及长历史的 500 档，各收到 500 个订阅 200。按名义窗末分别有 239 和 234 个 HTTP 完整响应、244 和 239 个快照。真正窗内成功终帧分别为 229 和 224，窗后各再见 15 个。冻结分片的 `result_us` 按原 20 秒窗口过滤同样得到 229 和 224，原 `samples.turns` 仍分别是 244 和 239。PY 长历史预置与测量各有不同的网关 PID/端口，预置单 WS 发 500 个请求并有 500 个同流匹配的成功终帧，重启后 500 个 WS 握手并发 239 个业务请求。Go 长历史 500 的 500 个窗内成功终帧跨 4.733 秒，最密一秒 294 个。 PY 纯流式（`runs/03-py-go/py-pure_stream/evidence.json`） · PY mixed（`runs/03-py-go/py-mixed/evidence.json`） · PY 冷恢复（`runs/03-py-go/py-cold/evidence.json`） · PY 长历史（`runs/03-py-go/py-long/evidence.json`） · Go 长历史（`runs/03-py-go/go-long/evidence.json`）

多核侧采样中，Go mixed 500 的网关平均 0.9658 CPU 核，78 个跨采样端点可见的 TID 有 CPU 增量，最高单 TID 平均 0.0199 核。该档原 CPU verdict 跨 0.9，最长约半秒侧采区间内的最高单 TID 折算为 0.0782 核。PY pure 500 侧采均值 0.5694 核，最大单线程 0.5602 核，工作集中。PY mixed 500 最高单线程 0.0816 核，总计 0.0867 核，同时窗口业务缺投递。稳定 TID 的全窗均值和半秒区间可能平滑短时突发，未覆盖采样之间消失的线程。Go mixed 500 的协调者和假 Provider 同进程约 0.328 核，四驱动合计约 0.466 核，捕获约 0.010 核。各档 JSON 另列主机 idle、iowait 和 I/O PSI。窗口时钟按启动锚点对齐，另列侧采时钟差量，临界点保持近似。例如 Go mixed 500 的观察差量约 9–35 ms。 按 PID/TID 归因（`cpu.tsv`） · 原始证据校验（`evidence.sha256`）

正式批次 54 档，附同参 R0 纯流式 6 档。设施原功能自检经隔离复跑 22/22，外部解码及阶段单测 5/5，设施和产品检出均干净。保留首轮并行开发负载，同时保留首次原自检与 PY mixed 的部分时段有临时 Probe 流量重叠这一干扰。所启动的容量、后处理与临时自检进程均退出。 隔离自检（`setup/selftest-isolated/stdout.log`） · 最终解码（`setup/evidence-post-review.log`）

本轮审查与处置见 [独立审查](review.md) 和 [逐项闭环](review-closure.md)。扩展校验覆盖 原始证据（`evidence-raw.sha256`） 和 派生证据（`evidence-derived.sha256`）。原件不随派生调整变化。
