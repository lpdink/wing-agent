> 来源 `T/A/formal/cap-extra/handoff.md`，原件第 1–50 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式容量补证

R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf`。本轮沿用正式构建的同一 release。已审设施输入 `99bcd1a203831ea30d5283766c4816a4cc40b96a`，正式观察设施 `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f`，本轮独立设施 `168ce18804f2d7db03eb0e717f172392552f9808`。每场记录实跑时独立设施的 SHA。原正式批双清单复验通过。补批 10 个 mixed 500 诊断和 4 个冷启动身份场均在同机串行，各用私有 PID、网络和 HOME，实际观测到 18 个网关进程，ELF、PID、端口、FD 16384/16384 均有收据。 现场时序（`runs/series.tsv`） · SHA、环境和退出（`setup/closure-check.txt`） · [正式批交接](../cap/handoff.md)

## 正式 mixed 500 的十个窗口尾请求

从正式原 PCAP 重新组装 20 条 WS／Provider TCP 流，以端口对、SYN 和 FIN 包号切定每个 TCP 世代，避免不同档的端口复用。保留原包号，解码未见选定流的挂起序号空洞或不完整 WebSocket 分片。十个请求均在预计窗末前 9.657–29.454 ms 发出，同流均见 `delivered`。流 4854 另有同 RID 的 `user_message_queued`，包 3982383，位于客户端 close 3982381 和服务端 close 3982395 之间。其余九流没有其它同 RID 服务端业务帧。十流均无 WS `turn_started`、正文、`turn_result` 或 `done`，均见客户端 1000 close 及双方 FIN，客户端 close 位于预计窗末后 10.911–14.066 ms。 十条逐 RID 账（`analysis/started.tsv`） · 原包字段（`analysis/started-pcap.jsonl`） · 重组覆盖（`analysis/started-decoder.json`）

归档历史的十条同 RID 各有 `user_message_accepted` 和 **`turn_started`**。以记录的 `created_at` 和同宿主 UTC+8 时钟比较，九个 started 事件创建晚于对应客户端 close 12.260–19.551 ms，流 4854 的创建早 2.043 ms。事件创建时间可用于时序核对，归档文件没有 fsync 时点。十次同 prompt 上游 POST 均在客户端 close 后 37.728–57.500 ms 才发出，收 HTTP 200 头，未见完整 SSE 响应，磁盘也无匹配终态。证实十轮确实进入业务且未交付 started 帧。九轮的事件在关闭后才产生，流 4854 缺关闭前的具体转发状态。原终帧分类保持未观察。 Provider、关闭和原历史行（`analysis/started-audit.json`）

## mixed 500 的 CPU、编码、线程和连接

初次显式 TID 的 R1 采到窗内 1,442 个叶样本，覆盖 16 个 Tokio TID，包含线程账本约 74.8% 的实采 CPU 运行时间。`poll_notified` 94、取消检查 92、`Context::run` 59、`AtomicWaker::register_by_ref` 37。按符号分组，有 Tokio／运行时 325、WS／帧 222、投影／分发 179、JSON 56、未知 181。JSON 中可见 `serde_json::Value` 的 map 解码、扫描转义。后续 R1 进程级挂载只有 137 个窗内叶，宿主 1 分钟负载 6.03–32.17，原进程读数 8.831 核，该场作为挂载扰动和环境差异原件留档。初次 Go 显式 TID 仅 14 叶，同场记录线程消失和缓冲映射失败。Go 进程级小缓冲方式取得窗内 2,167 叶、81 个 TID，实采线程运行时间覆盖约 100%。Go 可见 JSON 342、内存／分配／GC 302，含 `AppendQuote` 31、`consumeObject` 28。分类覆盖可识别叶符号，运行时和未分类符号仍保留。 R1 叶与线程数据（`runs/01-r1-mixed/supplemental-summary.json`） · R1 进程级挂载（`runs/07-r1-mixed/supplemental-summary.json`） · Go 叶与线程数据（`runs/08-go-mixed/supplemental-summary.json`）

R1 显式 TID 场与 Go 进程级场分别观察到 16,968.7 和 16,884.6 事件/s、1.069 和 0.906 进程核。它们由不同探针及环境取得，用途是定位路径。R1 线程快照有 524–559 个 TID，窗内有 1,002 个不同 TID 累积 CPU；Go 固定观测到 506 个，82 个累积 CPU。R1 的 2,600 个上游 POST 均新建物理连接，Go 2,600 个中复用 1,650 个。初次 Go 另见复用 1,774 个。表明连接复用稳定减少 mixed 的连接工作。特定池锁的实测窗口不足以解释完整 CPU 差额。对正常容量的同档方向继续参考正式交错复测。 R1 连接和队列（`runs/01-r1-mixed/extra-evidence.json`） · Go 连接和队列（`runs/08-go-mixed/extra-evidence.json`） · 正式交错（`A/formal/cap/go-r1-pairs.json`）

## 具体池锁的等待和持有

硬件断点的短命校准程序命中 400/400，能读取 PC、单调时间和指定寄存器。目标真实 release 的 ELF 指令字节与运行映射逐一验证。R1 以 TID、SP 和 `R14+0x18` 锁地址配对，命中 `Lease::drop` 的 CAS 前、快慢路径汇合后的已持有点、`xchg` 解锁后及确认慢路径指令。只观察原生 16 个 Tokio 核心 worker。Go 以 `R14` 中的 goroutine 地址和同一 mutex 地址配对 `net/http.(*Transport).tryPutIdleConn` 的 `idleMu` CAS、快慢汇合点、慢路径及 `deferwrap2` 的 `XADD` 解锁后。Go 首场全进程只有两个探针启用，其余事件报告 `Too many events are opened`。保留 1,802 个仅到获取点的配对。后场选取 48 个此前较活跃 TID，29 个有样本，未配齐的一轮保持缺失。两端的完整样本各自落在一个具体锁地址。 R1 指令（`setup/r1-pool-lease-disassembly.txt`） · Go 指令（`setup/go-pool-return-disassembly.txt`） · 短程序校准（`setup/breakpoint-registers.samples`） · Go 全进程失败记录（`runs/10-go-mixed/extra/pool-perf.log`）

| mixed 500 被动诊断 | 完整配对 | 获取 p50 / p99 µs | 持有 p50 / p99 µs | 明确命中慢路径 |
|---|---:|---:|---:|---:|
| R1 `Lease::drop` 内的 `Pool.state` | 1,801 | 1.360 / 3.880 | 1.410 / 3.160 | 16 |
| Go `tryPutIdleConn` 内的 `idleMu` | 961 | 1.410 / 3.780 | 1.840 / 3.730 | 6 |

R1 明确慢路径获取时间 p50 2.530 µs，最大 10.100 µs。所有完整 R1 配对的最大获取和持有为 31.280 和 9.980 µs，Go 对应 11.930 和 11.800 µs。两场没有报告 perf 丢失或节流记录。这里的获取耗时是尝试指令前至已获取点的墙钟差，持有是已获取点至释放指令后的差。硬件异常及记录会扰动调度。两段都是插桩观测值，无法限定无探针真实分布。配对覆盖指定路径、观测线程和样本窗，不能推定池配额排队、socket accept、其他锁或全部调用点。 R1 每次锁观测（`runs/09-r1-mixed/extra/pool-perf-summary.json`） · Go 每次锁观测（`runs/11-go-mixed/extra/pool-perf-summary.json`）

GDB 全停场确认同一 `Pool.state`，取得 82 次完整下界配对和 22 个持有上下界配对。固定断点前后只约束被调度器与调试器共同扰动的调用。明确慢路径的持有下界中位数已达 22.457 ms，且有 4,360 个 `ptrace_stop` 线程占用样本，说明用全停值推定自然耗时会显著偏离。 全停区间及缺项（`runs/03-r1-pool/extra/lock-summary.json`） · 线程占用（`runs/03-r1-pool/supplemental-summary.json`）

## mixed 500 的 I/O

无 syscall 跟踪的 CPU 场中，窗内取样间隔 R1 19.35 s 的 `/proc/io` 写入字节为 492,122,112，Go 19.59 s 为 557,428,736。R1 `wait_log_commit` 438 个线程快照，Go 639 个，另有 Btrfs 树锁及写回等待。写入字节是内核进程账本，阻塞点快照是占用。另用两场 `strace -ff -T -yy` 直接记录历史文件 `fsync`。R1 已由 `/proc` 验证的网关 TID 有 2,212 次成功历史同步，p50/p99 8.871/10.018 ms，追踪中此外发现 25,571 次对应临时历史路径，p50/p99 8.881/10.076 ms，其 TID 未在周期采样独立识别。Go 已验证 TID 有 24,300 次，p50/p99 9.205/10.617 ms。R1 九行未完整配成 syscall 入口与结果，保留计数。跟踪覆盖本目标的线程和后继，暂停与存储调度影响时长和计数，窗边界也使用正式采样的墙钟换算。由于文件调用并行，时长之和无法解释关键路径。 R1 直接同步（`runs/12-r1-mixed/sync-summary.json`） · Go 直接同步（`runs/13-go-mixed/sync-summary.json`）

## 四个原启动缺样及独立对照

正式 Go 端口 40425、59855，R0 50143，R1 56431 均有第一代启动命令、监听和带配置身份核验的健康链路，两条 Rust 日志自报 FD 16384/16384。原四个实例仍缺可独立验证的 `/proc` PID、ELF 和 FD。沿对应型号和冷恢复 1 或 100 的输入另开四场，1.5 ms 轮询采齐每场两代共八个新进程的实际命名空间 PID、ELF SHA256 和软硬 FD，均为 16384/16384。正式缺样数量仍为四。 原旁证和新进程记录（`analysis/cold-identities.json`）

## 复现和材料

每场 `command.txt` 是未改动的冻结入口，`observer.sha256`、`observer-commit.txt`、`gateway-entry.*` 和 `machine.json` 记录实际命令和环境。性能采样命令见 `extra/*.command.json`。现有完整场景的目录名已占用，复现使用新的输出目录。

```text
E=T/A/formal/cap-extra
W=〔本地路径〕
"$E/observer/replay" "$W/target/release/wing-gateway" "$E/runs/new-r1-mixed" lock-passive \
  --scenario mixed --levels 500 --subscribers per-session
"$E/observer/analyze-runs" "$E/runs/new-r1-mixed"
```

现场原件、解码、逐请求账和报告均纳入 SHA-256 校验清单。试验进程已退出。 [台账](ledger.md) · [裁定](decisions.md) · 校验清单（`evidence.sha256`）
