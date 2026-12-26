> 来源 `T/D/arch/report.md`，原件第 1–71 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 组独立架构审查

审查范围 `a97bd697550c1f79ef5fb9ee933c834252755772..b601787adb3258bf5029fb66f7e43a089d69e12d`。唯一行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。下文 Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对基线的 `libs/core/wing/`，证据路径相对任务材料的 `D/`。源码和现有原始日志均为只读核验。交错给出可执行复现条件，本轮未运行网关、构建、测试夹具或故障注入。

## 阻塞

### [B1] Fleet WebSocket 在 D 内独立升级，遗漏两端保活并混用关闭期限

- **位置与证据。** `config/fleet/ws.rs:201–221,308–331,361–445` 直接创建两端 raw WebSocket；转发只处理数据、Close 和读写错误。无周期 Ping、Pong deadline，所有收尾共用 `CLOSE_WAIT=1s`，关停分支使用 1001。PY `gateway/fleet/routes.py:337–358,403–433` 上游用锁定 websockets 17.4 的 `connect`，保留默认保活，显式的 `close_timeout=1` 只配置上游客户端。下游经 `gateway/server.py:580` 的 Uvicorn 0.55 默认 SansIO。D 终端的 `tools/terminal/wire.rs:30–34,135–164,174–198` 及 `terminal/logs/b4-b5-final-py.log` 已用同一 Uvicorn 实现确认下游 20 秒 Ping、20 秒匹配 Pong 期限、应用主动关闭的 10 秒握手与停机 1012。Fleet 的 33/129 连接和慢写日志覆盖数据通路，未覆盖这一协议生命周期。
- **复现。** 两边各用已升级且可写的本地原始连接，分别记录空闲后的首个 Ping，回复正确、错误及不回复三组。当前 D 两侧都不会主动发 Ping；若上游先发正常 Close，下游在 2 秒时才回复，D 的共同 1 秒期限先关闭 socket。还需把上游有数据待转发时的 Close 与下游关停分别测量。此项已由调用链和终端 PY 实证确认默认语义，Fleet 同路径需要补原始 socket 对照。
- **修法与归属。** **D / config-Fleet 本地负责。** 在各自传输 owner 恢复两端既有保活和 Close 生命周期，保留同方向数据/Close 顺序、既有 handshake timeout、上游 `max_size=None` 及下游 16 MiB。终端 `Wire` 里可复用的是传输所有权与控制帧机制，Fleet 不应依赖终端 PTY 包，也不能把上游客户端的期限套给下游。共用代码如需移动应在传输层接线，Fleet 修复并不依赖 B 的通用 WS 入口。置信度高。

### [B2] Provider 的 HTTP 客户端仍改变合法请求的响应及物理连接生命周期

- **位置与证据。** `provider/transport.rs:163–181,196–209,309–333` 应用层限制活动调用，Reqwest/Hyper 处理 HTTP/1 头、实际 socket 和 idle 池。`verify/logs/{py-live,overlay-provider}/provider-response-headers.log` 给同一上游送 101 个短头，PY 一次成功，叠加 Rust 两次上游尝试后 `error_during_execution`。退出 0 是差异探针命中。当前 SHA 的构造器仍是同一路径。锁定 Python 依赖实证 `provider/logs/py-dependencies.log` 确认 HTTPX 0.29.0 / HTTPcore 1.0.9、缺省 2000、null 100、显式 1/23，以及 connect 5、read/write/pool 各 1200 秒。Rust `read_timeout` 加首头/总期限仍没有独立的 HTTP write 阶段期限。另有 idle 容量口径差异，Fleet 的 `config/fleet/http.rs:118–135` 已按锁定 HTTPcore 的全池连接数迭代淘汰 idle，Provider 只传 `pool_max_idle_per_host`。单 socket 复用、5 秒到期和 2000/2001 实测各自成立。
- **复现。** 沿用 101 头正反供给，加真实 h11 未完成 head 字节边界。连接计数取显式 23，保持 22 条响应体未完成，让第 23 条完整返回，观测对应连接是退役还是可复用，再开一条请求核对 TCP 身份。用受控时钟及不读取 request body 的上游分别触发 write/read，避免靠等待 20 分钟推断分类。保留备选 Provider 在本池等待期间先完成及真正取消后归还的既有断言。
- **修法与归属。** **D / Provider 定义并验证行为，Cargo/HTTP 依赖由专职集成 〔执行身份〕 接线。** 恢复锁定 h11 的未完成头字节语义和 HTTPX 的连接生命周期。Fleet 的逻辑可提供对照，但其 pool timeout 为 None，Provider 自身还有 deadline 和 TLS，两者直接共用整个客户端会混淆策略。不可单纯提高 Hyper 头数。保留鉴权、错误归类、旧代 lease、取消、响应消费到达真实归还点。置信度高（头数、默认策略和缺失 write 配置），中高（idle 计数交错待实网复验）。

