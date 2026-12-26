> 来源 `T/C/agent/handoff.md`，原件第 1–194 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C / agent 交接

实现和测试归属 `crates/wing-gateway/src/agent/`。已有 session/storage/Provider 接口保持原形。分项依据见 [决策表](decisions.md)。

## 隔离与复现

在 `W/rp-C-agent` 或本目录 `r0/source` 运行命令。`isolated.sh` 建私有 PID、网络、挂载和 procfs，启用私有回环。每次运行按参数分配 HOME、WING_HOME、临时目录，去掉编排身份和网关覆盖变量。Cargo 并发 2、debug 关闭、incremental 关闭，离线使用本机 Cargo 依赖。R0 二进制来自本次 `git archive a97bd697550c1f79ef5fb9ee933c834252755772` 的新副本，先构建原版，再仅为对照移植测试。PY 按指示只读 `git show`/`git grep`，既有记录只作测试方法参考。隔离入口（`isolated.sh`） · PY 路径原件（`python-chain.log`）

```text
T=T/C/agent
bash "$T/isolated.sh" "$T/repro-build" cargo build --locked --offline --bin wing-gateway
bash "$T/isolated.sh" "$T/repro-test" cargo test --locked --offline -p wing-gateway -- --test-threads=2
cargo fmt --all -- --check
bash "$T/isolated.sh" "$T/repro-clippy" cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings
git diff --check
python3 scripts/ci/comment_budget.py
```

真网关 `R0`/`R1` 共用 HTTP/WS 驱动（`http-ws.py`）。两条真实 file SID，共一条 WS，从正常发送、Ask、回复、Provider 到冷盘确认核对。R0 通过三秒的否定观察确认只见 16 项，回复首个 Ask 后才见第 17 项。R1 在首项回答前见齐 17 项，并在该阻塞期内确认另一 SID 的 `turn_result/done`。两个版本都确认 58 条主 SID 磁盘记录，17 个 `ask_settled`、17 个按 Provider 原调用顺序持久化的工具结果、唯一正常 `done`。网关 HTTP 关停均响应 200、退出 −15。R0 原件（`r0-http-ws.log`） · R1 原件（`r1-http-ws.log`）

真实 fsync 故障试验仅边车注入文件 `history.jsonl`、RID `fault-db`、`type=done` 的一次 EIO。R0/R1 均观察到明确 WS error/错误 `turn_result`，盘上的故障 `done` 不出现，同 SID 后继 `done` 正常确认。原 `turn_result` 与 owner terminal 的确认边界分开验证。看 注入源（`eio.c`） · R0 原件（`r0-eio.log`） · R1 原件（`r1-eio.log`）。

```text
T=T/C/agent
# 展开参数 r0 与 r1 各运行一次，使用独立运行目录。
bash "$T/isolated.sh" "$T/repro-wire-r1" env PYTHONPATH=〔本地路径〕 \
    python3 "$T/http-ws.py" "$PWD/target/debug/wing-gateway" r1
bash "$T/isolated.sh" "$T/repro-wire-r0" env PYTHONPATH=〔本地路径〕 \
    python3 "$T/http-ws.py" "$T/r0/source/target/debug/wing-gateway" r0
cc -Wall -Wextra -Werror -shared -fPIC "$T/eio.c" -o "$T/eio.so" -ldl
bash "$T/isolated.sh" "$T/repro-eio" env PYTHONPATH=〔本地路径〕 \
    LD_PRELOAD="$T/eio.so" AGENT_TEST_EIO=1 python3 "$T/http-ws.py" "$PWD/target/debug/wing-gateway" eio
```

## 归属接口和待集成实测

- C/session owner。`session/owner/native.rs` 的 `HistoryOwner::confirmed_tail` 与 `history/topology.rs::confirmed_tail` 先发有限 suffix 或 `Reopen`，仍可能截住 agent 回归。继续沿同一接口提交或明确权威分支改变。`session/owner/mod.rs` 的 `history_budget`、`session/owner/history/topology.rs` 全局和拓扑工作集、`live.rs` inbox、event/projection 约束和 `operations.rs::aside` 的每 SID 8 项限制均由 owner 归属处理。`AgentFactory::{open,aside}`、`Agent` 和 `HistoryOwner` 类型维持原形。关闭、RIDs、归档、写确认、Wake 规则继续由 owner 保护。
- C/storage。`storage/session.rs` 的 `HistoryLog::records/append/read_aux/write_aux` 仍受 Storage S2 admission；`storage/session/append.rs` 的 proof `MAX_RECORDS=4096` 和 1 MiB 格式/proof 需按真实恢复链裁决。agent 回归用文件实现 port 绕过更外层，真实 HTTP 只对已可达负载取证。`storage/spill.rs::Store::open` 的 32 writer 门槛仍可能使同源文本走错误提示，单 spill 文件 64 MiB 和保留 sweep 属既有 Python 行为。agent 继续依赖 `SpillWriter::{write,finish,discard}` 与返回的 `capped`。
- D/provider。`provider/transport.rs` 仍有 SSE 4 MiB/JSON 64 MiB 及 active 进度计量，`provider/wire.rs` build body/shape 和 `provider/mod.rs` 全局 prepare 4、调用 admission 耦合真实活跃 Provider。65 tools、长输入/输出在 agent Port 独立可达，真实 HTTP 的 17 项证明该区段跨原 cap 并完整闭环。`provider/token_count.rs:92 TokenCount::storage_bytes` 唯一消费者已随 `agent` 字节账本删除。D 或集成 〔执行身份〕 应删除该无调用方法并运行完整 `-D warnings`，无需改 `ModelProvider` 或 `ModelLease` 形状。Python default、null 与显式连接池策略归 D。
- D/config/tools。`config/mod.rs::load_resources` 默认生产路径复用配置 I/O，`config/resources.rs` 的 256 KiB/文件、4 MiB 汇总、16384 步及深度 64 仍优先。`agent/prompt.rs::load_from_paths` 独立本层采用测试路径。`tools/builtin/mod.rs` 的进程/调用共享名额仍可能早拦真实大型工具批，`tools/host` 的注册/排队归 D。`ToolExecutor`、`ToolEvents`、`ToolFeedback` 与配置 `ResourceSource` 无接口迁移。
- B。`platform/ws/mod.rs::Limits`/序列化 admission 和 `session/http/budget.rs` replay/chunking encoder 可能先阻断更大内容。集成通过 `/api/session/send`、`/api/session/subscribe`、WS 已有帧重组验证原文，保留 Python 单帧 16 MiB、出站 8 MiB 分片与每连接待发 128 MiB。保留每连接事件顺序。`boundary::event::EventSink` 与协议字段原样对接。

