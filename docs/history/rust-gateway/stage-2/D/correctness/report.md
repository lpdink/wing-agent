> 来源 `T/D/correctness/report.md`，原件第 1–99 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 组独立正确性审查

**结论：需返修。** 审查提交 `b601787adb3258bf5029fb66f7e43a089d69e12d`，范围从 `a97bd697550c1f79ef5fb9ee933c834252755772` 起的 97 个文件。Python 唯一基准为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下 Rust 路径相对于 `crates/wing-gateway/src/`，Python 路径相对于基准的 `libs/core/wing/`，证据路径相对于本报告上两级 `D/`。复现步骤供独立隔离设施执行。本轮以已提交源码、锁定依赖源码和已有日志为证，未运行网关、构建或有副作用的实验。归属标为 D 的条目可在 D 处理，跨域项需在同一实际候选上验收。

## 阻塞项

### [B1] Wake 延后准备会重排同源 Ask，D 本地

- `services/wake/dispatch.rs:98–129,162–168,845–881`。`active` 防止同源准备同时执行，但 `Deferred` 把已取出的事件移到整个队尾。`order_targets` 以准备完成的次序建立 `(source,target)` 尾链，因此无法修正此处反序。同触发器不会并发认领，仍可能以错误顺序实际进入目标 inbox 并产生有序但错误的历史。
- 确定性交错：同一已有热源的 Ask H 正等待 `subscribers` 读回，此前已释放 `ReadSession(source)`。将同源、同目标且内容不同的 Ask A、B 按顺序入待处理队列。让涉及该源的新登记持 `Resource::Session(source)`，再完成 H 的准备。A 取不到共享读租约，返回 `Deferred` 并排到 B 后。此时释放登记租约，B 可先准备并占尾链，A 随后等 B 的回执。`operations.rs:64–84,115–134` 的等待标记和活动通知提供该窗口。Python `wake/service.py:451–498,503–538` 以创建顺序执行热路径，同一轮的查询、热目标入箱与记账无这次重排。已有 `concentrated_live_events_each_consume_quota_once` 及分离目标探针的日志验证重复认领和投递阶段的独立性，未覆盖该准备冲突。
- 修法：延后的事件保留原队列位置或独立保存源内序号。暂时挂起可明确放行无需保序的后继，严禁把同目标、同类事件的序交给准备完成次序。给上述交错加屏障，查目标历史 H/A/B、三个正文与对应 `fire_count`，同时保留已证实的 Done 静息等待期间独立 Ask 先行和归档撤销用例。

### [B2] C 到 D 工具入场会反转模型批次，跨 C/D，B 还须完成订阅接线

- `tools/builtin/mod.rs:200–226` 和 `mutation_order.rs:22–46` 按 `Builtins::invoke` 首次获调度的次序登记，`files.rs:60–107` 以该次序进入规范路径锁。`agent/tools.rs:491–546` 在进 D 前等待历史准入。主叠加 `5eca2f59:agent/tools.rs:496–570` 还将参数准备 offload 并等待结果。前一模型调用可停在该等待，后一同 SID Todo 或同文件别名先在 D 登记。结果向量按模型索引整理时，副作用已发生。Python `agent/tool_executor.py:209–214,358–379` 按索引创建任务，`tools/builtin/{todo,write,edit}.py` 的相关状态修改/读改写没有应用挂起段。已有的文件路径锁、同 SID Todo 状态交换及 commit 后的事实回执均有正确性依据。
- 已有复现：同模型批次 64 个 Todo 交替 pending/completed，期望 32 个转换提示。主叠加 `verify/logs/overlay-tools/tools-same_target_todos.log` 先暴露订阅 `Lagged`。独立 C-entry 补测 `verify/logs/entry-final/entry/tools-same_target_todos.log` 已消除该观察阻挡，64 项可落盘却只有 20 个期望提示。文件别名、不同目标独立前进和取消用例在工具分支通过，无法证明异步准备反转时正确。
- 修法：C 在可挂起的准备前保留批次索引和变更登记契约，D 按该索引维护同资源入场、规范路径排队和取消释放。给最早调用加准备屏障，验证同目标顺序、取消后的后继及独立目标在前者执行阶段仍能完成。B/C 同时保留单连接有序输送，消除已知订阅条数及额外字节门，复核持续订阅和重连历史相同。避免复加整个工具批次限并发。

