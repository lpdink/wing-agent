> 来源 `T/B/http/review.md`，原件第 1–68 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-http 独立正确性审查

审查 `a97bd697550c1f79ef5fb9ee933c834252755772` 到 `81c9e749e17e9984f051db09476dcfd00e04f918` 的两个实际提交。生产改动在 `b6adb5cc9a9e91d7b8eaeb67a70507b5708f7ad8`，HEAD 追加两类日志写故障测试。Python 基准为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。下文 Rust 路径默认为 `crates/wing-gateway/src/`，Python 路径默认为该基准的 `libs/core/wing/`。

## 阻塞项

### [B] 01 · 本步骤 · 优雅关闭仍截断已经进入处理的普通请求体

- 位置 `platform/http.rs:183–193,331–359`、`platform/http.rs:494–535`。R0 的全路由请求体取消保留在 HEAD，新用例明确要求截断。连接已经进入 handler，Hyper 发出 `100 Continue` 后，一旦关闭令牌就绪，`ReadingBody` 会用 `ConnectionAborted` 结束尚未消费完的 body，包括 peer 仍然可以把余下内容送完的情况。Rust 真实 `/api/settings/set` 等待 `{` 后的 `}` 时收到 SIGTERM，在收到 `}` 之前就返回 `422 validation_error`，detail 为 `Could not read the request body`。
- 锁定 Uvicorn 0.55.0 `protocols/http/httptools_impl.py:347–354` 对已有未完成的 cycle 只取消继续保活，`server.py:281–326` 等待连接和任务，默认 graceful deadline 为 `None`。独立实验用同一路由、相同请求和 `100 Continue` 握手，在 PY 协议的 `shutdown()` 已返回后发送 `}`，服务器完成正常 JSON 校验，返回 `422 validation_error`、`Field required`。已启动的普通上传与真正断连在这个交错下有不同结果。
- 最小改法是将纯 HTTP 接收与进程关闭令牌分开，让已进入的普通请求从 Hyper body 读到完成或真实断连。保留 listener 停止接受、Hyper graceful shutdown、WS tracker、实际业务取消和归档/写入 fence，特别是 `/api/session/send` 的业务令牌。关闭中的路由副作用仍由既有领域 owner 控制。把当前测试改为先收到首块、关闭后仍能收尾，以及缺尾时 peer 实际断开会释放连接的两个受控断言。

### [B] 02 · 依赖接线 · 头部、URI、trailer 和 chunk extension 仍有 Rust 专属拒绝

- 位置 `platform/http.rs:136–139`，Hyper 1.13.0 `proto/h1/role.rs:30–35,162–218`、`proto/h1/io.rs:23,177–230`、`proto/h1/decode.rs:18–25,185–186,430–455`，http 1.5.0 `uri/mod.rs:145,296`、`header/map.rs:286–289,1690`。复跑同样的真实网关 GET，150 个头及 425,984 字节字段在 PY 为 200，R0 与 HEAD 均为 431。HEAD 相较 R0 已正确把监听 backlog 从 128 对齐到 2048，真实文件描述符不足仍以 OS 错误退出。
- 新的边界复测用实际完整 request-target 长度 65,534/65,535/65,536。PY 依次为 200/200/400，HEAD 为 200/414/414。`httptools` 0.9.0 `parser/url_parser.pyx:15,68–74` 明确上限 65,535。对同一个 `POST /api/settings/set` 的 chunked `{}`，附加 17,000 字节的普通 trailer 值或 17,000 字节的普通 chunk extension，PY 继续进入校验并给出与短输入相同的 `Field required`。HEAD 从短输入的 `Invalid settings save request` 变为 `Could not read the request body`。不能只比 422 状态。Hyper 的两个 16 KiB 限值独立存在，extension 按整个 body 累积。
- 这是 Cargo/锁定解析器与表示层接缝，现有 builder 无法单独完成。固定 `max_headers` 只换配额，`max_buf_size` 也会改写侧缓冲，关闭 `max_header_size` 不会解除自然读上限或 chunk extension 的独立限制。交给依赖归属，按实际收到的输入增长，并保持 PY 的 URI 边界及其状态、头部和 trailer 合法性、Upgrade 和写背压。复测跨旧阈值能进入业务，补 chunk extension 累积、trailer 和持久连接的相邻边界。HTTP 本步骤的应用入场删除、提取器默认限制删除和 backlog 修正可以保留。

### [B] 03 · 本步骤有局部修复路径，运行时检查另需合流 · gzip 的独立活动令牌仍会被共享池挡住

