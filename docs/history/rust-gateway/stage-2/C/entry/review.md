> 来源 `T/C/entry/review.md`，原件第 1–63 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C-entry 独立正确性审查

- 审查提交 `b42e072a40f2d77ee906b2da2832172df358e119`，范围 `a97bd697550c1f79ef5fb9ee933c834252755772..b42e072a40f2d77ee906b2da2832172df358e119`。
- Python 唯一基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下 Rust 位置相对 `crates/wing-gateway/src/`，Python 位置相对 `libs/core/wing/`。跨域候选均按各自提交检查，未作为已集成结果。

## B — 阻断项

### B1. 每连接 128 MiB 待发预算漏计 owner 已发布事件，两个订阅的同连接顺序也可倒置

- 位置：`session/owner/stream.rs:158,208–215,259–322`，`session/owner/mod.rs:1393–1425`。B-ws `30259789ca5f43345b76987ad9772e44ac9bb9b4` 的 `platform/ws/connection.rs:705–744`、`platform/ws/registry.rs:634–658`、`platform/ws/queue.rs:143–181`。
- 证据：Hub 向 socket feed 的无界队列发布。B 对 `events.next()` 返回、序列化分片完成且进入 Outbox 的事件才计字节。若 feed 停在 A 的首次大对象复制或 refresh 投影，随后同 socket 已发布一批合计超过 128 MiB 的待发事件，Outbox 此刻可仍为零。放行后若 writer 逐条及时写完，连接可能始终不触发回收。若另一个 SID B 的较小事件在这时到来，独立的 feed 也可先将 B 写出。PY `gateway/server.py:603–628,644–707` 在同步事件回调内序列化、分片并立即按每连接总待发字节入队，含当前写入项，超过阈值回收。连接内按该入队顺序发送。
- 建议：C 与 B 把 socket 的事件排序和唯一一次待发帧字节计费落到统一的连接投递路径。从已发布、接收者已确定的边界兑现该语义，保留重放先于后继事件和单写者。内部订阅继续使用现有无界通路。保留 8 MiB 分片软阈值、16 MiB 帧硬限及每连接 128 MiB 阈值。
- 验证：`composed_real_registry_replay_pending_cut_and_slow_feed` 的 150 个小事件顺序实测通过。B 的 `pending_event_boundary_includes_inflight_frames_excludes_direct_writes` 只向 Outbox 直接送已编码帧。缺少跨 owner 队列及多 SID 的真实 WS 对照。合流需用受控投影或 writer 验证边界恰好 128 MiB、加一越界、其他连接继续，以及同一连接的跨 SID 发布顺序。

### B2. Aside 的观察者写失败可覆盖已经完成的 HTTP 答案

- 位置：`session/owner/live.rs:1234–1243`、`session/owner/stream.rs:271–322`、`session/owner/operations.rs:2595–2628`、`agent/aside.rs:150–165,325–362`。Agent 候选 `ae4b18b65193e5a93522a102ad4d485ba5e5ad51` 的 `agent/aside.rs:142–158` 保留错误传播。B-ws 候选 `platform/ws/registry.rs:392–426`、`platform/ws/delivery.rs:26–77` 保留 socket 断开或超时的回执错误。
- 证据：模型完成后，若活跃订阅者在 Hub 选中后、registry 校验前断开，`fence_delivery` 失败经 `AsideEvents::publish` 传到 `events.done(...)?`。若注册成功但 socket 没写出终帧，`Core::aside` 又会把成功结果改成 `Unavailable` 或 `TimedOut`。原版此差异在本提交仍可达。PY `agent/aside.py:333–360` 发 `AsideDoneEvent` 后返回已经获得的结果。`gateway/routes/session.py:892–942` 指定 HTTP 为答案权威副本。WS 写入与回收由 `gateway/server.py:644–738` 独立结算。
- 建议：保留 socket 代际、一次性 fence、健康端所见顺序和传输失败信号。观察者的断开、回收或终帧写超时在投递侧结算，HTTP 保留完整的已完成答案及原有模型失败和实际中断语义。
- 验证：当前 `aside_fence_selects_only_admitted_active_socket_generation` 实测验证代际、两个不同 receipt 和取消返回。上述 HTTP 错误映射由生产链确认。合流需用真 HTTP 和两条 WS 验证慢端及断开、健康端终帧、HTTP 完整内容及 RID 一致，并保留模型尚在执行时的中断回归。

### B3. 此 SHA 的公开路径仍叠加未经授权的容量限制