### [B3] 两个上传入口仍用旧配置裁决实际字节，D 本地

- `tools/host/routes.rs:581–618,742–764,775–802`。初始 `max_bytes` 在 `Content-Length` 预检用一次，又在每个实际 chunk 用一次。后续配置检查即使拿到新版，也无法挽回已被旧值拒绝的请求。Python `gateway/routes/session.py:323–329,442–453` 只在收包前用旧值预检声明长度，收完后一并检查真实字节，文件还经 `runtime.py:624–634` 转给 SessionManager 当前配置。
- 最小交错：用合法 chunked 请求和真实小文件或图片，在第一个 chunk 后保持连接。热重载将限制从低于完整样本改到高于样本，然后发送剩余字节。Rust 到 `stage_upload:597` 提前 400，Python 无声明长度可拒绝，用新值接受并落盘。稳态无 `Content-Length` 且超限时，Rust 也会在 body 中途回错，Python 在 EOF 后按完整字节数判定。该差异在当前源码成立，既有 268,501,030 字节上传跑的是同一配置。
- 修法：保留按声明长度的预检，在完整 body 收到后按当前快照裁决真实长度，留住代际文件 capability 和 staging 的关闭/磁盘错误处理。测试旧上限升高与降低、不带声明的超限、断连无落盘和归档后禁止迟写。

### [B4] 终端应用预读阻住同批 Pong，D 本地，完全背压停机需 D/B

- `tools/terminal/viewer.rs:155–179`、`tools/terminal/wire.rs:77–98,135–166`。在首条输入等待 PTY 写确认时，Rust 读到下一条应用消息即停读。真实锁定 Uvicorn 0.55.0 `websockets_sansio_impl.py:188–216,285–323` 一次处理同一 `data_received` 中所有已解析事件。普通数据会暂停之后的 socket 读取，但同批 Pong 已解析，仍会处理并取消超时。
- 最小交错：真实 PTY 输入用 FIFO 暂停，等待服务端 Ping。客户端把一条短二进制应用消息和匹配 Pong 作为一个到达批次。在终端上保持首条输入未结算。Rust 把短帧存入 `queued` 后不再 poll，Pong 无法从已缓冲输入取出，最终误发 1011。Python 同批 Pong 生效，此时没有关闭理由。`terminal/logs/b4-b5-final-{py,live}.log` 已覆盖匹配和错误 Pong、真实输入阻塞时无 Pong、慢回放、以及无后续数据的 peer Close，均未覆盖该组合。
- 修法：把底层批次的控制帧处理与应用有序消费分开，底层按 Python 暂停新传输读取并处理同批控制事件；已开始的 64 KiB 块仍由 PTY owner 结算。复验同批数据加 Pong、后续数据与 Close、替换 viewer 和进程回收。完全背压时另有已知行为差异。PY `terminal/logs/b4-b5-slow-stop-py.log` 在恢复客户端读取后交付回放及 1012，Rust `wire.rs:169–172` 只尝试一轮写，`viewer.rs:47–50,88–92` 在 stop 时立即放弃回放。要恢复这种关闭顺序需与 B 的 upgrade drain 接线，用同一慢读情形对账尾帧、关闭码与 PTY 清理。

### [B5] Provider 配置仍有未经授权的数值上界，含 D 本地可修项与 B/Cargo 接线