## 风险与证据边界

- 重放没有 128 MiB 后切两遍的降级和全局账本，单遍在阻塞工位保存原始消息直至确定活动链。极长已归档分支可能提高峰值 RSS，存储分流读流和正确性另按完整集成对照。Tokio 1.54.1 `runtime/builder.rs` 的默认阻塞线程 512 上限和调度队列照用，agent 层没有新预算或自建工位。同步磁盘与重投影继续在 blocking/现有同步 IO port；CPU 饱和、fd 和真实 OS 错误保留原语义。
- R0 最初 Bash 两条失败源于 PID 命名空间中看到宿主 `/proc`，原装配已改成 `--mount-proc`。复验 R0 全部 94 个既有选中测试通过，4 个新阳性预期红。原记录 首次（`r0/test.log`） · proc 校验（`r0/proc-smoke.log`） · 修复后的同原件（`r0/replay.log`）。
- 严格 Clippy 只因上述 Provider 孤儿方法失败。交接中保留严格原始状态以及对 dead_code 放行一次的全目标独立结果，限定现有归属范围。 严格（`r1-clippy.log`） · 限定（`r1-clippy-adjusted.log`）

## 独立审查闭环

唯一正确性审查 `〔会话标识〕`，范围 `a97bd697550c1f79ef5fb9ee933c834252755772..ae4b18b65193e5a93522a102ad4d485ba5e5ad51`。已核实工作树、模型、工具和默认 `done,ask`，长等和自动 `done` 按 SID 与派发时间合并一次。审查 103 项通过、Agent 行覆盖 90.46%、变更行覆盖 97.6%，该数字绑定审查 SHA。收据（`reviewer-receipt.json`） · 长等（`reviewer-wait-1.json`） · [审查](review.md)

| 项 | 处置与补测 |
|---|---|
| B1 | 已修。在调用和回调确认后先准备且发布两个完整直播事件，再开始获取 spill writer 并产生持久预览。用独立 Reviewer 同一真实 fsync 闸复验。正常与 EIO 两个模式首 SID 的两个事件都在闸内可见，另一 SID 已完成，放闸后按原次序落一条工具结果，EIO 无正式 file 且预览明确失败。成功（`r2-spill-ok.log`） · EIO（`r2-spill-eio.log`） |
| B2 | 补两种大物理前缀、owner port 17 个 terminal 与明确 Reopen、131073 活跃行、256 MiB 活跃重放、2 GiB 常驻与 3 GiB replay charge 的独立测试。真实 138412469 B 活动链追加/冷开与真实 200 万行 rewind 行为另见审查 V6/B5。大样本手工执行，避免进入常规短套件。 |
| B3 | 按入口补增量字节/帧数/blocks、长 ID/name、配置 513 tools、16 MiB schema reminder、完整失败详情、同调用 17 回调、一天以上 Ask、长媒体、长 Aside，以及大 compact node、大 JSON aux、长候选字段与 512 MiB pending 账本。正向结果、R0 对照和缺口在本报告末尾登记。 |
| B4 | 跨 D。已独立重现严格 `-D warnings` 仅剩 `provider/token_count.rs:92` 方法未调用。移除它是 D 或集成 〔执行身份〕 的唯一必要代码动作，保留 token 编码。归属内诊断命令对 `dead_code` 做单次放行，并保留原始失败。 |
| B5 | 跨 C/owner。`session/owner/operations/tests.rs:1565` 原拒绝测试现在收到 `Ok(Some("retained"))`。真实完成证明 Agent 物理行 cap 已解除。归属方应改旧测试为原规模成功、旧记录字节/父根、失败边界与 release/resume 的正向断言。 |
| S1 | 已补 ACK 闸：A 取走后在实际历史追加 ACK 前挂住，填入 B/C，owner 尝试同一 serial 时 Pending。放闸后 A 确认，提交 owner 代际使 B/C `Conflict`，新 prompt 与 Edit 权限同代，关停消费剩余回执为 Unavailable。 |
| S2 | 已修。初始输入移走既有消息所有权，Steer 的 reservation 与准备结果一并从 blocking job 返回，失败仍按原 disposition settle；临时所有权丢失触发写栅栏。工具开始/终结 JSON、验证与 schema 克隆进现有 blocking 路径，直播在线性化点发布；Aside 问题裁剪和模板拼接进 blocking，原始 request、ModelLease 和 cancellation 接线照用。 |
| S3 | 已补 Agent owner-port 与 fallback 的大后缀、换代和真实 fsync 证明，Owner 环/Storage admission 待对应步骤，接线位置见上。 |
| S4 | 现有 Provider/Config/Tools 接口交 D。大模型形状和 catalog 本层以合规端口验到业务完成，真实 17 工具已覆盖当前外层可达区段。 |
| S5 | 现有 HTTP/WS 入口、帧分片与 EventSink 交 B。真实 Ask 和 spill 已经逐事件取证，最终大请求、冷开全量及跨层 16 MiB 内容公开协议重组属于集成范围。 |

