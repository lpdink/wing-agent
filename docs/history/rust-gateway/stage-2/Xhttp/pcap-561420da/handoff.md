> 来源 `T/Xhttp/pcap-561420da/handoff.md`，原件第 1–49 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp 独立取证 · 561420da

对象 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。Python 基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。性能参照 Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf`。产品和冻结 A 原件保持原状，校验清单全过。原件摘要校验（`input-check.log`）

## 49 条失败的判定

**7/7 pure_stream500 和 42/42 mixed500 是首个请求在新 TCP 连接上收到假 Provider 端的裸 RST。监听队列溢出及 SYN 重传窗口的内核连接状态是高把握归因。** 产品的首拨定时器有独立且已测得的开销，原件不足以把 49 条中的任何一条直接归因给该定时器。

| 档位 | 首尝试中断 | 首 SYN 到同序号重传 | 握手 ACK 到 RST | POST 头到 RST | 当档新 TCP 中发生 SYN 重传 |
|---|---:|---:|---:|---:|---:|
| pure_stream 500 | 7 | 1006.327–1007.062 ms | 1.230–1.424 ms | 3–7 µs | 283/507 |
| mixed 500 | 42 | 1059.822–1061.987 ms | 0.222–0.683 ms | 3–24 µs | 343/2510 |

每条原始包序均为 `C SYN → C 同序号 SYN → S SYN-ACK → C ACK → C 请求头 → C 完整请求体 → S RST`。首 SYN 没有 SYN-ACK。POST 两段连续，无此前复用、同 socket 第二请求、客户端 FIN/RST、响应头、上游 payload 或已建立态的响应确认。RST 未置 ACK，序号等于客户端 ACK 字段。按绝对包号验证报文长度、按 RID 对上 7+42 条 `attempt=1` 告警。pure 首例为 flow 1785，包 1658834、1669141、1669366、1669476、1670153、1670159、1670160。mixed 首例为 flow 3226、请求 4543、RST 包 1247225。mixed 同 Provider 端口另有 647 条**客户端发出**的 RST，与这 42 条及其流不同。后继 200 独立记账，49 条首尝试失败保留。逐包 pure（`pure_stream-rst-packets.tsv`） · 逐包 mixed（`mixed-rst-packets.tsv`） · 协议断言（`rst-validation.log`）

冻结 FakeProvider 在 `socket.listen(128)` 上由 aiohttp 接收，正文解析以后才登记请求并进入剧本。正常剧本错误走 HTTP 响应。失败时同监听器其余请求仍返回数据。驱动发送请求节奏、协调者调度和并行进程可以改变 SYN 到达及 accept 频率。原件没有表明驱动直接关闭了这 49 条上游 socket。R1 同 host 首 SYN 的 10 ms 峰值为 pure 356、mixed 440，原机 PCAP 两场均报告零丢包。包序和同机复现支持监听压力。原场没有 listen 队列长度、`TcpExt` 或 accept trace，无法逐条区分半连接队列、accept 队列和 SYN cookie 最终丢弃的具体内核分支。假 Provider 监听（`../../A/early/cap/facility/frozen/libs/wing-probe/wing_probe/provider/server.py:169`） · 冻结参数（`../../A/early/cap/run-round.sh`）

隔离 PID／网络／HOME／WING_HOME 中，仅用普通 TCP 客户端和本机监听器做 12 连接定向探针。填充 backlog 1、2、3 后发送，确认第一波各发生 12 次 `ListenOverflows/ListenDrops` 才清空首批。第二波分别得到 10/9/8 次 `ConnectionResetError`、同数 `SyncookiesSent` 与 `SyncookiesFailed`、0 次 `TCPAbortOnData`。27 条 PCAP 与原案同一七包形状，成功进入 handler 的分别为 2/3/4，12 个连接在 accept 就绪且 backlog 128 的对照全部完成，零溢出、零 RST。这个小探针复现了内核路径，保留原 500 档的测试设置和失败账。计数与退出（`listen-probe-captured.log`） · 复现 PCAP（`listen-probe.pcap`） · 复现逐包（`listen-probe-rst-packets.tsv`）

## 同 host 等待和性能

同一冻结容量脚本的历史对照包含 PY、Go、R1。500 档重核参数为同 provider 配置、每 session 订阅、file、50 事件/s、1 字符、5 秒预热、20 秒窗口、4 分片、`provider_max_connections` 省略。自动校准后的帧间隔差异约 19.857–19.944 ms。不同跑次的低档阶梯、系统负载和运行时不一致，数据用于区分阶段及识别复测点。逐阶段原包重算（`control-comparison.jsonl`）

| 500 档 | PY | Go | R1 |
|---|---:|---:|---:|
| pure 首轮 `client_request→turn_started` p50 ms | 12649.998 | 1465.675 | 684.094 |
| pure `turn_started→首 SYN` p99 ms | 50.924 | 1.033 | 4.412 |
| pure 首 SYN→SYN-ACK p50/p99 ms | 0.001/1051.217 | 0.007/1063.266 | 1001.687/1007.218 |
| pure 事件/s、网关用核 | 9500.6、0.570 | 21796.4、0.761 | 23829.9、1.792 |
| pure 投递 p99 ms | 2949.067 | 16.571 | 24.390 |
| mixed 新 TCP／复用请求 | 500/0，500 条都在窗口后 | 717/1413 | 2510/0 |
| mixed 事件/s、网关用核 | 窗口无正文，0.086 | 16468.5、0.968 | 16616.6、1.791 |
| mixed 投递 p99 ms | — | 6.296 | 2.524 |

这些是同包时钟上的可见阶段。`turn_started` 走独立 WS，先发 SYN 后收该标志可能得到负差。它不能代替进程内的 Provider 入场时刻。Go mixed 有一条首次 HTTP 距该流 SYN-ACK 1647.522 ms，符合 `net/http` 同时等 idle 和拨号、拨号结果可能留作日后复用的机制，不能作为请求在队列中等待 1647 ms 的证据。Go `MaxConnsPerHost` 配置为 2000。Rust 的配置与 PY 缺省都是 2000。Go `getConn` 在计数达到显式阈值后才会进入 `connsPerHostWait`，Rust `Pool::assign` 同样只在物理池无可用 idle 且满额时留等待项。原件支持这批慢项主要落在 Provider 前、TCP 握手和上游响应阶段，未见 Go/Rust 附加的同 host 固定容量门触发。内部锁和任务调度的具体等待需要采样。Rust 连接池

Go 的 `drainTerminalBody` 在终止事件后有界排空普通响应尾部，并按该 host 的空闲数量保留连接。Python/OpenAI `[DONE]` 早退及 HTTPcore 全池物理数参与空闲裁剪是不同的原始行为。候选没有复用 RST 流。mixed 的 1413 次 Go 复用与两栈真实路径相符，下一轮可按 POST/HTTP EOF/关闭逐条定位 churn。为取得 Go 的复用率而移植 drain 或改宽空闲限制会改变 Python 语义，现场无此必要。Go 源位于上述 SHA 的 `gateway/internal/provider/provider.go:222`、`transport.go:204–229`，Go 标准库 `net/http/transport.go::getConn`、`queueForDial`。Python 实装见 `httpcore/_async/connection_pool.py:270–324` 和 `http11.py:238`。

复用差异之外，pure 在 R1、Go 都只于预热开户且各有 500 个 200 头，稳态网关 CPU 仍约 **75.2 对 34.9 µs/事件**。mixed 为 **107.8 对 58.8 µs/事件**。这确认了相似产出下整网关 CPU 有差值，分不到 Xhttp 或某个调用点。Rust 的读 clock、H1 chunk framing、逐行 SSE clock、JSON/进度锁、每事件 demand oneshot、WS 编码/写、审计和存储都是待测候选。`Pool::assign` 每次短锁中扫物理项，`Waiting::take` 和 `Lease::drop` 也查表。提取原实现、没有实际 TCP 的单线程 release 定向测量中，0/100/500 活动项的 acquire+drop p50 为 **0.20/0.38/1.20 µs**。这证实线性查找开销，不能外推锁争用，也不足以解释纯流稳态差值。保留唯一 socket 归属和事件确认顺序。微测（`bench.log`） · 逐事件确认

**已复核的产品修法。** `connector.rs::race_addresses` 把首地址也放进 `sleep_until(Instant::now())` 分支。摘取冻结函数、相同 socket 操作和当前锁定 release 依赖，在独立 loopback 交替 64 次，候选单地址建连 p50 **1.065 ms**，立刻调用该地址 p50 **0.007 ms**。首个拨号可在进入 `select!` 前加入 `pending`。后续地址仍错开 250 ms，最新尝试失败后仍立即补下一地址，整个 connect 时钟、取消及首成功获胜规则保持原样。此修法只针对已证实的首拨时延和可能的同 tick 聚集，不能替代监听端观测或宣称修掉 49 次 RST。首地址代码 · 测量（`bench.log`）

## 正式验收补点

1. 保持冻结场景、配置、驱动与 listen backlog。每档同时采集 provider 监听 `Recv-Q/Send-Q`、`TcpExt.ListenDrops/ListenOverflows/SyncookiesSent/Recv/Failed` 增量，按 socket 四元组关联首次 SYN、内核 ESTABLISHED／RST、`accept`、HTTP handler 靠前入口和业务 RID。记录接受时刻及 driver/Provider event loop lag。发生同类失败仍列首错、计数和重试前线证。
2. Rust 记录 pool wait/授予、在途/闲置/等待项、是否复用、先尝试地址、实际拨号 poll、TCP 成功、写入、首头、读取 EOF 和关闭原因。Go 用 `httptrace.GetConn/GotConn/ConnectStart/ConnectDone/WroteRequest/GotFirstResponseByte`，关联 `Reused/WasIdle` 和该 host 的内部等待。PY 在同一位置采 httpcore trace 和 actor 入场。分别输出预热、稳定窗口和 drain。阶段差分不能混用不同 socket 的 SYN 和 HTTP 请求。
3. 安静机上随机交错串行多轮，稳定期按实际完成事件数归一 CPU／分配，再取带符号栈与任务等待。报告 `Input::read/body`、SSE/JSON、demand 唤醒、WS 投递和存储占比，分离首拨、吞吐与投递尾延迟。只有锁关键区实测为瓶颈时才调整数据结构，保留 Python 计量和顺序。

复核脚本默认以只读打开 A 原件。`read_pcap.py CAP 本目录`、`verify_rst.py CAP 本目录`、`compare_wire.py T/A` 对应主要离线结果。`verification/run-isolated python3 -B listen_probe.py --capture` 是小流量复现。`bench/run.sh` 只在本组目录生成冻结函数的测量夹具并连接本机隔离回环。没有重跑 500 压测。原件校验见 `input-check.log`。