- `config/catalog.rs:384–389`、`config/snapshot.rs:438–444`、`provider/media.rs:138–146`。`image_max_bytes` 仍按 `i64` 解析和验证。Python `config/models.py:333–363` 仅要求 `null` 或正整数，媒体规划 `provider/media.py:105–107` 使用该显式值。`config/wide/{py,final-r1}.log` 记录 `2^63` 的 Python 热重载及真模型回合成功，审查 SHA 在配置读取拒绝。对目前 `i64` 型媒体大小，可由 D 无损保留 `u64` 范围、验证正值并精确比较，无须改变 C 的媒体引用布局。更宽字面量复用共享精确数字表示。
- `provider/transport.rs:163–179`、`boundary/provider.rs:148–198`。最后一提交确实补通 `max_connections` 的 `2^63`、`u64::MAX`，以及 Anthropic 上游接到精确的 `max_tokens=u64::MAX`；但 `max_connections=2^64` 仍在 settings 返回 `ok:false`，下一轮的请求还打到上次 `/max/chat/completions`，不能把这一轮成功计作新配置生效。`max_retries=4294967295` 和 `max_retry_delay=2147483648.0` 在文档接受后仍使 Provider reload 失败。同一份 Python 真探针这三项均切换代际并实际到新上游。`config/models.py:250–274` 无这两个 Rust RetryPolicy 天花板。`delay_after` 另有人为指数步阶，扩大表示时须保证不会在用户配置的真实上界前截平。
- 修法：D 负责单图和配置消费，跨 Cargo/边界保留精确字面量并接线至连接计数、重试政策和 notice。校验错误仍应保留，验证在更大可表达值下真实 reload、出站字段、首次成功和一次实际退避。`timeout_first_chunk/timeout_total` 的 `Duration/Instant` 表示及 `model` 窗口留作同一数值传播审计的待决项，现有证据仅证实上述具体输入。勿改既有业务钟值。

### [B6] Provider HTTP/1 库仍在合法响应上丢整个回合，跨 D/Cargo

- `provider/transport.rs:196–208,309–343` 使用 Reqwest 0.13.5 的 HTTP/1 client。Hyper 1.13.0 `proto/h1/role.rs:31,1045–1056` 默认最多 100 项。Python HTTPX 0.29.0/HTTPcore 1.0.9/h11 0.16.0 的 HTTP/1 接收以 100 KiB **未完成事件字节**判断，缺少 100 项拒绝。`verify/logs/{py-live,overlay-provider}/provider-response-headers.log` 同输入给 101 个额外短头。PY 一次成功；Rust 请求两次，最终 `error_during_execution`、正文 0。两边探针均以检测差异为成功条件。该项与终端 WS 的 128 个握手头策略不同。
- 同一 transport 的上下层时钟及回收仍有差。PY `provider/transport.py:27–51` 构造 5 秒 connect、1200 秒读/写/池，`httpcore/_async/http11.py:80–106` 先发完上传再读响应头。Reqwest配置了 read，加上应用 header/total 和池等待，并未实现独立的逐次上游写期限。另有可核实交错：一条完成的闲置 socket 放置期间无请求。PY `provider/pool.py:6–8` 和 HTTPcore `connection_pool.py:270–299,418` 只在池请求进退时巡视，而 Reqwest `async_impl/client.rs:979` 打开 Hyper-util 0.1.21 `pool.rs:425–459` 的定期驱逐，足够长的无请求阶段可见提前 EOF。锁定 HTTPcore 淘汰 idle 时按所有物理连接数比较 keepalive 上限，Reqwest 的 idle-per-host 另计。持住 20 条上游连接再完成第 21 条，请求不再进退时可观测已完成 socket 的差异。
- 修法：同一低层 HTTP 实现处理实际 h11 的阶段和物理池契约，保留默认 2000、`null` 的 100、显式值与真实池等待，保持 401/429、截断和 body EOF 归还。用合法短头跨原数量的真实 WS 回合、写侧受控阻塞、持住连接时观察完成 socket、无访问的 keepalive 及 reload/cancel 验收。仅调高 Hyper 数量没有解决这些阶段和单位差异。

### [B7] 深文档及有效整数仍被共享表示拒绝，跨 D/B/C/Cargo