### [B3] 配置与业务 JSON 仍有跨边界的整数、层深和 YAML 表示门槛

- **位置与证据。** 最终提交已使 `max_connections=2**63` 至 `2**64-1` 成功设置、保存和重载，Anthropic `max_tokens=2**64-1` 完整发送；更早叠加日志里的 `2**63` 失败已过时。最终 `config/wide/{product.sha,py.log,final-r1.log}` 仍记录 Python 成功而 Rust 拒绝 `max_connections=2**64`、`max_retries=4294967295`、`max_retry_delay=2147483648.0`、`image_max_bytes=2**63`。拒绝点分别见 `config/catalog.rs:385,572–609`、`provider/transport.rs:163–181`、`boundary/provider.rs:148–181`，及同源图片配置归一化。`provider/decode.rs:275–310,451–473` 和 `config/settings/save.rs` 继续走 serde 的默认深度或 `Value` 表示。PY 已有依赖探针确认 512 层合法 JSON 与工具整数 `2**64`，Rust 小层数组与宽用量 token 的单测不能覆盖这些业务字段。`config/input.rs:229–255` 锁定 `serde_yaml_ng` 的深度/alias 跳转保护仍生效，`config/decisions.md` D-config-6 记录了 PyYAML 引用图与树形表示差距。循环 alias 可以被加载这一点只证明解析差异，公开有效字段是否能保存含循环值仍需以对照确认。
- **复现。** 重放 `config/wide` 的热重载、目标 URL 和 Anthropic 请求体断言，把 `outside` 与三个其他字段从差异预期转成两端一致。对 Provider 正文、实际工具参数和设置请求分别传合法深树、精确整数与非法 JSON 对照。YAML 以深但有效、紧凑共享且能读取/保存重载的真实配置为验收，保持非法配置错误和真实 IO。
- **修法与归属。** **D config/provider 与 B `boundary`、C 媒体及工具历史、Cargo 集成共同接线。** 保真贯穿文件、设置、Provider、执行和回放，保留数值业务约束与真实失败，给深值的解析、遍历、写回与释放一致的栈安全。未知字段可沿用已有 `RawValue` 边界做窄处理，业务字段必须完整承载。置信度高（公开已验证四个数值差异及 JSON 依赖），中（哪些共享 alias 可达公开保存路径）。

### [B4] Bash 配置正则仍因自设编译资源上限要求本不需要的确认

- **位置与证据。** `tools/builtin/bash.rs:180–211` 执行配置模式，`.size_limit(256 * 1024)` 的失败落入要求确认。PY `tools/internal/shell_safety.py:37–45` 对配置直接 `re.search`。`tools/handoff.md` 与 `tools/logs/order-regex-engine.log` 记录 `^printf yes(?:[xy]{500000})?$` 匹配 `printf yes`，当前 256 KiB 失败，去掉覆盖后 regex 依赖默认 10 MiB 仍失败，关闭 `regex-automata` NFA 大小限制的同环境探针则正例匹配、`printf no` 不匹配。已验收的大纯字面和长输入仍保留。
- **复现与修法。** 用同一受信配置跑无副作用的正例、相邻非匹配和无效模式，核对是否按既有权限流程进入 Ask。**D / tools 负责等价和权限行为，Cargo 〔执行身份〕 只在需要依赖接线时参与。** 移除两个资源型编译门槛；审批、非法模式和其他既定权限边界保持原有判据。置信度高。

