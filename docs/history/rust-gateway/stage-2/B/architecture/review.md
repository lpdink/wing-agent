> 来源 `T/B/architecture/review.md`，原件第 1–87 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 组独立架构审查

**审查结论为需返修。** 有 B 归属的列表线帧误拒和 JSON 校验口径偏差。整合仍受 C/B 重订重复投递、C 原生投影与 Aside HTTP、HTTP 解析依赖约束阻塞。已通过的测试和证据范围见末节。

审查树 `〔本地路径〕`。真实合并 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，范围起点 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。合并两父提交为 `e212f16510ff7af4463c3bf171876cd430964012`、`eabee25435bb34c9b5a918cda8594ac70707ecfa`。合并树和第二父提交的树均为 `9810bee5da22dcab3a722b5893db5d3b9f2346bc`，所以该父提交的交付库、二进制和覆盖率原始证据在源码层适用于受审树。下文 Rust 文件位置均以受审树为准，路径省略 `crates/wing-gateway/src/`。

## [B] 阻塞

### B1 · 列表 8 MiB 判定可以把本来能发送的一行变成 reset

- `session/http/list.rs:455–469,500–513` 把字面 DEL (`0x7f`) 计作 6 字节。实际写端 `platform/ws/wire.rs:171–188,250–262` 的紧凑模式保留 DEL 字面量，为 1 字节。锁定 PY `gateway/session_list.py:225–245` 判定的是 `model_dump_json(ensure_ascii=True)` 输出。隔离只读执行 pydantic-core 2.50.5 得到 `b'{"title":"〔本地路径〕"}'`，证实 DEL 同样占 1 字节。受审树 `platform/ws/tests.rs:2675–2695` 也明确断言 wire DEL 字面量，但其测试直接 bind 到 Registry，绕过了列表尺寸判定。
- 一条含 DEL 的 upsert 行若实际紧凑帧刚好 8 MiB，列表预检至少多算 5 字节。只有一行时 `build_deltas` 返回 `complete=false`，流在 `list.rs:440–451` 结束本代并发 reset。客户端重订后同形更新可再次触发。多行时会额外拆分，改变序号和 128 MiB 待发字节。
- **归属 B session HTTP + WS。** 让批次的长度判断与实际 WS 的紧凑序列化共享同一规则或同一编码结果，保留 8 MiB 和不可拆时的真实 reset。用完整 list HTTP→WS 路径检查正好 8 MiB、+1、DEL/BMP/非 BMP、拆分后的成功前缀及 reset 序号，并确认正常预检字节和 Outbox 实收相等。**置信度高**，Python 字面字节独立复核，Rust 结果由源码分支和现有 writer 测试证实。

### B2 · 入口拆分后的 JSON 解析没有一致保留 PY 的运行时边界

- `session/http/wire.rs:259–284` 将 `application/json` 请求交给 `session/http/dto/validation.rs:20–28,134–145`。`RawValue` 用锁定 serde_json 的 `de.rs:1102–1189,1217–1239,1284–1292` 迭代跳过嵌套值和整数文本。未知字段进入 `RawMembers` 后没有相应解析检查。`platform/ws/wire.rs:450–465,543–585` 特别保留了 4300 位整数规则，但同样迭代跳过未知嵌套结构。两个正常入口对同一 PY 解码结果采用了不同的成功条件。
- 只读复验锁定 CPython 3.12.13 的 `json.loads`。普通合法请求外加未知整数时，4300 位可读，4301 位抛 `ValueError`。未知数组深度 200、1200 和 4000 可读，10000 抛 `RecursionError`。在锁定 FastAPI 0.165.0 `routing.py:471–516`，前述两种真实解析异常进入 HTTP 400 `There was an error parsing the body`。在 PY `gateway/routes/ws.py:129–136,207–213`，它们会离开请求循环并清理身份。按 Rust 源码，HTTP 的 4301 位未知整数和 HTTP/WS 的 10000 深未知字段仍可通过到业务。整数和嵌套反例都远小于 WS 16 MiB。
- **归属 B 会话 HTTP + WS，解析依赖协同。** 对照同一锁定 PY 的完整输入解析语义，共享重复的检查，分别沿真实 HTTP 400 和 WS 清理返回。用真实端点确定深度相邻边界及根容器计数，保留 200 层和 4300 位的成功例，覆盖负号、指数、未知字段及格式错误先后的语义。**置信度高**，基线已执行，Rust 分支为源码推导，未实跑端到端反例。`sys.getrecursionlimit()==1000` 与实测 JSON 边界不同，采用实测和锁定解析器行为。