- 设置 `config/settings/save.rs:28–53` 先拿 `RawValue`，随后仍构建 `Document`。YAML 读和回读用 `config/input.rs::yaml` 与 `config/settings/emit.rs` 的 `serde_yaml_ng` 0.10.0，依赖对 128 层和别名跳转 `events.len()*100` 有硬限制。`config/review-final{,-py}.log` 与 `config/review.md` 的冻结请求实测 135 层 JSON、合法共享 YAML alias 在 Python 通过、Rust 拒绝，另有合法 135 层 YAML 热重载实测。被拒的设置无法经实际磁盘写入/激活。
- `provider/decode.rs:45,211–222,275–310,453–471` 仍受 serde_json 1.0.154 默认递归深度与 `Value` 数值表示影响。D/provider Python 探针已接受 512 层以及大于 `u64` 的工具整数。当前 Rust 参数会变成显式错误，避免把舍入后参数执行，具体能力仍缺失。`tools/host/routes.rs:297–327` 也先把整个注册 body 构成 `Value`，按同一默认深度拒绝。可在已经注册连接上提交完整合法工具定义加 135 层未用顶层字段，Python FastAPI `gateway/routes/tools.py:27–43` 进入注册，Rust 先 422。这个注册例为静态路径，已实测的是设置和 Provider 参数。
- 修法：跨域统一栈安全、无损的数值/文档表示和 YAML 共享别名，覆盖加载、保存备份与重读、工具 WS、模型参数执行及历史回放。只消费几个标量的入口可在 D 局部先只解码声明字段，保持完整语法校验。保留实际协议和文件合法性判断，避免增加代用的树深、节点或 aliases 上限。

### [B8] Bash 模式仍因 256 KiB 编译体积上限改变业务判断，D 实现、Cargo 接线

- `tools/builtin/bash.rs:195–212`。`^printf yes(?:[xy]{500000})?$` 对正常 `printf yes`，Python `tools/internal/shell_safety.py` 的 `re.search` 接受。已有 `tools/logs/order-regex-engine.log` 记录 Rust 应用 262144 字节、库默认 10485760 字节均 `CompiledTooBig`，锁定低层库可使用 `None` 并得到同一真实匹配。`verify/logs/overlay-extra-tools/tools-whitelist_regex.log` 真网关中长字面量和 64 KiB 以上快路已通过，`compiler-cap` 仍落入额外确认。这是资源拒绝，已有效的用户授权规则未命中。
- 修法：用支持取消该资源限制的锁定编译接口，保留现有语法兼容和权限判断。原命令、合法正例、明确不匹配负例、真实编译错误都过公开入口。避免靠替换固定值改变复现阈值。

### [B9] Audit 专用连接尚未恢复，Memory 查询仍被单写者拖住，跨 B/C/D

- `platform/gateway.rs:262–265` 将共享 main 与 `usage_reads` 传给 `services/ops/mod.rs:45–68`。`services/ops/audit.rs:554–569,599–648,671–712` 在同一 5 秒写截止内做 250ms 尝试，且确认丢失回执使用 Usage 读者。Python `audit/writer.py:32–49,66–96,122–152` 有独立写连接、按事实/批次真实事务执行，5 秒用于 flush。保持一条 main 作业挡在 SQL 前，提交 Audit，Rust 即使无真实 SQLite 锁也可能被底层一秒队龄或整批写截止挡掉。切换为无界 C 入口也仍有后一层截止。若真实前批回滚在截止附近，Rust 健康分拆行可沿同一 deadline 未开始事务就丢失。保持 Usage 查询未返回并使 Audit 请求丢确认，数据库已经有事实，Rust 的同读 lane witness 连续失败，Usage 可在 prefix 栅栏见 `audit flush did not confirm its accepted prefix`，直到读者恢复。已有真实重启证据只证明无竞争路径。
- `services/mod.rs:82–84`、`services/memory/mod.rs:360–418,444–453`、`memory/trace/store.rs:57–79` 把 Memory 查询、Trace 读和写都交给 `storage.memory_db`，仍用单写连接。Python `memory/sqlite.py::_read` 每个查询各开 WAL `mode=ro` 快照，写端单 owner。冻结一个已开始的写事务，后续正常查询在 PY 可读上次确认快照，而 Rust 等写到自己的查询 deadline。保留初始化和同写者顺序，撤销跨读写的无业务依赖串行。
- 修法：C 提供同一 canonical WAL 的独立 Audit writer、独立 witness 和 Memory read 路径，B 装配，D 清掉共享 lane 才需要的人工写窗口，同时保留 4096 含在途、128/50ms、真实 SQLite busy/rollback、确认不确定提交和关闭排空。给真实 SQLite writer 与读者分别加屏障，用超过 64 个已接任务、慢写期间独立读、健康拆分行及丢回执恢复验证。保留用户指示的现有 Usage SQL 业务 deadline，分开报告它与 Python 的差异，不把底层排队策略当成同一个 deadline。

