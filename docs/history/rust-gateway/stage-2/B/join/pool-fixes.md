> 来源 `T/B/join/pool-fixes.md`，原件第 1–40 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 活跃编解码与共享阻塞池返修

正确性 S1、架构 S5。执行树 `〔本地路径〕`，父起点 `84b6d48b98ae9bb66d3f1644602013febe0281fe`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。最终产品 SHA `26ead0c9c9b80b81e96042e8516948ade7391076`，验证设施 Git `4b814e05880833bcf52ed654e3a283ec4ec34c22`。旧 `group/pool-fixed-mixed.log` 中的 512 个真实默认工位为本步入口反例。无重新派发或复审。

## 处置依据

- PY 的 `gateway/routes/ws.py` 在该连接请求循环解码全文 JSON，`gateway/routes/session.py` 由 FastAPI/Starlette 解析和编码常规会话 HTTP。锁定 ASGI 请求路径没有 Rust 这一层 B HTTP、B WS 和其它内部工作的 512 个通用阻塞工位。另有 PY 对特定路径的既有 `asyncio.to_thread`、AnyIO 和专用 gzip 40，生命周期与当前 B 活跃编解码不同。
- `platform/blocking.rs` 直接用原生 `thread::Builder` 交一个实际作业给 OS，每个工作持有自己的输入。HTTP `wire::offload` 覆盖收体汇集、解码及较大响应编码，包括列表、列表增量、首次和刷新回放。WS `connection::Cpu` 覆盖实际输入、feed、普通错误和工具直写编码。回放 prepare 在原生工作中直接编码首批。这些路径没有额外线程工位、软件队列、信号量、资源预算或批次策略，也没有在 Tokio 异步请求 worker 上执行这些重计算。
- 保留每连接顺序、代次、逐连接待发字节与实际写回执。原来的每作业移交锁仍只决定等待者或线程唯一占有输入。线程取之前取消可回收输入和 tracker，线程已取得输入则自行完成，tracker 随线程持有直至结果返还或丢弃。HTTP 请求 extension 与现有 WS upgrades/gzip 一起由 `serve_with_shutdown` 的后台 tracker 收尾。连接和请求 Future 即使已析构，正在执行的原生作业及结果处置仍有 owner。真实 WS 和 HTTP 保留旧公开错误形状，实际线程创建 `io::Error` 随诊断保留。测试 gate 固定线程开始前、开始后及已放弃结果正在析构三个状态。

## 原始实测

| 场景 | 结果及原始记录 |
|---|---|
| 组基线 `84b6d48b`，真实 TCP | `wire-pool/base-final.log`。16 调度 worker 的生产缺省运行时中，256 个 `/api/session/send` HTTP 和 256 个 WS 读的真实解码闭包都在门内，随后提交的 HTTP、WS、feed、工具作业均等到释放才完成。释放后全部 256 条 HTTP 校验回包、256 条 WS 错误回包相关性相符。 |
| 最终 SHA，前 512 个 B 作业保持运行 | `wire-pool/delivered-native.log`。同形 256 HTTP 与 256 WS 真实工作仍持有时，独立 HTTP 按真实 422 校验，独立 WS 输入得到正确 `request_id` 及 400，假 Provider 驱动的实际 C 会话 live 文本由 B writer 送达，真实工具编码和写回执完成。开闸后 256 条 HTTP 完整错误 JSON 与 256 条 WS 错误相关性核对。另一个已进入 worker 的 6 MiB HTTP 输入在仅关闭 HTTP 后仍由该 worker 持有，B 取消后释放纯工作，未把 POST 交给 C。 |
| 真实默认 Tokio 池满 | `wire-pool/delivered-shared.log`。在 `#[tokio::main]` 原入口通过实际 `spawn_blocking` 占满 512 个工位并得到全部启动信号。独立 HTTP/WS 解码、实际 owner feed、真实工具编码及写回执均在释放前完成。未调整 `max_blocking_threads` 或 runtime 属性。 |
| 实际关停、取消和结果析构 | `wire-pool/delivered-shutdown.log`。普通 HTTP 已断开且 WS 已完成 1001 关停，运行中的 HTTP codec 独自保有进程实例锁。释放 codec 后进程退出 0 并可重新取得锁。库回归对线程取得输入之前的 WS decode 和 tool 取消、已运行的 WS 工件、只断 HTTP、新订阅提交、关停先于初始提交和取消后结果析构逐项覆盖。 |
| 真实 OS 派发错误 | `wire-pool/delivered-fault.log` 与 `logs/delivered-wire-dispatch-fault-gateway.log`。对真实产品二进制的 `pthread_create` wire 调用点注入 EAGAIN，HTTP 500、WS 1011、OS errno 11 原因可查，独立 health、握手和 Pong 仍通。既有 panic 返回的内部工作错误也有定向回归。 |
| 生产装配 529 HTTP/WS 混载 | `wire-pool/delivered-529.log`。529 个真实响应仍待尾块时，普通 send 及 request ID、Ask 工具答复和错误 waiter 400、interrupt、18 条 `history.jsonl`、新实例和冷回放均通过。全部 529 尾块可读。逐连接 128 MiB、至少 257 条 WS、65 MiB 受控 owner 首次及刷新全帧和后继、同一连接重订及真正关闭维持整包 TCP 断言。 |
| Stock 吞吐抽样 | `wire-pool/throughput-base.log` 与 `wire-pool/delivered-throughput.log`。各四批 256 个真实小 HTTP 校验请求，带连接建立首批分别 66 ms、60 ms，三批热连接分别 14/11/12 ms、13/12/12 ms。样本只说明该隔离场景，没有把原生线程创建开销推断为所有负载的吞吐。 |