### B3 · 重订提交只切换 feed，无法线性化 owner 的单次发布

- `session/owner/mod.rs:1369–1416` 在准备前缀之前登记新成员。`session/owner/stream.rs:308–358` 可同时向旧、新成员发送 E。`session/http/routes.rs:182–203,253–265` 完成 prepare 后提交。`platform/ws/registry.rs:264–297,732–738` 的连接锁保护旧 feed 最终入队和切换，但两个输入中缺少可关联的 owner 发布身份。PY `runtime.py:729–737` 在无挂起区间完成路由替换和前缀，`event_bus.py:178–208,232–246` 对一个 client/SID 只选一次。
- 原始 `B/join/logs/rework-owner-overlap-final.log` 冻结交错为 A 旧 feed 已把 E 送出，B 初始编码解门后发送前缀，再送同一次 E。假 Provider 只请求一次，E 无 UUID。旧白名单仅 `done` 的对照在前缀之前为 0 次，之后为 1 次。`rework-owner-overlap-expected-once.log` 留有正向验收当前失败的原始断言。另一个源码交错是 E 已被旧白名单选中、旧 feed 尚未入同实例 FIFO、新白名单排除 E，提交时关闭旧流会让 E 失去两边路径，需要同一接线补验。
- **归属 C owner + B 注册表和 HTTP 合流。** 将可校验的单次发布身份和切点带到同一连接实例/SID 的最后准入，保留已经确认的 FIFO 前缀、旧流实际接收的事件和新白名单独有的事件。相同文本、外部 UUID 可空、HTTP 请求 ID 可复用，按这些字段合并会吞掉合法事件。保持准备工作在锁外，补验两组原有白名单、旧独有 E、并行真实取消和同名替换。**置信度高**，重复实证，旧独有 E 为源码交错待复验。

### B4 · C 原生投影在 B writer 前继续拒绝合法回放及读取

- `session/http/budget.rs:8–12,53–62` 的 16/64/96/160 MiB 仍被 C `session/owner/projection.rs:616–632,657–688,752–780` 和 `session/owner/mod.rs:207–215,1380–1422` 调用。`session/owner/stream.rs:249–259,335–356` 还有 256 订阅成员、128 队列项及独立 resident 预算。真实 `B/join/logs/delivery-native-projection.log` 用 68,162,803 字节冷历史，实际 `/subscribe` 和 `/get` 均在 owner 返回 `503 session projection capacity is exhausted`。B 的 65 MiB 成功证据用合成 owner 端口，覆盖了后半链路。
- PY `gateway/routes/session.py:660–682`、`runtime.py:1231–1261`、`gateway/frames.py:171–222` 和 `gateway/server.py:644–715` 分别给出普通完整读取、大回放和传输字节策略。C 的 128 MiB 投影许可持有的是内部对象，B 的 128 MiB 是一个 WS 实例待发的真实帧字节。
- **归属 C 清理执行路径，B/总合流收尾。** C 去掉投影及流上的无依据判定后，清理 B HTTP 下只剩 C 调用的 `budget` 模块及其重复 WS 规则。复跑真实 owner 的同一输入、期间刷新及原生 get，检查 ACK、完整重组、后继和断开。**置信度高**，有原始运行日志及清晰归属。

### B5 · C Aside 的 2 秒写回执决定 HTTP 权威结果