### [B10] B/C 仍决定 D 公共链路能否完成，跨域集成门禁

- 审查 SHA 的 `agent/tools.rs:31,491–507,549–563` 仍有并发 16 和结果媒体结构门，`storage/database/worker.rs:32–33,65–90,329–337` 仍有 64 进件及 1 秒队龄。D 去除了本层资源门，`verify/logs/d-bounded/tests.log` 的 16 个 ReadImage 仍因 `storage queue is full` 失败。D 原版真 Wake 扇出 144 的 `verify/logs/d-live/wake-fanout144.log` 得 `64 done/1`、`38 failed/0`、`42 active/0`。远程工具 297 次同一释放窗口，`verify/logs/d-live/tools-remote_global_burst.log` 显示 297 进业务但 66 个 WS 入队拒绝。C agent、会话存储和 B `platform/ws/{connection,registry}.rs` 的拒绝是独立故障面。
- 对应 Python `agent/tool_executor.py:209–214` 全批启动、`store/file.py::write_file` 以目标身份保护提交、`gateway/remote_tools.py` 无 RPC 条数门且同 WS 串行写。已有 CPython 真端验证支持完整 16 项 ReadImage 和 Wake 扇出。主叠加已给出可行接线证据，见下方已核实项；它不是全 B/C 的干净合并。仍需锁定最终整合 SHA，完成涉及 B 总连接/HTTP 活动门、WS 入站、订阅/历史、C 工具批次、会话文件及数据库 owner 的原场景。保留同 SID 单主回合、目标文件与归档代际、重复调用 ID 和确认后可见。最终 tests/Clippy 同样应在该 SHA 收口。

## 建议返修项

### [S1] 配置锁的发布后持有范围超过可证明的互斥，D 本地为主，接线方协助验收

- `config/reload/mod.rs:596–651,793–858`。从指纹与备份到配置代次原子发布存在明确交错。如果两次 settings 写各读相同基线，二者可覆盖同一备份。如果两个准备都从同一代提交，旧 Provider 与新配置可错配。这些事实需要同步。当前整个 `serial` 又跨 Fleet reconciliation、会话资源刷新、日志配置和设置事件确认。Python `runtime.py:1081–1149` 的写盘段到第一次 await 前同步结束，`system.py:102–134` 在其后的 Fleet 回调确实可挂起，`gateway/server.py:504–511` 只让 Fleet 自己用其 `_lock` 排序。让 A 已写盘、发布后停在 Fleet retire，B 带 A 的新指纹保存。当前 Rust B 连写盘都进不去，PY B 可以发布新的配置文件与备份，随后等 Fleet。本地断连探针已经把 guard 跨发布强制串行，证明迟到/旧基线 409，未证明独立后置工作须锁住下一个保存。
- 修法：给指纹、落盘、代际切换和已承诺发布各自可核实的顺序约束，将可挂起的后置阶段放到合适的 owner，按代防止旧结果回覆新状态。复验上述两个有序保存、旧基线 409、已写请求断连后事件只发一次、故障后关机排空。不得以删除整个正确性锁或保留全事务单工位代替缩小持有范围。