### [B5] B/C 在 D 入口前后仍能拒绝业务，且同批排序只修到了 D 入场之后

- **位置与证据。** `platform/http.rs:177–227,455–507` 仍有全局连接和 data 工位；`platform/ws/connection.rs:149–171` 输入入队失败结束连接，`platform/ws/registry.rs:746` 是 `tools/host/remote.rs:399–499` 的实际 writer。C `session/owner/stream.rs:31–36,121–135,243–292` 仍在 B 的出站约束之前按每订阅条数/内存字节淘汰订阅；`agent/stream.rs:30,395–405,748–770` 和 `agent/prompt.rs:37–38,596–599,715–780` 对 D 已放行的流和 prompt 再限制，`storage/executor.rs:9–15` 对媒体/历史仍有共用工位和读工作集。PY `gateway/server.py:647–675` 的回收依据是每连接序列化的待发事件字节，`gateway/frames.py` 单独定义 8 MiB 软分片、16 MiB 单帧硬限。PY `agent/tool_executor.py:181–214,342–380` 在默认无用户 Hook 路径按原批次任务进入同步 Todo 更新（`tools/builtin/todo.py:132–164`）。审查 SHA `agent/tools.rs:491–548` 仍以 16 项 `buffer_unordered` 并各自 await 准备。`tools/builtin/mod.rs:190–223` 与 `mutation_order.rs:21–46` 在 D 的抵达时刻才取顺位。
- **复现。** 独立 D 的远程 297 次全部接手，66 个结果在 B 输入拒绝，叠加 B 后 297/297。有 C storage 时同 SID 16 张图片经公开 WS/HTTP 逐字节读回，独立 D 仍撞旧额度。主叠加 64 项 Todo 产生订阅 `Lagged`。entry 隔离走通 64 项成功/持久结果，却只得到 20/32 正确转换，正确性复核重放 18/32；C 先挂起第 0 项准备、第 1 项先到 D，即可使 D 的正确 FIFO 执行倒序。五轮别名 Write/Edit 正向证据说明 D 消除了已按序进入后的解析重排。Fleet 516+1 与 Provider 4096+1 的正向结果依赖所测叠加，不能赋给 D 独立 SHA。见 `verify/decisions.md` 与 `verify/logs/{overlay-tools,overlay-tools-confirm,entry-early,overlay-provider,overlay-config}.log` 及所索引子日志。
- **修法与归属。** **B 负责传输入口与按连接出站字节，C 负责 agent/session/storage，C/D 共同确定批次顺位接口。** 去掉无 PY 依据的重复准入，在 C 的异步准备前登记同资源调用顺位，传批次标识和模型下标或等价预登记票，失败与取消结算顺位，保留规范路径入队、同 session Todo 原子变更和同连接 FIFO。测试同时卡住第 0 项准备和独立请求，核对 32 个预期转换位置、17 个独立工具、完整 Diff、16 项媒体、prompt/模型流跨旧值和 ACK 落盘。验收必须位于真实 B/C/D 合并树。置信度高。

### [B6] SQLite 共享队列使 Memory/Wake/Usage 再受拒绝，Audit 可在进入真实 SQLite 前丢事实

