> 来源 `T/D/provider/review.md`，原件第 1–52 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/provider 独立正确性审查

**阻塞合入。资源行为尚未对齐。** Provider 内删除了 4096 调用准入、四工位、请求与响应字节额度、帧与工具额度及缓存快照上限。公开配置和 ReAct 路径仍有容量拒绝。真实网关对照还复现了连接配置值域、HTTP 响应头、Anthropic 连接归还切点的差异。Provider 单测 67/68，冻结覆盖率脚本随同一失败结束。

审查范围 `a97bd697550c1f79ef5fb9ee933c834252755772..6d828b1da7cddc78ddbdb0913c52d2508d9142a7`。Python 基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，验证库 `1ac2044309cc0e51422ebd6378449653e9299c18`。下文 Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对 `libs/core/wing/`。依赖以各自锁文件为准。

## 阻塞项

1. **[B] 公开重载和配置查询仍可在 Provider 入口之前因容量被拒绝。** 位置 `config/mod.rs:52,373–408`、`config/reload/mod.rs:297–310,560–564,632–690,835–854`、`platform/gateway.rs:537–568`。真正的网关实例走 `new_with_admin`，`/api/system/reload` 经 `hot_reload → serial → submit(false)`，旧请求持 `transaction` 穿过构建、发布及副作用，第二个请求的 `try_acquire_owned` 立即报忙。设置保存另有 8 个名额，配置资源 I/O 另有四工位。本轮独立 R0 4096 场景实际在 `/api/session/create` 收到 `configuration I/O capacity exhausted`。PY `gateway/routes/system.py:139–142`、`system.py:102–134` 没有 busy 准入，`provider/pool.py:97–107` 在首个 `await` 前整批发布，`runtime.py:1081–1149` 在首个挂起前完成读指纹、校验和写盘。若去掉提交串行，两个保存可能读同一基线后各自覆盖，两个重载也可能生成相同代际并让后发布的配置与 Provider 分叉。保留这两个不变量，拆开无副作用准备、受保护的版本核对及提交和须按序的副作用，移除名额拒绝。跨 config 归属用屏障分别验证等待重载、旧指纹冲突及独立配置资源读取。信心高。

2. **[B] 显式连接数在真正的配置入口已经缩窄。** 位置 `config/catalog.rs:405,587–595`、`config/input.rs:557–579`、`config/snapshot.rs:276–284`、`provider/transport.rs:163–181`。目录把 `Kind::Int` 归一成 `i64`，Transport 的正 `u64` 支持无法覆盖公开配置的 `2**63` 起点。锁定 PY `config/models.py:250–262` 仅约束正整数或 `None`，`provider/transport.py:40–51` 原值送 httpx，材料实测依赖也接受 `2**64`。独立用两版真实 `/api/system/reload` 实测 `9223372036854775808`，PY `ok=true`，R1 `ok=false`。一并核对同一转换入口经过的显式图片预算，以及 `boundary/provider.rs:154–188` 对 `max_retries` 的 `u32::MAX` 和对 `max_retry_delay` 的 `i32::MAX` 拒绝，PY `config/models.py:264–275` 无相应上界。与 config、B 一并保存数值精度及配置语义，并回归文件、保存与 reload 入口。计数实现可保持实际活动数，独立处理配置值的精确表示。信心高。

