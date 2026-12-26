> 来源 `T/A/formal/review/arch.md`，原件第 1–94 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A 组正式验收架构审查

**结论：需返修，R1 正式准入失败。** 一项阻塞来自候选 Rust 的压缩持久化单测，两种正式门禁均观测到原 10 秒断言失败。默认 Python 的 Wake 断言和双树共有的四项非 Hook 断言也保持红色。六项建议针对证据或验收接缝。受控、容量与原生对照的有效结果可分别采用。

## 范围和裁决依据

| 对象 | 实提交 |
| --- | --- |
| R1 | `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772` |
| PY，唯一行为依据 | `3969411147d84ad89946a90a1cc1a3e16a94dc95` |
| 冻结仅 Hook | `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac` |
| Go，性能对照 | `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf` |
| 早期 cap / control / accept 设施 | `99bcd1a203831ea30d5283766c4816a4cc40b96a` / `7d86b00984f066282794ac4807a7eb4855c2722c` / `50957cfbd63221d231405265a7dff9d0649961ce` |
| 正式 cap / cap-extra / control 观察器 | `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f` / `168ce18804f2d7db03eb0e717f172392552f9808` / `f5fd9159d80a6f288abd7980eb862d37668b9eac` |
| 正式 accept 设施 / 补证 | `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15` / `730ef0bbede05e26fbd687ee2e0f8b6c50b5de33` |

以下 `F` 为 `T/A/formal`，`A` 为其父目录。Rust 行号取 R1，Python 行号取 PY，Hook 场景另注明。保留 Python 已有资源策略和正确性同步，无 Python 依据或用户授权的额外控制应删除。测试中的 FD 对齐、Provider 屏障和诊断探针属于验证设施。

## 阻塞

### [B1] 压缩候选持久化的两个正式门禁均失败

`crates/wing-gateway/src/agent/compact/tests.rs:4409–4463` 分别创建超过旧 16 MiB 节点门和 32 MiB aux 门的输入。`prepare_window` 返回后，`ObservedDisk::pending` 在第 95–97 行等确认通知而超时。该通知只在 `delete_aux("pending_compact_write")` 成功后发出，见第 191–216 行。默认 `make test` 的 Rust harness 和独立 LLVM lib harness 各有这条失败原栈，普通 `cargo test --locked -p wing-gateway` 的同名项通过。LLVM 的 61,719/67,061 行测量为 92.0341%，lib 仍退出 101，bin 退出 0，严格 gate 退出 1。

PY 的 `libs/core/wing/store/file.py:507` 及 `libs/core/wing/agent/react_loop.py:243` 提供 aux 写入和后续应用的行为基线。这两份失败原件只把断点收窄到准备已返回、确认通知未观察的区间。它们既可能来自后台候选生成、编码、aux 落盘或清 guard 提前失败，也可能来自观测时序。产品常态是否必现仍待证。原执行者应沿相同输入、相同门禁条件核对 `prepare_window_using`、候选生成、两次存储确认和通知的先后，区分真实 I/O 错误、排队和错误提前返回。保留两份首败、输入和原断言时限。该失败独立阻断准入。

原件见 `F/accept/evidence/r1-formal-default/test.log:201–210`、同目录 `package.log` 同名项、`F/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:1286–1295`、`F/accept/evidence/coverage-reconciled-02/result.json` 及 `F/accept/evidence/coverage-reconciled-02.exit`。

## 建议

### [S1] 批处理入口的外层退出会掩盖正式红点

`F/accept/series.sh:6–16` 字节同补证实提交中的 `supplement/frozen-series-launch.sh`。最后一个执行语句是成功的 `printf`。原件 `series.log` 记录 default=1、base=2、hook=2、coverage=1、audit=1，脚本完成时的外层状态仍由 `printf` 决定。调用者仅等脚本退出就能把本批误认作通过。`facility/batch.py:148–151` 的 `raw_admission_passed` 和 `audit` 退出本身有严格判据，正式交接也正确判红。PY 原 Probe 的首败、四个非 Hook 原冲突和覆盖非零退出都要求保留，外层状态应在全部原件落盘后传递最终严格裁决，或者明确此入口只负责排程，并提供会返回裁决的唯一门禁调用。保留现有阶段回执及原日志，不以任何通过的定向补证覆盖全量结果。