- 位置及证据：`session/owner/mod.rs:542–549,1092–1115,1163–1171,1344–1423` 的 4 路冷开、2 路 Inbox 构造、预留投影及 `session/owner/live.rs:1039–1061` 的全 Core 128 MiB 缓冲仍可让刷新收件人被退休。`session/owner/projection.rs:280–292,586–688,751–772` 的大小和工位仍拒绝读或重放。`session/http/wire.rs:292–357` 的 4 路编码、每 SID 2 路历史及响应大小，`platform/ws/mod.rs:69–82`、`session/http/binding.rs:130–168` 的连接、绑定和队列限制仍在入口及出口。Aside 路径沿 HTTP mutation → `owner/operations.rs:2550–2552` 的每 SID 8 路 → `agent/aside.rs:28–29,85–98,217–222` 的全 Agent 64 路及问题字节。Wake 路径沿本次无界 handoff → `services/wake/mod.rs:326–353` 的 R0 工位/计量 → `storage/database/worker.rs` 的 R0 队列。
- PY 依据：`gateway/routes/session.py:145–219,661–718,892–935`，`session/session.py:805–858`，`agent/inbox.py:96–146`，`agent/aside.py:122–175`，`wake/service.py:451–501`。这些路径无对应额度。PY 配置的 Provider 每实例连接池、默认 2000 与显式/null 语义由 D 保留。
- 建议：按归属合入 history `309ca2c3228ebd34c20f8c462f3bf2ff50ec7694`、B-ws `30259789ca5f43345b76987ad9772e44ac9bb9b4`、B-session `5de23854eb3cfe530c6fb83a4087c7e43b028834`、B-http、C-agent、C-storage `6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3` 和 D-Wake `c0ec0e879145fd52ac795b13a2a2294b81cd1747` 的处置。合流时明确消除 `Snapshot::capture_replay` 的旧截断分支、`Core::project_on` Inbox 调用、`Refresh` 的许可与历史 pin 字段、旧 `publication` 计量路径之间的冲突。`inline_clone` 对 `event_resident_bytes_bounded` 的调用仅选线程，应在删除 `session/http/budget.rs` 前接到可用归属。
- 验证：history、B-ws、B-session、C-agent、C-storage 和 D-Wake 的候选源码对相应旧额度有移除。当前审查 SHA 仍可触发上述拒绝，执行者的局部绿灯无法验证公开路径合流。建议用真实网关复验旧阈值叠加，包括大重放与紧随其后的 live 事件、大输入及并发冷开、跨 SID Aside、Wake → 目标入口 → SQLite／历史一次性回执、归档与关闭。

## S — 需接线验证

### S1. Hub 的正常订阅 EOF 会被 B 解读为整条连接失败

- 位置：`session/owner/live.rs:2355–2427`、`session/owner/stream.rs:169–192,232–244`。本树 `platform/ws/connection.rs:793–827,225–244`；B-ws `30259789` 同样在 `connection.rs:717–744,239–248` 将 `None` 转成失败关闭。
- 证据：`finish()` 让内部消费者先读完 terminal 和 dropped IDs 再见 EOF。绑定仍活跃时，B 可先把终态加入 Outbox，随后读到 EOF 并以 `SUBSCRIPTION_FAILED` 关闭，此时 writer 若仍堵在上一帧，就无法走 `SHUTDOWN` 的排空分支。标准进程停机有自己的连接停止信号，不能从内部 drain 测试推导该 EOF 交错已被覆盖。PY `gateway/server.py:690–716,748–777` 由连接写端及连接退出各自负责排空或清理，逐出前按 `session/manager.py:1238–1243` 检查订阅钉住。
- 建议：在 B 端显式区分 owner 正常结束、替换或取消、真实 feed 失败，保留 writer 对已接收终态的结算及对错误的可见信号。
- 验证：内部 `finish()` 大事件、关闭排空、归档和健康 peer 关停均通过。尚缺让 writer 受控落后、使 owner 正常 EOF 到达后检查最终帧和关闭原因的真 WS 验证。

### S2. 验证能证明入口拆除，合流和覆盖率证据仍缺

- 位置：`session/owner/tests/repair.rs:1481–1570`、`tests/real.rs:3324–3360`、`tests/composed/wire.rs:1213–1310`、`operations/tests.rs:4951–4983`，以及指定 `logs/`。
- 证据和验证：R0 `r0-wire-inbox.log` 同一真实 HTTP/WS 场景在旧条数上限返回 503 `session inbox is full`。R1 验证 66 条积压、同 RID 两次只成功一次、全部 ACK/WS 顺序、合并原文和已提交 RID 拒绝。真实控制路径在 65 个打断进入后才释放 Gate，测试核对唯一持久事件。321 个任务、20 个 Gate/settings 等待、19 个事件准备工作以及第三个 clone worker 有受控组件证据。R0 `r0-job-ceiling.log` 记录超时，无法独立定位第几个任务被拒。大 Inbox 本地及全局字节、97 MiB 内部事件、257 个订阅及 Ask 压力有组件断言。未见该 SHA 的可执行生产行覆盖率记录。
- 建议：保留组件证据，在合流后补公开边界的大字节积压及受控门故障，记录 R0 实际拒绝点、R1 入业务顺序与全部结算。按任务约定记录生产行覆盖率的分母和结果。