- **位置与证据。** `storage/database/worker.rs:32–34,64–90` 的每 lane 64 `try_send` 与 Main/Usage 逾龄；D `services/memory/mod.rs:318–357,390–418` 让读与写走同一个 DB 口。`platform/gateway.rs:262–270` 把 Main/Usage 读口传给 `services/ops/mod.rs:45–68`，Audit 在 `services/ops/audit.rs:554–569,599–649,671–711` 进 Main 排队前开启 5 秒**批次**截止，250 ms 让行切片与 Usage 读见证。PY `memory/sqlite.py:678–737` 的 Memory 写队列无界且一个 writer，文件库读独立 WAL 快照；`audit/writer.py:66–102,122–152` 是独占 Audit 连接，真实 SQLite busy 与 5 秒 flush 分别计时。`services/ops/audit.rs:1009` 的 `shared_deadline_checks_queued_transactions_and_subsequent_attempts` 明确钉住了 Rust 排队截止，发生于 SQLite 锁竞争之前。
- **复现。** 让一个非事务慢任务先占主 owner，保持 SQLite 实际可写，提交 Audit 事实并穿过批次截止后释放，核对已接受事实是否落盘。另以慢 Memory writer、独立 WAL 读和超过 64 的 owner 进件，确认后续真实业务、无重复、取消、重启；单独用 SQLite 外部锁/失败触发器和丢确认屏障验证真实失败和见证。`verify` 主叠加 Wake 144/144、公开背景 WS 六条 Audit 事实重启可读和 Memory 真实 rollback 都有实证，尚未覆盖慢 owner 与独立 Audit 写/见证组合。
- **修法与归属。** **C 提供适配的读写 owner，B 在组合根装配，D 负责 Audit 和 Memory 的业务入口及回执。** 主写/单连接所有权与实际 WAL 锁保留。给 Memory 读和 Audit 写、提交见证提供可验证的独立进展，去掉 owner 外的人为容量拒绝与 Audit 整批排队期限。保留 Audit 4096（含在途）、128/50 ms、5 秒 flush、确认后才宣告是否可见；保留 Memory 原业务超时、schema 栅栏和角色正确的读/写事务。置信度高。

### [B7] 门禁证据未收口到实际合并提交

- **位置与证据。** `verify/logs/overlay-reviewed-checks.log` 的 `5eca2f590511662bdf6613a476cdd0d49b238323` 构建、fmt、diff、评论预算通过，测试和 Clippy 均为 101。`overlay-reviewed/tests.log:1234` 为 1067 通过、3 失败、4 ignored，另有二进制 4 通过。三类失败详见 `verify/review.md` B6。Provider 的 `transport.rs:465–481` 按 SSE 事件等消费者续拉，C `agent/compact/tests.rs:3707–3721` 在首个文本后等未来事件产生的重试状态，造成真实屏障超时。另两项旧测试仍要求规则、rewind 曾有的过载行为。旧叠加的死代码诊断不等于当前 D 的局部 Clippy 失败。最终 `config/wide/final-*` 标识 `b601787a`，构建、Clippy 和 94 个 config / 74 个 provider 局部测试通过。较早 `verify/logs/d-coverage-final.log` 记录 D 生产行联合 93.80%（27960/29808），六分域 92.00–95.18%，有多个已知 gate 和 live 失败仍需核验状态。
- **复现与修法。** **C 和专职集成 〔执行身份〕 修复公共门禁，A/D 验证负责汇合能归因到最终 SHA 的覆盖与端到端证据。** 保留原规模，把过载预期改为完整结果与原故障断言。Compaction 由消费方在事件边界续拉再核对真实 retry/取消/进度因果，避免回退额外预读提前改变快照。最终在实际合并树重跑全包测试、Clippy、格式、注释和隔离生产矩阵。`verify/verification/coverage` 与 `entry-isolation` 的关键子命令失败要反映到进程退出码。置信度高。

## 建议与待决

