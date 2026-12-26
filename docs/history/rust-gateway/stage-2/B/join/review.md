> 来源 `T/B/join/review.md`，原件第 1–72 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-join 独立正确性审查

**结论：退修。** B 的准备／提交拆分、逐连接首批积压 ACK 和真实 TCP 阈值验收成立。重订期间同一 live 事件可重复送达，需要 B/C 共同收口。B 内还有取消、旧流和实例回收的验证缺口。C 的投影容量、Aside 写回执和依赖差异分别交其归属。

审查 HEAD `51290979c109394e38612f1552b75a4523b0645a`，生产改动 `e599692d71cb07ac0d3253411080893820a68c1d`。实际起点 `e212f16510ff7af4463c3bf171876cd430964012` 的父提交为 `54189b9e18da74a586d6d4a6b536191b3ef3f3d2` 和 `a34a1d5a772be63d48cafa63de558bad7a4f096e`，第一父链含 session 分支合流和 HTTP 分支合流，三支均为真实 merge。本步七个改动文件全部位于 B 树。唯一行为基线是 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 只用于对照。外部设施审到 `c13e3a463eca514ecdf14725afef26c1e6d09557` 的 Git 对象，冻结目录内容与该对象一致。下文 Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对基线的 `libs/core/wing/`。

## 按严重度列项

### B01 · B/C 接缝 · 同一 live 事件可以跨重订前缀出现两次

- **生效路径。** 同一个物理 WS、同一个 canonical SID 已有订阅 A。用相同 `kinds` 发 `replay:false` 重订 B。在 `session/owner/mod.rs:1369–1408`，B 已在 owner 中注册。`session/owner/live.rs:73–78,1101–1109,1158–1166` 与 `session/owner/stream.rs:308–358` 表明普通发布按 `kinds` 向两个成员入队，待激活成员也接收。将 B 停在 `session/http/routes.rs:182–203` 的编码门。此时发布一个业务 `text` 或 `aside_delta`，让真实 WS 读到 A 发出的这一帧，再释放 B。`platform/ws/registry.rs:270–297,724–730` 会原子入 B 的前缀并取消 A，B 的队列还持有刚才同一条事件。`session/owner/mod.rs:1463–1484` 的 UUID 去重只针对快照中的 facts。`routes.rs:211–235` 的 `Cut` 在 `replay:false` 时也不去重。于是输出为 `E → session_init/context_stats → E`。两次均是完整的 live 应用事件，原子 FIFO 只证明旧 feed 不会在 B 前缀后新入队。
- **基线与归属。** PY `event_bus.py:178–208,232–246` 同一 client/SID 在索引中只有一条路由，重订覆盖白名单。`runtime.py:729–733,1231–1261` 在无挂起区间完成换路由和发前缀。一次普通发布只经 `gateway/server.py:624–628` 对该 client 入队一次。Rust 在合流前已有 owner 重叠窗口，本提交使重订在任何初始编码完成前可持续重叠，并以门控稳定构造。现有 `session/http/tests/resources.rs:638–674` 只在新 ACK、读完前缀且释放旧准备后发布 `text`。真实压力探针也没有同 SID 的这种重叠。
- **最小建议。** B 保留 prepared 前缀、重新验代次及同一 FIFO。交 C 与 B 对齐一次发布的身份及交接切点，仅抑制已经经旧 feed 入同一实例 FIFO 的那次发布。未被旧 `kinds` 接收或未成功入队的事件仍可由新 feed 投递。不可简单清空待提交队列，亦不能靠固定窗口、配额或禁止重订回避。以当前编码门固定交错，断言一条旧端已交付事件只出现一次，再以不同 `kinds` 或首订覆盖必须保留的间隙事件。**置信度高，基于已提交的真实调用链，原始日志没有执行该交错。**

### B02 · C 交接 · 投影预算在生产 owner 先于 B 的线帧边界拒绝