## 返修版本验收

最终提交 `be2b86c67993073f08b379a5fcdefb0de05a1463` 在首审提交 `ae4b18b65193e5a93522a102ad4d485ba5e5ad51` 上追加。仅 Agent 范围内实施。稳定的 R2 构建与测试产物在步骤专用 `cargo-home`，依赖归档只读取现有 registry。隔离脚本启用私有回环后丢弃额外命名空间 capabilities，权限负测不受虚拟 root 的 DAC 绕过影响。原共享 Cargo fork 产生的自执行路径失效保留在早期日志，该记录不用作最终门禁结论。

| 门禁或实验 | 结果与原件 |
|---|---|
| `cargo build --locked --offline --bin wing-gateway` | 退出 0。 构建（`r2-final-build.log`） · ELF SHA256（`r2-build.sha256`） |
| `cargo test --locked --offline -p wing-gateway --lib agent:: -- --test-threads=2` | 119 通过、0 失败、4 个大型用例另行逐项实跑。 常规（`r2-final-agent.log`） |
| `cargo test --locked --offline -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture` | 4/4 通过，包含 512 MiB pending、256 MiB active replay、2 GiB resident、3 GiB replay charge。同源 R0 4/4 按原阈值失败。 R2（`r2-large-agent.log`） · R0（`r0-review-large.log`） |
| `cargo test --locked --offline -p wing-gateway --bin wing-gateway -- --test-threads=2` | 4/4 通过。 bin（`r2-bin.log`） |
| `cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings` | 退出 101，只报 Provider 孤儿 `storage_bytes`。同目标一次诊断运行 `-A dead_code` 退出 0。 严格（`r2-lint.log`） · 诊断（`r2-lint-diagnostic.log`） |
| `cargo fmt --all -- --check`、`git diff --check R0..HEAD`、注释 | 退出 0，1361 个跟踪文件扫描，0 超额。两个提交均过仓库格式钩子。 格式（`r2-fmt.log`） · diff（`r2-diff-check.log`） · 注释（`r2-comment-budget.log`） |
| 覆盖率 | `cargo rustc --locked --offline -p wing-gateway --lib --profile test -- -C instrument-coverage`，独立 PID/网络中运行 `agent::` 普通和 `--ignored` 两批。`llvm-profdata merge -sparse` 合并后 `llvm-cov export -format=lcov`，生产 Agent 5685/6207 行（91.59%），任务基线变更行 1599/1654（96.7%），两判据均通过。 [生产行](r2-coverage-production-combined.tsv.md) · 变更行（`r2-patch-coverage-combined.json`） · 常规插桩（`r2-coverage-test.log`） · 大样本插桩（`r2-coverage-large.log`） |
| 真 HTTP/WS 实链 | 17 Ask 前置同时入场、另一 SID 独立完成、58 条结果；断连重订和取消后 56 条历史含 17 有序结果；真实终态 fsync EIO 下错误可见且后继成功。 正向（`r2-http-ws.log`） · 断连取消（`r2-wire-cancel.log`） · 终态 EIO（`r2-eio.log`） |
| 真 spill 闸 | R0 放闸前 0 条直播，R2 放闸前两个原文事件均确认，另一 SID 正常结算。正常场景 1 个正式 spill，EIO 0 个正式 spill且有持久预览。 R0（`r0-spill-ok.log`） · R2（`r2-spill-ok.log`） · R2 EIO（`r2-spill-eio.log`） |

分项原始命令脚本 返修验证（`r2-validate.sh`）、R0 补测（`r0-review-validate.sh`）、插桩入口（`r2-coverage.sh`）、spill 闸（`wire-spill.py`）。初次插桩导出使用过窄路径匹配造成报告计算失败，已用实际 LCOV 路径及普通和大型两批数据复算。只计算生产行指标时排除了测试专属文件，变更行门禁纳入所有映射命中行。