- **[S1] 依赖限制要匹配 Python 的作用域。** `tools/host/routes.rs:48–60,185–201` 和 `tools/host/workspace.rs:431–455` 在 Workspace 私建 40 token；PY `gateway/workspace/routes.py:132–144` 的同步 handler、Starlette `FileResponse` 分块与同 loop 其他 `run_in_threadpool` 共用 AnyIO 默认 limiter。`tools/decisions.md` 已区分独立的 CPython `asyncio.to_thread`；四个 Read 工位有 `tools/builtin/read.py:60–68,112–121` 明示。复现应先占实际同 pool 的非 Workspace 同步路径，再核对 Workspace 进展，并验证等待与每块释放。不应为所有 Rust blocking 工作加一个共享预算。**B 组合根与 D/tools** 按锁定依赖的真实调用成员和持有期接线，保留 CPU 和文件 I/O 卸载。当前私池与 PY 的作用域差异可信，完整跨域成员待实测。
- **[S2] Fleet 上游解析和共享日志的边角仍有具体交接。** `config/fleet/headers.rs:16–23,76–118` + `http.rs:239–245` 已验证 110 个合法头与未完成 105 KiB，`HeaderMap` 仍有 32768 表示限制，HTTP chunk trailer/incomplete 部分按 `config/review-disposition.md` 待核。超多短 header 应用同一个协议夹具分别卡在读取边界内和完整结束，核对 Python 的 h11 字节式判定、重复头及响应内容；下游 B 的表示也参与透传，D 不能只调大一个计数。另一方面本 SHA `platform/logging.rs:32,47–49,189–227` 仍保留双队列和 64 KiB 行门槛；配置警告已去掉私有 32 项，PY `common/logger.py` 生产 tracing 等价路径为共用 4096 FIFO（WARN 留 64、回落汇报），已在 B 叠加以 70 KiB 原样及满载 drain 验证。应将该 B 实现实合，并对正常分流与启动/写入故障 fallback 分别观察，留住用户可见失败。**D/Fleet、B/HTTP 分别负责对应解析接口，B/logging 负责组合根。** 置信度高（源码与已有实测所覆盖区间），中（极端 header/trailer 公开端到端形态及 fallback 细节）。
- **[N1] 已有同步的职责可判定。** `config/reload/mod.rs` 的事务与发布栅栏保护读基线、备份、原子替换、auth/provider/snapshot 同代及关停；两个保存从同指纹进入会造成覆盖。`config/fleet/supervisor.rs` 单 alias worker 与代际归属防止旧 target 的故障撤销新连接。`provider/pool.rs:140–172,193–243` 的原代比较、注册后关停和旧 lease 计数防止准备较慢的旧代覆盖新代。`provider/ledger.rs` 同 SID 写序与 SQLite optimistic revision 确保 record/clear 后证据可确认；保留 Python 的每会话 200 行窗口（`context/cache_ledger.py`）。这些同步没有独立资源拒绝，每一处都有特定竞争对象。
- **[N2] 终端、Dream、Trace、Wake 窄同步和原策略已核。** PY `gateway/terminal/service.py:184–205` 的八个 live/closing 和创建锁用于启动至发布；`tools/terminal/service.rs:299–373` 有据。单 PTY input/resize 及 ACK、viewer 代际、回放快照与 live 输出顺序保留。`services/dream/mod.rs` 单生成工位对应 PY `agent/dream.py` 的 `DreamSlot`，不是候选排队额度。`services/memory/trace/{mod,worker,store}.rs` 的每格式四 active reader、每轮 64 个候选、512 KiB/32 行与 256 KiB 内容预算对应 `memory/trace.py`；同源 cursor/pending 批次得保留到事务结算，晚段失败只补未确认部分。`services/wake/{dispatch,archive,store}.rs` 的同触发器认领、同目标事件次序、归档代际、持久事实后才扣次需保留，异目标项可以推进。`TIMER_PAGE=32` 是可续查物理页，`dispatch.rs:684–719` 对在途目标排除后立即继续取页，没有 32 工位上限。Wake 失败 500 字符有 PY `wake/service.py:58–59` 依据；正文规则与容量独立。Wake list/dispatch 和 trace 扫描已核对有显式错误/状态告警，Audit 见证失败也有日志及 Usage 不确定回执，整体信号仍取决于 B5/B6 落地。

## 架构七条逐项结论