- 位置 `platform/gzip.rs:22–51,94–98,195–208`、`platform/startup.rs:516–519`、`main.rs:58–60`。独立验证运行实际 Starlette 1.10.0 `middleware/gzip.py:30–42,212–222`，把 40 个默认 AnyIO 令牌占住，gzip 仍在 40 个不同线程上同时运行，第 41 个等待，释放后 41 份均可解压。AnyIO 4.16.0 `_backends/_asyncio.py:2723–2744` 在接收专用 limiter 后使用默认不 abandon 的线程调用。HEAD 正确删除了额外的 16/8 入场与工作额度和满载降级，等令牌可取消，已运行压缩继续持有令牌直至返回。
- HEAD 中先取 gzip 令牌再投到所有域共享的 Tokio 池。Tokio 1.54.1 `runtime/builder.rs:324` 默认 512，`runtime/blocking/pool.rs:462–500,624–625` 对无可用工位的任务入队。若其他域的任务占完工位，单个 128 KiB gzip 已持有第一个限额，实际压缩仍未开始。当前 Rust 测试手持 gzip 令牌，无法覆盖这个交错。Python 参考的默认 AnyIO 工位用完后仍允许 gzip 开始。
- 用只供 gzip 的阻塞执行路径兑现原有的 40 个活动令牌，仍在异步 worker 外压缩，等待可取消，实际工作结束前持有令牌。该局部修复无需改 Cargo 或为其他域新增预算。全进程其他 `spawn_blocking` 的汇聚行为留合流归属核验。为该步骤补可控共享池在释放前仍被占满、独立 gzip 先开始的断言。本次未在 HEAD 实际占满 512 条线程，Rust 的可达性依据锁定源码。

### [B] 04 · 本步骤的计时点 · 两处 5 秒 readiness 仍然把慢启动变成全网关故障

- 位置 `platform/gateway.rs:57,439–444,474–518,582–591,711–750`。复跑 `timed_out_preflight_cancels_and_joins_without_opening_a_consumer`，5 秒确实触发取消并等待 owner。实际 `WakeService::prepare_start` 在 `services/wake/mod.rs:1162–1199` 等 archive 检查，五秒后会被平台取消并丢弃该 work 的结果。另一处 `services.wait_ready` 若在五秒后才成功，maintenance 会报错并可经 `background_failed` 停整台网关。真正的慢成功与真正的失败由时间归并。
- PY `gateway/app.py:104–140`、`wake/scheduler.py:64–80,121–134` 没有对应的固定 readiness 期限。Wake 实际恢复错误有日志，不能用移除等待本身来对齐。`services/mod.rs:478–502` 现已有可取消等待和真实状态检查，`platform/gateway.rs:711–750` 现已有 worker 错误、panic 和异常退出监督。两处计时器均在平台，交接没有给出必须先改变服务接口才能移除的具体交错。
- 本步骤用现有作用域取消、真实 Result 和 worker 监督替换两个墙钟失败分支，保留 preflight 成功才允许建立消费者和 RuntimeGate 才发布等先后关系。慢于旧阈值仍成功、真正故障可见、取消后等待 owner、无重复 Wake 由 B 与 Wake/Audit/Memory 归属共同验收。若某一真实 worker 没有完成或失败通知，应给出该具体路径再交依赖归属。`startup.rs:902–909` 过时只诊断后继续等待，与 readiness 分开。`startup.rs:746–755` 仅在收到 shutdown 后触发，但会把后来成功的 assembly 改成 `TimedOut`，其退出原因应随关闭生命周期另核对，不能拿它作为 readiness 的依据。

### [B] 05 · 本步骤 · 日志生产者在公共 FIFO 锁内执行时区文件操作

- 位置 `platform/logging.rs:337–365`。必要同步是同一记录队列上的入队、reserve 判定、关闭和 drop 计数。HEAD 持此锁调用 `Local::now()` 并复制任意长度记录。锁定 Chrono 0.4.45 `offset/local/unix.rs:25–34,42–63,89–103,107–120` 在各线程初始化和缓存刷新时可能调用 `symlink_metadata` 并读时区文件。一个共享 Tokio worker 停在日期查询时，其他产生日志的 worker 及消费线程的 dequeue 都会等待该 mutex。R0 的文件轮转日期计算在日志线程。R0 格式化已会在生产者用本地时钟，但在 FIFO 锁外，HEAD 额外引入了锁内日期求值。这里依据锁定源码，未做故障注入。
- PY `common/logger.py:395–411,431–439` 先记录生产者日期，再 offer 到队列，`352–391` 与 `444–455` 证明 4096 等待记录、64 warning reserve、半满报告和关闭排空。将生产时间戳带到消费者后转换本地日期，或复用 formatter 已取得的同一事件日期。将准备数据移出入队临界区，让锁仅保护真实队列状态。保留生产者跨午夜的日期语义和两路按同一记录序列输出。

### [B] 06 · 本步骤 · 直接诊断线程启动失败后丢失可写日文件的故障原因

