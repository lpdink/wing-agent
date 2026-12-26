> 来源 `T/C/history/review.md`，原件第 1–73 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C history 独立正确性审查

**退修。3 项 B，4 项 S。** 工作树 HEAD 为 `309ca2c3228ebd34c20f8c462f3bf2ff50ec7694`。审查范围为 `a97bd697550c1f79ef5fb9ee933c834252755772..309ca2c3228ebd34c20f8c462f3bf2ff50ec7694` 的一个提交、17 个文件。PY 指 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下 `owner/`、`storage/`、`session/http/` 与 `agent/` 路径相对于 `crates/wing-gateway/src/`，PY 路径相对于 `libs/core/wing/`。

## B · 阻断

### B1 · 真实 fsync 回滚测试仍断言已删除配额的处置

- **位置与事实**　`owner/tests/real.rs:2795–2877`、`owner/tests/real/append_fault.c:15–20,32–56`、`owner/history.rs:475–480,537–583`、`owner/live.rs:896–956,2080–2155`。测试把 R0 历史预算拒绝换成一次真实 `EIO`，仍等待 `user_messages_dropped(["heavy"])`，并期待更换 agent generation。`Batch::finish` 对普通明确失败走 `Retry`。原来让该用例丢弃的分支特判 `HistoryTooLarge`。
- **交错与 PY**　Ask 阻塞主回合 → `heavy` 入队 → 回答 Ask 释放工具 → steer 写入，实际 fsync 触发一次 `EIO` → 截断回滚 → 原 `asking` 回合以带 EIO 的 `turn_result`、`error`、`done` 收口 → `heavy` 重新作为下一主回合被接受。下一次模型调用没有 fixture 脚本，随后 panic，订阅等不到预期的丢弃事件。PY `agent/react_loop.py:233–271,337–357` 把 steer 的明确失败批放回 inbox，`HistoryWriteUncertain` 另行收口。`store/file.py:452–475` 在 fsync 失败后尝试回滚并抛出原错误。
- **建议与验证**　保留真实 fsync 注入。安排 `heavy` 的后继模型脚本，按两个 RID 分别断言 EIO、终帧、`heavy` 恰好一次被接受，以及磁盘、重放和冷恢复内容。若要断言回滚批在后继开始前不可见，在后继写的确认点加确定性同步。保留不确定失败的 fence 与原有 Wake 行为。独立复跑时确认注入目标的硬链接与 `history.jsonl` inode 相同，`append-steer-hit` 存在、一次性 flag 已消费，实际 JSONL 为 `asking` 的 EIO 终结后接 `heavy` 的 user、accepted、turn_started。当前失败是测试预期错误，注入确实命中。`real.rs:2065–2069` 后续的 done-fsync/Wake 用例也因此未执行。

### B2 · `rewind=current` 仍会因四次正常发布返回 409

- **位置与事实**　`owner/operations.rs:291–303,2115–2137,2247–2300`、`owner/live.rs:1365–1383,1450–1459`。SID gate 保持，但 agent 的流事件可在投影期间前进。每次在 capture 和 publish 之间出现 `text` 就增加 `revision`，拒绝陈旧结果是正确的。连续四次发生该交错，`current` 以 `session changed while preparing refresh` 返回 409，即使会话无 compaction、错误或真实业务冲突。这个上限源自 R0，仍位于本次重写的投影路径。
- **PY 与建议**　PY `runtime.py:882–932` 对 `current` 保留 compaction 业务检查，随后同步冻结并依次发 stats、sync、branch targets。用同 SID 的发布顺序为整组刷新确定切点，再把纯构造留给 blocking worker。保留状态确认、事件顺序、同 SID 同步及取消，去掉以投影失败次数制造的容量拒绝。
- **验证**　`owner/tests/repair.rs:286–333` 的一次失效重捕获独立通过。沿 `revision` 的四次交错静态可达。退修用确定性屏障使四次真实流增量落在切点竞争窗口，断言刷新完成且快照与直播序列无丢失或倒序。

### B3 · 删除历史投影唯一使用者后，严格 Clippy 失败

- **位置与事实**　`owner/projection.rs:551–571` 移除了 source budget。`session/http/budget.rs:11` 的 `MAX_PROJECTION_SOURCE_BYTES` 已无引用。没有运行时交错，任何编译该包的 `-D warnings` 检查都会因 `dead_code` 失败。
- **PY 与处置**　PY `session/session.py:805–857` 无该源历史上限。删除失去使用者的声明，按 B 的文件归属做最小交接。独立 `cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings` 对准确 HEAD 退出 101，只有这一条诊断。二进制可构建并伴随同一警告。

