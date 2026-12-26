> 来源 `T/A/control/review.md`，原件第 1–80 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A2 独立正确性审查

**结论：需返修。** 冻结原件足以确认 R0 的六个受控场景偏离，以及修正后的归档交错双端通过。设施作为 R1 验收门仍有三项阻断：原版 Probe 的逐场景原件未留存，WS 可在旧连接被逐出的情况下报通过，Wake 可在摘要或投递损坏的情况下报通过。

审查设施从根 `339d2d53f35727f481b3523329e12e594d0e93c9` 至冻结 `dfe463ebb7a8261ca1ee67b9d249ac0d1d85ac3c`，行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，Rust 对照 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。下文 `control.py`、`run.sh`、`open_gate.c` 均指设施冻结版本。Rust 源路径相对 `crates/wing-gateway/src/`，PY 源路径相对 `libs/core/wing/`，另行标出的 Probe 和依赖路径除外。证据路径相对本报告目录。全部核对来自已提交源码和既有原件，包括只读打开冻结 SQLite。置信度高于单次黑盒结果的地方均给出对应分支或交错。未执行验证或容量任务。

## B · 阻断验收

### B1 · 两套原版 Probe 的成功现场被 pytest 删除

- **位置** `run.sh:29–39`，PY `libs/wing-probe/pyproject.toml:58`、`libs/wing-probe/conftest.py:169–189`。
- **问题与证据** 启动器设置 `PROBE_DUMP=always` 并把产物落到 `--basetemp`，继承的 `tmp_path_retention_policy = "failed"` 随即清除成功场景的目录。双端冻结 `junit.xml` 各为 20 通过、0 失败、0 跳过，`run.log` 各列出 20 个产物路径，实际两个 `fixtures/` 目录均为空。README 关于逐场景网关日志和产物完整留存的说法与原件冲突。工具断开、Aside interrupt、负向 ACK、大帧重组和慢端回收目前只有测试代码与运行结果，无法独立复查各场景的原始帧和日志。
- **修法** 设施仅对 Probe 的 pytest 运行设置 `-o tmp_path_retention_policy=all`，或将转储写到 fixture 临时目录之外。保留原场景节点和断言。冻结时按日志列出的路径检查转储和网关日志确实可读，另存新运行，原件保留。

### B2 · WS 计数可把累计欢迎误当作同时在线

- **位置** `control.py:171–211,267–326,333–370`。PY `gateway/routes/ws.py:84–127,207–220`，R0 `platform/ws/registry.rs:126–167`、`tools/host/remote.rs:152–189`。
- **问题与证据** `retained` 是 socket 对象列表的长度，收过欢迎的对象从未重新验证存活，最终 `close()` 对已关闭连接也能正常返回。实现若在接纳第 257 条匿名连接或第 129 条具名连接时先逐出一条较早的连接，两个边界连接仍能完成业务，`contract_ok` 仍为真。具名场景的边界业务也只验证会话输入，若边界连接收到欢迎但没有真实 ToolHost 归属，仍可通过。现有 R0 的 503 和 1011 各有自己的代码分支和原始记录，结论成立。
- **修法** 在边界连接完成业务时仍持有全部连接，核对所有旧连接仍可响应带唯一载荷的 Ping/Pong 并且欢迎类型及 ID 唯一。具名边界再通过原版 `test_remote_tools.py:79` 所用公开路径完成一次具名注册与调用，并确认断开只清理这一连接的归属。对本回合的 ACK、提交、结果、Done 验证相同 SID 和请求 ID，分开记 HTTP 101 和欢迎帧。PY 的同一 ID 原子预留及断开后按归属清理提供判据。旧连接无需发送大量业务。

### B3 · Wake 以小目标为结算边界，且漏验完整信封语义

- **位置** `control.py:1077–1136`。PY `wake/service.py:451–476,492–538,581–591`、`wake/envelope.py:22–59`。
- **问题与证据** 小目标先完成时，单次列表快照可读到大目标尚 `active`/`fire_count=0`。若大目标 Provider 已进入，随后 `counts["large"] == 0` 会错误报错。若列表先见大目标 `fire_count=1`，后续 `until_frame(..., "done")` 丢过该目标提交帧，缺失提交事件、错误 `sender`/来源或者只剩标题均可通过相应分支。即使读到了提交帧，公共分支也只查 `finished` 前缀。PY 冻结原件的 `large-wake/wire.jsonl:40–43` 与目标物理历史实际包含摘要和省略号，场景未把它们列为验收条件。计数取于场景退出前，晚到重复没有被覆盖。
- **修法** 用同一个接收循环按 SID/请求 ID 分别跟踪两条 Wake 的提交与 Done，等待大目标真实完成或大触发器持久终结失败。两条独立源允许独立结算，对列表与调用计数在结算后对账。校验目标提交、Provider 输入和物理历史中的 sender、来源、2000 个字符加省略号的正文、小正文原样及唯一提交。单次触发器在入队后记账，核对终态和 `fire_count`。重复投递与静息可用明确的下一业务事件或归档/重启见证划定收口点。继续用小源做正对照。

