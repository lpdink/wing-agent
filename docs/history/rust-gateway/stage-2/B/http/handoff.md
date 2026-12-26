> 来源 `T/B/http/handoff.md`，原件第 1–55 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-http 交接

- R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。改动范围是 `crates/wing-gateway/src/platform/{http.rs,http_tcp_tests.rs,gzip.rs,logging.rs,mod.rs,gateway.rs,startup.rs}`。实施提交 `b6adb5cc9a9e91d7b8eaeb67a70507b5708f7ad8`。最终 SHA 和审查处置见本页末尾。
- 移除进程 HTTP 连接槽、数据和反馈槽、预留晋升和压力回收。读取或发送尚未完成时独立 TCP 请求照常进入业务。保留正常套接字背压、真实 OS 失败、shutdown request token、实例锁和升级 tracker。回应结束后的 5 秒空闲保活采用 Uvicorn 默认，关闭在途 work 采用 Uvicorn 的 grace 无默认时间上限。
- gzip 使用锁定 Starlette 的 40 个活动令牌及 128 KiB 单 body/流 chunk 卸载阈值，已运行压缩的令牌持续至工作返回。移除额外 16/8、identity 和 inline streaming 降级。1024 字节压缩阈值、level 6、排除规则及编码协商保留。日志采用 PY 4096 FIFO/64 warning reserve/半满恢复通知/7 自然日，保留真实写失败和 drain，移除 64 KiB 截断与自创两路限额。

## 复验和原始证据

在 `〔本地路径〕` 运行以下命令。`D=T/B/http`。`isolated/run` 为每条测试命令创建独立 PID/user/net namespace、单独 loopback、自动临时端口和干净环境，数据根在 D，不加载任何编排设置或真实配置，cargo jobs 2。最终 wrapper 在启用 loopback 后 drop capabilities，以便权限故障测试不受映射 root 能力影响。`isolated/run-r0` 为 R0 所用原样 wrapper。

| 命令/方法 | 原始日志或设施 | 结果 |
|---|---|---|
| R0 `"$D/isolated/run-r0" cargo build --offline --locked --bin wing-gateway`，随后 `cargo test --offline --locked -p wing-gateway platform:: -- --nocapture` | `logs/r0-platform.log` | 构建与 81 平台用例通过。覆盖 R0 读/写超时、压力回收、延迟业务、取消、gzip 两种降级、日志丢弃和升级关闭 |
| 在 R0 的 `platform/http.rs` 追加临时 `#[cfg(test)]` 子模块 `r0-default-tcp.rs`（见 D），真实 TCP 运行 `cargo test --offline --locked -p wing-gateway default_capacity_and_feedback_over_real_tcp -- --nocapture` | `logs/r0-default-tcp.log`、`r0-default-tcp.rs` | 已确定 480 个处理在途时普通/64 KiB 超界反馈 503，8 个反馈在途时第 9 个 503，528 socket 的第 529 个要等释放后才进入。临时模块已从树移除 |
| `"$D/isolated/run" 〔本地路径〕 -B "$D/isolated/python/probe.py"` | `logs/py-deps-tcp.log` | 从 PY archive 载入实际 gateway，缓存路径按 uv.lock 的版本和解释器 ABI 选取，Uvicorn 0.55.0 自动选择 httptools。150 头、425,984 字节头字段为 200。66,000 字节 target 为 400。默认连接限制为 null，backlog 2048，keep-alive 5s，grace null |
| `"$D/isolated/run" python -B "$D/isolated/transport.py" "$D/isolated/wing-gateway-r0" R0`；R1 同命令使用 `target/debug/wing-gateway R1` | `logs/r0-binary-deps.log`、`logs/r1-binary-deps.log` | R0/R1 backlog 128/2048、正常 200、二类 Hyper 头部上限 431、过长 target 414、非法头 400。hard/soft 64 实际 EMFILE 系统错误与退出码 1 一致 |
| `"$D/isolated/run" cargo build --offline --locked --bin wing-gateway`；`"$D/isolated/run" cargo test --offline --locked -p wing-gateway -- --test-threads=4` | `logs/r1-verify-final.log` | 构建成功。942 library tests、4 binary tests、doc tests 全通过。529 TCP 响应开始后保持释放闸关闭，11 个业务 handler 实际入场，独立 health 和 gzip 完成。逐一确认每条 response。两个 16 MiB 慢读流互不阻塞，断开其中一个会释放对应 body，另一个完整结束 |
| `cargo fmt --all --check`，`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`，`git diff --check`，`python scripts/ci/comment_budget.py` | `logs/r1-static.log`、`logs/r1-log-errors-static.log` | 静态通过。Cargo fork 的 manifest unused-dependency 诊断来自未改的 `image`、`tracing-appender`、`walkdir`，依赖修改留给统一 Cargo 归属 |
| `"$D/isolated/run" env RUSTFLAGS='-C instrument-coverage' LLVM_PROFILE_FILE="$D/isolated/coverage-final/wing-%p-%m.profraw" cargo test --offline --locked -p wing-gateway -- --test-threads=4`；`llvm-profdata merge -sparse` 和 `llvm-cov report` | `logs/r1-coverage-final.log`、`logs/r1-coverage-report.log` | 整体 94.72% 行，92.65% region，92.79% function（项目依赖和独立测试文件排除）。插桩全包中独立 storage 归档压力用例的原 30s deadline 超时，941 passed。非插桩同版本全包通过，R0 独立非插桩归档原测试通过（27.02s，`logs/r0-storage-control.log`）。B-http 平台插桩 81 项全过 `logs/r1-coverage-platform-tests.log`。原始基线首轮测试 wrapper 的 DAC 权限偏差见旧日志，最终限制 capabilities 后用例通过 |