3. **[B] HTTP/1 响应仍有 Rust 独有的字段条数拒绝，底层超时阶段也有差异。** 位置 `provider/transport.rs:196–208,309–349,374–384`。锁定 Hyper `1.13.0` 的 `proto/h1/role.rs::DEFAULT_MAX_HEADERS` 为 100，reqwest `0.13.5` 未覆盖。锁定 httpcore `1.0.9` 的 `http11.py:45,140–218` 将 100 KiB 用于不完整事件，读取按各次 I/O 计时，写入也有独立计时，PY `provider/transport.py:27–37,270–301` 再叠应用期限。reqwest `async_impl/client.rs:2678–2695,3093–3109` 从整次发送起给等待响应头开启一个 1200 秒计时，包含连接后写入和此前的读取耗时，缺少对应的独立写阶段。例如显式应用期限大于 1200 秒时，写入与读取分别在 1200 秒以内但累计超出，会在 Rust 提前失败。实际黑盒给健康 SSE 响应附 101 个小字段，完整头区小于 4 KiB，同一控制响应两版成功，宽头 PY 一次成功，R1 请求两次后失败。应由传输与依赖维护者恢复按阶段的计时、错误分类及 PY 的 HTTP 解析语义。字段数量提额无法恢复该语义。信心高，长时间 I/O 差异为源码证据。

4. **[B] Anthropic 的 `message_stop` 提前结算并释放连接。** 位置 `provider/transport.rs:372–432,1072–1075`，R0 已有此路径，冻结版本仍保留。PY `provider/anthropic/provider.py:449–488` 在 `message_stop` 产出权威块后继续迭代 HTTP body，`agent/react_loop.py:579–659` 消费到生成器结束。锁定 httpcore 的 `http11.py:196–207` 和 `connection_pool.py:401–420` 在响应结束或取消关闭后才归还池。独立真实网关实测显式 `1`，fake 同一个 chunk 下发正常正文及 `message_stop`，用 `asyncio.Event` 扣住 HTTP 零块。PY 已发布用量、第二请求登记在途后仍未进入上游，首轮尚未结算。R1 在释放屏障前首轮已成功，第二请求实际入站。末段 HTTP 读失败也会因此被提前的成功盖过。应复现 PY 的权威块消费、继续读和 finally 关闭边界，取消时允许及时回收。增加带屏障的末帧、HTTP EOF、尾段中断和同池队首验证。信心高。

5. **[B] C 的流与历史资源拒绝仍覆盖公开 Provider 路径，B 的出站也须独立验收。** 位置 `agent/stream.rs:335–405,481–496,625–675,743–771`、`agent/history.rs:1000–1009`、`storage/executor.rs:73,149–157`、`platform/gateway.rs:281–288`。运行真实 WS，fake 依序发 17 个各 1 MiB 的普通文本 SSE 事件。PY 成功并回传 17,825,792 字节，R1 终态显示 `model stream exceeded the agent budget`。另有 262144 帧、最终和中断快照的 16 MiB 测量、工具 ID/名称 4096 字节拒绝。PY `agent/react_loop.py:579–659` 按内容、配对、权威块和结束判据消费，行和历史均无这些 Provider 流额度。公开 2000/4096 用例在 create 还未走到 Provider 时触发 C 的 live window 或 storage 准入，有时也触发 config I/O。B 的 WS 有独立帧和投影实现，PY `gateway/frames.py` 的 8 MiB 分片软阈值与 16 MiB 单帧硬限、`gateway/server.py` 的每连接 128 MiB 待发字节仍须遵循。协调 C/B/config 删除无依据的拒绝，保留单 SID 顺序、历史提交及分片语义。集成后原负载复跑，分别核对完整正文、工具配对、公开 WS 事件顺序、持久化和中断。信心高。

6. **[B] 工具 JSON 仍拒绝 Python 可接受的深度和精确整数。** 位置 `provider/decode.rs:170–181,229–274,351–430`、`provider/wire.rs:111–132`，锁定 `serde_json 1.0.154` 默认递归层数。`oversized_integer` 明确把超过支持位宽的合法整数改成 `arguments_error`。Anthropic 直接对象还可能先在外层 `Value` 解码失败，使整个块被跳过。PY `provider/base.py:151–195` 对参数使用 `json.loads`、object 和 UTF-8 校验，锁定解释器已验证 512 层和大于 `u64` 的精确整数。Rust 现有 `out_of_range_anthropic_wire_number_keeps_pairing_in_stream_and_sync` 验证了保留配对的降级，而合法参数经过它会变成工具错误回执。跨 Cargo、`Document`、工具执行和历史重放恢复精度及深度语义，继续拒绝畸形 JSON、非对象或不可编码 UTF-8。回归须用实际双协议流式和同步逆向验证精确值、配对及重放。信心高。