- `session/owner/mod.rs:207–213,1385–1408,1414–1422` 的全进程 128 MiB 投影预留及 read worker，与 `session/owner/live.rs:1225–1240` 的 `try_acquire_many_owned` 会在进入 Registry 之前返回 503。`session/owner/operations.rs:417–447` 的真实 get 路径共用预留。真实 refresh 经 `session/owner/live.rs:1131–1155`，预留失败会 `retire_lagged`。已形成的 refresh 仍需经过 `session/owner/mod.rs:1435–1458` 的只读投影和 clone 工位。`session/owner/projection.rs:685–732,750–792` 和 `session/http/budget.rs:8–12,53–62` 的额外逻辑字节检查也参与这条链。`session/owner/stream.rs:31–36,202–208,244–292,329–356` 还按成员数、条数和驻留字节拒绝、退订。准备越久，待提交 feed 越可能滞后并在前缀 ACK 后令 WS 1011。PY `runtime.py:729–733,1231–1261` 与 `gateway/server.py:644–715` 提供的是对每个 WS 已序列化事件的计量，未给这些 C 入口同单位的保护。
- 冻结 `probe/native_projection.py:17–60` 先由真实会话跑出三轮真实 Provider 适配链与合法历史，再冷置入合成正文并启动真实 owner。`logs/delivery-native-projection.log:1–3` 记录 68,162,803 B，replay 和 get 均原样报 `session projection capacity is exhausted`，无 replay 的 200 由探针断言。它只直接证明该拒绝点，未实测大 refresh 的 C 退订。
- **最小建议。** 交 C 删除无依据的物化额度、工位拒绝和 owner feed 资源拒绝，保留状态切点、已提交历史 pin、真实读取失败和取消。由 C 移除最后的 caller 后再清理 B 边目录的 `budget.rs`。合流后用同一冷输入走真实 owner 的初始和 refresh 两条产线路径，验证内容、后继事件和 ACK。**置信度高。**

### B03 · C 交接 · Aside 的 owner 写确认会覆盖已取得的答案

- 生效路径 `session/http/routes.rs` 的 Aside handler → `session/owner/operations.rs:60–70,2588–2621` → `session/owner/live.rs:1553–1564` → `session/owner/stream.rs:395–462` → `platform/ws/registry.rs:445–481` 和 `platform/ws/delivery.rs:39–79`。`stream.rs:433` 的 2 s 是 C 发起的 deadline，任何活动收件 WS 的失败或取消可覆盖模型成功。`logs/delivery-runtime-tcp.log:6–10` 记录一个真实慢读端持有 12,583,173 B，健康同 SID WS 已收到 `aside_done`，HTTP 仍在 2.004 s 后报 504。独立会话的 Aside HTTP 和 WS 一致。PY `agent/aside.py:333–360` 发终态并返回权威答案，`gateway/server.py:690–715,836–859` 独立推进发送。
- 重订又有一个可达的相同错误出口。`platform/ws/registry.rs:294–297` 切到新 feed 后，`session/http/routes.rs:252–255` 再调用 `activate_socket`，`session/http/binding.rs:232–238` 随后取消旧 owner token。并发 `publish_aside` 可在 registry 已切换到新 feed、owner 尚标记 A active 时把 receipt 关联给旧流，给新流的是普通事件。健康 peer 也可能收到正确终态而 HTTP 因旧订阅取消或 fence 到期失败。过大首批路径跳过 owner 激活正确，关闭会取消实例的 token。普通重订的这段交错仍存在。
- **最小建议。** 由 C 让成功 Aside 的 HTTP 结果直接取权威模型结果。慢读、真实 socket 错误、终态排序和实例匹配继续走 WS。按 B01 的代次切点核对 owner 激活，无需引入写送达截止期。用现有慢端夹具和一次有门控的重订复验成功 HTTP、健康终态、慢端／旧实例清理，并保留真实 Provider 失败。**置信度高，慢端 504 有实证，激活交错为静态推导。**

### B04 · 依赖交接 · 生产 ingress 仍有 Python 无对应的提前拒绝

- `platform/http.rs:130–137` 使用锁定 Hyper 1.13.0。依赖 `proto/h1/role.rs:31,162–218` 默认 100 头字段，`proto/h1/io.rs:23,177–230` 默认 417,792 B 读上界，`proto/h1/decode.rs:20–25,185–186,450` 有累计 extension、trailer 各 16 KiB 边界。锁定 `http` 1.5.0 的 URI 边界也经此入口。`B/http/logs/{py-parser-boundaries,r1-parser-boundaries}.log` 给出 150 字段／425,984 B 的 200 对 431，17,000 B trailer/extension 影响是否正常进入业务校验，以及 target 65,534/65,535/65,536 B 上 PY 的 200/200/400、Rust 的 200/414/414。PY 保留 httptools 实有 URL 边界。整个 B-join 的 Cargo、锁文件没有改动。
- **最小建议。** 交依赖责任方按收到的消息解析及增长，保留 PY URL 边界和状态码、合法性、升级及真实网络错误。`max_headers` 或 `max_buf_size` 的另一固定值无同单位证据。其他依赖差异见 S04。**置信度高，为已知依赖阻塞，本步无需跨范围修改。**

