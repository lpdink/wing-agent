> 来源 `T/B/session/review.md`，原件第 1–50 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-session 独立正确性审查

审查 HEAD `8d6b47d21ebe3d42252326043d21453c78e0b0d0`，唯一父提交 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 Python 基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。真实差异共 15 个文件，位于 `crates/wing-gateway/src/session/http/` 和 `session/api.rs`。下文 Rust 行号取自该 HEAD，Python 行号取自基线。

## B 阻塞

### B1 · 放开 body 上限后，缺 Content-Type 的大请求可以产生业务副作用

- **位置与影响。** `wire.rs:231–251` 的 `is_none_or` 将缺头判为 JSON。`mod.rs:65,87` 移除 `/send` 的 16 MiB 和其他 JSON 路由的 Axum 2 MiB 后，缺头的合法 JSON 也会进入业务。例如缺头 `POST /api/session/send` 携带 16 MiB + 1 B 的 `content` 与有效 SID，在 owner 接受时会入 inbox 或 settle feedback 并回 200。小 body 的同类差异已存在于 R0，R1 扩大了可到达业务的输入范围。对相同输入，PY 返回 422，owner 入口没有执行。 wire.rs routes.rs
- **证据与修复。** PY `gateway/app.py:142–149,165–166` 和 `gateway/routes/__init__.py:28` 使用 FastAPI 的默认内容类型规则。锁定的 FastAPI 0.165.0 `applications.py:849–887,1008–1024`、`routing.py:471–488,2653–2691` 中，严格内容类型默认为 true，累计 body 上限默认为 None。独立的内存 ASGI 探针用锁定版本的 FastAPI、Starlette 和 Pydantic，采用同形的模型与基线错误聚合。三段 body 的内容字段为 16,777,217 字节，有 `application/json` 为 200，缺头为 422 `Input should be a valid dictionary or object to extract fields from`。Rust 行为由提交源码确认。恢复严格内容类型，保留 `application/json`、`application/*+json`、空 body 的 `Field required` 和无累计限值。真实 HTTP 回归同时核对两种请求的状态、错误正文和 owner 调用次数。现有大 body 用例的 HTTP helper 总会加 JSON 头。 tests/mod.rs

### B2 · 异步 worker 仍承担放开上限后的大 body 拼接和大错误编码

- **位置与影响。** `wire.rs:248–264` 先等待 `Bytes::from_request`，到 64 KiB 分支才卸载解码。Axum Core 0.5.6 `extract/request_parts.rs:106–112` 在收到尾帧后同步调用 `Collected::to_bytes`。锁定的 `http-body-util` 0.1.5 `collected.rs:36–39`、`util.rs:73–95` 多 buffer 分支会分配一整份并复制全部字节。其次，`dto/validation.rs:37–51` 完整聚合后，将大 detail 交回 HTTP worker，`wire.rs:159–166` 同步构造 JSON 和编码。`axum` 0.8.9 `json.rs:205–237` 的 `IntoResponse` 在调用线程执行 `serde_json::to_writer`。例如几条多帧的大 `/send` 同时到尾帧，分别让工作线程进入全量复制，无挂起点，已就绪的轻量 `status` 或 WS writer 要等 worker 归还。大量非字符串的 `tag.add` 会走第二条路径，触发完整 422 的同步编码，原 64 条上限曾掩盖这段工作量。这里是线程归属，输入与错误明细都应完整。 wire.rs validation.rs
- **修复与验证。** 保持异步收帧，把大 body 的拼接与解码一并交给现有 blocking 路径。让大校验错误带着已在 blocking 线程编码好的响应返回，沿用完整明细、状态码和响应头。用受控的拼接或编码执行点验证另一连接的请求在其释放前仍能前进，同时核对大合法 body 到达 owner、大非法 body 返回完整有序的 422。现有测试分别核对 16 MiB 合法输入、65 条错误和通用 blocking helper 并行，未断言这两个同步尾段的线程归属。 tests/mod.rs

## S 建议