## N — 已核对的正确性约束

### N1. 请求、控制、同 SID Gate、settings 与 RID

- 位置及证据：`session/owner/mod.rs:139–148,291–317,344–366,1138–1223,1514–1598`、`operations.rs:699–707,1007–1030`、`live.rs:299–320,349–404,744–763`。请求 256、控制 64、同 SID Gate 等待者 16、settings 等待许可和 Inbox 的条数/字节许可均已从负责路径删除。`Core.admission` 把任务登记与停止准入放在同一临界段，Gate 仍保护同 SID 的加载、代际、设置及写入。settings 在暂放 Gate 前已订阅变更，再拿锁重读。入队占用跨挂起区防止与定向答复重用 RID，历史确认后才进入近期表。PY `session/session.py:1115–1121,1153–1165`、`session/manager.py:1716–1727` 和 `agent/inbox.py:64–93,142–158,251–276` 给出依据，1024 是既有近期 RID 保留条数。
- 建议及验证：保留登记、同 SID 串行、入队与提交的占用转换。核过真实 ACK、已提交 RID、转向重试、待确认取消、settings 释放和中断回归，均通过。Gate 表的 256 清理触发只清除无持有者且无待决 fence 的条目，无满载拒绝。`mod.rs:925–931` 移除未知后端诊断的 128 字符截断，PY `session/manager.py:393–398` 返回完整后端名，长字符串回归通过。

### N2. 流状态、Wake、Dream 安装及归档/关闭

- 位置及证据：`session/owner/live.rs:231–251,1085–1094,1153–1210,1261–1426,1703–1750,1842–1914,2153–2206,2355–2427`、`dream.rs:69–86`、`mod.rs:800–816,1682–1727`、`operations.rs:1572–1622,1788–1847,2838–2878`。流状态和工具计时保留全量，inline 字节/访问数仅选线程。Ask 在发布临界区中入 handoff，Wake 首次实际 poll 仍必须取得同一个 epoch 锁。真实接收端关闭仍拒绝 Ask 并尝试结算失败。Done 在历史确认及公开终态后交接，`wake_pending` 保护转交，停机关闭入端后排空旧项。Dream 安装用同一准入锁和 `TaskTracker::is_empty` 防止与首次 attach 交错。逐出仍复查活动、队列、旁路和订阅，等待 worker 和 agent，封 log 后才做归档移动。关闭移除了每批 16 个的资源排队，仍逐个检查完成或不确定。
- PY 依据：`session/session.py:826–871` 的完整同步切面，`wake/service.py:451–501` 的事件发射后调度，`session/manager.py:250–253,439,653,1094–1129,1193–1206` 的构造时 Dream 设置、并行收 worker 及单循环归档切点。
- 建议及验证：保留同源 Wake 转交顺序、一次性回执、归档代际与持久化屏障。实测 41 个 Ask FIFO、随后 Done、接收端关闭失败结算、Dream 在有 job 时拒装和安装后的真实 confirmed prefix、18 个关闭同时到屏障及归档故障重开。未发现本 diff 移除上述正确性同步，也未发现 owner 内的重复 Wake 或归档后迟写。B1–B3 和 S1 的传输与合流路径仍需结案。

## 验证和结论

独立复验从审查 SHA 导出私有临时副本，离线 Cargo，jobs 2，隔离 PID、私有网络回环、HOME、WING_HOME、临时及会话目录和编排身份。`cargo build --locked --bin wing-gateway` 成功。`cargo test --locked -p wing-gateway --lib session::owner` 首轮为 144 通过、1 失败，命名空间 root 的 DAC 特权使元数据权限故障注入未命中。去掉 `CAP_DAC_OVERRIDE` 和 `CAP_DAC_READ_SEARCH` 后，单项通过，并用同一二进制以 4 个测试线程复跑 owner 组，145 通过、0 失败。独立 `git diff --check` 和注释预算通过，审查树干净。

执行者 `logs/r1-package-final.log` 记录 950 库测试和 4 二进制测试通过。最终 build、clippy、fmt、diff 和注释日志通过，Clippy 报告三条现有 Cargo 清单未使用依赖警告。较早 owner 日志的 native 生命周期失败在执行者最终日志和独立 owner 复验均通过。合流后的真实端到端和覆盖率未在本轮验证。

**结论：不通过，置信度高。** 本次 owner 范围内的配额拆除及核心同步有通过证据。阻断项为真实连接 128 MiB 计费/顺序、Aside 成功答案的交付错误传播，以及当前 SHA 公开执行链仍叠加的其他域上限。