7. **[B] 128 MiB 请求用例在验收正文前 panic，连带覆盖率缺失。** 位置 `provider/tests.rs:1591–1628`、`provider/wire.rs:222–237,296–301,362–365`、冻结 `run-coverage:16–20`。真实 loopback fake 已收到并解码第二个请求，`model == "large"` 断言通过。默认 `explicit_cache_mode=true` 会把末条正文转成文本块数组并挂缓存控制，测试却对整个 `content` 调 `.as_str().unwrap()`。PY OpenAI 序列化同样支持显式缓存时的文本块，现象符合线形状。修正断言读取数组里的文本块，保留 128 MiB+1、全字节比对、首调用屏障、完成和取消验证，重跑完整集合及覆盖率。信心高，本轮完整测试及冻结覆盖率脚本均复现。

## 建议与剩余正确性检查

- **[S] SSE 工具终结有跨 `await` 的半提交窗口。** `provider/transport.rs:1078–1141,1158` 先更新同一 `Attempt` 的文本、usage 和待完成工具的 `emitted`，等 blocking worker 解出 `ToolFinal` 后才安装结果并交帧。此间取消或 resume 取快照，可见这个事件的文本，却把它同一事件终结的工具仍视为未完成。PY `provider/openai/provider.py:389–444` 从更新正文到安装已解析工具再 `yield` 没有挂起，`agent/react_loop.py:659–686` 据快照补提交已终结的工具和配对结果。此窗口 R0 已存在，解除参数额度后可以用大参数直接放大。应把重解析留在 blocking worker，把事件快照与最后结果原子发布，并用屏障停在 final parse 前验证取消、快照及 pairing。`state.openai/anthropic` 和未封存快照还会在 Tokio 线程持锁复制任意长度的正文或参数，建议同一修复把大复制移出该临界区并保持事件一致。信心高于具体交错，未做这项白盒复现。

- **[S] 保留代际发布的互斥，补晚绑定和旧实例关闭生命周期。** `provider/pool.rs:147–246` 在锁内比较 expected 后整批发布，`provider/mod.rs:292–371,517–526` 让任务登记和关闭共用同一切点。删除这两个锁会允许重载互相覆盖，或在 tracker 已被关闭后遗漏工作。正在运行及退避中的请求保留旧实例符合 PY `provider/base.py:274–294,342–359`。另一方面，`agent/stream.rs:177–211` 在可挂起的 `prepare_leased_window` 前得到 lease，重载可在窗口构造期间发布，随后尚未登记为调用的 lease 仍向旧端点发请求，也可在 shutdown 后持有闲置 client。PY `agent/react_loop.py:471–494` 构造窗后晚解析，解析到首次迭代没有挂起，旧实例按在途归零关闭。与 C 在真正发起的切点验证代际，保证基于同一代的模型、窗口与 transport，保留已登记调用的旧代际和重试。公开网关用显式路径，另一个库入口 `Provider::new → follow_source` 可在目标 B 构建时遇 C 替换后直接返回 `Ok(())`，调用有机会解析仍驻留的 A。建议用确定性屏障覆盖 B、C、关停和未启动 lease。信心高，晚绑定与自动跟随交错为源码结论。