### [S2] Fleet 响应头阶段、WS 解析仍有依赖差，D 与 B/Cargo

- `config/fleet/http.rs:255–268,387–416,433–454`，Hyper 1.13.0 `proto/h1/conn.rs:180–189` 可在上传未完时读响应。现在仅 `body().is_end_stream()` 的头前路径等待 `finish`。复现交错是分段上传保持不结束，上游发有非空正文的合法早点响应并保持请求读端，Rust 先下发状态和可用正文，PY HTTPcore `http11.py:80–106` 等上传结束或真 WriteError 后才读响应。已有 99+1 连接与早空响应夹具证明池资格未提前归还，未覆盖非空响应下发和取消。D 可在下载和上传各自 ownership 明确后统一响应头交付切点，保持下游断连 499 与真实上游错误后同代撤销。
- `config/fleet/headers.rs:16–23,76–116`、`config/fleet/ws.rs:237–263`。110 个短头及 105 KiB 未完成头已有 PY/Rust 正反对照。合法短头数量仍可能超过 `HeaderMap` 的 32768 项表示，例如短重复字段的总字节可在一个跨越 100 KiB 的合法完成读内结束。chunk trailers 也走 Hyper 单独的终止头解析。WS 固定 128 项/8192 字节行/1 MiB 采用基准默认值，锁定 websockets 17.4 的 `WEBSOCKETS_MAX_NUM_HEADERS`、`WEBSOCKETS_MAX_LINE_LENGTH` 和 `WEBSOCKETS_MAX_BODY_SIZE` 显式环境覆盖尚未对齐。最小依赖复验是完整短头/合法 trailer 后正文正确结束，以及仅改变这些已支持设置再复测 WS。只在依赖确需变更时由 B/Cargo 接手头容器；保持真实帧大小、控制帧及坏握手判断。Fleet 代理的 HTTP/WS 旧阈已拆，本项不撤已有 Python 活跃连接规则。

### [S3] Python 执行器的共享范围尚未接通，跨 D/B/C

- `tools/host/routes.rs:48–60` 和 `workspace.rs:395–414,431–455` 的 40 工位在 workspace 路由内共享。PY `gateway/workspace/routes.py:76,91,119,134–147` 的同步 handler 和 Starlette FileResponse 的分步读取共用事件循环的 AnyIO 默认 40。PY `gateway/routes/session.py:367–386` 的媒体读直接构造 Response，不能归入这个 limiter。需要按实际调用确认两边成员。`tools/builtin/glob.py`、Python 文件上传与会话 list 等 `asyncio.to_thread` 则共享另一默认执行器。当前 Rust 短 Read 专有 4 对应 `tools/builtin/read.py` 专用池，这一限制成立。许多其余工作进入 Tokio 1.54.1 共享 blocking pool，其中含 Python 无同一作用域的 PTY/Provider 等工作。
- 最小交错：40 个 workspace 同步文件系统动作在受控屏障未完，比较第 41 个依赖同 AnyIO 池的文件读步骤，以及使用另一执行器的独立工作。另验证同个真实 CPython 默认执行器上 Glob metadata、上传及会话查询竞争。已验证越过旧 R0 4/8/64，不能替换这两个有效 Python 池的成员和满载语义。接线方需先核定目标 Python 解释器的 worker 数公式、进程可见 CPU 与实际 caller 集，再只把同池成员纳入等价等待；共享 Tokio 执行设施出现跨业务饥饿时按实际阻塞交错解决。不得引入第三套全局预算。

### [S4] Audit 饱和一轮后日志告警永久静默，D 本地