### [S2] 容量交接的同档比较漏了整轮延迟和同场观察成本

`F/cap/observer/high-level.py:23–36` 的配对表仅导出投递 p99。该值属于事件交付，`overview.tsv` 同时有冻结 PY 驱动的整轮 `turn.p99_ms`。mixed 相邻首对 R1/Go 为 **3597.102/3501.442 ms**，反序为 **3400.099/3461.389 ms**，两对均为 900 个窗内完成。事件投递 p99 则分别为 0.625/1.920 与 0.567/2.398 ms。对于一轮已开始、陆续有正文、末端等待结果的请求，两种延迟会给出不同方向。四对事件率近似、Go 网关 CPU/事件更低、R1 投递尾延迟更低均成立，整轮尾延迟的方向随场次交换。以同一配对表呈现三类结果，并保留原 `degraded` 与 `capped` 原因以及原脚本逐场节奏校准。无首次 POST RST 的 pure 反序对仍有 7.177 µs/事件 CPU 差，Go/R1 的实测节奏 19.803/19.557 ms 也应随该对发布。

主测和交错执行同一冻结 PY 入口，命名空间、软硬 FD 及采集器相同，未并入 perf、GDB 或 strace 场。`observe.py:26–39,111–129,140–153` 仍在测量时轮询历史 inode、读 `/proc`、采监听并写 PCAP。按 `process.jsonl` 的相邻窗内 CPU 累计，本次八个 Go/R1 交错场的扫描器约 0.031–0.033 核、捕包进程约 0.008–0.012 核，收据中的 PCAP 约 303–399 MB，包账平且丢包数为 0。直接观察 CPU 低且成对接近，回环内核开销和同盘写回如何影响网关及假 Provider 的唤醒仍未测定。典型交错是采包文件写回与多个新连接的 Provider accept 同时发生，网关进程 CPU 栏无法计入该接缝。用现有原件给出观察成本和范围。若要把差额认作无采集条件下的产品成本，仍需独立的同参对照。

原件：`F/cap/go-r1-pairs.json`、`overview.tsv`、`runs/interleaved/{05-go-mixed,06-r1-mixed,11-r1-mixed,12-go-mixed}/run.json` 及同目录 `evidence.json`、`process.jsonl`、`capture.stats`。

### [S3] 锁诊断能定位一条交接路径，仍缺未经插桩的主要成本归因

`F/cap-extra/observer/pool_perf.py:6–52` 和 `summarize-passive.py:46–114` 确实量到了同一把锁的成对指令区间。R1 是 `Lease::drop`，只挂 16 个选定 Tokio TID。Go 是 `tryPutIdleConn`，只挂后来选的 48 个 TID，29 个有样本。二者分别有 1,801 和 961 个完整配对，明确慢路径 16 和 6 次。获取 p99 为 3.880/3.780 µs，持有 p99 为 3.160/3.730 µs。GDB 全停样本能证明被探针改变的时序，不能给自然运行定界。R1 `provider/transport/http_client.rs:269–324` 的进入路径包含 `assign`、连接状态检查及排队，锁诊断测得的释放调用点不能替代这段。在 PY 对照中，连接的放回、逐出和排队是 httpcore 的池状态语义，见 `provider/transport.py:40–51` 和锁定依赖 `httpcore/_async/connection_pool.py`。

Go 在消费到权威 SSE 终态后排空尾部，见 Go `gateway/internal/provider/transport.go:197–228`。同档 2,600 次请求里两次观察到 Go 复用 1,739/1,681 次、R1 两次为 0。它是有原件的 mixed 连接成本差异。R1 配额等待、其它锁或 Tokio/WS 调度能各解释多少，仍待证。建议把“已定位额外连接工作”和“已估计主要 CPU 差额”明确分开。后者若要成立，需要从开始取得、分配到释放的调用点证据和可比的线程覆盖或调用栈。保留 158 个首次中断及其后继 200，禁止从 Go 排空反推 PY 产品策略。

原件：`F/cap-extra/runs/{09-r1-mixed,11-go-mixed}/extra/pool-perf-summary.json`、`runs/03-r1-pool/extra/lock-summary.json`、`F/cap/provider-resets.jsonl`、`F/cap/handoff.md:39–69`。

### [S4] 受控跨旧门的证明仍缺 gzip 与其它真实阶段重叠

