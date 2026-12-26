> 来源 `T/B/session/handoff.md`，原件第 1–60 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-session 交接

R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一行为依据 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。执行树 `〔本地路径〕`。逐项证据见 `decisions.md`。验证均在本步骤的离线 Cargo 缓存和独立 HOME/WING_HOME/TMPDIR 内运行，PID、mount/proc、network namespace 独立，网络只启本地 lo，测试监听 `〔IP 地址〕:〔端口〕`，不继承编排身份。锁定依赖及隔离检查见 `dependency-and-isolation.log`。真实 TCP owner 端口由合成 fixture 提供，整包另有真实 Rust owner、磁盘和模拟上游组合验证。

## 两轮实测

在执行树运行以下命令，`D=T/B/session`。

| 轮次和命令 | 原始日志 | 判断 |
|---|---|---|
| R0，`bash "$D/verify.sh" cargo test --locked -p wing-gateway session::http -- --test-threads=2` | `r0-session.log` | 原 25 条全绿，其中明确覆盖 4 个 worker、两层 history、mutation、未消费 response body、原 decoder 413、64 validation issues、64/256 订阅限制。 |
| R0，只添加受控观察 fixture，`bash "$D/verify.sh" cargo test --locked -p wing-gateway session::http::tests::resources -- --test-threads=2` | `r0-tcp-thresholds.log` | 六条预期红，都是 503 的旧容量拒绝或旧编码预算。read/Aside 的前置请求已确认到达 owner 并仍被 gate 控制。history 慢读端仅收响应头，发送体大于 TCP 发送缓存，始终不读 body。首次探针编译失败记录在 `r0-tcp-probe-compile.log`，修正后取得以上结果。 |
| R1，`bash "$D/verify.sh" cargo test --locked -p wing-gateway -- --test-threads=2` | `r1-gateway-tests.log` | owner 仍卡住时 5 个读进 owner，分别验证同 SID 与异 SID。第 5 个 Aside 和 fork/rewind/status 完成。list 普通读/订阅同时通行。真实断开取消 owner token。8 MiB 慢读端不妨碍同 SID 读。65 MiB HTTP get 和 17 MiB list/watch。65 MiB replay/refresh 走真实 HTTP 到 fixture registry。17 MiB 真 WS 分片、Unicode/转义内容、初始 ACK 和下一事件顺序。其余协议、持久化、取消及 I/O 错误回归见完整日志。 |
| R1，`bash "$D/verify.sh" cargo build --locked --bin wing-gateway` | `r1-build.log` | 构建真实 gateway 二进制。 |
| R1，`bash "$D/verify.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | `r1-clippy.log` | gateway 包及所有 target。 |
| R1，`bash "$D/verify.sh" cargo fmt --all -- --check`，`python3 scripts/ci/comment_budget.py`，`git diff --check` | `r1-fmt.log`、`r1-comment-budget.log`、`r1-diff-check.log` | workspace 格式及注释预算，diff 检查。 |

## 跨组接口与验收

- C owner 仍直接调用 `session::http::budget`。`owner/projection.rs` 用 `JsonBudget`、`MAX_HTTP_HISTORY_BYTES`、`MAX_PROJECTION_SOURCE_BYTES`、`MAX_SNAPSHOT_BYTES` 及 `check_replay_event` 和 `event_resident_bytes`，路径含 `/get`、初始化、刷新。`owner/operations.rs` 用 `JsonBudget` 和 `MAX_SNAPSHOT_BYTES`，路径含列表/归档扫描及响应、owner 快照预留。`owner/live.rs` 和 `owner/stream.rs` 用 `MAX_RESIDENT_EVENT_BYTES` 和 `event_resident_bytes{,_bounded}`，供热/冷发布、订阅 stream、inline/offload 分派。仅后者的访问次数和 inline 字节阈值若继续用于线程选择，可移到 C 内部实现，必须保留 offload 分支且去除独立按大小/深度终止。B 已删除 HTTP 唯一专用 `budget::encode`。C 消除这些调用后，合流 〔执行身份〕 检查 `git grep -nE 'http::budget|check_replay_event|event_resident_bytes' -- crates/wing-gateway/src`，删除无引用的 `http/budget.rs`、目录内 tests 及 `http/mod.rs` 的模块声明。若 C 的实际保留函数仍有引用，先迁至 owner 归属并验证真实调用再删除。R0 owner 的 list/reset 切点、配置 fence 及 `watch_list/list_row` 真实错误接口适用，B 仍使用这些接口。
- C owner 含 `owner/operations.rs::read_snapshot`、`read_projection`、`projection_buffers`、history/source 相关工作量。`owner/operations.rs` Aside 容量、`agent/aside.rs` 问题字节限制，与 B 删除的 HTTP mutation 配额是两个独立入口边界。合流后需用真实 owner 重跑相同压力探针。另核对 Aside inflight 同 request ID/代际、closing、取消、持久化、真实 I/O 的原有语义。
- B 平台 `platform/http.rs` 的连接、data/feedback 准入与 gzip 整体编码仍可能在生产 HTTP 入口先发生。`platform/ws/registry.rs::bind_session_with_initial` 的订阅槽位、连接身份和原子初始前缀，`ws/connection.rs` 的单 writer/order/ACK，`ws/wire.rs::encode` 的 `boundary/event.rs::WS_EVENT_BYTES` 64 MiB logical 事件限制与阶数/容量均是独立的后续边界。合流测试应用可重组、总待发帧实际字节低于 128 MiB 的 65 MiB replay/refresh，读到完整内容及后续帧。当前真实 WS 测试选择 17 MiB，同时用真实 HTTP 检查 65 MiB 已到 registry，因此不会把 writer 的 64 MiB 路径误判为 B HTTP 的残留。Rust 客户端 `crates/wing/src/gateway/chunk.rs` 的 64 MiB buffer 属客户端现有策略，mission 要求保持客户端。PY gateway 下游 writer 的 128 MiB 是 per-connection 按帧实际字节，8 MiB soft/16 MiB hard 与 WS write timeout 继续按 PY 验证。
- B 保留 Tokio 的通用 blocking scheduler 及从 async worker offload 的分派。析构取消阻止后续 bind/owner 操作，已启动的纯序列化、解析、去重工作可自然完成。无新增配额。未决边界仅上述 C/B 平台集成及真实端到端验证。

## 独立正确性审查与退修

审查交付 `8d6b47d21ebe3d42252326043d21453c78e0b0d0`。唯一 Reviewer `〔会话标识〕`，〔执行身份〕，自己的独立审查树。`review-wait.json`、自动 done 及完成时间一致，报告 `review.md`。两项 B、三项 S 和一项 N 均已逐项处理，未派复审。

- B1 对齐锁定 FastAPI 0.165.0 默认严格 Content-Type。无 Content-Type 的非空 JSON 不进 owner，返回原有 422 dictionary 校验错误。保留空 body `Field required`、合法 `application/json` 和 `application/*+json`。真正分段 TCP 请求分别验证 16 MiB + 1 B 无头/有合法后缀，以及 owner 零次/恰一次调用。
- B2 Axum body 只异步收帧。聚合、相邻/分段字节的拼接、JSON 解码、完整校验错误串与响应编码统一到 blocking worker。主动采用每个 JSON body 一次 offload，避免小输入放大为大校验错误时从 async worker 编码。`Body` 自身使用 `http_body_util::BodyExt::collect`，绕开使用默认限制的 extractor。实测真 TCP 多段输入在受控 DTO 阻塞时另一连接 HTTP 仍前进，解锁后完整回 50,001 条错误。真实 `/tag` 验证 65,537 条字段错误及有序尾错误。无资源额度或新的容量拒绝。
- S1 列表 pending 用 FIFO 与去重集合，按 PY 每批最多 8 个不同 SID、首窗口 25ms、积压立即进入下一批，滚动接收投影及编码期间的 ready invalidations。单测暂停投影并验证期间的 SID 与 archive 在下一批立即可见。实际列表 workflow、reload、split 和错误 reset 仍做回归。
- S2 pending 按请求顺序存储，applied fence 同时索引 canonical 和 order，只弹出已不可能被旧请求读取的 fence。旧 active stream 按实例的 SID 和 order 回收，消除每次应用对 active 的全扫。reaper 不会删除 replacement。继续测试 65 pending、257 fences、无关旧请求成功和 alias 过时被拒。
- S3 实际 TCP HTTP 订阅配合真 WS 完成 refresh 后 assistant/tool 去重、私有 marker、不同 request、一次性 ID 及后继帧验证。独立测试用单测试 blocking worker 的 gate 暂停旧 refresh，在 gate 仍关闭时相同 SID 重订已 ACK，旧 token 必须已取消，释放后只见新订阅前缀与后续帧。试验 worker 配置局限于该测例。
- N 尚未执行的 blocking work 在等待者析构后 abort。已经开始的纯工作在 worker 内自然结束，其输出的 bind/提交仍受 identity、请求取消和连接 token 检查。
- 审查新增 owner 交接。从 `owner/operations.rs::aside` 到 `owner/stream.rs::publish_aside` 与 `platform/ws/delivery.rs`，R0 对完成事件的 writer fence 有 2s deadline，慢端可能把已完成的 HTTP 权威答案变为 504 或 503。PY `agent/aside.py:333–360` 发完成事件后直接返回，写出由单连接 writer 处理。需要 C 与 B 平台合流按此测试慢 writer + 健康 HTTP/WS 的完成 ACK、次序、内容及断开。这不是本树能够独立移除的等待。`platform/ws/registry.rs` 初始 payload 结构计量目前亦经 HTTP binding 锁同步执行，合流若在存活实例校验前完成重计算，提交点还需重验实例/代际及原子入队。

R1 首次包测试以 namespace root 运行，950 测例通过，一项真实权限用例 `native_metadata_permission_fault_allows_reclaim` 的 `result.is_err()` 失败。`verify.sh` 改为保留实际 UID，并在配置 lo 后清空 capabilities。独立复测该用例通过。随后直接使用同一 R1 lib 测试二进制执行 951 项全部通过，gateway 二进制另 4 项通过。`r1-gateway-root-diagnostic.log`、`r1-native-test-isolation.log`、`r1-native-permission.log`、`r1-gateway-tests.log`、`r1-gateway-binary-tests.log` 包含原始证据。Clippy 的 3 条既有 Cargo manifest unused-dependency 警告遵守本步骤不改 Cargo 的边界。

## 最终提交与复验命令

退修提交 `8ee9f700910eda6b56a0bc77965a9e9b3004beaa`。最终提交 `5de23854eb3cfe530c6fb83a4087c7e43b028834`。Clippy 首轮发现已编码 `Response` 作为 `Result` 的 error 体积过大，最终提交将它包装为 `BodyRejection`，仍在 blocking worker 编码，HTTP handler 仅归还响应。诊断见 `final-clippy-unboxed-diagnostic.log`。提交顺序和独占范围见 `final-commits.log`、`final-scope.log`。

| 最终验收命令 | 原始日志 |
|---|---|
| `bash "$D/verify.sh" cargo test --locked -p wing-gateway session::http -- --test-threads=2` | `final-session.log` |
| `bash "$D/verify.sh" <final-session.log 中的 lib 测试二进制> --test-threads=2` | `delivered-gateway-tests.log` |
| `bash "$D/verify.sh" <final-session.log 中的 main 测试二进制> --test-threads=2` | `delivered-gateway-binary-tests.log` |
| `bash "$D/verify.sh" cargo build --locked --bin wing-gateway` | `final-build.log` |
| `bash "$D/verify.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | `final-clippy.log` |
| `bash "$D/verify.sh" cargo fmt --all -- --check` | `final-fmt.log` |
| `python3 scripts/ci/comment_budget.py` 和 `git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD` | `final-comment-budget.log`、`final-diff-check.log` |
| `bash "$D/coverage.sh" final` | `final-coverage-build.stderr`、`final-coverage-tests.log`、`final-coverage-summary.json`、`final-coverage.log` |

覆盖率口径是 B-session 独占路径的可执行生产 Rust 行，LLVM export 原始计数按路径过滤并排除测试文件。`boundary/session.rs` 只有数据与 trait 声明，没有独立可执行行。`coverage.sh` 以最终 commit 的锁文件编译同一组真实测试，使用 `llvm-profdata merge` 和 `llvm-cov export -summary-only`，并断言行覆盖率达到 90%。

最终生产覆盖率为 1,789/1,951 行（91.70%）、1,575/1,817 区域（86.68%）、242/258 函数（93.80%）。行覆盖率口径与仓库 Rust `scripts/ci/patch_coverage.py` 对可执行行的规则一致，统计是本步骤全生产路径而非仅 diff。`final-coverage-tests.log` 中 41 项通过。最终构建、Clippy、格式、注释与 diff 检查已通过。Clippy 仍列出 Cargo manifest 的 `image`、`tracing-appender`、`walkdir` 三条 existing unused-dependency 警告，来自独占范围外的 manifest。

退修中间提交的直接整包测试存在构建缓存产物路径被后续 Cargo 构建回收的问题。`review-fixes-gateway-artifact-diagnostic.log` 保留 8 个需要重启测试二进制的 `ENOENT` 及并行验证中的一次 archive-move 等待超时。最终交付工件对应的 `delivered-gateway-tests.log` 中这九项逐一通过，最终结果以该日志为准。

最终 `5de23854eb3cfe530c6fb83a4087c7e43b028834` 验收完成。真实隔离包测试 958 项通过，gateway 二进制 4 项通过，会话 HTTP/WS 41 项通过。上述计数、构建与静态检查均对应最终同一份代码，执行树 `git status --porcelain` 为空。