1. **列表积压沿 FIFO 移除，避免逐批搬动整个余量。** `list.rs:306–328` 在首个 25 ms 窗口接收全部通知，然后每次对 `IndexSet` 执行头部 `drain(..8)`。锁定的 `indexmap` 2.14.2 `inner.rs:174–180,409–451` 更新后缀索引并通过 `Vec::drain` 移动后缀。快照编码期间积下 N 个不同 SID 时，当前实现的消化工作为二次量级，且发生在同一连接的 async 订阅任务上。PY `gateway/session_list.py:175–184,213–214` 每轮只从有序字典移走该批，并立即安排余量。用可从头弹出的保序队列和去重集合，保留 25 ms、8 个不同 SID 和即时余量调度。再测首批投影挂起时新通知已就绪的情形。当前分支在余量耗尽前完全停拉源流，积压期间已到达的通知随后又等一次完整窗口，尤其会让已就绪的归档变化晚一帧。可在下一次立即 flush 前并入已就绪通知，保留 reload 优先与 seq 连续。 list.rs list/tests.rs
2. **普通订阅 fence 的清理成本随仍存的 fence 增长。** `binding.rs:145–150,161–203` 在每次应用和多数取消时持同连接锁扫 `pending`、`applied` 和 `active`。最早一个别名解析未返回时，随后 N 个不同 SID 的成功解绑均留下 fence，每次还遍历此前的 fence，累计二次增长；同连接其他订阅变更也在这把锁外等待。257-fence 用例已证明同样的合法交错。让最老 pending 的顺序在插入和移除时增量更新，仅在最老顺序前移时清除已过期 fence。保留 canonical 校验、精确 fencing 与按实例回收。 binding.rs binding/tests.rs
3. **把 refresh 去重和过滤接到同一个真实 HTTP/WS 回归。** `routes.rs:182–225` 初始 `Cut` 和 refresh `Cut` 都已卸载，消费新事件前等待切点，`replay=false` 仍把 refresh 当普通实时事件。`replay.rs:25–74` 按 assistant 时间戳匹配并逐个消费对应 request ID 的 tool ID。现有 65 条测试直接构造 Cut，真实 WS 测试只在 refresh 后发 `text`。把含已提交工具尾部的 refresh、随后重复 assistant/tool、同 ID 第二次或不同 request ID、下一独立事件，以及只订 `tool_result_turn` 的条件放到同一用例。这样能验证 refresh 确实切换去重状态，私有 assistant 标记穿过 owner 过滤且不会作为公开帧送出。用受控取消补查 refresh 计算期间重订后的旧 stream。 routes.rs replay/tests.rs resources.rs

## N 细节

- `wire::offload` 抛弃等待者时，Tokio JoinHandle detach。大型解码、列表编码和 replay 切点扫描只处理自有数据，结果丢弃后没有 owner 写入或 registry 提交。已开始的 blocking 工作可以结束。若补取消回归，可同时断言尚在通用调度队列的纯工作在取消后跳过，或者取消时 abort 尚未开始的 task。没有必要引入新的准入层。 wire.rs

## 已核对的语义与交接边界

- **HTTP 资源策略及 ACK。** `wire.rs` 内独立的 4 读、4 history、每原始 SID 2 history、4 mutation、4 编码槽位、body permit、16/64 MiB HTTP 编码和初始/refresh 适配层预检均已删除。`binding.rs` 的 64 pending 与 256 fence 驱逐、`list.rs` 的 64 notices、`replay.rs` 的 64 tool scan、DTO 的 64 条校验聚合亦已删除。保留缓存查询每类默认 20、合法值 1–200，list generation 的 `1..=2^53-1`、token 和身份校验，compact 1200 秒及错误映射。PY 标签结果上限 64 与上传字节规则各有自己的业务路径。`send` 仍先等待 `SessionPort::post`，之后回显 request ID。`fork`、`rewind`、`aside` 等仍在 owner 返回后编码，归档、冲突和 I/O 相关错误分支沿用 R0。 boundary/session.rs routes.rs
- **普通订阅和 list 顺序。** 若旧 alias subscribe 停在 owner、后来的 canonical unsubscribe 先完成，pending order 和 canonical fence 阻止旧订阅复活。连接实例改变时，旧 token cancel，registry 按 `ConnectionKey` 再验当前实例。初始事件严格按可选 `sync_session`、`session_init`、`context_stats` 准备，registry 在订阅锁内把完整前缀放入 writer 队列，live 转发也通过同一锁，HTTP ACK 在入队成功后。List 新扫描期间旧 active 仍可送 delta。reload 与 reserve/bind 使用同一 epoch，旧扫描失效，已绑定世代发送下一 seq 的 reset。PY `gateway/session_list.py:87–161,175–253` 支持这些代际规则和 8 MiB ASCII 计量。Rust split 首半先发，尾半携 remove/archive，后半不可拆时由有效前缀接下一 seq reset。真实读错、lag、断开、错误初始前缀各有可见出口。 binding.rs list.rs registry.rs
- **C owner 接缝。** 已核实 R0 owner 仍从 `http::budget` 导入并执行历史、快照、replay/refresh 与 resident 预算。`owner/stream.rs:31–36,243–293` 还限订阅数、通知条数和 resident 字节，真实 list watch 可在 HTTP 前缀放开后继续因 owner lag reset。`owner/operations.rs:2526–2579` 仍有限 8 个 Aside 和同 request ID 检查，`agent/aside.rs:217` 仍有问题字节限制。合流由 C 分清这些资源策略与同 SID 登记、取消和稳定投影切点，使用真实 owner 跨前置旧阈值，核对全部响应、持久化、错误和注销。最后按实际引用归并或删除 `http::budget`。 projection.rs stream.rs operations.rs
- **Aside 的跨域 ACK 待决。** R0 `owner/stream.rs:395–444` 为已经完成的 `aside_done` 登记所有匹配的活跃 socket 实例，设 2 秒写出 deadline。`owner/operations.rs:2609–2621` 会以等待失败替掉成功答案。一个网络读端因前置 WS 帧堵住写出两秒时，健康 HTTP 端将收到 504。重订取消旧 stream 或实例断开时，也可能出现 503。PY `agent/aside.py:333–360` 发出完成事件后直接返回答案，`gateway/server.py:644–715,836–853` 的发送方独立执行每连接 128 MiB 待发帧字节和 60 秒写超时。这里需要 owner/平台在合流判定书中核清完成事件入队与 HTTP 权威答案的界线。用两个真实 socket 加一个受控慢 writer 验证已完成模型结果、HTTP/WS 内容一致、旧绑定取消及健康连接继续可用。保留协议真实失败与已入队事件顺序。 stream.rs operations.rs delivery.rs
- **B 平台接缝。** 已核实 `platform/http.rs:180–194,589–624` 在 session router 外仍有连接、data、feedback 准入，data permit 仍被 `AdmittedBody` 持有，feedback 分支仍有 64 KiB 读体。正式 router 叠加 `platform/gzip.rs:37–59,103–130` 压缩准入。WS `registry.rs:223–269,639–659` 仍有订阅容量和初始事件 resident 估算，`ws/wire.rs:52–101,229–294` 仍会在写出前按逻辑事件 64 MiB、形状或 resident 计量拒绝。按 PY `gateway/frames.py:35–39,171–222` 与 `gateway/server.py:644–715,836–853` 判断实际分片及每连接积压语义。初始前缀的大 payload 结构计量现同步发生在普通订阅锁内，平台合流时应把重计算放在锁外执行，提交时再校验实例、代际并原子入队。合流需跑正式路由上的慢 HTTP body、协商 gzip、实时 65 MiB replay 和 refresh，确认实际编码帧总量低于 128 MiB、正确重组及后继帧。客户端重组上限按任务边界保留。 platform/http.rs gzip.rs ws/wire.rs