- `session/owner/stream.rs:395–443` 给活跃目标注册 2s writer fence，`session/owner/operations.rs:2601–2621` 已得到模型结果之后，还会用 fence 失败覆盖成功。B `platform/ws/delivery.rs:39–79` 执行传入的 deadline，属于写回执结算。PY `agent/aside.py:333–360` 发终态后直接返回结果，`gateway/server.py:644–715,836–859` 独立处理 WS 写出、超时和回收。
- `B/join/logs/rework-runtime-tcp.log` 中慢端在真实 TCP 写 poll 仍阻塞时持有 12,587,241 待发字节。健康 WS 已收到同 SID 权威终态，HTTP 却在 2.003s 返回 504。慢实例断开后同名替换仍正常，进一步定位在 C 等待契约。
- **归属 C，B 继续提供传输结算信息。** 让业务返回以模型和 owner 的真实结果为准。仍用每连接实例和单 writer 保持可见的传输错误、超限与帧序。用原混载复验慢端尚未释放时 HTTP 已返回完整答案且健康 WS 同内容，并覆盖调用取消、主动断开、同名替换。**置信度高**，真 TCP 原始日志和代码一致。

### B6 · HTTP 解析依赖仍有独立容量拒绝

- 生产 `platform/http.rs:134–137` 仍走 Hyper 1.13.0。`proto/h1/role.rs:31,162–171` 默认 100 个头，`proto/h1/io.rs:23,473,556` 的 417,792 字节自然缓冲限，`proto/h1/decode.rs:20–25` 独立限制累计 chunk extension 和 trailer 各 16 KiB。锁定 `http` 1.5.0 `uri/mod.rs:145,296` 还有 65,534 字节 target 表示限制，`header/map.rs:289,1754–1797` 有头集合表示上限。锁定 PY Uvicorn 0.55.0 配置实际使用 httptools 0.9.0。
- 读 `B/http/logs/{py-parser-boundaries,r1-parser-boundaries,r1-binary-deps-final}.log`。150 个头、425,984 字节头字段 PY 200、Rust 431。65,534/65,535/65,536 字节 target 为 PY 200/200/400、Rust 200/414/414。17,000 字节 trailer 或 extension 已影响 Rust body 能否到达设置业务，PY 进入正常 validation。两边基础设置校验文案原先也不同，对这个差异有判别力的是 Rust 从本端短 chunk 的 `Invalid settings save request` 变为 `Could not read the request body`。
- **归属专职依赖合流，B 负责入口与真 TCP 验收。** 同步处理解析及 URI/头表示，保留 PY target 的精确边界、非法报文处理、流控、升级和 HTTP 流程。复验相邻边界、有 trailer/extension 的合法 body、同连接 pipeline 与真慢读。Hyper 固定头数组和读写共用配置无法表达这份契约。**置信度高**，源码、依赖锁和两边真实 TCP 日志。

## [S] 建议返修及待决