## 最窄接缝交接

- 活跃 B HTTP/WS 已独立完成，C/D 自有阻塞作业和没有 B 请求时的单次启动装配使用原执行器。唯一相关同步 B 发布残留为 `platform/ws/registry.rs::EventSink::publish` → `wire::event_frames`。生产 D `config/settings/mod.rs::set/publish` 调 `RuntimeServices.events`，同步返回的真实准入错误被用于 settings HTTP `warnings`，含每连接真实丢失、积压与脱离。不能在 B 单方异步分离后假报发布成功，也不能让调用者占住 Tokio worker 同步等另一线程。`wire-pool/sync-settings.log` 在实际 D `/api/settings/set` 走到该发布编解码时按精确 gate 暂停，健康端成功而 settings HTTP 收据确实待定。开闸后真实 `settings_changed` 与 HTTP 收据有同一已提交 fingerprint。若总合流要把这条同步接缝移出 Tokio 核移交，需协同 D 调用者把同一准入结果纳入其异步收据，保持变更顺序、真正错误和连接计费。此 gate 的等待不作为生产 settings payload 的持续 CPU 时长证据。
- C/B 重叠仍有 `wire-pool/delivered-overlap.log` 原样实证。原组收到的旧独有发布、C 原生投影、Aside HTTP writer fence 及传输依赖归属见 `group-fixes.md`。最终 529 对照中的 Aside 仍 2.004s、504，健康端及同名新实例正常，这是同一 C 待决。

## 可复验命令

`D=T/B/join`。原树运行 `"$D/probe/wire-pool-export.sh" base 84b6d48b98ae9bb66d3f1644602013febe0281fe`、`"$D/probe/wire-pool-export.sh" delivered 26ead0c9c9b80b81e96042e8516948ade7391076`、`"$D/probe/wire-pool-export.sh" sync-settings 26ead0c9c9b80b81e96042e8516948ade7391076`。用 `"$D/isolated.sh" env PYTHONPATH="$PWD/libs/wing-probe:$PWD/libs/wing-sdk" <锁定-CPython-3.12.13> -B <probe> <对应二进制> [mode]`。各 export 只加观察门、合成响应和释放信号。真实 runtime builder、功能入口和依赖锁定一致。独立 user/PID/net/proc、loopback、独立 HOME/WING_HOME/TMPDIR、随机端口、cargo jobs 2。真实数据、在用网关和编排环境均独立于测试。

- `probe/wire_pool.py` 的 `base` 对照与最终 `native`、`shared`、`shutdown` 及 stock `throughput`。`probe/wire_sync_settings.py` 对应 sync-settings 导出。`probe/runtime_tcp.py ... r1`、`probe/overlap.py` 对应最终导出。`JOIN_LOG_PREFIX` 分隔网关原始日志。
- Stock 用 `cargo build --offline --locked --bin wing-gateway --message-format=json` 并复制报告的 executable。`cc -Wall -Wextra -Werror -shared -fPIC -o "$D/wire-pool/wire-fault.so" "$D/probe/wire_fault.c" -ldl`。`probe/wire_fault.py <stock-executable> <wire-fault.so>` 用调用点地址限定真实故障注入范围。
- `probe/stable-tests.sh wire-pool-delivered`、`probe/coverage.sh wire-pool-delivered`、`probe/group-main-coverage.sh wire-pool`。静态 `cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`cargo fmt --all --check`、`git diff --check 84b6d48b..HEAD`、`python3 -B scripts/ci/comment_budget.py`。原始记录 `wire-pool/` 和 `logs/wire-pool-delivered-*`。

## 最终验证结果

- 最终 SHA 库 **1001/1001**、入口 **4/4**、doc 成功，`logs/wire-pool-delivered-{lib,bin,doc}.log`，`logs/wire-pool-delivered-tests.exit` 为 `0 0 0`。
- 插桩库 **1001/1001**，B 库生产可执行行 **6471/7134（90.71%）**，`logs/wire-pool-delivered-coverage.log`。独立 `main.rs` 插桩入口 **4/4**，**54/55（98.18%）**，`wire-pool/delivered-main-coverage.log`、`wire-pool/main-coverage-tests.log`。
- 锁定构建、Clippy、格式、注释预算及差异检查均通过，`wire-pool/delivered-*`。Clippy 的三条既有 Manifest unused-dependency 诊断仍见原始日志。产品工作树与冻结验证库已跟踪范围干净，精确变更仅在 B 独占路径。库外配置、工具、owner、客户端、Cargo 与锁文件无本步差异。