最终全包 `cargo test --locked --offline -p wing-gateway -- --test-threads=2` 使用稳定独占 Cargo home。网关 lib 966 通过、1 失败、4 个大用例另行 4/4 通过。唯一失败为 B5 的 Owner 旧拒绝断言，2,000,000 行上的合法 rewind 现在实际返回 `Ok(Some("retained"))`。这次全包的进程自执行、真实 Bash、权限故障、Storage 移动、集成 Owner 与其他测试均通过。四项 bin 测试独立实跑通过。 全包原件（`r2-full.log`） · bin 原件（`r2-bin.log`）

补测结果已经核对到追加提交。R0 审查补测中 13 个独立本层边界预期失败，另有 4 个真实大样本对照、3 个 R0 隔离门槛和 R0 大摘要负例。R2 相关测试实际执行 119 + 4 项，全通过。32 MiB aux 的 R0 日志记录未能出现候选写确认，按 R0 阈值和独立样本定位；R2 验证了相同内容确认、应用与 aux 退役。Agent 本层 B1–B3 与 S1–S2 有正向证据，B4/B5 和 S3–S5 保留上述归属交接。没有复审。编排工作树与 Reviewer 树均干净。所有本轮 Cargo、回环网关、Provider 及注入器进程结束。R0 补测（`r0-review-paritybounds.log`） · R0 隔离（`r0-isolated-cases.log`） · R0 摘要（`r0-summary-replay.log`） · 交付 SHA（`delivery.sha`）

## 整组双审 S1 唯一返修

原 SID `〔会话标识〕` 从干净的 `be2b86c6` 按指令快进到 `c7337f127fa7960720e4b84e9babe7d6c127e4a1`。整组双审的基线 `4d9534c2b315c00529343730eea2c127db4f4007` 到该快进点的 Agent 生产和测试无差异。返修提交 `c7e0397969c4c867c1c0288e4eeb2cedd1aab6ac`。范围为两份 S1 的 Agent 部分。[正确性 S1](../correctness/review.md) · [架构 S1](../arch/review.md) · [History S1 交接](../history/handoff.md)

`agent/history.rs::compute` 的返回接口和调用方语义保留。在调用时创建可按需增长的独立 OS 线程，线程带当前 tracing span。一份回执对应一个已提交准备。无共享 permit、工位数、业务队列或重试。已经开始的准备在安全检查点协作取消，仍必须先有真实回执再进入 durable append、事件发布或配置安装。现行在途 Journal 锁内构造父链及提交，再更新 tip；Tool/Ask 调用关闭仍等待本次回调。没有把磁盘写或 CPU 投影回搬到 Tokio。主动放弃等待的准备仍只持有闭包已有的私有输入， durable 写依旧由调用方在准备确认后发起。真实 OS 无法创建线程呈现 `Unavailable` 和原因。工作线程 panic 返回 `Internal`。按工作提交创建线程会增加频繁小任务的线程创建成本，实际 OS 线程数、内存和 CPU 依然可耗尽，各类实际失败继续可见。

### 双基线饱和实证

受审版 `git archive 4d9534c2` 写到本步骤 `s1/reviewed-src`，只移植相同压力测试的测试源码。测试使用锁定 Tokio 的生产默认 512 工位，通过 512 个互异的入口回执和持有到释放的一次性通道验证饱和。额外任务从真实 `spawn_blocking` 进入并保持 Pending。先在真实 Owner 中使 SID A 的内置 Ask 在途，再持住所有共享阻塞 worker，普通入口投递另一 file SID B。受审版等五秒时只有 A 的 Provider 请求，释放后 B 才进入并完整完成。快进基线另经相同门控复现。交付版在工位与额外排队任务始终未释放时收到 B 的 `ask → ask_settled → tool_call_result → turn_result → done`，A 可被中断并写入中断的工具结果。两份确认 JSONL 均核验父链、实际工具 ID、正文和终态。B 已释放并冷开，读回原文，Agent/Owner/Tools 完成关闭，然后才放闸。磁盘端为产品 FileStore，内置 Ask 是产品实现，Provider 推理、Wake 和 cache 由本地测试端口提供。512 真实线程模式为独立重测试，常规单工位模式运行完全相同的业务和等待断言。受审原始日志（`s1/reviewed-pool-replay.log`） · 快进基线（`s1/baseline-pool.log`） · 交付双模式（`s1/after-pool-final.log`）

阶段性门控还发现 `storage/database/worker.rs:479` 的 SQLite owner `spawn_blocking` join 要等共享池。交付试验在仍占满时关停 Agent/Owner/Tools，SQLite join 在放闸后实际运行并确认。全套真实 Storage/Owner 关闭和历史错误测试照常跑。`session/owner/stream.rs::copy` 的重事件 clone、`metadata.rs::canonical_workspace`，B 的公开 WS/HTTP 编码和 D 的真实文件、进程工具阻塞派发以及 Provider work 接线分别仍需各自归属验证。门控用真实 Owner 订阅流与 FileStore，另用正常公开 HTTP/WS 回归隔开的接线，不扩张到上述外域。N1 的 cap 同源需要 `SpillReport` 或 Storage writer 提供真实值，保留 B6 和外域由对应 〔执行身份〕 收口。初步关闭接缝实测（`s1/after-pool.log`） · 公开链路（`s1/wire.log`）