### S01 · B 本地 · 请求取消与旧流回归没有覆盖新提交点

- `session/http/tests/resources.rs:528–612` 将原先「实际重订成功时旧 refresh 已排队」改成「unsubscribe 成功，挂起的旧重订得 409，再发新订阅」。之所以能通过，是解除单 blocking 工位后才开始实际成功替换。`resources.rs:615–679` 的新用例暂停的是新请求 encode，没有同时启动已绑定 A 的旧 refresh。它只验证别的请求先提交及旧请求 409、WS 断开导致旧请求 400。没有在 `routes.rs:182–203` 暂停时仅断 HTTP 或取消 request token 并保持对应 WS 存活的线上断言。`platform/http.rs:183–185` 只给 send 透传 stop，subscribe 的 HTTP 丢弃主要由 Hyper 的连接／服务未来、`RequestCancel` guard 和 `Change::drop` 实现。Hyper 1.13.0 `proto/h1/conn.rs:493–510` 默认在 busy 状态观察 EOF，`session/http/wire.rs:177–209,287–296` 的 guard 和 `AbortOnDropHandle` 则覆盖等待中工作，已经开始的 CPU 闭包还能正常完成。
- **最小建议。** 使用精确门控暂停旧 refresh 的处理、让新订阅真正提交，释放旧工作后验证旧 refresh 未到达且新 feed 可用。另在纯准备门内对 HTTP 单端做真实断开，等待 handler Drop 的确定性信号后释放编码，确认原 WS 绑定和后继事件仍在。用现有 shutdown/连接门控再覆盖停止赢在提交前和在途已接受的正常语义。可以加 test-only 观测字段或门，无需加产品限额。**置信度高，验证缺口。**

### S02 · B 本地 · 同名替换测试把逻辑关闭当作已注销

- `resources.rs:652–659` 等 `old_instance.closed` 和 HTTP 400 后立即做同名握手。`registry.rs:617–634,648–664` 会先标记关闭且让 lookup 过滤。`close` token 唤醒和旧 HTTP 结束可以发生在 `connection.rs:108–114` 的 `Lease::detach` 前，`registry.rs:147–153,543–558` 此时按身份查重仍可能返回 403。`probe/routes.rs:13–15` 的 `/__join/closed` 同样只观察可见状态或 close token，而 `probe/runtime_tcp.py:228–232` 立即替换。本轮实际成功，不能由当前断言推出稳定交错。首批超 128 MiB 用例先收 Close，再继续后续测量，证据更强。
- **最小建议。** 同名重连验证以移除该实例的注册为屏障。可用同一关闭握手的对端证明，或者用测试专用的精确 detach 信号。替换后继续核对不同的 `ConnectionKey` 和完整前缀。不要通过重试消掉 403。**置信度高。**

### S03 · B 组验收 · 慢写混载只证明已观测的运行窗口

- `probe/runtime_tcp.py:195–225` 先在 8 KiB 接收缓冲和有限客户端排队下制造真实写背压，读的是 Registry 总 pending，初始订阅 ACK 后才打印此前的采样。它通过 `assert not aside.done()` 依赖健康 TCP/Provider 调用在 owner 的 2 s 内完成。此采样还可能发生在 writer 取项前，虽然 504 后再次看到 pending、并收到同 SID 健康终态，共同支持这次实际阻塞。按 `:228–229` 是探针主动 abort 慢客户端，现象为真实断连后实例回收。测试没有等待平台帧写超时。`probe/runtime_tcp.py:249–263` 的 529 个 HTTP 响应则有硬释放门，确定性成立。
- **最小建议。** C 修成功结果后，复验优先把「确实在途且未释放」绑定到精确慢实例或 writer 测试 gate，在 ACK 后采样，随即验证健康操作的进度。用真实 abort 的场景继续验证注销，另用已有 transport 错误测试承接真正的写失败。保留 PY 的 60 s 帧级期限。**置信度高。**