## S · 需修正的测试缺口与判据

### S1 · 第五个慢读场景的阳性路径只读取空历史

- **位置** `control.py:408–445,500–580`，R0 `session/http/routes.rs:310–322`、`session/http/wire.rs:319–352,394–429`，PY `gateway/routes/session.py:655–665`、`runtime.py:771–785`。
- **问题与证据** 四条真实大历史压住发送窗口，`read-fifth` 刚创建且始终为空。只针对非空或大历史重新设四个工位的实现也能通过。前三条剩余连接的零窗口和返回全文已验，RST 后通过空读只证明该入口仍可工作，无法单独证明该连接的资源及请求任务已清干净。场景对前四条显式请求 `identity`，压缩处理未覆盖。
- **修法** 在同一轮四条仍持有期间，以独立 SID 的第五条非空、同量级历史读作见证，核对完整内容和历史，保留 RST 前后对照。每 SID 的旧 2 工位有不同作用域，可同 SID 持两条后核对第三条，读取使用同一已确认快照。决策表分别列出两项与其它 read/work/mutation 工位、gzip 与尺寸门的证据等级。PY 的同步读视图仍须保持。

### S2 · Aside 的观察者缺失或错误终态可漏报

- **位置** `control.py:587–630,653–721`。PY `agent/aside.py:122–175`、`gateway/routes/session.py:892–940`。
- **问题与证据** 同 SID 场景的观察者若握手受拒，`ws is None` 跳过订阅和全部 WS 断言，HTTP 全绿即通过。已有观察者时，循环忽略 `aside_failed`，看到最后一个预期 Done 即退出，未核对 `started == succeeded` 或额外事件。两种场景断言的是 Provider 请求总数，未将假上游解析到的请求内容逐一对应所有闸门。当前原件可见同 SID PY 9/9、R0 4/4 的 Started/Done，Provider 数和对应 HTTP 内容吻合，早期错误的字段已修正。
- **修法** 同 SID 观察者失败须使场景失败，检查每个在飞请求的 Started、唯一终态、内容及归属。对一个处于首正文闸的请求做独立取消交错时，核对只结算被取消的请求和继续完成的成员。把 Provider 请求按模型与该轮用户问题逐条关联，并记录闸门到达及释放，佐证重复 ID 在查重处拒绝。保留同 SID 查重、快照与登记的短原子区，Provider 等待置于该区外。

### S3 · 冷开 1 秒观测会把夹具调度慢混入 R1 偏离

- **位置** `control.py:797–829,870–921`、`open_gate.c:34–45,57–79`。PY `gateway/routes/session.py:145–157`、`session/manager.py:624–666`，R0 `session/owner/mod.rs:527–548,552–603`。
- **问题与证据** Rust 前四条等待最多 1 秒后即提交第五条，即使前四个标记尚未齐。后续可能在放闸前五个全到达，却因 `before` 集合未齐仍报 `divergence`，混入夹具调度延迟。冻结 R0 四个独立 TID 均先留下标记，第五明确 503，现有结论不依赖该超时。标记的确切含义是已进 libc 打开调用的包装器，真实打开由放闸后的原参数转发完成。
- **修法** Rust 分支前四条必须各自进入包装器才发第五条。日志分别记录超时且无阳性见证、提前完成且有状态码、以及跨闸成功，超时用于判定证据不足。第五条先放自己的闸并核对 HTTP 历史，确认其余四条仍持有，随后核对四条及物理历史。同 SID 继续以唯一安装为判据：两个 resume 若同时通过内存缺席检查，必须串行复查并复用同一在场对象，避免独立实例写同一历史。

### S4 · WS 入站、出站的库默认和应用配额需分项处置