在本树设 `T=T/C/agent`，`AGENT_TEST_CARGO_HOME="$T/cargo-home"`，使用本步骤的 `isolated.sh` 与 `cargo test --locked --offline -p wing-gateway --lib real_asks_and_history_settle -- --include-ignored --nocapture --test-threads=1`。受审导出目录用同一命令，按相同数据和断言收集预期红。初版试验误用 `OptionalPorts::clear` 的 panic 桩，修成局部 NoCache 后才采集真实基线，初始日志保留为夹具修复记录。回归命令（`s1/checks.sh`） · 插桩命令（`s1/coverage.sh`） · 初始夹具（`s1/baseline.log`）

### S1 最终验收

| 验证 | 结果 |
|---|---|
| `cargo build --locked --offline -p wing-gateway --bin wing-gateway` | 通过。构建（`s1/final-build.log`） · ELF 摘要（`s1/gateway.sha256`） |
| `cargo test --locked --offline -p wing-gateway -- --test-threads=2` | 库 1007 项通过，入口 4 项通过。另跑 `--lib agent:: -- --ignored --test-threads=1 --nocapture`，5 项全过，包含默认 512 工位实测和原四个大样本。全包（`s1/final-test.log`） · 专项（`s1/final-ignored.log`） · 入口（`s1/final-bin.log`） |
| 故障与公开协议 | 实际 OS `NotFound` 源、panic 和后继工作覆盖见全包。正常 HTTP/WS 17 Ask、同一数据断连取消和冷重开、真实终态 fsync EIO、spill 正常及 EIO 的闸前完整直播都通过。Ask（`s1/wire.log`） · 取消（`s1/cancel.log`） · 终态 EIO（`s1/eio.log`） · Spill（`s1/spill-ok.log`） · Spill EIO（`s1/spill-eio.log`） |
| 生产行和增量覆盖 | 5709/6231 生产行（91.62%），基于快进点的变更行 282/298（94.6%）。独立 Cargo home 执行常规和重测试后合并插桩数据。生产（`s1/production-coverage.log`） · 增量（`s1/patch-coverage.json`） |
| 格式、提交差异和注释 | 全过，1363 个文件 0 违规。格式（`s1/final-fmt.log`） · diff（`s1/final-diff.log`） · 注释（`s1/final-comments.log`） |
| 严格 Clippy | 退出 101，B 的 `session/http/budget.rs` 三个无人使用的声明及 D 的 `provider/token_count.rs::storage_bytes`。同目标仅降 `dead_code` 等级的诊断运行通过。由对应归属在组合 SHA 收口。严格（`s1/final-clippy.log`） · 诊断（`s1/final-clippy-diagnostic.log`） |

两份整组审查的 Agent S1 已按相同门控关闭。本轮仅有一次追加提交，工作树干净，所有本轮回环服务和验证进程已回收。对 S1 剩余外域入口保留以上交接。N1 需要同源 receipt 或 writer 提示，B6 由其现有归属推进。

## 第二轮返修交接 · D 正 B2、架 B5、D-tools-8

产品提交 `4c6768296c46515afc4685f2685116d50a754701`，完整基线 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。只改 `crates/wing-gateway/src/agent/` 与 `tools/` 的执行路径及对应测试。交付 ELF 来自真实提交的干净归档。门控 ELF 来自各自基线或交付归档加冻结的观测门。D 原件保留，最后一版设施 SHA `65191ed447e590759146553fbae8127cc2839389`，独立设施历史注明每次实质改动。 快进原件（`phase2/ff.log`） · 提交（`phase2/commit-final.log`） · [命令](phase2/commands.md) · 来源和身份（`phase2/provenance.log`） · ELF 校验和（`phase2/delivery-gateway.sha256`）

### D 正 B2 · 公开批次逐条对账

| 版本 | 结果 |
| --- | --- |
| PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 64 条 WS/历史/磁盘对齐，32/32 转换。 对照（`phase2/py-wire-frozen.log`） |
| R0 `a97bd697550c1f79ef5fb9ee933c834252755772` | 64 条成功结果落盘，24/32 转换，真实 WS 订阅 `Lagged` 后缺失 Done。 对照（`phase2/r0-wire.log`） · 网关原件（`phase2/runs/r0.kD1avK6k/same_target_todos/gateway.log`） |
| 基线 `561420da` | 首次归档见 18/32，首次 WS 对账断言误用了假 Provider 请求模板 ID。修正并冻结后，用 Provider 实际发出的 ID 对比，64 条内容与成功位均齐备，16/32 转换，预期失败。两份故障输入和物理行保留。 首次（`phase2/base-wire.log`） · 三方对账（`phase2/base-wire-frozen.log`） |
| 交付 `4c676829` | 64 条 WS 成功位与结果正文、历史链和原始 JSONL 按 ID 对账。工具结果按模型顺序持久化，所有奇数下标均有转换，所有偶数下标均无转换。 交付（`phase2/delivery-wire.log`） · 原始 JSONL（`phase2/runs/order-final.twFEG3ob/same_target_todos/sessions/〔会话标识〕/history.jsonl`） |

### D 架 B5 · 实际入口与交错