### S04 · 依赖和执行器交接 · 消息剩余量、协商与共享池

- WS `platform/ws/mod.rs:259–262` 使用锁定 tungstenite 0.30.0。其 `protocol/frame/mod.rs:177–207` 先按帧长度读取，`protocol/mod.rs:683–686` 才按消息总长拒绝 continuation。PY websockets 17.4 `protocol.py:586–606` 给 `Frame.parse` 剩余消息预算。Uvicorn 0.55.0 `config.py:206–210` 与 `websockets_sansio_impl.py:90–102` 默认协商 permessage-deflate，现有 Rust WS 入口未协商该扩展。由依赖责任方保持同一个 16 MiB 消息边界、判定时点和压缩口径。客户端 `crates/wing/src/gateway/chunk.rs:37–40,228–243` 的 64 MiB／1024 chunk 窗口独立交接，本步 65 MiB raw 对端的通过覆盖 gateway。
- `routes.rs:182–203` 经 `wire.rs:287–295` 新增一个通用 Tokio blocking 调度阶段，混同默认 512 线程的运行时队列。实际依赖 Tokio 1.54.1 `runtime/builder.rs` 的默认值与 `runtime/blocking/pool.rs:462–500` 证明满时排队，连普通订阅用的小前缀也走该阶段。PY runtime 首批编码在该请求的无挂起正文执行，未见与全进程 Rust blocking 工作共用的产品限制。这里没有新增 `Semaphore` 或业务拒绝，529 条持有的是 HTTP body，不能证明共享 blocking 池满时的行为。交并网执行器验证派发隔离，继续保持大编码在线程外、取消和真错。不新增跨域工位政策。**置信度高为源码差异，生产压力影响待实测。**

### N01 · B 准备契约可收窄

- `boundary/event.rs:43–49,79–93` 的缺省实现返回闭包延迟到 commit 才调用 `bind_session_with_initial`，与「已完成编码」的注释不完全等价。已核对该 trait 全部实现及直接调用点。实际 `platform/gateway.rs:380–391` 把 concrete production Registry 接入，`platform/ws/registry.rs:429–438` 明确覆写准备路径。其他实现是 HTTP、owner 或 boundary 测试夹具，旧 helper 的 `Result<()>` 也只见生产空批 bind 及测试调用。建议最小收窄该默认契约或由夹具显式实现，避免未来实现把昂贵处理带回锁内。**置信度高，当前生产入口未受影响。**

## 已核实的行为和同步