A2 `slow_history` 固定 `identity`，`cold_open` 卡在不同 SID 的文件打开，9/65 条 Aside 卡在 Provider 首正文。它们分别证实旧全局四/每 SID 二、冷开四及 Aside 四/八/六十四没有遮挡对应业务。A3 原生 Fleet gzip 三态是 16,000 字节的单路请求（`F/accept/supplement/test_native.py:151–177`）。以它证明外层 gzip 资源边界或与历史编码的叠加会产生假阳性。R0 `platform/gzip.rs:23–59` 有 16 准入/8 执行门。R1 `platform/gzip.rs:25–71,117–130,233–245` 的 40 工位有明确的 PY 依据，现场锁定 Starlette 1.10.0 `middleware/gzip.py:30–42,212–217` 确认每事件循环独立于 AnyIO 默认池，只在单块达到 128 KiB 时等待，持有期为该压缩工作。PY `gateway/app.py:155–158` 挂载此实现。R1 当前拥有独立 gzip 工位和按响应的 encoder，静态路径没有发现旧 16 准入或同 SID 响应工位移入 gzip。

建议交接补一个明确的合流待决。令历史响应有已证实的未释放前置，使用实际进入大块 gzip 的请求跨过旧门，另独立验证 Python 有依据的 40 个压缩工作占用时，第 41 个只等待对应压缩，空闲的 identity 历史或其它独立业务仍能完成。释放后核正文及断开清理。可先以已存普通和插桩 harness 的 gzip 边界单测附上已证范围。已有 16,000 字节原生三态、A2 成果和所有旧失败继续单列。相同原则适用于同一 Tokio 进程中维护/usage/list/file upload 共享默认执行器与原本同步的冷恢复；`platform/default_executor.rs:42–54,63–108` 的阈值应逐调用链绑定 PY `asyncio.to_thread`，冷恢复不能借那条路被排队。

### [S5] 容量的两份轮次汇总对未知或冲突终帧的判定不同

`F/cap/observer/aggregate.py:235–248` 用 `not result.get("is_error")` 选集中完成样本，缺字段或 `null` 会算成功。`F/cap/frozen/tools/phases.py:64–100` 在同流、同 SID/RID 关联后要求状态非空，但两个分别到达的成功/失败结果可同时落在两张表，重复差值仍是 0。具体反例是一个 ACK 后先见缺失状态的终帧，或相同 RID 再到一个异状态终帧，随后关闭连接。冻结 PY 驱动的 `driver_shard.py` 以及 PY `agent/react_loop.py` 中同一主回合的终态归属是判据，连接关闭和 ACK 本身不表明成功。

只读扫了 R1 主测和交错的 10,613 条逐请求记录，6,311 条关联了结果，未见上述未知状态、错误结果或重复终帧，因此已报告的 R1 实测绿色数量未受此缺陷影响。建议旁路汇总与复核对同一键应用同一明确成功原语，单列缺失和冲突，检查集中完成密度与原件的 500 条有效波形一致。原始冻结判据不动。补批十条 mixed 窗尾需继续使用其原归类：十条均真正入场，均无线上终态。流 4854 的 started 创建早于客户端发 Close 2.043 ms，只有 queued 到线，缺关闭前的物理发布证据。

### [S6] 新目录的锁复现命令不能产出同口径锁配对

`F/cap-extra/handoff.md:40–48` 给出新目录的 `replay … lock-passive` 后接 `analyze-runs`。后者第 10–14 行只解 PCAP 和容量账。真正生成 `pool-perf-summary.json` 的 `summarize-passive.py:119–121` 硬编码三处已封存旧目录。按现有交接执行会得到负载证据却没有锁结论，直接运行现存汇总入口又会重写旧证据。场景仍有 PY 锁定脚本和真实 ELF 的逐场哈希作为基准。建议将只读输入、新输出、实际锁实采 SHA 及完整配对入口写进同一复现步骤，并核验新目录确实产出锁时点、覆盖和未配对数。A2 文档的通用新目录跑法可用，`F/control/observer/run.sh:5–7,25–31` 则绑定正式材料目录，带旁路重放的命令也应明确使用新目录的观察器入口。A3 `batch.py` 的固定树路径和 LLVM 同批对象是实测身份约束，应在新的专用副本复用。

## 小项和观察边界