## 结论、置信度和独立验证清单

**退修，两项 B、三项 S、一项 N。** 对 B1、B2 的执行路径置信度高。列表时序和两处 owner/平台接缝由源码推演确认，联合端到端表现仍待验证。

- 独立核对审查树 HEAD、父提交、变更文件和清洁状态。`git diff --check a97bd6975..8d6b47d2` 通过，`PYTHONDONTWRITEBYTECODE=1 python3 scripts/ci/comment_budget.py` 扫描 1,361 个文件，零违规。
- 用 `git show` 查阅唯一 PY 基线的 HTTP routes、Runtime、EventBus、Aside、ListWatch、分帧、sender 和锁文件。只读检查锁定 Uvicorn 0.55.0、FastAPI 0.165.0、Starlette 1.10.0、Axum 0.8.9/axum-core 0.5.6、http-body-util 0.1.5、Tokio 1.54.1 与 indexmap 2.14.2 源码。独立在内存 ASGI scope 运行上述双请求探针，使用锁定 Pydantic 2.14.4，确认有头 200、缺头 422。探针使用合成 handler、分段 ASGI body、无网络及无持久写入。
- 复核实现方原始隔离日志。R0 旧版会话测试 25 通过，跨旧阈值真实 TCP/WS 探针 6 项均触发预期 503。R1 会话测试 34 通过、gateway 全包 951 通过。构建、clippy、fmt、diff 原始日志有结果，clippy 记录三条 manifest unused-dependency 警告。覆盖率当时只有 instrumentation 构建产物记录，90% 仍需覆盖率报告。 R0 TCP 日志（`B/session/r0-tcp-thresholds.log`） R1 会话日志（`B/session/r1-session.log`） R1 全包日志（`B/session/r1-gateway-tests.log`）
- 用例强度按真实入口核验。同 SID 与异 SID 各五个读确实进入受控 owner，期间独立查询及 update 前进；两个慢读端跨旧同 SID 限值；五个 Aside 和 fork/rewind 有 ACK 与内容断言。65 MiB replay/refresh 的测试止于替身 registry，17 MiB 测试到真实 WS writer。已有 gate 覆盖替换、解绑、断线与 reload，但完整生产链的跨 owner/平台旧阈值、B1/B2 的 Rust TCP 回归以及 S3 的组合去重断言仍待独立复验。本审查的 Rust 验证为提交与依赖的静态检查以及原始运行记录复核。 resources.rs [handoff.md](handoff.md)