- **位置** R0 `platform/ws/mod.rs:69–82,148–160,278–284`、`platform/ws/registry.rs:110–122,639–658,673–727`、`platform/ws/connection.rs:104–170,323–376,519–548,562–603`、`platform/ws/queue.rs:184–229`。PY `gateway/server.py:580–585,644–716,803–834`、`gateway/routes/ws.py:129–173`。
- **问题与证据** A2-08 泛列相邻门。出站 1024 个槽和进程 512 MiB 会在单连接仍低于 PY 的 128 MiB 时拒绝或回收。扩容的进程级入口还可被一条正在写 socket 的连接持到 `drop(expansion)`，其间无关连接也可能等扩容，缺少跨连接顺序不变量。入站 R0 以 32 槽、每连接 32 MiB、进程 128 MiB 触发 1013。PY 锁定 Uvicorn 0.55.0 的 `auto.py` 在此环境选 `websockets_sansio_impl.py`，其 `:81,99–102,285–304,559–564` 为单连接队列、16 MiB 消息上限和暂停/恢复 transport 读入，`config.py:207` 的 `ws_max_queue=32` 未用在该实现的队列上。PY 的 8 MiB 出站分片、16 MiB 单帧和 128 MiB 每连接待发字节各有自己的口径。
- **修法** 在 B 域交接中明列每个拒绝/排队点，删除附加的进程、条数资源裁决与纯扩容工位。保留实际入站消息上限、依赖背压、单连接有序投递和 PY 出站字节语义。同连接的已序列化事件由同一个 writer 顺序写出，分片到齐前不能被该连接后续事件插队。多连接分别持有自己的队列即可满足此不变量。原版慢端 Probe 通过只覆盖场景指定的单连接回收。

### S5 · 决策表未把已实测入口与下一层资源裁决连起来

- **位置** 历史 R0 `session/http/budget.rs:8–12,53–62`、`session/owner/operations.rs:403–455`、`session/owner/mod.rs:144–153,207–215`、`agent/history_budget.rs:9–27`、`agent/history.rs:1000–1034`、`storage/executor.rs:149–212`。HTTP R0 `platform/http.rs:45–68,180–229,565–624`、`platform/gzip.rs:37–59,103–131`。Wake R0 `services/wake/mod.rs:40–47,326–352,1107,1324–1329`、`services/wake/routes.rs:245–255,341–345,488–494`。
- **问题与证据** 只删历史 HTTP 4 或冷开 4，此设施仍可能全绿，而历史响应 64 MiB、Owner 投影预算、每 SID 16 等待者门、Agent hydration/live 64/256、存储 64 准入与 8/2 执行工位仍可拒绝或强制排队。HTTP 512/480 与 feedback 工位会独立拒绝并回收连接，gzip 16/8 满时可返回 identity 或走不同的输出路径。Wake 即便丢弃单事件上限，仍有事件总量、控制、列表和归档 handoff 门。这些是执行路径上的静态发现，现有边界实验只给相应前门直接归因。
- **修法** 分别在 B/C/D 决策中落到调用链，核对满载结果和 PY 的同作用域根据。PY `runtime.py:771–785`、`session/manager.py:624–666` 是同步投影/恢复，`gateway/server.py:580–585` 使用 Uvicorn 默认 `limit_concurrency=None`，`gateway/app.py:158` 使用 Starlette gzip，`wake/service.py:451–538` 由事件 task 和持久触发器推进。未获授权的资源门默认删除。保留按 SID 的 generation/历史确认同步、关停登记和取消。例见 R0 `storage/executor.rs:157–164,205–212,224–231`，如果检查 stop 与登记任务之间能插入关闭 tracker 的操作，shutdown 可能先返回而阻塞写入仍开始执行。登记锁保护该交错，8/2 工位与 64 判拒不参与该不变量。Wake 须保留触发器领取、结算、归档协调与重复投递保护，PY 同一事件内逐个投递的顺序也须单独核对。

## N · 记录与复验口径

### N1 · 冻结名称、实际执行版本和错误类别需分开落档

- **位置** `run.sh:19–32`、`control.py:78–88,362–366,1167–1187`，`handoff.md` 及各运行根的 `command.txt`、`probe-tree.sha`、`gateway.sha256`。
- **问题与证据** 主体运行早于末次归档提交，旧 R0 `pinned` 文案断言失败的原栈仍在。首个 HTTP/WS 错误含预期的重复 ID 400，`completed_handshakes` 实际指获欢迎的连接，具名 R0 的边界另有 HTTP 101 和首帧前 1011。运行根记了 Probe 树 SHA 和二进制摘要，未单列设施 SHA 或 Rust 二进制的构建源 SHA。PY 的二进制摘要对应 `.venv/bin/wing-gateway` 入口文件。
- **修法** 交接明确主体由根设施产生、归档修正由末次提交产生，并留存每次设施和实际构建源 SHA。独立记录预期冲突、HTTP 握手、应用欢迎、首个意外业务错误及场景成功数。故障分类引用错误正文和具体验收点。

## 原件复核清单