在真实 HTTP/WS 入口，门控让第二项结束参数准备，再让独立 Write 发布结果。公开驱动读取文件并看到首项仍被阻塞后，才在另一 SID 发 Todo，取得对端结果并放开首项。基线第二项先执行且缺失完成提示。交付仍允许先完成第二项准备、先提交独立文件并让另一 SID 的 Todo 结束。同批 Todo 的转换恢复，历史和 WS 结果正文一致。生产测试另从组合执行器验证 64 项，并在 Builtins 让后项别名 Edit 先解析、较早 Write 等待 Diff 回执，期间第三项独立文件实际写入。 基线门控（`phase2/gate-peer-base.log`） · 交付门控（`phase2/gate-delivery.log`） · 网关跟踪（`phase2/runs/final-gate.jmbwdvzy/prep_order/gateway.log`） · 物理索引（`phase2/result-index.log`）

现行 SessionTools 至 Builtins 的任务内转发是传票契约。未来若该调用链新增派发任务，传票需一并跨任务转发并重跑真实逆序门控。文件批内顺位止于按模型顺序加入规范路径锁，已确认互不相关的路径可独立推进。PY 的机制来自按模型排任务及三类变更无挂起段。默认配置及已选工具定义的证据见源链原件。 执行链（`phase2/execution-chain.log`）

### D-tools-8 · 错误、取消及作用域

同批原版 D 夹具五轮 Write/Edit 符号链接和五轮纯 Write 别名全部按模型顺序发布 8 个 Diff，物理终值均为 `7`。真实 FIFO 正常写和中断均让独立文件先提交。中断记录 65536 个真实已写字节、同目标排队调用取消、完整三个工具结果，Diff 与字节吻合。真实目录错误保留原 OS 原因，后续新文件及 Edit 正常完成。活动远端 `Write` 挂起时本地 Write 与 Read 仍完成，缺失必填路径的 Edit 留下失败结果；远端断线独立返回失败。生产断言覆盖未消费票的 Drop、参数拒绝和已进入队列的取消。 公开矩阵（`phase2/delivery-wire.log`） · 远端及参数拒绝（`phase2/delivery-selection.log`） · 相关测试（`phase2/delivery-unit.log`）

### 检查与待决

锁定离线构建、格式、差异和注释检查通过。Agent/Tools 组选区 307 项，300 通过，5 按原标记忽略，Aside 与 Compact 两个上游用例有同名基线失败。Aside 在 `agent/aside/tests.rs:908` 仍期待旧的规则容量拒绝，实际配置返回 `Ok(())`。Compact 子进程在 `agent/compact/tests.rs:54` 的 Gate 等待超时，父项在第 617 行报告子进程失败。严格 Clippy 在基线和交付均退出 101，诊断集合完全一致。lib 10 项、lib test 4 项均为已有 dead code，源位置是 `provider/token_count.rs:99` 和 `session/http/budget.rs:8–12,21,53,66,109`。 构建（`phase2/delivery-build.log`） · 基线单测（`phase2/base-unit.log`） · 交付单测（`phase2/delivery-unit.log`） · Clippy 基线（`phase2/base-clippy.log`） · Clippy 交付（`phase2/delivery-clippy.log`）

工具既有的共享 Tokio blocking 工位单独留有来源，Read 四工位沿用 PY 的独立扫描池。全包终验和超出本步骤的诊断由组接线处理。 资源源证据（`phase2/tool-workers.log`）

同选区基线 297 通过、2 失败、5 忽略，对照复现相同的 Aside 和 Compact 失败位置。未合入任何设施文件。产品及设施工作树干净，20 个已记录启动器及隔离网关、Provider、Cargo 和测试进程已退出。 门禁摘要（`phase2/related-summary.log`） · 清理（`phase2/cleanup.log`）

## 第四轮返修 · Xdeep 新生成参数