- [N1] `F/cap/observer/exports.py:110–125` 在跨来源比较网关首错和 Provider RST 时只按微秒比大小。同微秒应沿前批已确立的原包物理序，以 `(at_us, packet)` 为总序。现有正式 R0 网关错误、R1 Provider 首错在不同可辨识事件中，未发现此比较改变已报告首错。产品错误和外部断连仍应保留原接口、包号、正文或无正文的状态。
- [N2] A1 原四次短命冷启动缺 `/proc/exe`/FD 的联合记录，独立补采八个新启动不补写历史身份。A2 34 个实际启动中有一次 Wake 重启只具 PID namespace、日志、端口和 HTTP 旁证。A3 以实际 exec、父 TID、bind、listen、socket inode 与退出联合判定。固定 Python Fleet、显式 readiness/teardown 替身、`ps` 和本树 CLI 各自归类。A3 默认 Python 一次退出换端口后成功，原因未独立取得。建议在总表沿用这些现场标记。

## 七项核验和结论边界

| 核验项 | 结果 |
| --- | --- |
| 分层与归属 | A1 测冻结负载与线路，补批测诊断，A2 测交错，A3 判全量和覆盖。产品 diff 为 gateway 范围与根锁文件，设施均独立。已读 Python `test_layering.py` 与 Rust 客户端 `layer_guard.rs` 的扫描对象，A 的外部设施不触发新增包族登记。 |
| 最小 diff | `git diff --shortstat R0 R1` 为 271 文件，根外改动只有 `Cargo.lock` 的 gateway 依赖项。A3 正式设施相对首轮只改 `batch.py` 与 `gate` 的工作树路径绑定。Hook 相对 PY 为 21 份 Probe 场景/夹具，运行时源码保持原版。A3 仍有严格判定、复算和复现接缝，见 S1、S5、S6。 |
| 重复与复用 | 冻结启动、假 Provider、客户端和跨版本负载共用。A2 对窗尾 RID 引用 A1 补批原件并另算时间。A3 重算使用同一证据而保留第一次分类失败。风险为两份终态定义分叉及报表入口遗漏，见 S5。 |
| 抽象与归属 | 容量旁路、诊断插桩与准入裁决各自有固定输入。PY 的默认 executor、AnyIO、gzip、Read 扫描和 Provider/Fleet 连接池是不同作用域。抽查终端八槽含 closing 及创建锁（PY `gateway/terminal/service.py:177–218`）、trace 每文件格式四个活 reader（PY `memory/trace.py:288–335`）、gzip 40、Provider 省略/`null`/显式值。容量样本只用默认连接条件。该交叉检查未证实所抽路径存在无依据的新资源上限。 |
| 契约与不变量 | 同 SID 冷安装复查与 generation、归档后封写、提交后可见、Wake 结算、物理 WS 单写者、具名工具归属均有代码依据。尤其 `session/owner/mod.rs:496–518,755–785` 的同 SID 锁防止两个查见缺席的请求分别发布对象，匹配 PY `session/manager.py:599–674,985–997` 同步区；`platform/ws/queue.rs` 的 128 MiB 与 PY `gateway/server.py:644–716,785–801` 的单连接在途事件及 1013 一致。正式原慢端用例已读到 1013 且两健康流有完整 ACK、提交与终态。R1 末提交 `native.rs:392–407` 转发 Dream 终态 admission；正式十项无直接隔离该接缝的用例。未以自然负载证明所有重绑定、同 SID 冷安装、归档移动和 OS 故障交错。 |
| 仓库整洁 | 产品和八套设施的实提交身份核对完成，工作树状态干净。流程、原件和判分专属脚本留在仓库外，现有层次或客户端未被设施修改。 |
| 一致性和测试面 | 固定 PY/Hook 1067 同序，逐阶段与 JUnit 实证为 1032/34/1、1062/4/1。30 项仅原版红的定向归因中，12 项定向过，七处 FIFO 所有者、release 与 ack 有原件。例：`F/accept/evidence/r1-formal-hook-focus-01/trace.〔本地编号〕:4` 是实际候选临时写的 EACCES，恢复后验历史、catalog 和原 SID。三个 Python 路径断言与 `test_env_coverage.py:142` 的 Python 刷 profile 信号断言仍红。固定 Python Fleet 三例只据其各自进程裁决，原生补证给真实 Rust hub/remote、SSH、gzip、会话、Range、PTY 和离线回退。替身注入的任意 `/probe/*` 方法、重定向、流式延迟和 WS echo 仍在固定 Python 样本边界内。 |