- **S1 · B WS 取消只应损坏实际已开始发送的连接。** `platform/ws/connection.rs:506–537,584–595` 中 `active(receipt)` 返回后，其他任务可在 `during_tool_write` 第一次 poll 前取消 call。biased select 可以在写 future 从未被 poll 的情况下失败，仍执行 `gate.finish(false)` 并停止整个连接。`platform/ws/connection.rs:435–455` 的 event 路径区分了这一情形。PY `gateway/remote_tools.py:174–209` 在写前超时返回本次调用错误。B 在同一实际写开始判据下处理两条路径，保留对已部分写入的封闭。验证工具在编码结束/首写之前取消、旧连接继续送后续工具和事件，以及真部分写取消仍不能泄出完整帧。**置信度高**，为源码可达竞态，既有部分写测试不能覆盖首 poll 前取消。
- **S2 · B WS 保活及关闭要按真实 transport 交接验证。** `platform/ws/io.rs:139–158` 在 `Writer::ping` 已 `sink.send` 完整 flush 才开始 Pong 期限，而锁定 Uvicorn `websockets_sansio_impl.py:338–369` 一到 20s 就 `transport.write` 并安排 20s 回调。Rust `connection.rs:325–330,388–432` 的单任务可被当前帧或工具写阻挡，现有 `platform/ws/tests.rs:2577–2630` 明确断言停超过 ping timeout 仍存活。另见 `registry.rs:77` 和真实关停测试用 1001，Uvicorn `websockets_sansio_impl.py:171–186` 生产 shutdown 发 1012。回收后 `connection.rs:123–139` 只 poll 一项，入站排队或业务解码未完成时第一项可能不是 Close，PY `:516–528` 显式恢复读并等握手或 transport timer。B 与依赖归属需对同一不可写/恢复场景实测传输可接受、计时、1001/1012、1013 echo 和新实例，再对齐发 Close 的阶段与码。必须维持单 writer、不会冲刷被取消的部分帧和 owner 的完成确认。**置信度高**于源码差异，慢端网络时序差异尚无等形 PY/TCP 对照。
- **S3 · B 日志降级路径绕开了 PY 的正常日志 record 队列。** `platform/logging.rs:154–191` 在日写线程无法启动时把整个 tracing `fmt` writer 接到 `:49–74,88–99` 的无界直报通道。若普通日志持续产出且 console reader 卡住，正常 records 不再享有 4096 条、末 64 给 WARN 以上的共享规则。若两线程均启动失败，`console_writer()` 返回 `None` 并报告写成功，连启动错误也不可见。PY `common/logger.py:352–411,514–523` 在进入服务前启动正常记录 listener。B 保持直接平台报告和正常记录的归属，用已存在的 PY 规则处理工作线程启动失败，或通过仍可用的 sink 明确报告无法建立正常 listener。故障注入需覆盖主日志线程启动失败和两个线程同时失败，交付测试覆盖的是直报线程启动失败而日记录线程正常的反向情况。**置信度高**于分支行为，未运行线程失败注入。
- **S4 · B 未改启动路径仍有限额。** `platform/startup.rs:408–438` 对 `~user` 的 NSS 缓冲达到 1 MiB 即把 `ERANGE` 当最终错误。PY `config/loader.py:25–45` 走 `Path.expanduser()`，锁定 `posixpath.py:256–298` 调 `pwd.getpwnam`。以 `objdump -d --disassemble=pwd_getpwnam_impl` 读取锁定 CPython，`getpwnam_r` 遇 `ERANGE` 加倍，直到表示边界或实际分配/系统失败。B 将停止条件对齐实际失败或算术无法增长，用合成 NSS 接口复验跨 1 MiB 后成功和真错。`platform/instance.rs:289–295` 的锁 holder 读取 64 KiB 有 `gateway/instance_lock.py:58–59,226–233` 依据，应保持。`instance.rs:325–353` 对已经读出的 host/version 再取前 200 字符，PY `gateway/instance_lock.py:97–123` 报全值。保留终端控制字符处理，去掉缺少依据的额外长度截断。**置信度高**，真实机器的 NSS 未接触。
- **S5 · B/依赖执行器待决。** `main.rs:58–61` 的锁定 Tokio 1.54.1 builder 默认 blocking 512，`session/http/wire.rs:287–295`、`platform/ws/connection.rs:489–498,628–635` 共享该队列，`platform/ws/wire.rs:221–230` 的 `block_in_place` 依赖同运行时交接 worker。PY 的 `asyncio.to_thread`、AnyIO 和同步 WS 编解码拥有不同的执行边界。当前证据只证明独立的 gzip 40 可以跨模拟堵住的 Tokio 池前进。总合流在受控的实际队列压力下验证独立 HTTP 解析、WS 普通输入/工具、会话投影、停止和真错，确认哪条路径形成 Python 没有的跨域队列。修复应针对可证实的相互阻塞，保留对共享 async worker 的卸载和各连接内顺序。**置信度高**于依赖默认，实际生产混载影响待证。
- **S6 · WS 依赖和客户端待决。** `platform/ws/mod.rs:240–269` 使用 tungstenite 0.30.0，能以 16 MiB 单帧/累计消息报 1009，缺少锁定 Uvicorn 默认开启的 permessage-deflate。超过累计剩余量的 continuation 目前在读完续帧后才判定，PY 协议先用声明大小判断。由依赖归属验证声明超累计后不提供尾部、协商压缩和解压后 16 MiB 边界，保留普通未压缩兼容。`crates/wing/src/gateway/chunk.rs:37–40` 的客户端 1024 chunk/64 MiB 属独立接收策略，本任务给出原始对端重组 65 MiB 的服务端证据，客户端待总验收。**置信度高**于协商/接收边界，压缩端到端未复跑。
- **S7 · D 域交接，B 文件保留接线归属。** `config/routes.rs:49,70`、`tools/terminal/routes.rs:49`、`services/wake/routes.rs:37` 的显式 body 限额可优先于 B 入口的 `DefaultBodyLimit::disable`，分别由 D 对应 owner 提供 PY 执行依据。`boundary/provider.rs:155–180` 还会因 `u32` 次数和 `i32::MAX` 秒上界拒绝配置，PY `config/models.py:264–275` 的重试字段无这两条上界，`common/with_retry.py:77–94` 直接读取。该边界文件由 B 改接线，策略与真实消费者 `provider/{pool,transport}.rs` 由 D 统一，验证配置接受和普通错误路径即可。`platform/gateway.rs:310–319,877–887` 只装配审计及收尾，D 验证记录策略、真实写失败与上报，包括 per-fact 16 KiB。**置信度高**于现存调用及默认，完整 D 对照待该域验收。