执行 SID `〔会话标识〕`，`codex/〔执行身份〕`，UID 〔本地编号〕。原独占树从 `4c676829` 快进到 `1635e1ab62ebc44050dd69021dcf9437c56deee5`，产品交付 `831de151f223ce6222a5e30c42f018a64cc0be7d`。锁定 PY 为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`。真实隔离、默认通知和冻结设施原件见下。 快进（`phase4/ff.log`） · 来源（`phase4/provenance.log`） · [命令](phase4/commands.md) · ELF（`phase4/gateway-release.sha256`）

### 逐项公开结果

- OpenAI SSE 和 Anthropic delta 的 140 层、宽整数从生成实参、直播、磁盘、后继请求到 HTTP/WS 冷开完整贯通。Anthropic 流初始块按 PY 忽略 `input`，可见 140/1100 层样本继续执行空实参工具流程。相关非流式实际 Provider HTTP 在 PY/Rust 都保持实参。 四版输入矩阵（`phase4/comparison-release.tsv`） · 真实效果（`phase4/effects-release.tsv`） · Anthropic 效果（`phase4/effects-anthropic-release.tsv`） · Python 非流式（`phase4/sync-configured.log`）
- 正常 Bash 先 Ask 再批准写盘，拒绝和取消均未执行；Grep 宽整数实测命中。远端 140 层实参可见原值与取消收尾。远端宽整数仍卡在裸 `Document` 的直发编码域，明确失败且 host 收到零写入，直播、历史、后继请求的精度仍在。 批准（`phase4/effects-release-bash-approve.log`） · 拒绝（`phase4/effects-release-bash-deny.log`） · 取消（`phase4/effects-release-bash-cancel.log`） · 远端取消（`phase4/effects-release-remote-cancel.log`） · 远端宽整数（`phase4/effects-release-remote-wide.log`）
- PY 与 Rust 在 252/1100 层均能真实 Write 再报告不可持久化；两个版本在 40000 层或 4301 位均未写效果，冷开后同 SID 再发成功。合法的最大邻近样本 251 层正常确认。NaN/Infinity 在 WS/盘上为 null，OpenAI 当轮后继请求仍携原来的非有限语义。首次实际核验捕获了 Rust 盘上的裸非有限，交付已把磁盘投影接回 PY 语义。 251（`phase4/effects-release-last-writable.log`） · 252（`phase4/effects-release-first-unwritable.log`） · 1100（`phase4/effects-release-dump-failure.log`） · 40000（`phase4/effects-release-parse-failure.log`） · 4301 位（`phase4/effects-release-digits.log`） · 非有限首次（`phase4/effects-delivery-scalars.log`） · 交付（`phase4/effects-release-scalars.log`）
- 原 64 Todo 的 WS、历史、磁盘逐条对账，32/32 转换位置准确。五次别名 Write/Edit 仍顺序发 Diff，真实 FIFO 中断保留已写的 65536 字节和独立 Write。 次序回归（`phase4/todo-release.log`）

B 独立回放控制在基线有一次既有的 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket` HTTP subscribe 超时。严格 Clippy 的 Cargo manifest 既有 unused-dependency 警告单列。整包终验及跨域远端精确直发归组接线。 B 基线（`phase4/test-base-http.log`） · 严格 Clippy（`phase4/clippy-release.log`）

交付选区 496 项通过、5 项按原标记忽略。锁定构建、严格 Clippy、fmt、diff 和注释检查通过。试将远端检查异步派发时，首次 poll 后 pending 登记的三项生产测试超时。交付恢复了已通过 496 项的同步准入版本，保留这一实证和本轮两个临时提交。深值在 Agent 准备阶段仍由原有原生线程处理，远端入口的线性类型检查保持首次 poll 同步。后续适配应将 `OwnedDocument` 或精确预编码载荷贯通 `RemoteCall → ToolWrite`，保留原有首 poll、截止与写回执。产品和设施仓库干净，隔离进程已退出。 交付选区（`phase4/test-release.log`） · 诊断原件（`phase4/test-final.log`） · 检查摘要（`phase4/checks-delivered.log`） · 清理（`phase4/cleanup.log`）

## 第五轮返修 · 远端宽整数落到实际 host