- 位置 `platform/logging.rs:48–74,106–121,141–146,238–245,398–402`。在 `gateway logs` 已启动且日文件可写时，第二个 `gateway stderr` 线程的 `ThreadBuilder::spawn` 可因真实 OS 错误失败。`CONSOLE` 会永久保存 Err，`report` 构造的 writer 随后吞掉启动、绑定和退出直报。日文件的 `report_console_failures` 跳过 Err，只在 metrics 留一个无错误详情的计数。R0 `platform/logging.rs:239–244` 已把该启动错误写入日文件，HEAD 移除了这个有效的备用诊断。PY `common/logger.py:253–263,405–412,502–523` 由同一个 listener 提供正常两路日志，实际写错会调用 `handleError`，没有需要静默忽略的第二个线程初始化失败。
- 恢复通过仍可写的日文件报告一次具体启动错误，保持现有真实错误计数且不新增日志额度。以可注入的线程启动错误测试生产路径的备用诊断能够落盘。已有 BrokenPipe 和坏日路径测试验证的是各 sink 已启动后真的写失败，不能验证这个分支。本项为明确的代码路径和 R0 差异，未真的耗尽系统线程。

## 建议

### [S] 01 · 本步骤 · 首个流式 gzip chunk 的等待和实际失败缺少线上的断言

- `platform/gzip.rs:119–123,195–213` 在响应体内才申请首个大 chunk 的许可。Hyper `proto/h1/dispatch.rs:185–195` 可在 body pending 时 flush 已生成的头，所以可以先发 `200 Content-Encoding: gzip`，之后首个 job 才开始。Starlette `middleware/gzip.py:151–163` 首个 streaming body 压缩成功后才发 headers，失败时还可以走应用的真实错误处理。这里最有意义的新交错是首个 offload 在等待或真实失败。已有测试直接 `.oneshot()` 取得 `Response` 再等 body，未观察线上边界。
- 先对首个 chunk 做编码再交给 HTTP transport，已有 head exclusions 和后续流依旧按序。补阻塞首 chunk 时头部尚未发出、首 chunk 与中途真正编码失败各走对应路径的断言。保留编码协商、Vary、gzip 字节、trailer 和 peer 断开。未独立注入 Rust 压缩错误，时序为源码推导。

### [S] 02 · 合流验证 · 旧阈值证据止于测试 handler，真实反馈和 ACK 还需放到同一个并发场景

- `platform/http_tcp_tests.rs:48–157` 的真实 TCP 证明确切跨过 480/528，以关闭 release 门维持 529 条响应体和 11 个 handler，并验证健康、大 gzip 和所有回包。发送和控制路由是 echo gate，70 KiB 反馈也只回显，未执行 `session/http/routes.rs:77–118` 的真实 `post`/ACK 或实际 interrupt。独立补跑了既有 `session_http_send_identity_ask_and_rollback_projection` 和 `session_http_send_accepts_long_base_body_and_applies_explicit_bound`，两者通过，但未与占用跨阈值组合。PY `gateway/routes/session.py:249–277` 的反馈经过 `runtime.post` 的业务判定。
- 合流时使用真实 runtime、合成会话和假 Provider，在旧阈值占用仍存在时观察普通请求、实际控制和真实问答反馈各自进入其分支。验收 ACK 中的 request ID、反馈去向、事件顺序、历史落盘和已有错误状态。`session/http/mod.rs:69` 的显式 16 MiB 与 Wake/terminal/config 自有路由的限制仍归各域，并在真实 fallback 路径核对。保留实际媒体、审计和归档已有策略，只按各自 PY 依据核验。

## 已确认的修改

- R0 在 480 条普通请求在途时拒绝一般发送及超过 64 KiB 的反馈，8 条反馈占用时拒绝第 9 条，528 条 socket 占用时第 529 条在释放前进不了业务。HEAD 的应用层 TCP 许可、优先预留、晋升判断、压力回收、大请求和反馈分类配额均已移除。HEAD 在旧占用之上进入业务、无统一 2 MiB 提取限制、保留局部 route limit 和正常 400。`http.rs:79–114,130–159` 保留每连接 dispatcher、JoinSet 与升级转交，WS driver 和子任务完成前实例锁不可获取的回归通过。真实慢读独立推进，断开只释放对应 stream，另一条 16 MiB 全部收到，内容逐字节校验。未发现保活空闲 5 秒的既有测试失效。
- Python `common/logger.py:41–43,224–233,352–456` 支持日志 FIFO 4096、警告保留 64、半满后报告及七个自然日。Rust 已移除 1024/32 的普通日志分流、64 KiB 截断及短 drain 计时。正常日志的 Mutex/Condvar 用来维护共同 FIFO、reserve 与关闭交错，应保留。70 KiB 整行和已接收记录关闭时排空通过。平台实例锁及 WS 驱动清理同步也应保留。
- `audit/writer.py:15–18,85–102,104–150` 的 4096 含在途、128/50 ms 批处理及 5 秒读确认屏障，与启动 readiness 的计时是不同策略。支持保留各自已有语义，逐 fact 16 KiB、真实写失败及服务恢复路径由 audit 归属核验。HTTP 层删除资源拒绝没有理由改现有领域错误。

