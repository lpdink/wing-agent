> 来源 `T/B/correctness/review.md`，原件第 1–92 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 组整体独立正确性审查

**结论：需返修。** 审查 `a97bd697550c1f79ef5fb9ee933c834252755772..3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，唯一 Python 基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。合并提交树与第二父 `eabee25435bb34c9b5a918cda8594ac70707ecfa` 的 `git diff` 为空，故该父提交的交付验证可用于相同源码。下文 Rust 路径相对于 `crates/wing-gateway/src/`，PY 路径相对于该基线的 `libs/core/wing/`，日志路径相对于任务根。原始反例仍适用于 B-only 树。

## B · 阻塞

### B1 · 同一 WS 实例重订期间一次 live 发布可送两次

- `session/owner/mod.rs:1369–1410` 在首批投影和编码之前先注册新成员，`session/owner/stream.rs:308–358` 将同一次发布交给两名匹配成员。A 的旧 feed 仍活跃，E 经 `platform/ws/registry.rs:732–738` 入 FIFO 并送出。B 的首批编码完成，`registry.rs:270–297` 安装新 feed，已排在新 feed 内的 E 又入一次。HTTP 的 `session/http/routes.rs:253–268` 及 `binding.rs:195–250` 封住过时提交和旧代次，缺少跨流的出版身份。`replay.rs:25–48` 只处理特定回放尾消息，对普通 `text` 无法去重。PY `event_bus.py:178–208,232–246` 每对 client/SID 只有一条路由，`runtime.py:707–737` 在无挂起区间安装路由并发首批。
- `B/join/logs/rework-owner-overlap-final.log:1–2` 记录一次 Provider 请求对应首批前后各一个完全相同、无 UUID 的 `text`。旧白名单仅 `done` 时为前零后一。`rework-owner-overlap-expected-once.log` 的断言如实失败。两例一起排除了按内容判等和整段丢弃新 feed 积压的修法。
- **归属 C+B，置信度高（实测与代码一致）。** C 提供单次发布身份或等价的有序切点，B 在精确连接实例及同一出站顺序中完成交接。只有同一实例已成功入 FIFO 的同一出版才可抑制。用冻结 `probe/overlap.py --expect-once` 验证两种白名单，并确认后续合法出版、回放前缀和重连均完整。

### B2 · 真实 owner 仍在 B 传输之前拒绝合法历史与投影

- `session/owner/mod.rs:207–215,1380–1389` 与 `session/owner/operations.rs:403–447` 先取得进程范围 128 MiB 投影预留，再进入带槽位的投影。另有 `session/owner/projection.rs:585–688,751–766` 的来源、`/get` 及 replay 大小检查和 refresh 工位、驻留预留。`session/http/mod.rs:14` 继续暴露 `budget`，`session/http/budget.rs:8–12,55–63` 的 16/64/96/160 MiB 被 owner 在生产链调用。owner stream 的 `session/owner/stream.rs:214–293,339–355` 也可先按条数或驻留字节使 feed Lagged，列表会 reset、会话流会关。PY `gateway/routes/session.py:660–665` 读取完整历史，`runtime.py:1231–1261` 生成首批后才按 `gateway/server.py:657–688` 的单连接线帧字节准入，`gateway/session_list.py:139–173` 用保序去重字典接收失效通知。
- `B/join/logs/delivery-native-projection.log:1–3` 的 68,162,803 B 合成冷历史在真实 owner `/get` 及 replay 均回 503 `session projection capacity is exhausted`。同树使用合成 owner 的 65 MiB TCP/WS 通过只能证明 B HTTP 和 writer 后半链。C 的 128 MiB 与 B 出站 128 MiB 的对象、单位和持有期不同。
- **归属 C，B/总合流清理 `http::budget`，置信度高。** 删除无 PY 依据的 owner 投影预留、读/流容量拒绝及计量相关锁职责，保留快照 pin、历史一致性、取消、真实落盘及顺序。以真实 owner 完整复验 65 MiB `/get`、初始 replay 和 refresh，另用卡住的不同 SID 投影以及同 SID 的发布与列表更新验证仍完整推进。已知的 owner 请求、控制、Aside 和 history/open 限制仍须 C 逐项对照，不能从 B TCP 结果推断已消失。

### B3 · 慢 WS 把已经成功的 Aside 变为 HTTP 504，重订还可提前失败

- `session/owner/stream.rs:395–444` 为活动订阅选接收实例，套 2 秒 fence 并以旧成员取消作为失败。`session/owner/operations.rs:2601–2622` 用该结果覆盖已经成功的领域结果。`platform/ws/delivery.rs:48–76` 按调用方截止结算实际写回执，`platform/ws/connection.rs:435–455` 的每帧 60 秒属于另一层。A 的大帧在慢 socket 上待写，B 的同 SID 健康 socket 已收到 `aside_done`，HTTP 仍报错。另一个可达次序是旧订阅被选中后重订，再由旧 token 使 fence 返回 Unavailable。PY `agent/aside.py:333–360` 先发布再返回权威答案，`gateway/server.py:690–715` 另行发送。
- `B/join/logs/rework-runtime-tcp.log:6–9` 在真实 writer 已 poll pending 后确认 12,587,241 B，健康同 SID WS 收到成功终态，慢端仍阻塞时 HTTP 在 2.003 秒回 504。用例还覆盖慢实例失效与同名替换。它把 owner 的 2 秒与 WS 的 60 秒分开测到了。
- **归属 C，B 保留传输真实错误与顺序，置信度高。** 将 HTTP 答案从传输结算解耦，保留实际业务错误、中断、请求 ID 和 WS 发布失败可见性。重跑 529 在途响应组合与确定性重订、断连交错，确认 HTTP 答案、快端终态、慢端结束及磁盘状态。

### B4 · 生产 HTTP 仍受依赖的头组、请求目标及 chunk 元数据限制

- `platform/http.rs:134–137` 只关闭读头时限。锁定 `hyper 1.13.0` 的 `proto/h1/role.rs:31,162–176` 与 `io.rs:23,473` 仍是 100 个头和 417,792 B 读缓冲，`decode.rs` 还有 trailer 和累计 chunk extension 边界。`http 1.5.0` 的 `uri/mod.rs:145,296` 上限 65,534 B。锁定 Uvicorn 0.55.0 实际走 httptools 0.9.0。`B/http/logs/py-parser-boundaries.log`、`r1-binary-deps-final.log` 和 `r1-parser-boundaries.log` 记录 150 头与 425,984 B 头为 PY 200 / Rust 431，target 65,534/65,535/65,536 为 200/200/400 对 200/414/414。17,000 B trailer 或 extension 在 PY 已到业务验证，在 Rust 仍在读体失败。独立真实 EMFILE 对照同为退出码 1，属于 OS 行为。
- **归属依赖接线，B ingress 验收，置信度高。** 保持 PY 的请求目标边界及错误形状，处理 Hyper/http 对其余合法输入的限制。保留正常 HTTP 解析、流控、pipelining、升级、错误与 OS 失败，并以相同合法输入复测。另有锁定 `tungstenite 0.30.0` 的依赖待决，见 S4。

### B5 · Session HTTP 绕开了 PY 全文整数转换限制

- `session/http/wire.rs:259–284` 只对 JSON 头、空体分流。`session/http/dto/validation.rs:20–28,134–149` 将整个对象和每个值读成 `RawValue`，已知字段才转换。正常 `/api/session/send` 的 `session_id`、`request_id`、`content` 外附一个未知整数字段，4301 位值可跳过并继续到 `routes.rs:102–116` 的 `post`。PY 由 Starlette 1.10.0 `requests.py:264–269` 把整个 body 交给 `json.loads`，CPython 在 DTO 忽略未知字段之前失败。FastAPI 0.165.0 `routing.py:471–516` 的普通解析异常返回 400。WS 已经通过 `platform/ws/wire.rs:450–465,545–585` 保存了此 PY 默认，HTTP 未调用对应逻辑。
- 只读调用锁定 CPython 3.12.13 的 `json.loads` 复验，4300 位解码成功、4301 位抛 `ValueError`。Rust 可达性为源码推导，原始 HTTP 测试覆盖大请求、缺 Content-Type 和大量校验错误，未覆盖这个分支。顺带核对到 CPython 可解析 UTF-16 JSON bytes，Rust `from_slice` 路径需要同输入对比。
- **归属 B，置信度高（PY 复验、Rust 静态）。** 在 DTO 投影之前保留 Python 整数转换语义，沿用现有解析错误形状。用真实 HTTP 测试两侧边界、未知嵌套值、负号和小数/指数区分，并断言 4301 位时 owner 零调用。补核对 PY 支持的 JSON 字符编码。

## S · 建议

### S1 · 共享阻塞调度仍可能延误健康连接，WS 等待者丢弃时作业继续排队

- `main.rs:58–61` 使用 Tokio 1.54.1 默认池。`session/http/wire.rs:287–295` 的解析、普通编码、首批及 refresh 与 `platform/ws/connection.rs:489–497,628–636` 的工具编码和入站解码共享池。gzip 已在 `platform/gzip.rs:39–65` 使用独立原生执行，原始测试只证明这个分支。`platform/ws/wire.rs:221–230` 的 `block_in_place` 也依赖共享池移交 scheduler core。Tokio `runtime/builder.rs:324,2194–2196` 与 `scheduler/multi_thread/worker.rs:473–506` 表明默认容量为 512 加 scheduler 工位，移交通过同池 `spawn_blocking`。共享池工作线程已全部占用且活跃调度 core 都进入长编码时，健康任务要等任一既有作业或编码返回，`connection.rs:155–162` 同一任务的读、写、心跳也随同步编码暂停。PY gzip 的专用 40 与 AnyIO 默认和 asyncio executor 是不同作用域，未见这条跨域接线。
- `write_tool` 发生取消时丢 `JoinHandle` 会分离尚未启动的闭包，`application` 等解码结束才看取消。两个闭包都持 upgrade/process tracker。在受控共享池阻塞期间断开，已无调用者的排队工作仍可推迟升级任务与进程结束。HTTP 的 `AbortOnDropHandle` 已区分排队与已开始工作。
- **归属 B 的 WS 调用与执行器归属，置信度高（依赖与代码），默认负载幅度未实测。** 将长工作从持有同 socket 驱动的 poll 移出，保留单 feed 顺序和绑定提交次序，并让已取消的排队工作撤销。已开始的工作按原生命期收尾。门控混合 C/D 阻塞、B 大编码、健康 HTTP/WS 和断连，查生产装配的任务进度及正当 shutdown join。无需扩大池或引入产品并发策略。

### S2 · 工具取消可能在新帧写入之前误关整条连接

- `platform/ws/connection.rs:506–537,584–595`，任务通过 `active(receipt)` 后，独立的 HTTP/owner 取消可在第一次 poll `sink.send` 之前到达。`select!` 的取消分支优先，随后仍 `gate.finish(false)`、`client.stop(SEND_FAILED)`。同连接健康的会话与其他工具调用因此一起被断开。PY `gateway/remote_tools.py:174–216` 在获得单 host 锁后检查 deadline，未发请求超时只结算该调用；socket 背压由传输处理。Rust `Writer::frame` 在 `connection.rs:435–455` 已区分写 future 是否被 poll。
- **归属 B，置信度高（静态交错）。** 未 poll 的发送应只结算相应 receipt。可能已有部分写入的路径仍封闭底层，避免控制帧或 Close 刷出取消的发送。给两分支加同一 TCP 实例上的门控用例，第一种验证下一条工具/事件仍进，第二种验证部分帧未刷出。D 后续核对 `tools/host/remote.rs:534,666` 包装错误时具体 source 的保留。

### S3 · 清洁回收的 Close echo 并未等待到实际确认

- `platform/ws/connection.rs:122–139` 在 1013 已写出后仅调用一次 `stream.next()`。锁定 tungstenite `protocol/mod.rs:664–676,680–703,745–748` 在 `ClosedByUs` 仍可返回先到的 Ping/Pong 或应用消息。A 已发普通帧并稍后才看到 server Close，B 的回收 reader 先读到普通帧即退出，合法 echo 随后的进程可见时点提前。若已有未取出的 `QueuedRead`，`platform/ws/io.rs:103–124,276–286` 还可能将 echo 的 socket 读停到应用释放。PY Uvicorn `websockets_sansio_impl.py:285–291,371–378,516–528` 关闭后丢弃应用消息、恢复 transport reads，并在 echo 或既有期限结束。`platform/ws/tests.rs:2778–2809` 只测第一条就是 echo 的路径。
- **归属 B，置信度高（协议与静态交错）。** 在已有回收握手期限内等待真正 Close/连接结束，其间停派发应用消息并恢复 transport 读。实测在 echo 前有普通帧或 Pong，以及读流原已暂停的情况。保持旧实例先注销与新实例独立。

### S4 · WS 依赖、客户端和 D 的剩余边界需分别验收

- `platform/ws/mod.rs:240–268` 及锁定 tungstenite `protocol/mod.rs:610–618,680–708` 每物理帧先走固定 16 MiB，续帧的剩余额度在取到 payload 后才检查。锁定 Python `websockets 17.4` Sans-I/O 按剩余消息预算读帧，`B/ws/py-check-rework.log` 证实恰 16 MiB 上界和 +1 的 1009。PY 默认也协商 `permessage-deflate`，当前 Rust handshake/WS 库无扩展。**归属传输依赖，置信度高。** 以锁定客户端核验早期长度拒绝和协商，入站 16 MiB 与应用出站 8/16 MiB 各自维持。
- 客户端 `crates/wing/src/gateway/chunk.rs:36–44,182–190` 仍具有 64 MiB 重组窗口、1024 与既有进展期限。65 MiB raw TCP/WS 验收通过后，现有客户端仍可能在重组时报错。**归属客户端边界/总合流，置信度高。** 按任务保留客户端，原生端到端验收报告记录实际表现，避免在服务端引入客户端上限。
- `platform/http.rs:73–77` 移除了默认 Axum body 上限，D 仍通过 `config/routes.rs:49,70`、`tools/terminal/routes.rs:49`、`services/wake/routes.rs:37` 的内层 `DefaultBodyLimit` 生效。`services/ops/audit.rs:27–29,152` 有独立 16 KiB fact 上限，需与 PY `audit/writer.py:15–18,66–150` 的 4096 含在途、128/50ms 批和实际 flush 分开验收。工具 schema 注册限制在 `tools/host/remote.rs:26,251`。Provider 默认/显式/null 走 `provider/transport.rs:132–138`，其额外响应/流体限制另见同文件 34–36、968–976、1022–1073。**归属 D，置信度高（调用真实），D 合并行为待验。** 用原生 Router 真实到达对应 owner，按 PY 的请求、记录或连接单位分别验证，保留实际错误、鉴权与领域截止时间。

### S5 · 日志初始化真错可以吞掉已有启动错误

- `platform/gateway.rs:63–69` 的启动失败经过 `platform/logging.rs:107–122`，当 `thread::Builder::spawn` 返回 OS 错误，Console 的 `OnceLock` 保存 Err，`ConsoleWriter(None)` 仍返回写入成功，flush 也无错误。若错误发生在 `assemble` 安装日文件之前，启动虽然返回失败退出码，原诊断和日志线程失败原因均无输出。两个日志线程均启动失败时 fallback 同样无诊断。现有 `console_thread_start_failure_has_a_daily_diagnostic` 只在日文件 worker 启动成功的分支验证。
- **归属 B，置信度高（静态真错分支）。** 在二进制运行边界保留现有 `StartupError` 和诊断派发失败的可见结果，日文件健在继续记录单路失败。用故障注入验证启动安装前失败和两路失败，保留正常运行的异步记录及 PY 日志队列语义。

### S6 · 未改 POSIX 路径仍有按记录大小及显示长度的限制

- `platform/startup.rs:348–355,418–437` 用于 `--check-cutback` (`main.rs:30–35`) 和独立 `PlatformBoot` 的 `~user` 路径解析。在 NSS 仍返回 ERANGE 时因 1 MiB 停止，超过该缓冲的合法账号记录（例如大 GECOS、短 home）也会失败。PY `config/loader.py:24–45` 的 `Path.expanduser` 沿 OS 账号查找，无这一层。原生启动实际由 `config/mod.rs:199–215` 走 D 的 `config/input.rs:160–182`，独有 64 KiB 一次性缓冲。`platform/instance.rs:292–295` 的 holder 文件 64 KiB 读限有 PY `gateway/instance_lock.py:58–59,88–94,226–233` 依据，应保留。`instance.rs:329–353` 又把 host 和版本截到 200 字符，PY `instance_lock.py:109–117` 会完整识别已有 holder。两个合成 holder 的 host 可以在 200 字符前一致、之后不同，诊断失去区别。
- **归属 B 平台和 D 原生启动，置信度中高（静态、NSS 未实测）。** 按真实账号接口区分缓冲不足与最终 OS 错误，保留进程锁、记录读取 64 KiB 和控制字符清理。用合成 NSS 返回及持锁 fixture 验证，避免使用机器的真实账号数据。

## N · 验证口径

- `B/join/logs/rework-coverage-production-only.log` 的 6,217/6,855 行（90.69%）为 B **库**生产可执行行，包含目前仍被 C 调用的 `session/http/budget.rs`（118/124）。`platform/gateway.rs` 为 202/345，`platform/startup.rs` 为 547/650，汇总不能证明每条 lifecycle 路径已测到。`main.rs:58–84` 另由四个二进制测试验证退出、SIGTERM、启动和 cutback。重新合流后按最终源码口径重算，区分可执行文件和库的验证。

## 已验证与验收边界

- 本轮实际执行 `git rev-parse HEAD`、`git show -s HEAD`、`git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD`、`git diff eabee25435bb34c9b5a918cda8594ac70707ecfa HEAD --stat`、`git --no-optional-locks status --porcelain`，SHA/双父如上，diff 检查通过，第二父同树，审查树干净。逐项对照四域 `decisions.md`、`handoff.md` 和原始日志。只读 Python JSON 探针使用 `env -i .../cpython-3.12.13-linux-x86_64-gnu/bin/python3.12 -I -B`，未打开网络或真实数据。Cargo 或 TCP 复跑需要独立写入测试产物，本轮按唯一写入要求仅核读执行者的原始证据。
- 实施者最终同树证据 `B/join/logs/rework-stable-{lib,bin,doc}.log` 与 `.exit` 为 985/985、4/4、doc 成功，构建、Clippy、fmt、注释、diff 通过。Clippy 的三个 manifest unused-dependency 诊断有原始记录。先前使用会被 Cargo 替换的测试工件造成 terminal ENOENT，最终稳定工件复跑已覆盖。HTTP 支线曾有整包 946 通过、2 失败，原记录保留，早期对照和最终整包应按各自 SHA 解读。
- HTTP R0 `B/http/logs/r0-default-tcp.log:6` 证实 480 data / 8 feedback / 528 socket 拒绝或等待。最终平台门控实验在先前 529 响应尚未释放时已进入 11 独立 handler、health 和 gzip，真实 owner 混载完成普通 ACK、70 KiB 正确 Ask waiter、错误 waiter 400、interrupt 和 18 条历史确认。慢读之间进展、活动上传收到 SIGTERM 后等待尾部或释放、实际 errno、升级唯一归属与实例锁复取有独立验证。五秒 HTTP keep-alive 只在完成响应后由 `platform/http.rs:210–266` 启动，已装配 worker 的两个旧五秒硬期限已撤除，`startup.rs:741–751,889–904` 的五秒只报告仍在清理。真实 Wake/Audit/Memory 慢就绪、失败和唯一收口仍需与 C/D 合流注入，现有 readiness unit test 与常规启动证据不足以代替。
- WS R0 `B/ws/r0-thresholds.log` 验证第 257 个连接和第 32 个额外输入的旧拒绝。`py-check-rework.log` 确认 PY 的 257 连接、同连接 34 条/36 MiB 输入、精确 16 MiB 和 +1、精确 134,217,728 B 及独立 1025 队列项。当前 `platform/ws/queue.rs:155–200` 在 `registry.rs:709–729` 的每实例状态锁中计实际文本帧字节，`connection.rs:308–331` 写完或放弃才释放。生产默认 TCP 精确等于 / +1 测试及另一个清洁 1013 echo 测试分别证明实际计费与回收。B-only 合流补测初始批次大于 128 MiB 的 HTTP 200、WS 1013、下一次旧身份 400，匹配 `B/join/logs/python-replay-attempt-3.log`。计费与拓扑正确，部分帧已写出时断开以防后续 flush 误提交，清洁 Close 的交错见 S3。
- `platform/ws/wire.rs:24–25,250–330` 按编码后的字节与分片信封开销应用 8 MiB 软边界，`platform/ws/connection.rs:388–425,435–455` 以 16 MiB 单帧兜底，异常超限事件帧记录告警、其余帧继续。`session/http/list.rs:478–526` 在标准列表 delta 先做紧凑 ASCII 8 MiB 递归拆分。hello 与工具直写经过独立分支，测试覆盖大于 16 MiB 的工具直写及实际回执。三种边界分别对应 PY `gateway/frames.py:35–39,171–222`、`gateway/server.py:803–855`、`gateway/session_list.py:215–253`、`gateway/remote_tools.py:174–197`，另有接收端自身协议限制。
- 会话 HTTP 在旧门槛之上的入场、17 MiB 列表、65 MiB replay/refresh、成对回放去重与后继有序，由正常 HTTP adapter 配合真实 TCP/WS 和合成 owner 覆盖。八个合流定向测试在 `B/join/logs/rework-session-final.log` 通过。旧 refresh 已运行、HTTP 单独断开、WS 实例物理退出后同名替换、shutdown 先于提交均有精确门控。列表 25 ms、八个不同 SID、快照切点、代际和 reload 互斥，以及有效拆分前缀后的下一序号 reset 均有代码和测例对应。真实 owner 的重叠与上游边界见 B1–B3。
- 保留同步的依据包括实例 flock 阻止双写，`UpgradeOwner` 完整移交防止锁早释，连接实例/注册和关闭提交共序，`binding.rs` 的 canonical fence 阻止更早未知 alias 在后一次退订后复活，列表 reset 与 bind 共同水位，以及 ACK 前缀先入 writer FIFO。日志 4096 条/末 64 warning reserve、半满恢复报告与七自然日，gzip 40 个实际工作/128 KiB 卸载线、启动 FD 地板、2048 OS backlog、归档 256 文件/256 MiB，均可从 PY 或锁定实际依赖找到相应对象和持有期。D 的业务限额与 C 的磁盘/owner 不变量继续按各自真实调用裁决。

**置信度：** 对已实测的合流反例、B 入口容量移除与 PY 保留边界为高。并发时间安排与个别依赖边界的新增发现为源码级证据，需后续按上述受控交错复验。阻塞收口需要 B、C/B 接缝、依赖归属共同完成，D 的剩余生产路径与现有客户端兼容性仍为独立待决。