## S · 要求补齐的验证与接口问题

### S1 · 三份 18 MiB refresh 仍落在 R0 聚合预算内

- **位置与交错**　`owner/projection/budget_tests.rs:54–104` 顺序构造三份 frame 并保活。R0 `owner/projection.rs` 的 `materialize_refresh` 每次先从 192 MiB 池预留 96 MiB，成功后归还未用部分。R0 `session/http/budget.rs:134–183` 对该 `content` 计一个字符串副本容量及少量字段开销。保留前两份约 36 MiB 后，剩余约 156 MiB，第三份仍可预留 96 MiB。它也直接调用 materializer，绕过 `Bus::refresh → Hub`，测不到源快照队列里的拒绝。
- **PY 与建议**　`session/session.py:826–871` 全量构造 refresh，`gateway/server.py:82,653–680,690–706` 只计每连接排队实际帧字节。构造能通过 R0 单份限制、且保活前两份后确实让第三份 R0 无法预留的输入，记录同输入 R0 红与 R1 绿。合流另外走订阅流，确保大刷新到达后仍有后续事件。
- **验证**　现有三份完整内容用例独立通过。按 R0 实际计量复算，聚合阈值未触及。

### S2 · fork 竞争摸到了旧 owner 槽，尚未覆盖原子切点与原生 staged 发布的组合

- **位置与交错**　`owner/operations.rs:1896–1924,1965–2035` 在源 SID gate 下持 writer，依次取 tip/visibility、读 compaction guard、创建两个 storage reader，随后释放 writer。`storage/session.rs:994–1022` 在 reader 创建时取文件读上界或 memory 行数，`storage/scan.rs:77–97,260–303` 按冻结前缀读取。`owner/operations/fork.rs:88–132,301–334` 校验首遍长度和第二遍所选行的 UUID/parent。普通同 SID append 在两次 reader 获取期间被 writer 排除，之后可以正常提交并超出两个 reader 的边界。子 SID gate、确认票据及未确认时的可见性处理仍在 `owner/mod.rs:400–432,845–890`。
- **证据与缺口**　`owner/tests.rs:2307–2368` 四个异 SID 在 fixture 的 `DiskLog::records` 门内等待，第五个经真实 TCP HTTP 完成并读回内容，三项释放后成功，一项取消，总数九，独立通过。R0 同工况日志明确是 owner 原 503。这个夹具走 fallback，未阻住真 writer 的确认或原生 staged publish。现有 `operations/tests.rs:2317–2398,4024–4090,4220–4296` 分别覆盖丢 ACK、长前缀、双读拓扑差异。`operations/tests.rs:4300–4319` 的 262,145 空行和 33 MiB target 经过合成流，R0 先触发行数，无法独立证明 draft/单行/拓扑字节各旧门槛。72 MiB 原生前缀用例走 stage，也无法证明 R0 **仅 fallback** 的 64 MiB copy 门被命中。
- **PY 与建议**　`session/manager.py:720–760` 与 `session/fork.py:24–62,207–230` 在同一同步调用中固定物理前缀、重映射再写 child。保留现有锁和确认边界。补原生可控交错。在源 fsync 未确认时启动 fork，断言 child 未发布。放行后在两个 reader 均打开、尚未复制时提交另一批，断言 child 逐条只含冻结切点，源后批保留。另单独用小行跨旧拓扑/行数、用 16–32 MiB 合法目标跨旧 draft、用 fallback 物理长前缀跨旧 copy。明确注明更大行由哪一层先挡。若取消发生在尚未取得 `1899` 或 `1997` writer 的等待阶段，目前会等 writer 释放才观察 token，宜让纯等待可取消，保持已开始的持久化确认。
- **验证**　确认了本提交保留正常源写入的原子开读点，以及第五个通过旧 owner 准入。未取得上述同 SID 原生竞态与全部旧容量的独立证据。

### S3 · 缺失 rewind 目标的公开错误详情变化

- **位置与交错**　删除 R0 `owner/operations.rs:2212–2222` 的恢复中间层后，任意不存在或不可见的 UUID 直接走 HEAD `owner/operations.rs:2144–2146,2975–2978`，HTTP 仍为 400，详情由 `uuid "…" not found` 变为 `rewind target "…" not found`。单请求可触发。
- **PY 与建议**　`context/manager.py:1203–1220` 仍为 `uuid … not found`，`gateway/routes/session.py:1002–1016` 公开返回原详情。保持上一版本的公共错误格式，补真实 HTTP 断言。`operations/tests.rs:1063–1082` 独立通过，只核对 `InvalidInput`。