交付 `b903071aa789558e7da4205fe176a073fe834d96`，直接父 `82fa09652293462f863481d47a061d3bdfd36520`。合流第一亲 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`，第二亲 `d0941683c53ecc11a9d3904b7496767dca10c9d3`。原树 `rp-C-agent` 从干净的 `831de151` 快进，全程原 SID `〔会话标识〕`，UID 〔本地编号〕，`codex/〔执行身份〕`。 版本、工具和通知来源（`phase5/provenance.log`） · [命令](phase5/commands.md)

远端实参从生成到 `RemoteCall` 继续保有精确标量标志与合法用户名。独立写通道携带受管对象，首次 poll 仍登记 pending 与真实发送回执，在原生编码线程上编码和验证。`OwnedDocument` 使早拒、掉线和取消都安全释放深树。原 254 层 Pydantic 远端帧规则仍由真实写回执报告，原回放和已持久工具事实的排序、真实字节计费路径保持各自职责。 执行链（`phase5/execution-chain.log`）

原 R0、Phase4、真实双亲基线和 PY 的独立公开原件留在 `phase5/runs`。R0 首错在 Provider 结构或 64 位检查，Phase4 与双亲基线首错在 `remote writer cannot encode lossless tool arguments`，三个 Rust 对照均无宽值 host 实收。普通远端工具的原控制仍成功。 [五版矩阵](phase5/comparison.tsv.md) · PY 原件（`phase5/py.tsv`）

最终两协议 17 个公开用例通过。Python 与交付版本的 13 个实际宿主请求帧将动态 `call_id` 归一后逐字节一致。两种宽数和 140 层混合树的每一项都校验实际 JSON 类型，保留字符串、标记形状真对象及反转义后的键。实际 host 的结果回流至会话与后继 Provider，盘上与 HTTP/WS 冷开读取一致。超时与取消后的迟到结果仅留宿主原件，断开报告真实错误。未授权远端工具无 host 请求，Bash 拒绝无物理效果。PY 原生远端 254/255 邻界用锁定 Pydantic 复测。 [公开矩阵](phase5/comparison.tsv.md) · 原生邻界（`phase5/native-remote.log`）

交付锁定构建、98 项相关测试、fmt、diff、注释与严格 Clippy 通过。Clippy 保留四个既有 Cargo manifest 提示。原生编码沿用原 worker 和截止，不引入排队或额外计费。整包、LLVM、首次超限回放、归档和 33×4 MiB 的 B 计费压力由组接线另验。本轮产品树、验证库干净，隔离进程已回收。 检查摘要（`phase5/checks.log`） · 清理（`phase5/cleanup.log`）

## 正式 A3 返修 · 大转义测试夹具

专用树 `rp-C-agent` 从干净的 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 起作唯一一笔 `99e6e796039864ea364efabaca82f5f75926b0c1`。只修改 `crates/wing-gateway/src/agent/tests.rs::Disk::write_aux_owned`，复用原 serializer，先显式 flush 再 fsync 与 persist。写入或 flush 失败通过原 I/O 错误路径可见。生产存储已在写盘前聚合，未改。 产品差异（`formal-compact/product.diff`） · 来源（`formal-compact/provenance.log`） · [复跑](formal-compact/commands.md)

未改源码的默认及 LLVM 定向试验在各自原 `strace` 下均复现第二样本的原 10 秒 `aux_written` 超时。两种未改 ELF 用独立外部计数和稀疏阶段点时，两份候选均通过。LLVM exec-only seccomp 确实启用，控制证明新增的子线程写操作仍出现一进一出两次 ptrace 停顿。原 A3 两份红态均保留。默认焦点总耗时 72.09 秒，LLVM 74.61 秒，均含测试前后写历史与停止收尾。原等待注册到通知的阶段耗时以独立稀疏采样为准。 基线默认（`formal-compact/evidence/base-default-focus/stdout.log`） · 基线 LLVM（`formal-compact/evidence/base-llvm-focus/stdout.log`） · 线程控制（`formal-compact/seccomp-stop-count.tsv`）

首次本地默认全包的目标大转义用例通过。另一项 `selected_file_tools_preserve_split_utf8_and_refuse_special_file_replacement` 在 UnixListener bind 报 `path must be shorter than SUN_LEN`，此轮证据目录路径得到 113 B 的地址。正式运行用较短地址，既有该断言通过。保留首次独立结果 1221/1/5，以本阶段同一 Btrfs 短目录重建单域验证环境，重用已封存交付 ELF，原测试源码、线程及期限不变。 首份整包原件（`formal-compact/evidence/final-default-lib/stdout.log`） · 短目录驱动（`formal-compact/facility/verify-short.sh`）

短目录复验的默认 lib 为 1222 通过、5 忽略，bin 4 通过，doc 0 项退出 0。LLVM lib 以正式缺省线程及 exec-only seccomp 完整运行，目标样本通过，套件为 1221 通过、1 失败、5 忽略。唯一失败为 `tools::builtin::tests::bash_drain_retains_the_group_across_failed_cleanup` 第 3091 行，`pending.detail` 未匹配 `subprocess cleanup temporarily blocked`。原 A 正式 LLVM 同名项通过。本轮保留首个 LLVM 整包结果，未重跑、未改 Bash。 默认复验（`formal-compact/evidence/default-l/stdout.log`） · LLVM 原件（`formal-compact/evidence/llvm-l/stdout.log`）

LLVM bin 4/4，doc 0 项均退出 0。合并 lib/bin 的实际 profile 后已导出 LCOV，夹具的 BufWriter 建立、编码、flush、sync 和 persist 各 84 次。错误映射闭包没有命中。这是本轮有一项 Bash 红的原始覆盖产物，未拿它改判原 A3。 LLVM 原始覆盖（`formal-compact/evidence/final-coverage/unit.lcov`） · 夹具命中（`formal-compact/coverage-evidence.log`）

| 模式 | 候选字节 | `write` 旧→新 | 编码至 fsync 旧→新 | 等待登记至通知旧→新 |
| --- | ---: | ---: | ---: | ---: |
| 默认 | 16,777,634 | 100 → 3 | 178.173 → 177.756 ms | 364.642 → 364.810 ms |
| 默认 | 37,749,153 | 6,291,555 → 4,610 | 3,206.017 → 169.118 ms | 3,452.963 → 405.481 ms |
| LLVM | 16,777,634 | 100 → 3 | 178.475 → 177.821 ms | 569.475 → 569.752 ms |
| LLVM | 37,749,153 | 6,291,555 → 4,610 | 3,232.540 → 169.458 ms | 3,591.137 → 528.847 ms |

调用计数来自独立无 ptrace 的 libc 写计数，同一 `File` 写实际返回的字节均核 fsync 与快照大小。时间来自另一轮同 ELF 的稀疏 GDB 探针，从 serde 调用到 fsync 进入包含显式 flush；正式通过判定来自未安装计数器和断点的原 tracer 测试。两类临时 guard 也逐文件记录。四组对照确认候选真实长度恒定，按显式列出的时间戳和 UUID 字段归一后字节 SHA 一致。两次原回读、guard unlink 成功先于正确 `Notify`、应用后源历史完整前缀和同一正文均核实。 [时序表](formal-compact/timings.tsv.md) · 逐文件和 SHA（`formal-compact/readout.json`）

最终 `cargo build --locked --bin wing-gateway`、fmt、diff、注释预算及严格 Clippy 均退出 0。Clippy 有两条现存 manifest 未使用依赖告警。产品与设施树干净，阶段进程清零。后续全域 `make` 和 A3 完整采集以及 LLVM Bash 清理失败归组验收。 [门禁原件](formal-compact/checks.tsv.md) · 清理（`formal-compact/cleanup.log`）