## 结论、复验与范围

**结论为阻塞。** 已实测 HTTP 应用层容量删除有效。提交前仍需处理 HTTP 关闭中断 body、平台 5 秒 readiness、日志临界区与直报真实故障，兑现 gzip 独立派发，并由依赖归属处理 Hyper/http 线上边界。各问题的可独立安全修改与跨域接缝如上。

- 执行 `git rev-parse HEAD`、`git status --porcelain=v1 --untracked-files=all`、`git log --oneline R0..HEAD`、`git show --format=fuller HEAD`、`git show --format=fuller --stat b6adb5cc`、定点 `git show` 与 `git diff`。结束检查用 `GIT_OPTIONAL_LOCKS=0 git diff --check R0..HEAD` 和 `GIT_OPTIONAL_LOCKS=0 git diff --exit-code HEAD` 均退出 0，porcelain 输出为空，最终 HEAD 仍为 `81c9e749e17e9984f051db09476dcfd00e04f918`。`cargo fmt --all --check` 通过，`python scripts/ci/comment_budget.py` 检查 1,361 个文件、违规 0。
- 使用 `T/B/http/isolated/run` 的 PID/user/network namespace 和独立临时 HOME/WING_HOME，连接均为本地 loopback 合成数据。通过 `cmp` 确认提取的 PY `uv.lock` 和 `gateway/server.py` 与基准 Git 对象逐字节相同。独立复跑 `python3.12 -B isolated/python/probe.py` 退出 0。复跑 `python -B isolated/transport.py <R0/r1-bin> <R0/R1>` 两次均退出 0，实际 backlog、头部状态、健康、无效头及 EMFILE 与上文一致。
- 用 Executor 现存、带指定测试的 R0 库产物 `2feecd065aa3da5d/out/wing_gateway-1c3cc353bcfbd0e0` 运行 `platform::http::r0_default_tcp::default_capacity_and_feedback_over_real_tcp --exact --nocapture`，1 passed，0.27 秒。用 Executor 对最终日志补丁构建的插桩库产物 `590cbd5f69b27027/out/wing_gateway-1c3cc353bcfbd0e0`，复跑 `platform::http::` 8 passed、`platform::gzip::` 2 passed、`platform::logging::` 8 passed、`timed_out_preflight_cancels_and_joins_without_opening_a_consumer` 1 passed、`session_http_send_` 2 passed。profile 只写各测试的隔离临时目录，测试结束随目录清除。以上是独立执行已有产物，未在审查树重新链接。
- 三个独立 `python3.12 -B -` 实验均经同一 wrapper，分别验证 [B] 01 的 `Expect: 100-continue`/SIGTERM/尾字节交错、[B] 02 的 65,534/65,535/65,536 request-target 及短控制/17,000 字节 trailer/extension、[B] 03 的 Starlette 40 活动/1 等待及 41/41 解压。首次 shutdown 探针错误地期待错误正文直接暴露内部关闭原因，真实响应为 `Could not read the request body`，校正断言后完成两侧对照。首次 gzip 探针遗漏构造参数 `minimum_size` 而未进入测试，改成生产值 1024 后通过。
- 另核对 Executor 原始 `B/http/logs/r1-verify-final.log` 的生产构建与 942 库测试、4 二进制测试、doc tests 通过。该全包日志在仅加测试的 HEAD 提交前。`r1-log-errors-static.log` 记录 HEAD 的 clippy 与定向日志测试通过，3 条 manifest unused-dependency 诊断为已有配置。`r1-coverage-scoped-final.log` 为四个改动生产文件合计 630/695 行，90.65%。全包插桩 `r1-coverage-final.log` 有 1 个 storage 归档用例在原 30 秒期限失败，941 项通过，独立非插桩全包通过属于另一轮结果。
- 未验证全部 512 个 Rust blocking worker 的现场饱和、真实 worker readiness 慢成功与异步失败、日志线程启动失败注入、同一并发场景内真实 runtime 的 ACK/持久化、首 chunk 压缩故障、完整合流后的 WS 和跨平台绑定。置信度高于直接复现的 TCP 阈值、请求体关闭、解析差异和 Starlette 活动令牌。Rust 共享池与日志故障范围基于锁定依赖和具体交错，跨域运行验收仍待完成。