## [N] 小项

- **N1 · `session/http/budget.rs:65` 的注释已过时。** 该残留 encoder 采用紧凑默认 serde，生产普通事件经过 `platform/ws/wire.rs:250–261` 的带空格 ASCII 投影。它仍给 C 的资源门槛计数，合流随 B4 清理即可。**置信度高**。

## 七项覆盖与保留依据

| 审查项 | 核对结果 |
|---|---|
| 分层与归属 | 全部 33 个变更文件位于 B 授权范围。`platform/gateway.rs` 仍为 composition root，`boundary/event.rs:45–96` 的 prepared 交接只暴露提交闭包与 Bound/Recycled。默认实现插入现成事件，生产 Registry 覆写，两种调用均已核对。`session/http::budget` 反向被 domain 调用的问题见 B4。Python 未改模块登记，现有 `test_layering.py` 和 `crates/wing/tests/layer_guard.rs` 的检查面没有新增族或前端模块。 |
| 最小 diff | HTTP 的大量删行来自撤掉 socket/data/feedback 占位、压力回收和期限。WS 删除进程额度和 worker 后仍需要连接级字节准入与写结算。Session 删除 encoder leases、预检与验证截断。主要新增生产代码对应真实职责变化。`main.rs`、`lib.rs` 及未改的 health、diagnostics、CORS、policy、signal、provider metadata 和其端口仍纳入代码路径检查。 |
| 重复 | 需要收口的是 B1 的列表计量/编码、B2 的入口 JSON 词法边界，以及 C 回放计量的重复投影。`RequestCancel`、现有 session owner 接口、平台错误映射和 `TaskTracker` 仍复用。 |
| 抽象 | 已编码前缀与提交分离有实际竞争窗口依据。连接实例在提交时重验。普通 `Change::apply` 串行 alias fence、重订和解绑，list reset epoch 锁住配置发布和末次 bind，单 writer 保护线帧与写回执。不应删除这些同步。对无关 pending 的线性扫描位于 `session/http/binding.rs:239–250`，压力复验可一并观察同连接锁持有期。 |
| 契约与不变量 | 核对 Python 初始 `sync_session → session_init → context_stats`、ACK 和普通错误结算。逐连接上限按实际发送文本信封字节，`queue.rs:155–199` 在途帧持费直至 `connection.rs:328–334` 写完或失败。精确等于 128 MiB 接受，越过回收，首批超过返回 HTTP 200 + WS 1013，已注销身份后 HTTP 400。8 MiB 软分片、16 MiB 出站兜底/入站按完整消息、每事件帧 60s、工具直写与普通事件计费分离均沿代码核查。公开新增的是 Rust 内部端口类型，未发现此 diff 给公开 wire 字段首次填非 null。跨层事件切点和 parser 待决见 B1–B6。 |
| 仓库整洁 | Git diff 与注释预算通过。B 内部变更提交使用英文 `type(scope): description`。确认合并提交记录两个真实父提交，树与交付证据匹配。 |
| 一致性与测试面 | 保留 R0 阈值反例、真 HTTP/WS 进业务、slow reader、错误帧、取消、同名替换及持久化。B1 缺完整列表链边界，B2 缺等形 HTTP/WS 解析输入，S1/S2/S3 缺所列阶段的失败注入。证据测试用的受控 synthetic owner 与真实 owner 的覆盖边界已标注。 |