### S4 · 同一持久事实在共享延迟 refresh 后的去重缺直接验证

- **位置与交错**　`owner/mod.rs:1336–1369,1375–1439` 在状态锁内登记订阅与采样，`then` 按顺序物化，先发初始前缀。初始或 sync/refresh 的 `events[].uuid` 更新 set 后，普通同 UUID 事实被过滤。`owner/tests/repair.rs:334–369` 确认初始 replay 与 `rewind=current` 产生的普通 `Delivery::Event(sync_session)` 各抑制一次已表示的事实。它没有使两个订阅者同时消费 `Delivery::Refresh` 的共享 OnceCell。
- **PY 与建议**　`runtime.py:707–733,1231–1260` 与 `event_bus.py:178–208` 在同一事件循环轮次装载、挂路由并发初始帧。补两订阅者共享真实 refresh 的用例，把已确认但尚未送出的事实放在队列中，随后确认新事实与 live delta 各到一次、顺序正确，并验证一方取消不会拿走另一方的 refresh。保留 UUID 去重、绑定 activation 和状态/发布排序。
- **验证**　现有 dedup、真实 registry pending-cut、stream-cut 三个用例独立通过。未发现这次移动去重计算本身造成重排，延迟共享分支的竞态尚待实测。

## N · 已核实的语义和合流边界

- **N1 · 写入、归档与准入。** `owner/mod.rs:516–538` 在规范 SID 锁下重查并安装 owner。`owner/history.rs:537–615,719–739` 的 writer 跨真实 append/确认，确认后才换 tip、清 draft 与结算准备输入，seal 也用同一 writer。`owner/operations/rewind.rs:69–98` 的准备/提交锁和独立 commit token 保留。PY `chain.py:124–149,230–250`、`session/manager.py:624–662,1370–1408` 分别用同步无挂起段实现这些顺序。取消冷开并等待同 SID 归档、错误不安装 live、已归档重开、真实未确认写 fence、长历史重读和同 RID terminal 断言均有通过证据。继续保留这些同步。`owner/operations.rs:3165–3170` 的归档压缩每轮 256 文件、累计 256 MiB 从下一文件起停止、8 KiB 起压，依据 PY `store/base.py:67` 与 `store/file.py:83–86,1216–1285`，此处保留原策略。
- **N2 · 投影、列表与 Aside 层内确实越过旧门槛。** `owner/history/tests.rs:139–188` 的 131,073 条有效记录，仅 R0 每条固定费用 512 字节即超过 64 MiB。四份 NUL 历史各 45 MiB 内容按转义至少约 270 MiB，分别超过 256 MiB，合计超过 768 MiB，现都能逐条读回。`owner/projection/budget_tests.rs:106–129,154–205` 的约 84 MiB 转义结果完整，且两个真实进入 blocking 闭包仍被挡住时第三个完成。`owner/operations/tests.rs:3985–4018` 读回 72 条 live/archive 大列表，`owner/tests.rs:2214–2303,2373–2415` 第五个冷开、第九个同 SID Aside 先完成，另有两条已注册 Aside 的 interrupt 结算测试通过。PY `chain.py:170–222`、`gateway/routes/session.py:549–644`、`agent/aside.py:122–175` 没有对应 owner 限额。R0 对照原始日志确认冷开、fork、Aside、普通列表、大投影五种原拒绝。R0 列表先在普通 list 抛错，未独立测到 archive list 的旧拒绝。保留现有正向断言并补 S1/S2 所列缺口。
- **N3 · 跨域限制和真实协议。** `owner/live.rs:48,606–609,1008–1018,1106–1154`、`owner/stream.rs:31–36,121–135,244–292,339–355` 的 4 MiB 活跃快照截断、16 MiB 订阅积压、单大项/96 MiB 及条数会在 owner 层触发，能先于 renderer 或 WS writer 使合法 refresh 失败。例如 50 MiB 活跃历史按 `live.rs:272–281` 和 `history/topology.rs:66–68,337–339` 估算已超过单项 96 MiB，`Bus::refresh` 尚未物化便使订阅 Lagged。`projection.rs:261–269` 的 Overloaded 仍依赖 C entry 的截断标志，entry 删除截断时必须同时收掉消费者检查。`Publication::measure` 与 `http::budget` 引用同批收口。`owner/mod.rs:139–148,313–325` 的入口 slots、Hub 与事件工位属 C entry，`agent/aside.rs:28–29,93,217` 的 64 工位及问题上限、`agent/history.rs:37–46` 的水合限制属 C agent，`storage/session/fork.rs:59–96` 的 16 stage、`storage/executor.rs:9–15,75–87` 的读取/写入工位和账本属 C storage。B 的 `session/http/routes.rs:194,210–222` 重放编码及 `platform/ws/wire.rs:192–205,238` 64 MiB 逻辑事件上限是随后独立路径。按 C entry 任务及 B session handoff 分工，这些不应在本提交重复实施，合流要用原生 owner 验证大 replay、实时 refresh、rewind 顺序、后续事件与 ACK。PY `gateway/frames.py:35–39,171–221` 保留实际 8 MiB 分片软点、16 MiB 单帧硬点，`gateway/server.py:82,653–706` 保留 128 MiB 每连接已编码帧积压。当前 diff 未增加公开字段或首次填充非空值。`session/session.py:805–857` 的消息及事件投影、Rust `crates/wing/src/protocol/events.rs:571–575` 的双方快照变体与 `crates/wing/src/protocol/history.rs:81` 的媒体形状保持。媒体名及公开 null、工具 timing、`replay=false` 的初始两帧回归通过。B 边界合流前不能把 owner 的大结果测试当成线上送达证明。