| 检查 | 结果与证据 |
| --- | --- |
| 第五个慢读与 RST | 双端 `slow-history/wire.jsonl:52–61` 显示同一四条连接在第五次请求前后读窗为零，服务端未发送队列始终有数据，且夹具未消费正文。PY 第五条 200，R0 503 `session response encoder is busy`。随后客户端 RST，第 67 行双端在另三条仍受阻时返回 200，第 71–73 行各交付 9,438,154 字节并通过正文对账。R0 的 permit 由响应字节持有到析构。四条零窗口是 Linux 环回下的传输见证，未刻画上传、非环回和其它编码路径。 |
| 冷开 | `cold-open/wire.jsonl:104–125` 及 `.seen`。PY 重启 PID 〔本地编号〕 即五个打开的 TID，首闸占住时只见首条，释放后 5/5 200。R0 前四条 TID 〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕 到闸，第五 503 `too many histories are being opened` 早于第一条 release，4/5 200。两端各保持五条物理历史原字节，R0 第五条历史原件存在但本次未恢复成功。 |
| Aside | `aside-same/wire.jsonl:10–33`、`aside-global/wire.jsonl` 和各 `provider-requests.json`。PY 放闸前 9/9、65/65 到 Provider，最后成功数相同。R0 两项都是 4 个到闸且成功，分别拒绝 5 与 61 条。首个资源拒绝为 `aside-4` 的 503 encoder busy。同 SID 两端重复 ID 400，Started/Done 分别 9/9、4/4，历史和 metadata 按场景断言无变化。底层每 SID 8 与全局 64 分别来自 `session/owner/operations.rs:2553–2558` 和 `agent/aside.rs:84–102`，本轮被 HTTP 门遮蔽。PY 查重与 task 登记无挂起区，重复 ID 覆盖旧条目会让其失去取消归属。 |
| 匿名与具名 WS | `ws-257/wire.jsonl:767–813`、`ws-named-129/wire.jsonl:383–429`。PY 257/129 个不同 ID 走到欢迎，边界各 2 个回合完成。R0 匿名第 257 个 HTTP 503 空正文，具名第 129 个 HTTP 已升级、首帧前收 1011 `tool host attachment unavailable`，网关日志见 attachment failed。R0 各有一个边界回合完成。原日志可对账 `delivered → user_message_committed → assistant_turn → turn_result → done`，历史可公开读且有物理样本。ID 查重、连接代际、工具回调和断开归属是同步依据。 |
| 大 Wake | 两端 `large-wake/wire.jsonl:32–45`、Provider 记录、会话历史、`runtime/wing_home/core/wing.db`。两边大源 9,437,212 字节，源 Done 且正文尾标记在物理历史。直接只读数据库，PY 大小均 `done/1`，Provider 目标各调用一次。R0 小源 `done/1`，大源 `failed/0`，持久错误 `wake signal exceeds handoff capacity`，目标无 Provider 调用和历史。`runtime/gateway.log:10–13` 与 R0 `services/wake/mod.rs:937–1064,1287–1321` 同指本次单事件成本拒绝。PY 摘要发生在信封构造。该用例未打满队列总条数或总字节。 |
| 归档 | `*-archive-frozen/archive-race/wire.jsonl:8–26` 显示 Provider 首正文受闸、未订阅，归档 409 后同一闸内公开状态为 `working`。释放并订阅回合结果后，`TurnResult` 成功、同请求 Done、公开历史两条，退订后归档成功，追加返回 404 `session_archived`。归档原件 PY 2016 字节、R0 1889 字节，分别与本端归档前原字节对账。保留旧主运行的字面断言失败。PY `session/manager.py:1140–1167,1193–1245` 同步检查、摘除、移动。Rust `session/owner/operations.rs:674–677,1578–1600,1794–1817,2857–2883` 应继续保护这段交错，否则归档移动中可重新水合或让旧回合迟写 live 目录。此用例未冻结 rename/fsync 的内部窗口。 |
| 取消、断开、ACK 与原版回归 | 两侧 Probe 退出 0，每侧 20/20，含负向 ACK、Aside interrupt、工具真断开及注销、逐出/归档、分片及重放、慢端回收、Wake restart 补偿。逐场景原始文件缺失见 B1，证据强度限于 JUnit、终端日志及原版断言。受控原件能独立复查真实 HTTP RST、边界 WS 成功 ACK、归档后拒绝和大 Wake 的持久结算。 |
| 构建与范围 | `r0-build.log` 成功，`r0-rust-test.log` 25 通过、917 过滤，fmt 和 clippy 状态均 0，clippy 报三条 unused dependency 警告。PY 主体 7 通过，R0 主体 6 项偏离加 1 项旧归档断言失败，归档修正运行双端退出 0。未见 R1、覆盖率门或真实 OS 错误全覆盖的原件。 |

**置信度** 高：六项 R0 偏离的归因、归档旧断言误报、归档修正双端结果、两套 Probe 原件缺失和所列误通过路径。中：已定位的相邻静态门在 R1 的组合影响，取决于实际改动及受控交错。**待决** B1–B3 修正后的设施与证据，S 项覆盖范围在 B/C/D 与 R1 台账中的签收，R1 的前置仍持有时后继已进入业务及完整收口原件。