入站流控按消息队列是否已被应用取走来暂停 TCP 读取，保留应用同连接串行和读写分属，`platform/ws/connection.rs:167–218,612–637` 与 `io.rs:96–125,276–287` 对应锁定 Uvicorn Sans-I/O 的 enqueue/pause 和 ASGI receive/resume。连接表用短锁保留唯一 client id，实例 UUID、防止旧 lease 清理新实例、升级任务 tracker、session/实例 drain 均有身份或所有权约束。未发现移除这些同步的证据。HTTP 已去默认 Axum 2 MiB 提取上限，保留 PY Uvicorn 默认 backlog 2048 与交换间 5s；真实 EMFILE 仍退出。gzip 的 1024 B、level 6、128 KiB offload 以及独立 40 token 有锁定 Starlette 依据。日志通常路径的 4096/64、七个自然日与排空有 `common/logger.py` 依据。另核 PY 归档每批 256 文件或 256 MiB 源字节，以及 setup 摘要前十项。日志输出通常走 stderr、日轮转无 `new.log` 属 R0 已有磁盘/诊断差异，按本轮保持磁盘行为的范围记录，不作为新增资源策略。Wake preflight/readiness 去掉人为 5 秒失败，作用域取消、实际 worker 失败信号、真实 join 保留。真正迟到的 Wake/Audit/Memory 组合与降级由总合流/D 验收。

## 验证与置信度

- 本轮本人执行 `git log -1 --format='%H %P %s'`、`git rev-parse 'HEAD^{tree}' 'HEAD^2^{tree}'`、`git diff --quiet eabee254..HEAD`、`git diff --check a97bd6975..HEAD`、`python3 -B scripts/ci/comment_budget.py` 和 `git status --porcelain`。整洁检查通过，注释扫描 1363 文件、0 违规，工作树干净。只读复核真提交、PY Git 对象、锁文件和依赖源码。
- 两次只读 CPython/pydantic 复验采用 `unshare --user --map-current-user --pid --net --fork env -i`、固定 `/nonexistent` HOME/WING_HOME/WING_SESSIONS_PATH、锁定 Python `-IB`、标准输入脚本和只读的 wheel 路径，无 socket 或文件写入。验证 DEL 的单字节、4300/4301 与 200/1200/4000/10000 层输入。使用 `objdump` 只读锁定 CPython 对象确认 NSS 的 ERANGE 路径。
- 读取实施方 `B/join/logs/` 的 `rework-stable-{lib,bin,doc}.log` 与 `rework-stable-tests.exit`。同树 985 库测试和 4 个二进制测试通过，doc 退出 0。`rework-coverage-production-only.log` 的生产行 6217/6855（90.69%），统计不含 `main.rs`，`platform/gateway.rs` 单文件为 202/345。读取同树构建/Clippy、fmt/diff/comment 证据及早轮终端测试并发重编 ENOENT。最终改用固定来源工件的复验通过。Clippy 原始日志有三条既有 manifest 未使用依赖诊断。
- 读取 R0 的 `B/http/logs/r0-default-tcp.log`、`B/session/r0-tcp-thresholds.log`、`B/ws/r0-thresholds.log` 和 `B/join/logs/r0-tests.log`，以及 R1 的真实混载、冷投影、PY 慢端、重叠发布正反向、依赖 parser 和 gzip 日志。记录确认 529 在途 HTTP 响应时普通 send、70 KiB feedback、interrupt 与真实历史落盘，以及 257 条 WS、有序 ACK 和独立慢端隔离。上文未把这些实施方运行结果记为本轮重复运行。
- 本轮约束只允许写这份报告。构建、Rust 测试和网关探针的隔离运行会写工件或临时数据，因此未独立执行。整体结论置信度高。尚需合流验收的主要不确定性是 Tokio 混载、WS 依赖及同形慢写的基线计时，以及 C 从正式 owner 到 B writer 的完整大回放和原子重订。当前已证实的 B1–B6 足以判定需返修。