## 合流接口及待决

- B WS 归属。保留 `UpgradeOwner` 的接收、transfer、唯一 owner 和 join 接口。合流运行同连接握手、初始 replay、切片顺序、同 TCP 限速下健康、终端子进程关闭/实例锁和实际失败。WS 连接的 frame、queue cap 和 close timeout 单独按 PY 核对。`wing_http_connections` 继续包含升级持有的实际 socket，移除的策略对应监控序列一同删除。
- B session/list 归属。Ingress 保留 `/api/session/send` 的 shutdown token 和请求体错误/取消透传，确实删除了容量分类时的探测性读。根据 PY 查 `session/http/mod.rs` 的显式 16 MiB/列表 `wire::Encoder`。合流以真实 runtime 检查 ACK、反馈 waiter、大小、所有列表帧、消息序和历史落盘。
- D config/tools/services 归属。外层已禁 Axum 的隐式 2 MiB，具体 route 显式控制仍优先。`config/routes.rs`、`tools/terminal/routes.rs`、`services/wake/routes.rs` 等需逐项查 PY 并验证 nested fallback 的 extension 传播。`services/ops/audit.rs` 的 4096/128/50ms/5s 有 PY 源码证据，独立 16 KiB 字段、写期限等需按实际失败/恢复语义审查，平台未以其限值制造 HTTP admission。B/C 合流保留归档 256 文件 / 256 MiB 源数据及正确性 owner。
- 依赖待决。Hyper 1.13.0 的 100 个头及 417,792 字节读缓冲限制产生 431，真 PY 两组输入都是 200。含 17,000 字节 trailer 或 chunk extension 的设置请求，Rust 提前读体失败，PY 完整进入业务校验。Builder 只能分配固定头槽，读写缓存 setter 影响流控两侧。http 1.5.0 紧凑 URI/头部表示另有限制，PY 自身 URL parser 有 65535 字节边界而过界 400。专职 〔执行身份〕 处理依赖接缝，保存合法性、头值/顺序、trailer、upgrade 和慢读背压。本步骤保留可复测现象供合流解决。
- 启动与执行器合流。平台取消 Wake preflight 和 maintenance readiness 的 R0 两处固定 5 秒，保持作用域取消、真错、RuntimeGate 和 worker 监督。合流覆盖真实 Wake/Audit/Memory 的迟到 readiness、失败回收和唯一派发。gzip 现已独立于 Tokio 共享池，其他域使用默认 512 阻塞工位的组合行为留执行器归属核验。
- 用户允许的优雅排空可能持续到阻塞 peer/handler 结束。真实 accept 错误、shutdown signal、取消和实例锁用户可见的语义保留。初始构建和证明仅使用本地 loopback、合成数据和隔离假端口。未接触真实网关或数据。

- 审查输入 SHA `81c9e749e17e9984f051db09476dcfd00e04f918`。`logs/r1-coverage-log-errors.log` 的 8 个日志测试全过。与全包 profile 合并后，只取四个改动生产文件第一个测试模块前的可执行行，覆盖 630/695（90.65%），证据 `logs/r1-coverage-scoped-final.log`。本提交只追加日志故障测试。

## 独立审查及处置

审查员 `〔会话标识〕` 从 `81c9e749e17e9984f051db09476dcfd00e04f918` 审查，初次报告结论阻塞。`review_receipt.json` 与 `review_info.json` 核对直接上级、模型、独立树和默认 done,ask 通知 〔本地编号〕。`review_wait.json` 成功结束与自动 done 同 SID 同派发，按该审查 SHA 收一份 `review.md`，审查树干净。