- **准备、取消和提交。** `routes.rs:126–181` 先验 live 实例、建普通操作序号、接收规定种类的完整前缀。`routes.rs:182–203` 把 cut 与 wire 编码一起卸到同一个作业。闭包只持 Registry、身份和数据，`registry.rs:239–262,429–438` 在返回提交闭包前无连接变更。`binding.rs:194–251,255–265` 在 canonical 代次锁里排除旧操作，并把实际 action 与 fence 提交序列化。请求一定先通过 `routes.rs:245–259` 的取消检查，随后 `registry.rs:270–273,328–331` 重验实例 UUID 和 live 状态。同名新实例不能接受旧闭包。已经开始的纯计算还可结束，取消 HTTP 不会把这个闭包移交给后台 commit。若去掉 ordinary 锁，让旧 A 先检查、B 后检查并提交、A 再提交，旧 canonical 订阅可复活。应保留这道狭义同步。被移出锁的编码没有参与该不变量。
- **前缀、WS 真错和关停。** `registry.rs:270–297,695–737` 保留每实例状态锁。原子区覆盖前缀入队、旧 token 取消和关闭原因。如果只保留 mpsc FIFO，旧 feed 可检查 token 后停下，随后在新前缀之后 enqueue，或者并发 producer 都读到一个旧 pending 值并越过逐连接 PY 预算。`platform/ws/queue.rs:155–201` 对实际帧字节准入，计费持续到交付或清理。`connection.rs:265–331` 以单写者消费完整前缀和后继，单次应用分片保持内部顺序。失效实例／`AdmissionError::Closed` 仍是 400，写入 feed channel 失败仍是 503，请求的缺前缀、错误初始 SID、编码任务错误分别走原来的失败出口。入队后真正 socket 失败由 `connection.rs:388–456` 处理。`platform/http.rs:68–113,121–157` 等待真实 HTTP/upgrade ownership，WS shutdown 在 `connection.rs:108–164` 停止准入、清理旧身份、join 各半部。`lease.detach` 只删精确旧 key，`ConnectionStates::reap` 也只删该实例。实例表锁、关闭的 first-wins、单写者／升级归属均保护具体交错，早先删去的表项数、槽位、普通 HTTP 许可、全局帧预算和包装 body 的 permit 无此用途。
- **首批 >128 MiB 和真实 Python。** PY `gateway/routes/session.py:202–221` 同步完成 runtime 调用，并由 `gateway/server.py:657–688,748–799` 标记回收、安排 1013。冻结 `probe/python_replay.py:24–69` 只将合成正文加到真实 `Session.sync_event` 的结果，真实 PY 网关、EventBus、分片、Uvicorn 0.55.0 HttpTools/Sans-I/O 和 socket writer 都运行。`logs/python-replay-attempt-3.log` 实见 200、首 WS 应用数据前 1013、旧身份下一次 400、健康与同名替换可用。合流起点 `logs/merged-before-regressions.log:12–16,39–62` 实见旧 400 和重订 HTTP timeout。HEAD 的专门 `Recycled` 只在现存实例 `push_initial` 的 Backlog 分支返回，跳过 owner 激活并取消 feed，正常 Bound 先入队再 ACK。`resources.rs:682–735` 用生产默认和真 TCP 复现此结果，初始压力采样移至其他连接 publish 前，避免把测试另一路的事件计成目标 pending。此前正在写半个 WS 帧的真实错误仍可使连接以中断结束，经 `connection.rs:447–456` 不 flush 该部分。
- **65 MiB 与 257 条 WS。** `resources.rs:275–337,501–524,738–760` 验证 `platform::serve/app_router`、真实 subscribe HTTP、platform Registry/Writer 和真实 TCP 客户端，分别重组 `sync_session` 与 `session_history_refreshed`。逐片检查 ≤8 MiB、ID、索引、总数、原事件类型、SID，校验 65 MiB 全内容及 Unicode、转义尾标和后继 text。测试在读取首个应用前缀前取得 200，还分别验证 replay 开启与关闭。snapshot 来自 `session/http/tests/ports.rs:168–185,273–319` 的受控 owner，refresh 也由它注入。第 257 条真实完成握手、订阅、初始和 live，同时 Registry 确认 257 个活实例。它不试图绕过 C 的真实 256 个同 SID owner 订阅限制；C 的真实限制见 B02。
- **529 条 HTTP、Provider 及落盘。** 冻结 `probe/instrument.py:5–12` 仅给导出装配加探针 Router。`probe/routes.rs:17–27` 的响应首字节先到客户端，释放前尾部保持未完成。`probe/runtime_tcp.py:141–192,238–280` 先保住 529 条，然后真正走 `routes.rs:76–117,416–427`、owner、实际 Provider transport 和持久化。FakeProvider 在真实环回 HTTP/SSE 上脚本化模型输出。正常发送确认原 request ID，错误 waiter 400，反馈返回 `real-feedback` 并路由到正确 tool call，Provider 下一请求中实际收 `mocha`。70 KiB 为实际 JSON 请求体的 padding，Ask 答案是 `Flavor: mocha`。interrupt HTTP 200，真实中断终态及实际 control ID 出现在日志，探针核对 SID、Ask 结算和事件相对顺序，18 条历史记录在释放前可读，主终态与 UUID 对应，529 条尾 body 完整，同数据根重启后冷回放两次 Ask 结算。不中断的 R0 对照是 480 条仍持有时真实 send 503、Provider 收零请求，另有 528 容量和第 257 条升级 503 的原始 TCP 对照。
- **保留策略证据。** `platform/ws/wire.rs:24–25,140–189,250–307`、`queue.rs:15,155–201`、`connection.rs:46–47,388–456` 的 8 MiB 分片、16 MiB 帧、128 MiB 逐连接真实积压、60 s 按帧、5 s 应用回收分别对应 PY `gateway/frames.py:35–39,171–222`、`gateway/server.py:70–82,644–715,785–859`。WS 16 MiB 收消息、20/20 保活、10 s 已发送 Close 后等待来自锁定 Uvicorn，`platform/ws/io.rs:96–123,277–287` 的排队 pause/resume 对应 Uvicorn Sans-I/O `websockets_sansio_impl.py:285–304`，按同一连接停止继续从 transport 读，仍可消费已缓存帧。HTTP 连接数无上限，2048 为 PY listen backlog，5 s 是响应完成后的空闲 keep-alive；普通 active body 无新增 deadline。gzip 的 40 个活动工作和 128 KiB offload 对应锁定 Starlette 1.10.0 `middleware/gzip.py:30–42,51,212–216`，在 Rust 是独立执行，应用入口无 gzip 额外拒绝。日志 4096/64、半满报告及轮转见 PY `common/logger.py:41–43,352–456,514–523` 与 `platform/logging.rs:33–35,205–221`。实例 fence 的 `PROGRESS_*` 阈值和可选探针 160 ms (`connection.rs:48–50,342–378`，`ws/io.rs:212–255`) 无 PY 直接对应，本身不拒绝连接、帧、发布或写成功，归 C Aside 路径迁移时确认调用归属。未在本步提交差异 中发现新增的应用资源配额。