## 决定和验证记录

退修 B1–B3，处置 S1–S4 后再验收。收口时须结合 B/C 已划定的交接检查真实交互流，保留 PY 的资源策略与同 SID 正确性同步。

独立验证用准确 HEAD、隔离的用户/PID/network/mount namespace、仅本地 lo、临时 HOME/WING_HOME/TMPDIR 与 Cargo 缓存、合成 session 数据和测试临时端口，不继承编排身份。Cargo jobs 为 2，`CARGO_PROFILE_DEV_DEBUG=0`、`CARGO_PROFILE_TEST_DEBUG=0`、`CARGO_INCREMENTAL=0`，全程离线。下列 `$BIN` 为第一条测试构建命令生成的 libtest 二进制。故障复验另以同一二进制和同一 `append_fault.c` 编出的 preload 执行 fixture child，使退出后仍能检查其合成 JSONL。

| 独立命令 | 结果 |
|---|---|
| `git rev-parse HEAD`、`git --no-optional-locks status --short`、`git diff --check a97bd697..309ca2c3` | HEAD 匹配，工作树干净，diff 无问题 |
| `cargo fmt --all -- --check`、`python3 scripts/ci/comment_budget.py` | 均通过，注释检查 0 违规 |
| `cargo test --offline --locked -p wing-gateway --lib --no-run` | 成功，1 条未使用常量警告 |
| `$BIN session::owner --test-threads=2` | 138 通过，1 失败，167.74 秒。唯一失败为 B1 |
| `$BIN --exact session::owner::tests::real::integrated_owner_uses_tracked_storage_and_native_feedback --nocapture`，在保留 fixture child 数据的隔离目录中注入 `append_fault.so` | 退出 101，真实 EIO 后已进入 `heavy` 模型调用，随后 fixture panic/等待超时 |
| `$BIN storage::tests::resolve_and_history_open_are_stable_during_archive_moves --exact` | 退出 101，`storage/tests.rs:1668` 达到既有 30 秒 timeout。该调用链直接走 storage，未调用受审 owner，交 C storage 核实 |
| `cargo build --offline --locked --bin wing-gateway` | 成功，49.35 秒，1 条未使用常量警告 |
| `cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings` | 退出 101，B3 |

查看了步骤目录 `r0-*.log`、`r1-owner.log`、`r1-fork-targeted.log`、`r1-native-targeted.log`、`r1-test-first-run.log`、`r1-test.log`、`r1-clippy.log` 与 `coverage/test.log`，以及 C history 决策表、C entry/agent/storage 归属和 B session handoff。早期 fork targeted 记录的 0/9 与较晚 `r1-test.log` 及本 HEAD 的通过结果分开计。实施者较晚整包为 942 通过、2 失败，失败即 B1 与 storage timeout。覆盖运行日志为 939 通过、5 失败，90% 覆盖率未获可复验证明。本审执行了 owner 定向验证。