- **容量与正确性。** R0 正式 pure 50 档首包 5233 是配置 I/O 503，46/50 成功。300/500 纯流和 mixed 仅 256 个创建。正式 R0 冷 100 此次止于 99 个创建，早期 98 个订阅拒绝仍只属早期实测。R1 的 18 个主档都建齐、订阅齐并有关联快照，500 冷恢复和长历史各见 500 个成功终帧及正文磁盘一致。pure 500 的 500 条长流及 mixed 500 的 500 条长流未观察到终帧，mixed 另有 1,036 条成功。相同 500 档 Go 无预置冷恢复实为 404，冻结入口仍退出 0。原 `capped` 的 0.9 核保留。CPU/FD/线程/监听均为相应场次实采。158 次 Provider 侧裸 RST 命中首尝试，全部有同 RID 后继 200。监听 Recv-Q、重传和命名空间 TCP 计数支持监听压力，仍无法逐连接断定内核分支。A2 十项、二十原 Probe 均一次实跑通过。该组推进证据与未观察到的终态和内部交错并存。
- **LLVM。** 核对实际 `cargo llvm-cov show-env`、Cargo `--lib --bin` harness、两个 harness 的独立 raw profile、生产 ELF/rlib 的零映射并集。第一次评分 AST 错误原件保留。只读核对修证结果与 9 个文件 32 行的生产区间锚点。即使把 32 行都当作零命中，映射占比仍超过 90%。`main.rs` 入口在分母，第 67、74 行为零。未映射 4,338 行加分母的读数为 86.4424%，8 个 SQL 文件 150 行另计。五个默认忽略的重样本逐个运行均过，未混入 profile。数值达标和 lib 非零的严格门禁是两项并存的事实。
- **默认门禁。** `F/accept/evidence/r1-formal-default` 中 `make check`、普通 gateway 的 debug 构建、包测试、fmt 和 clippy 均退出 0，release 构建也退出 0。`make test` 退出 2，需同时保留其 Python Probe 及 Rust 子门禁失败。
- **默认 Python Wake。** `F/accept/evidence/default-wake-readout` 显示 08:16:42.985 创建 5 秒周期，补偿只见一次性触发，周期实际发于 08:16:48.033，首次 GET 已读到 `fire_count=1`。与 PY `wake/service.py:416–447` 的“仅对启动时已到期项补偿或重排”相容，表明本场首次读取已错过正常周期投递窗口。保留原 `make test` 的 1065/1/1 和退出 2。正式 A2 R1 同节点通过，对默认 Python 原件不发生替代效力。

## 核验记录与置信度

- `git show`、`git log`、`git diff --stat`、`git diff --check` 与 `git --no-optional-locks status --porcelain` 核读五个产品参照和八个设施真提交，审查工作树为指定 R1、干净，范围 diff check 无输出。查了主测执行入口 `534a18f58d2bf8ccaab894794c0133e06dee4b0a`、A2 执行入口 `23e704ad231db90a9887bd8dfeffd740b79bc7fd` 及补批逐场六个运行提交。正式档 72 主档＋12 交错＋6 独立诊断，补批另 14 场。A1 补批沿用 A1 release，A2、A3 是各自从同一 R1 构建的不同 ELF；结果按各自身份串接。
- 以 `sha256sum --quiet --strict -c` 只读核验 A2 全部 292 项，以及其它三路的选定报告、关键进程/PCAP 收据、锁配对、JUnit、阶段日志和 coverage 结果。全量封存校验仍引用执行方现场收据。以只读 JSON、TSV、JUnit 复算分档、终态、配对、覆盖和监听分类。依用户授权范围，测试执行以原件核验为限。
- 对红门禁、真实监听归属、Hook 边界、指定受控交错及已配对数字为高置信。对 Go 与 R1 在该有采集设施下的同档 CPU 方向为高置信。对纯流稳态主因、mixed 池锁无探针持有时间、4854 关闭前发布路径、压缩超时的具体根因和未测试的多层交错，仍缺决定性证据。待决项见 B1、S2–S4。正式准入继续判失败。