| 项目 | 处置与复验 |
|---|---|
| B01 | 移除对普通活动输入 body 的全局 shutdown 短路，保留实际断连、handler 回收和发送业务令牌。`shutdown_drains_an_active_upload_or_releases_it_on_peer_disconnect`。真实 `/api/settings/set` 用 `Expect: 100-continue`，R0 在 SIGTERM 后尾字节之前报告 `Could not read the request body`。最终接完尾字节进入正常 `Invalid settings save request` 校验，另一次对端断开后干净退出。`logs/r0-shutdown-upload.log`、`logs/r1-shutdown-upload.log` |
| B02 | 跨依赖交接保留为阻塞待决，未用较大有限值规避。`logs/py-parser-boundaries.log`、`logs/r1-parser-boundaries.log` 和 `logs/r1-binary-deps-final.log` 留下准确的头、请求目标、trailer、extension 和真实 errno 对照。65,534/65,535/65,536 在 PY 200/200/400，在 R1 200/414/414。17,000 字节 trailer 或 extension 的差异表达见原始 detail |
| B03 | gzip 的 40 活动工作令牌后直接派发原生线程，断开时未获工位的任务可取消、已开始工作直到结束才归还令牌。HTTP shutdown tracker 仍等待取消请求持有的运行中原生 gzip 工作，与受控的升级清理一起完成后才退出。真实 TCP 在模拟 runtime 唯一共享 blocking 工位仍由其他工作持有时取得 gzip 并结束。锁定 Starlette + AnyIO 在默认 40 全占用时专用 40 开始、第 41 排队并最终 41/41 解压，`logs/py-gzip-isolated-workers.log` |
| B04 | 去掉 preflight 和 maintenance readiness 的固定期限，保留作用域令牌、发布顺序和 worker 监督，成功晚到仍成功。测试等待确实跨过旧 5s，真实错误不发布。关闭途中 assembly 的 grace 只作诊断，不改真实退出原因。测试受控迟到 assembly 仍于 SIGTERM 后完成、唯一实例锁即刻前后行为正确 |
| B05 | 生产者入队前准备时间戳和字节，锁只含 FIFO、容量/关闭和丢弃数，不含时区查询、任意长度复制或 console level 读锁。消费线程转回本地生产时点，容量、跨午夜及日志关闭语义保持 |
| B06 | 日志 worker 在仍可写的日文件记一次原始直报线程初始化错误。`console_thread_start_failure_has_a_daily_diagnostic` 注入真实错误形状，断言具体原因只有一条并继续写入后续两条。常规 BrokenPipe 和日目录失败已有回归 |
| S01 | 先压完成首帧再交 HTTP headers。真实 TCP 持有 40 个令牌且业务已供首块时读不到头，开放 gzip 后完整 chunked 响应。注入工作派发错误，首帧失败为真实 500，已提交头后的错误结束失败 body。已验协商、解压、长度和流 |
| S02 | 合流负责真实 session handler 在 529 响应仍在途时的 ACK、Ask 反馈、interrupt、事件及持久化。B-http 的真实 TCP 阈值实验与独立 session ACK/持久化用例都保留，两个条件合并的场景归 session/runtime 合流 |

最终交付 `be3ad471689fcb12fce9c98c9783096e15a35509`。审查前 2 个提交和本次审后修复串行，工作树干净。审查树仍固定于 `81c9e749e17e9984f051db09476dcfd00e04f918`。

## 最终复验

- 最终提交的 `cargo fmt --all --check`、`git diff --check`、注释预算、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings` 和 `cargo build --offline --locked --bin wing-gateway` 通过，见 `logs/delivery-verify.log`。目录仅含独占树实现、对应测试及 D 中核验设施。最终工作树干净。
- 最终平台定向 `cargo test --offline --locked -p wing-gateway --lib platform:: -- --test-threads=4 --nocapture` 插桩 87 项全过，含 529 在途响应、后续 11 handler、独立 gzip、关闭上传、依赖池饱和、启动跨旧期限、日志出错和 WS 升级 join。`logs/delivery-platform-coverage-tests.log`。最终二进制 4 项通过、doc tests 退出 0，见 `logs/delivery-bin-tests.log`、`logs/delivery-doc-tests.log`。真实二进制的晚到上传及 peer 断开再次通过 `logs/delivery-shutdown-upload.log`。
- 最终整包库套件 946 passed、2 failed。`services/ops/tests.rs:2024` 的 usage 空闲响应回收断言走纯服务 Router，R0 在相同断言也可复现。最终 SHA 定向该用例通过（5.94s）。`storage/tests.rs:1668` 的并发归档/恢复用例在整包触发原 30 秒 timeout，R0 非插桩单独跑 27.02s 通过，最终 SHA 单独跑 20.00s 通过。两处在 R0 到交付 SHA 的 diff 无源码改动，整包红灯保留在记录中。证据 `logs/delivery-verify.log`、`logs/r0-usage-control.log`、`logs/final-usage-control.log`、`logs/r0-storage-control.log`、`logs/delivery-storage-control.log`。
- 先运行审后全包插桩，再运行最终二进制的 87 项平台插桩，合并 `.profraw` 并用最终产物的 coverage map 汇总。项目区行覆盖 94.67%，变更生产可执行行 334/367 即 91.01%。既有归档测试在前一轮全包插桩也触发 30 秒 timeout，证据 `logs/post-review-coverage-tests.log`。统计命令和校验见 `isolated/coverage-delivery/report`、`isolated/changed-coverage.py`、`logs/delivery-cov-report.log`、`logs/delivery-cov-changed-lines.log`。
- 余下风险。活跃请求或 WS 子任务无法结清时会推迟优雅关闭。原生 gzip 线程按工作创建，存在合流压测需要量化的线程启动成本，活动工作上限是 PY 的 40。Hyper/http 的解析限制及真实 session ACK 与旧阈值占用组合验证留给依赖与 session 合流。此次无二审。