- **[S] 核对生产缓存 owner 队列，保留同 SID 事务顺序。** `platform/gateway.rs:288 → provider/ledger.rs:58–96,125–136,181–196,663–715 → storage/database/worker.rs:32–33,64–90,331–335`。新测试 `tests/database.rs:555–625` 确实证明四个独立 SID 卡在准备和真实 DB 读之间时，第五个能提交，但没有压满生产 `Main` owner 的 64 槽和 1 秒排队期限。PY `context/cache_ledger.py:406–449`、`context/cache_store.py:168–176,330–336` 的 250 ms 是数据库锁等待，读、判、写在事务内，成功回执依赖 commit。Rust 同 SID 锁防止读旧 head 后 `clear` 穿过准备间隙，然后旧 record 重建刚清理的 head。SQLite 独占连接和修订核对也有相应不变量。C 应保留 owner 及真实 SQL 错误，去掉队列拒绝和排队时限。`tests/database.rs:487–495` 只测到 clear 先行，建议另外用屏障先挂住同 SID record，再发 clear 和独立 SID，检查 clear 后空账、无迟写及其他 SID 可提交。信心高。

- **[S] 保留 token 精确值和真实 SQLite 范围，按实际 Python 转换位置判断。** `provider/token_count.rs:24–57,71–77` 已修复 4300 字符误用于浮点字面量。界限来自 CPython 的十进制整数文本转换，`decode.rs:592–600` 却把它套到 Anthropic 每次输入合计，包括同步请求的中间求和。PY `provider/anthropic/stream.py:331–343` 在终结时把合计做十进制日志转换，`provider/anthropic/provider.py:391–418` 同步路径先给 Python `int` 求和后直接构造 `LLMUsage`。在同步 provider 边界，两个合法 4300 位字段可产生 4301 位结果，Rust 在该处提前报 `Overloaded`。建议以 PY 的输入和最终输出序列化边界做差分，检查 `agent/stream.rs:573–585`、`agent/mod.rs` 的原生量汇总是否提前丢弃 `exact_counts`。保留 SQLite 真实整数表示的诊断，并防止拿影子数值当作精确值。信心中高，超宽合计后续各消费端未实测。

- **[S] 补连接复用、默认 2000 和 4096 的分层证据。** 冻结 `blackbox.py:67,248–289` 上游总发 `Connection: close`，仅证明排队和断开，测不到同 socket 复用与 idle 回收。`transport.rs:1277–1314` 的 2000/2001 断言只直接驱动 `Connections::acquire`。`provider/tests.rs:1518–1588` 用 4096 个确定性媒体读屏障证明 R1 后续真实 HTTP 可过，同时解除 admission 和 media 工位，直接拿 R0 跑该测试会先卡在四个媒体读，无法单独证实 4096 拒绝。增加可复用连接的请求及回收断言，保留取消与错误阶段。为 R0 admission 单独挂在已登记且不经过旧四工位的阶段，公开路径保留原负载及达到阈值的判据。信心高。

- **[N] 修正文档与证据边界。** `D/provider/decisions.md` D-provider-03 将 128 MiB 用例记作已验证完整回合，应改为实际只确认已解码入站且断言失败。D-provider-09 的大媒体用例证据是两条 50 MiB 元数据引用都进入 read，且因读回字长不符得到占位，`provider/tests/repair.rs:991–1023` 只验证选择与降级。真正发送的保留图片字节另有小样本覆盖。保持 PY `provider/media.py:70–108,136–151,171–180` 的已配置策略及请求内缓存，并核对 C 的真实 media capability。信心高。

## 已核对可保留的同步和边界