## 实际复核的命令与结果

- `git rev-parse HEAD`、`git log --graph --oneline --max-count=26 HEAD`、`git show -s --format='%H %P %s' e212f165 51290979 39694111 a97bd697`、`git diff --stat e212f165..51290979` 和逐文件 `git diff`。核对了提交父链、七文件边界和两次提交。`git diff --exit-code a97bd697..51290979 -- crates/wing-gateway/src/session/owner crates/wing-gateway/Cargo.toml Cargo.lock crates/wing/src` 为空。
- `git show 39694111:<path>` 读取 runtime、EventBus、WS、HTTP、Aside、日志和 `uv.lock` 的真实 Git 对象。用 `rg`、`nl`、`sed` 查生产接线及锁定本地 Tokio 1.54.1、Hyper 1.13.0、tungstenite 0.30.0、Starlette 1.10.0、Uvicorn 0.55.0、websockets 17.4 源码。未使用其他实现作行为基线。
- `git -C <D> log --oneline c13e3a46`、`ls-tree`、`show c13e3a46:<probe>`、`git -C <D> diff --exit-code c13e3a46 -- isolated.sh probe` 复核冻结设施。读 `logs/{r0-tests,r0-runtime,merged-before-regressions,python-replay-attempt-3,review-head-targeted,delivery-runtime-tcp,r1-gateway,delivery-native-projection,r1-coverage,delivery-full-tests,final-terminal-control,final-stable-lib,final-stable-bin,final-stable-doc}.log` 和相关退出码。见 R0 28 通过、合流起点 2 个反例失败、送审 HEAD 8 个定向通过。原覆盖为 B 生产行 6271/6909（90.77%）。原执行整包送审重跑一轮 982/983，终端子进程 ENOENT，单项对照通过。独立快照工件的最终 `final-stable-tests.exit` 为 `0 0 0`，库 983/983、二进制 4/4、doc 退出 0。早期 `cargo build --offline --locked --bin wing-gateway`、Clippy 与格式核查成功由原始日志证明，旧未用依赖告警仍见。这里区分独立读证据与执行者运行结果。
- 本审查实际执行 `git diff --check e212f165..51290979`、`git diff --check a97bd697..51290979`、`git diff --exit-code HEAD`，均无差异诊断或未提交改动。`git --no-optional-locks status --porcelain=v1 --untracked-files=all` 为空。`python3 -B scripts/ci/comment_budget.py` 退出 0，1363 文件、0 违规。按本轮只读授权，未重编 Cargo、未执行另一次网络探针或改动源、工作树、设施。

**收口**：保留 B 已验证的准备／提交拆分和首批 200/1013。B-join 退修 S01、S02，B01 待与 C 用同一个发布切点解决；B02、B03 及慢端组合复验随 C；B04、S04 和客户端 65 MiB 的消费者交各自归属。最终全包原始日志已绿，现有用例没有封住上述交错。