1. **分层与归属**。本差异 97 个文件全在 D：config 25、provider 15、tools 31、services 26。Python `tests/test_layering.py` 的 `FAMILIES/FAMILY_RULES` 扫描 Python，`crates/wing/tests/layer_guard.rs` 扫前端分层／TUI frame，本轮三个私有 Rust 模块的新建不触发这些登记。B/C/D 的真实归属问题为 B1、B3、B5、B6，特别是终端/Fleet raw upgrade 绕过 B 通用数据路径，公开边界需按实际入口测试。目录历史使用 C 的 `SessionStore`/`HistoryLog`，B 仍提供 confirmed sessions 门面；代际、live/archived 双重匹配及普通历史首个有效记录语义有实现和现有组件测试。
2. **最小 diff**。已逐域检查文件路径、提交和新增生产面。新增 Fleet HTTP/WS 头分界、启动取消和 MutationOrder 均有旧阈值或具体交错作为动机，删除 Provider 预算与终端 output Buffer 及其专属测试的同类行为有正向回归。未单列可安全剥离的无关文件或格式噪声。需要控制的扩大面列于 B1–B6。
3. **重复与模板代码**。Fleet 与终端各有 WS transport，Fleet 和 Provider 各有 HTTP idle 逻辑，实际行为已分叉（B1、B2）。抽取仅应限于有相同协议语义的机械动作，按端口归属保留策略差异。配置、Wake、Memory、Terminal 已按入口用 RawValue 携带或跳过特定字段，完整业务 Document 的精度/深度决策收口在 B3。
4. **抽象**。Fleet 采用 per-target owner、Provider per-generation transport、工具 per-SID/canonical-path 顺序票、Wake 同触发器/目标 owner，均有具体生命周期。订阅多层预算、Main/Usage/Audit 的用途混装和 Workspace 私建依赖 token 的抽象粒度仍不匹配，见 B5、B6、S1。
5. **契约与不变量**。核对成对 tool ID、SSE 消费/回执、归档与同代视图、真写先于 ACK、同 SID 序与 WS 顺序。未发现本差异为既有公开字段首次填非 null 而需要独立 fixture 的新字段赋值；宽整数、错误/关闭码、字段保真与通用 JSON 的已知行为差见 B1、B3。协议 fixture 如因保真修复改变形状，以真正 PY 序列化生成。
6. **整洁度**。审阅新增模块注释与提交主题，未发现本轮新增的任务号、审查分级代号或未授权政策辩护；24 个提交主题均符合类型与作用域格式。注释门禁和 `git diff --check` 本轮通过。前置分支遗留和叠加 Clippy 失败按 B7 处理。
7. **一致性与测试面**。用同一 SHA 区分组件测试、独立 D 和叠加证据。保存/热重载、合法大数据、独立进展、取消、EOF、代际、SQLite rollback 和重启各有现有证据。重点遗漏是 Fleet 控制帧、Provider 池物理边角与宽业务表示、B/C 叠加准入与同批票、Audit 专用连接和最终门禁（B1–B7）。

## 结论、核实项与置信度

**需返修。** D 自有额外配额已有大量移除。最先应收敛的 D 本地问题是 Fleet 两端保活/关闭和 Bash 正则资源门槛。Provider 传输及通用表示、C/D 同批顺序、B/C 入口与存储串行及 Audit 连接是明确的跨域交付项。最大的风险是合并后仍出现健康连接被提前回收、已确认业务调用倒序或 Audit 事实丢失。报告列出的待决按各自的实证粒度验收。

- 本轮执行 `git rev-parse HEAD`、`git --no-optional-locks status --porcelain=v1`、`git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..b601787adb3258bf5029fb66f7e43a089d69e12d`。HEAD 与审查 SHA 一致，状态为空，差异检查退出 0。
- 本轮执行 `python -B scripts/ci/comment_budget.py`，1360 文件、0 违规。用 `git show` / `git grep` 读取指定 PY 和 R0、`git diff --stat/--numstat/--summary` 核对归属与新增模块，读取 D 当前生产调用链和测试。
- 核实现有证据中的最终 D config/provider（94/74、构建和 Clippy 退出 0、宽整数字段完整往返）以及不同 SHA 的 overlay compile/fmt、Wake 144/144、远程 297/297、Fleet 516+1、Provider 2000/4096 屏障、正文 17 MiB、Memory rollback、Audit 重启、门禁失败和 93.80% 覆盖。17 MiB 首次叠加运行的 WS 成功但历史断言得到 `[None]`；相同二进制的 `verify/logs/overlay-provider17-confirm/` 重放逐字节验证了 WS 和落盘，`r0-provider17/` 命中旧拒绝。首跑历史断言差异尚待在最终合并树用明确的提交见证与重启读回复验。此列表为原件复核，未在审查树重跑构建或生产实验。
- **置信度**。对精确 SHA 的生产链、已复现数值/头数、B/C 容量、Todo 次序、Audit owner 和门禁证据为高；对 Fleet 双端由锁定 Python 路径推导的生命周期为高、Fleet 全交错实网结果待验证；对依赖极端头/YAML 表示、实际跨类别 AnyIO、fallback 及最终集成复验为中。