- 正常配置的缺省 2000、`null` 对应 httpx 默认 100、显式 1/23，以及 `min(n,20)` 的 idle 配额有 PY 依据。`Connections` 的队首互斥只协调该配置池，取消会释放队首锁位，permit 的 RAII 整体保留。不同 provider/新代独立，失败响应体读完才归还，重试退避前归还。头和非流式总期限覆盖排队，120 秒 SSE idle 只等待完整行，慢消费者等待处没有合成五秒期限。物理连接边界与底层阶段的剩余差异见上。
- `send_event` 的尾帧消费确认用于避免改写下一事件的快照，单 SSE 事件可产生任意数量的帧。`transport.rs:252–274,465–481` 和 `agent/stream.rs:366–384` 的 retry ACK 保证旧 draft 重置、notice发布、ACK、退避和下一次 attempt 的顺序。若先重试，快照可能已切到新 attempt 而旧 draft 尚未撤销。保留 ACK 和取消偏置，独立调用无此排队。测试证实慢读恢复、取消保留前缀、未 ACK 时取消和旧代退避，事件内 final 安装见建议。
- 媒体投影解除了额外 128 MiB 夹紧和四工位。视觉、单图大小、请求内 base64 字节及数量量子来自 PY `provider/media.py:70–108`，请求内按 ID 复用和每个引用与真实字节的长度匹配用于保持同一会话的引用完整性。工具 UTF-8、类型、配对及最终状态是格式和历史不变量。缓存 200 行窗口加 head 及 SQLite 短 busy 的依据在 PY `context/cache_store.py` 和 `db/database.py:65`。清掉全 Ledger 四工位和快照资源额度后，主库 owner、SID 顺序以及有损数值转换的拒绝仍各有独立理由。

## 实际命令与结果

- `git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..6d828b1da7cddc78ddbdb0913c52d2508d9142a7`、`cargo fmt --all --check`、`python3 scripts/ci/comment_budget.py` 均通过。注释扫描 1359 文件，0 违规。
- 设置 `CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。`cargo build --locked --bin wing-gateway` 通过。`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 退出 0，Cargo manifest 另报 `image`、`tracing-appender`、`walkdir` 三个未使用依赖警告。`cargo test --locked -p wing-gateway --lib provider::` 首次编译达到工具 120 秒上限并结束，续跑完成并退出 101，67 过 1 失败，失败点 `provider/tests.rs:1620`。独立临时副本运行冻结 `run-coverage` 同为 67/68、退出 101，未生成覆盖率汇总。
- `git -C "$materials/verification" archive 1ac2044309cc0e51422ebd6378449653e9299c18 | tar -xf - -C "$scratch/verification"`，临时复制 PY 环境和 R0 二进制。以复制的 `run-blackbox <mode> <case> --limit <limit> --active <n> --binary <binary>` 在独立 PID/net namespace、临时 home 和会话目录运行。R1 `bytes`、`lifecycle`、`pool one 1`、`pool null 100` 退出 0。PY `bytes`、`pool one 1`、`pool null 100`、`pool default 2000` 退出 0。R0 `bytes` 退出 0 且复现脚本预期的三类 R0 字节失败。R0/R1 `pool default 2000` 和 `admission 4096` 均退出 1，落点为公开 create 的历史 live window 或配置 I/O，材料中的原始 storage queue 失败也已核对。PY runner 的 `GATEWAY EXIT -15` 是脚本 finally 发送 SIGTERM 后的进程状态。
- 补充对照用 `unshare -Urnpf --mount-proc bash -c 'ip link set lo up && exec "$@"'` 运行独立副本的锁定 PY 解释器，由临时 fake 覆盖冻结 `blackbox` 的 upstream 和场景函数，沿用公开 HTTP/WS 驱动及退出清理。实测 `101` 附加响应头时 PY 一次成功、R1 两次后失败。显式 `1` 的 Anthropic `message_stop` 后用 `asyncio.Event` 扣住零块，PY 等零块，R1 提前释放槽并成功结算。`/api/system/reload` 的显式 `2**63` PY 成功、R1 拒绝。17×1 MiB 文本 PY 完整结算、R1 被 C 中止。测试进程全部结束，辅助副本已清理。

## 未验证风险与收口

公开 Rust 默认 2000/2001 与独立 4097 入站须等 C/config 接线后验证。尚无物理 keepalive 复用与过期回收、真实 1200 秒阶段超时、全链路超宽 token、同一 SSE 事件内 final/cancel、真实同 SID 归档与并行 ledger 交错的独立实测。当前没有可采信的 90% 覆盖率结果。审查树 Git 状态干净，仓库未修改。