- `services/ops/audit.rs:343–348,379–412,725–755`。首次满时 `warned_dropped` 置真，`settle` 更新 finished 后从未复位。Python `audit/writer.py:66–81,136–144` 每次满有首次告警，回落到 2048 时会记录本轮掉量并重新武装。可冻结 writer 填满并令额外行掉落，排空，再重复一轮。Rust 只有第一次警告，第二轮仅指标累计，且已恢复状态和每轮掉量无对应告警。
- 修法：在同一 FIFO 进度锁内统计本轮掉落与 half-full 恢复，锁外报告，保持 4096 含在途和真实失败。将现有容量/关闭测试扩展为两次饱和及恢复，核对每轮落盘与掉量。

## 已核实项与证据范围

- 只读命令 `git rev-parse HEAD`、`git log --oneline R0..HEAD`、`git diff --stat R0 HEAD`、`git diff --check R0 HEAD`、`GIT_OPTIONAL_LOCKS=0 git status --porcelain=v1`。HEAD 为报告 SHA，97 个文件均在 D 独占目录，diff 检查无输出，写报告前工作树干净。通过 `git show PY:<path>`、`git grep … PY -- …` 和锁定包源码逐条追踪。`uv.lock` 的 HTTPX 0.29.0、HTTPcore 1.0.9、h11 0.16.0、Uvicorn 0.55.0、websockets 17.4、Starlette 1.10.0、AnyIO 4.16.0 已核实。Rust 侧核对了 Hyper 1.13.0、Hyper-util 0.1.21、Reqwest 0.13.5、serde_json 1.0.154、serde_yaml_ng 0.10.0、Tokio 1.54.1、regex 1.13.2。
- 配置发布和退役｜现有路径保留同指纹排他、原字节备份、提交后断连继续结算、旧代在途请求继续、新代独立进入。`config/files-{r0,py,r1}.log` 核对 64 MiB 文件、原字节备份和重载。`config/wide/product.sha` 绑定最终 SHA，`final-build.status`、`final-clippy.status` 为 0，`final-test.log` 94 项、`final-provider-test.log` 74 项通过，另有 fmt/diff/注释日志。`wide/final-r1.log` 最后仍有 B5 的失败。
- Provider｜`verify/logs/overlay-provider/` 有默认 2000 加第 2001 个等候、`null=100`、显式 1、独立池先完成、取消向队首归还、4096 在途时异 Provider 第 4097 请求完成。上游的 65 MiB SSE 与 `reviewed-smoke/provider-body17.log` 的 17 MiB 业务结果是不同场景，后者经公开 WS 和持久历史逐字节核对。`provider/logs/delivery-*.log` 验证 Anthropic `message_stop` 后保持 body 生命周期，真实尾读失败保留原分类，完成/取消后归还、401/429 重试差异、128 MiB+1 请求精确正文，以及 cache 同 SID 写者与 clear、独立 SID 先走。保留每实例池和按事件确认、进度锁、报告快照；这些证据不覆盖 B5/B6/B7。
- Fleet/终端｜`verify/logs/{r0-live,py-live,overlay-config}/fleet516.log` 的 R0 为 480 进入与 36 个 503。PY/叠加在 516 个前置上游请求仍挂住时，第 517 个独立请求完成，随后正文逐项相等并回收所有 SSH worker。配置域真 TCP 另验每 target 100/101、上传持池、断开、合法 CONNECT 原 path、WS 12 MiB 加尾帧及关闭和 16 MiB 入站消息。终端 `terminal/logs/b4-b5-final-live.log` 的 14 个隔离 HTTP/WS 场景、`b4-b5-tests.log` 39 通过；32→33 升级、4→5 replay、8→9 目录查找、慢读 12 MiB、分块输入结算与 PID 清理均有材料。基准的 8 PTY（含 closing）、创建串行、单当前 viewer、64 KiB 已接输入、8 MiB/5000 行历史和回收边界都有实际用途。
- 工具｜`verify/logs/{r0-live,overlay-tools}/tools-remote_global_burst*.log` 的真请求为 256 进入/41 quota 失败对比 297 进入、297 成功并落历史、0 WS 入队错误。`overlay-tools/tools-batch17.log` 带先前 16 个未完成的证据。`reviewed-smoke/tools-read-image.log` 对 16 个真实媒体经公开 GET 逐字节对账并核对自然缺文件失败。工具分支证据另有 9 个 Bash 前置共同进入、9 个退出回执与 PID 清理、超过 50,000 行和 8 MiB 的搜索、20 MiB Write 与长 Diff、长连接名、取消与上传临时数据清理。保留 Read 专有并行、Python rg 单行/期限、用户工具输出及文件策略和真实错误。
- Wake/后台｜`verify/logs/overlay-wake/wake-fanout144.log` 逐件核对 WS 与历史 144/144、SQLite 均为 `done/1`；`wake-controls.log` 持 72 个 `100 Continue` 的独立请求返回 200，解除后 73 个已确认且落盘；R0 同形态 8 个 503 且独立方 503。Wake 76 个组件测试日志覆盖确认后归档、取消、冷启动 261 个冻结、真正 SQL 失败、重复认领、无效历史行非成功及控制关闭。`background/return-tests.log` 191 项及 `return-background-http.log` 等覆盖 33 个 Memory 进本层端口、257 个 Dream 候选、独立 13 个 Trace 源、plain/gzip 各格式 4 槽、段事务后失败与重启只补缺段、目录整体事务失败后 0 增量、真 TCP 查询取消与重用。Dream 全局单 slot 对应 Python `DreamSlot`，Trace 范围预算、Audit FIFO、单资源排他以及归档与写回执要保留。
- 门禁与证据绑定｜`verify/logs/d-coverage-verified/summary.log` 在 `c97a381b` 的核验口径为 D 生产行 27960/29808（93.80%），六分区均超过 90%。这份覆盖与最终 SHA 的 94/74 项报告要分别读。`verify/logs/d-bounded/tests.log` 在旧 D 基线是 982 通过、4 失败，含 ReadImage 入队、归档移动时等待超时、aside 和 compaction。单跑断连配置用例通过。主叠加 `5eca2f590511662bdf6613a476cdd0d49b238323` 的 `overlay-reviewed-checks.log` 中 build/fmt/diff/comments 为 0，tests/Clippy 为 101。`overlay-reviewed/tests.log` 是 1067 通过、3 失败、4 忽略，失败为 aside、compaction 及原 history-limit 预期。Aside 与 rewind 仍要求旧 256 KiB/200 万行拒绝，保留原输入规模并改验成功与重连。Compaction `agent/compact/tests.rs:3724–3735` 在读出一条文本后不再拉 Provider frame，却等待 attempt 被丢弃。`provider/transport.rs:465–481` 要等消费者续拉才越过该事件，故屏障在新正确的消费契约下不可达。应在确认该事件被消费后再阻挡目标重试阶段，保留取消与部分状态断言。Clippy 记录跨域死代码。独立 C-entry 树使用另外一组父提交，不能替代全树 merge，entry owner 测试也仍有 1 个失败。未见覆盖、真实验收与标准全包门禁同时绑定 `b601787a` 或最终全域 merge 且全通过的证据。

## 结论与置信度

需返修并按实际最终组装 SHA 重验。D 可直接处理 Wake 延后顺序、上传的阶段配置、终端同批控制帧和可消费范围内的单图值。工具顺序、Provider HTTP/数值/文档、Fleet 依赖、B 公共 WS 和 C 存储、Audit/Memory 接线分别保留上述归属。待决还包括完全背压终端停机、共享执行器的实际作用域、极端协议表示和全包测试及覆盖绑定。实测差异与提交/依赖定位置信度高，新增静态交错尚未独立跑；其中终端取决于同一个底层接收批次，Wake 取决于租约在两个准备之间释放，Fleet 非空早响应及边角需遵循选定的真实读写时序做隔离复现。现有大量正向跨阈结果有效，无法抵消列出的可见错误或缺少的集成门禁。
