> 来源 `T/global/correctness-report.md`，原件第 1–58 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Rust Gateway 全局正确性审查

冻结候选 `44562e4b166291e3ea8d2415332e04e8a989cde8`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下 B 为影响正确性的阻断项，S 为可独立修复的差异或验证缺口，N 为保留项和硬约束下的待决项。Rust 路径以冻结树为准，Python 路径以锁定 Git 对象为准。交错和输入反例标明源码推导或既有实证。本轮只读，未启动进程、运行用例或编译。

## B1 同物理连接重订可能用旧快照覆盖已交付的回合结果

- 公共最小交错。连接已对 S 全量订阅，正在接收 R。请求第二次 `replay:true`，在捕获 R 尚运行的快照后、B 的初始编码提交前停住。在该间隙结束 Provider 回合，让旧 feed 实际交付 R 的终态正文、`turn_result`、`done`。之后放行重订编码并等待 HTTP 200。新快照仍是 R 完成前的消息和状态，三个已通过旧 feed 的增量不会在它后面重放。现有 Rust 客户端按 `SyncSession` 重建显示，停留在旧历史和旧运行状态。磁盘已经确认的回合也会在该连接的投影里消失，直至另一次同步。旧 feed 先收到终态这一条件可用 `before_initial_encoding` 与实际收到 WS 帧同步，无需靠时间猜交错。
- 候选在同一 `State` 下注册候选 feed 并捕获快照，随后释放 gate。`Hub::dispatch` 在相同物理连接还有接受该类型的活跃 feed 时跳过候选，包含发生在快照切点之后的终态。提交时新初始前缀拿到较晚的 `PublicationTurn`，旧 feed 的已选事件先排空。`staged.claimed` 只能去重已向候选暂存的事实，无法补回被 `active.contains` 跳过的事实。`Change::apply` 的旧请求顺序守卫覆盖两份 HTTP 请求互相超车，最小交错只使用一次正在进行的重订。快照切点 · 投递选择 · 激活顺位 · 客户端重建
- R0 `session/owner/stream.rs:308,384` 的普通发布会送给两份能匹配的流，新 feed 在首投影后继续消费已暂存事件，存在相邻重复投递，但上述终态不会因活跃 feed 存在而从新快照后消失。PY `libs/core/wing/gateway/routes/session.py:202`、`runtime.py:707,729,1231` 的路由安装、快照捕获与 `_push_sync` 在同一无挂起区间。`gateway/server.py:644–688` 同步计费入 FIFO。终态若先发生就包含在新快照，若后发生就在快照之后投递。
- 最小修复是在每个物理连接、每 SID 的快照切点原子建立发布交接。候选准备期间仍可保留旧订阅的取消可恢复性。成功提交后必须保证切点之后的增量能在权威快照之后到达，或者提交一份已经包含旧 feed 所交付事实的切点。按实际快照 UUID 去重，保留过滤器各自独有事件和已确认写入顺序。把现有装夹扩成真实 owner、同一连接、两个 `replay:true`、门内完成回合，核对快照、终态及前缀，另留取消候选对照。现有 `preparing_initial_frames_allows_rebind_and_rejects_disconnected_instances` 使用假 owner，放门后才发送 `text`，并验证旧候选 409；它不会捕获成功重订覆盖较新投影的交错。现有用例

## S1 存储原生工作线程在突发结束后长期占用物理工位

- `Jobs::run` 在所有老线程有工作时为每个新的独立作业建原生线程，符合去除旧工位约束。操作完成后，线程在 `Blocking::start` 的闭包里把新 `Sender` 推入 `idle`，然后永久 `recv`，仅网关关闭才放掉空闲 sender。曾有 N 个不同 SID 同时进入真实文件 I/O，全部释放并返回后，候选仍存活 N 个原生线程。后继 Provider、WS、工具原生工作可在真实线程创建失败时受波及，即使该时刻已经没有一条存储作业。进程资源会随历史峰值累计，每个线程的虚拟栈和 task 槽仍在。R0 `storage/executor.rs` 的共享执行器和固定工位不会把一个无上限的存储峰值固化，旧工位不应恢复。PY `libs/core/wing/store/file.py:404–484,730–746` 的同步文件路径与协程调用方使用的公共执行器均未给每个历史峰值的存储作业永久留下独占线程。线程创建与退出 · 任务关闭
- 最小修复是没有可立即移交的工作时退出，保留已接收 cleanup、原任务跟踪和真实创建错误，保持独立 SID 入场。通过受控 N 个物理冷读同时入场、释放、核对线程退场，再对下一独立原生作业施加实际创建故障。已有冷恢复和跨阈值证据覆盖前半段；`shutdown` 最终清零不能证明在用网关的空闲回收。

## S2 Fleet 普通 HTTP 新路径边界

- 已实证修复。`ResponseWire::section` 按锁定 `httpcore 1.0.9` 每读至多 64 KiB，先查完整事件再比较未完成 100 KiB，动态增长 `httparse` 槽并按项追加。原 98,339 B、32,768 个同名头和正文 `x`，R0 与直接父均 502，最终 SHA 和 PY 均 200。同名值顺序有真实下游证据。70 KiB 单字段、两字段超过 64 KiB、完整与尚未完整 100 KiB 前缀均对照。取消路径的 `Lease` 拥有物理 `Wire` 及许可，错误或未读完下游流 drop 关闭 TCP。连接复用只在结尾可证明且无残留数据时发生，健康探针有独立连接。前置 100 连接的每 target 池有 PY `libs/core/wing/gateway/fleet/supervisor.py:34,237–242` 依据。解析 · 回收 · [四端原件与命令](../D/round5/config/decisions.md)
- S2a 上游 101 的失败仍缺目标代际处理。普通 GET 返回 101 时，候选 `proxy` 直接返回 502 而不执行 `host.lost`，同 target 的已存在 WS 仍保持。R0 同一分支也仅 502。已有实际三端材料确认 PY 502 且撤销 target；锁定 HTTPcore 按原错误进入 `routes.py:283–291`。最窄修复限普通 HTTP 的意外 101，保留合法 WebSocket 升级与已有失败 CONNECT 路由。此项是继承的差异，Fleet 新 parser 验证明确保留了它。候选分支 · PY 与 Rust 对照（`D/round5/config/decisions.md:11`）
- S2b 上传遇真实 EPIPE 且仍可读时，`send` 在写请求头、chunk 或正文的第一个写错误上提前离开，从未尝试读取该交换真正的响应。固定回环已有上游 409，PY 网关、R0 或候选的断开形态不能从单端 502 推断。第五批已把能保持读端的锁定 HTTPcore 对照与双方网关的 502 区分。最小修复或复验须把可读半连接与全断对照，分别核对公开状态、下游取消和目标代际。保留真实 I/O 错误，无自动重发。此项待区分实际端到端交错。候选上传 · [现存故障证据](../D/round5/config/handoff.md)
- S2c 新增 HTTP/1.0 复用差异。合法上游连续接收请求并先返回 `HTTP/1.0 200 OK`、`Connection: keep-alive`、`Content-Length: 1` 和 `x`。保持原 TCP 空闲，下一普通请求会复用这一 socket。R0 每次新建，PY 锁定 h11 `_keep_alive` 对版本 `<1.1` 恒为 false，HTTPcore `_response_closed` 只在双侧 DONE 才回池。候选 `response.version == Some(1) || has_token(b"keep-alive")` 让 HTTP/1.0 也回池。对每连接有状态的上游，第二请求行为可观察不同。去掉此回池条件的 HTTP/1.0 例外，保持现有 HTTP/1.1 `close`、正文结算与底层错误判据。源码反例可用两个请求核对确切 TCP 身份。另有局部折行差异，h11 先折为单空格再校验整个值，候选在每行 `trim_ascii_end`，会改变旧式响应头 `X-Example: aa  \r\n bb` 中的内部空格。该差异可在同一 parser 收口。复用判断 · 折行 · h11 版本判断 · h11 折行 · HTTPcore 写错和回池

## S3 普通 HTTP 入口仍有可分离的内部解析额度

- 冻结版仍走 `http1::Builder::new().header_read_timeout(None)`。锁定 Hyper 1.13.0、http 1.5.0、hyper-util 0.1.21。无显式 `max_headers` 或改掉聚合缓冲更无累计 chunk extension 入口。100/101 短字段门、417,792 B 未完成头缓冲门、16 KiB 累计 chunk extension 与 trailer 字节、100 trailer 项仍发生在路由/取 body 之前或期间。PY 锁定 Uvicorn 0.55.0 实选 httptools 0.9.0，真实合法 150 短字段、425,984 B 单值、17,002 B 扩展、17,000 B trailer 值以及 150 trailer 项已抵达业务。R0 与候选都继承入口堆栈的拒绝。第五批对冻结版 `/api/health` 与 Fleet 入口重跑 101 字段仍 431，PY 200。入口 · 依赖裁决与输入（`Xin/final-c512/decisions.md:5`） · [冻结复验](../D/round5/config/ledger.md)
- 这些输入的头与 body 都能在现有类型表示。Fleet 已证明动态槽和保留重复行可工作，入口侧须在实际 server parser 解除有限槽、聚合读门及累计 extension 比较，保留帧终止语义与真实升级句柄。锁定接口以及已核的发布候选均缺公开开关，简单调 builder 额度会留下容量拒绝及读写耦合。局部解析层明确可分离，依赖发布和私有接线归待决。独立的 URI、头名、异名表表示限制见 N3。

## S4 具名 DNS 的物理准入未等义

- R0 经过 Tokio `lookup_host`，受同一个默认阻塞池牵制。候选 Provider/代理首跳和监听共用实际原生解析入口，数字地址直通，具名地址可在 Tokio 工位全占时实际进入 libc，提交后取消仍追踪到物理退出。锁定 AnyIO 4.16.0 / uvloop 0.23.0 内嵌 libuv 1.52.1，把 DNS 放其公共原生池，默认 4 工位时 DNS 同时 2，显式 6 时 3。已有放闸前同输入证据为 PY 进入 2 个，修后 Rust 进入 3 个；这仍是原生执行语义差异。R0 的 512 Tokio 工位也非该规则。[真实物理交错](../Xhttp/native-dns-56dfbc23/handoff.md)
- 最窄的等义修复应位于共享原生解析接线和其物理取消/回收，保持连接时钟、首拨、错名和 errno。当前依赖没有等义 libuv 执行入口。交接的三路 libc 实测可作为验收点，缺少共享实现不能拿 Provider 私有工位或全局 Tokio 额度替代。C/D 早期共同池材料也分别记录 Memory GET、健康 Usage、列表和 FILE 最终写的真实执行成员差异。该批证据证明已放开旧分支和保持业务可完成，具体成员的 PY 等义仍需用相同冻结输入重新确认。[D 真实分段](../D/round4/verify/decisions.md) · C 最终验证（`C/verify/decisions.md:96`）

## S5 Codec 结果交接的收尾覆盖不全

- `platform::blocking::start` 在线程中持有 `_lifetime` 到 `send` 返回。接收端先 drop 时，失败的 `send` 归还结果并在工作线程释放，现有测试确实对这条路径卡住析构，验证任务令牌仍持有。另一个合法交错是工作线程先成功 `send` 大结果，接收 future 尚未取走结果即因连接取消丢弃。令牌已经退出，大结果在接收端析构，`Dns` 的 socket 地址数组风险较小，实际大压缩、解码和初始编码结果可显著增加析构工作。等待任务令牌本身无法证明这种交错的物理释放。R0 多条路径由共享 `spawn_blocking` 和旧准入跟踪；没有同一新交接测试。PY 无原生 codec 跨线程结果槽，其同步路径在弃值后才能继续，已有运行中的库作业另由真实工作持有。交付与析构 · 取消测试先后顺序
- 最小回归在 native send 已成功、上层尚未收结果时确定性取消，检查响应资源析构相对于对应关闭跟踪的顺序。若需修复，令牌与未被认领的结果一起移交，或在取消路径由原生持有者回收。保持死等以前的物理作业与后续独立工作的隔离，无需引入工位。

## S6 真实 metadata 写失败时，普通输入的送达 ACK 仍与 PY 不同

- 合法普通 send 的 metadata staging 或提交前 `fsync` 返回真实 EIO。候选在 `live.save(meta).await?` 成功后才发 `delivered`、入队。该故障返回错误、没有 `delivered`、不会发 Provider。R0 同样先保存。PY `libs/core/wing/session/manager.py:1718–1727,1772–1793` 在普通校验和可用性通过后先 `emit(DeliveredEvent)`，`session/session.py:1484–1502` 随即落 metadata，失败回滚 title/interaction 并抛出，未入 agent。PY 客户端可看到 `delivered` 后 HTTP 错误。这是继承的可观测差异，此轮的正常写入、历史 append EIO 和故障工具事实都无法裁决这一 metadata ACK 顺位。候选 send · 真实写入和围栏
- 最窄复验在实际 metadata 写点注入故障并观察 WS ACK、HTTP 响应、Provider 零次和失败后重发。若对齐继承行为，将送达确认移到相同的有效性预检后，并保住请求 ID 认领至失败回滚，维持入箱和持久确认的现有区分。定向 Ask 的写入窗口另行按自身语义比对。

## N 已核的关键不变量与不可分离表示边界

- **N1 入箱、回合与磁盘所有权。** 同 SID 的 `load_locked` 背靠 canonical gate，打开前后复查归属。`preflight`、`InputClaim`、队列和 `steer_batch.confirmed` 防止相同 ID 在异步准备、已落盘未结算窗口重入。1024 recent 是 PY `agent/inbox.py:64–94` 的历史判据。单主回合由 `can_start_turn`、唯一 agent owner 和状态切点保证。回合实际结算核实历史 tip 对应的持久 `turn_result`，而后选择普通报告和 Wake，当前回合存在的退出标记随真实 owner 完成。归档先 drain 已加载 worker 和 Wake 写归属，再移动并核对代际。SQLite 独立读/写 owner 保留接受操作的真实事务回执，丢回执可见，关停等待写端消化与读者退出。PY `session/manager.py:1718–1727` 的无挂起输入区和 `store/file.py` 的同步修改有实际冲突依据。R0 正负对照分别卡住 64 入箱、第 5 个恢复和第 3 个扫描，C 正向在旧门仍卡住时暖 SID 进入并实际结束。`0`之外，受验父的 1024/1025 steer 都逐一核验 HTTP、真实 Provider 合并输入、磁盘序列、最近窗口淘汰与后继回合，归档/恢复和读并发落到实际文件。旧阶段红项留存，未提高限时。打开与关停 · 主回合 · 结算 · 归档 · SQLite · [原规模证据](../C/verify/decisions.md)
- **N2 WS 计费及工具事实。** `Journal::publish_fact` 确认 append 并同步选择事实顺位，释放 tip 后等待编码/准入，`PublicationTurn` 保住活 feed 的队列次序。`Outbox` 对实际序列化分片总字节逐连接收费，含在写与已预备待顺位的 event，同一工作可共享不可变帧，计费分属各连接。直接宿主调用用独立 writer 与写回执。发送前取消和过期不写，已开始而无法结算的部分帧隔离 socket，断开清理 generation、工具挂起和计费。PY `gateway/frames.py:35–39`、`gateway/server.py:644–712` 的 8/16 MiB 和 128 MiB，以及 `gateway/remote_tools.py:176–186` 的直发锁和截止有对应依据。B 父和 `b903071a` 的私有观测副本分别验证 33 个 4 MiB 真 Write，31 条保持计费，下一实际帧超过 128 MiB，慢端真实 1013。健康端按磁盘 UUID 顺序收到 33 份完整正文、ACK 与终态，另有同门内独立 SID 完成。第一准入暂停时第二同 SID 事实已落盘且完成准入。已见快照 UUID 晚发零计费，真实 `pthread_create` errno 11 后文件与事实仍在，健康端有 `error_during_execution` 和持久 `done`。`error_max_turns` 压力脚本证明终态、顺序和完整性，其成功业务回合需结合正常工具及后继原件判断。超额真实历史冷 GET 读回 134,218,621 B，订阅 200、慢端 1013、连接可替换。分开对待 B1 的重订往返顺序。Journal · 出站 · 宿主取消 · [父版原件](../B/phase4/join/handoff.md) · 实合原件（`C/verify/phase5/b-pressure.log`）
- **N3 HTTP 类型边界。** 入站 65,535 B 请求目标 PY 接受、65,536 B 400，而 Rust 在库层 414；65,536 B 头名和 24,577 个不同字段也有 PY 接受样本，Rust 拒绝。Fleet 下游仍需 `HeaderName`、`HeaderMap` 及 Hyper encoder；65,535 B 名实网可转发，65,536 B 字段名 PY 200、R0/候选 502。此前误归入 `HeaderMap` 硬边界的 32,768 个同名值已经用真实发送推翻。异名索引、超长名称、宽 URI 和跨不同名称的完整行序需要端到端更宽的表示；只改 parser 仍无法无损映射到现有 Axum 请求、响应及 `OnUpgrade`。共享 patch 会进入 `wing-api-client` 的依赖闭包，另来源的类型不兼容。此处硬约束下保留为待决，不能作为 S3 可表示额度的理由。表示证据（`Xin/final-c512/decisions.md:8`） · 冻结 Fleet 实网（`D/round5/config/decisions.md:9`）
- **N4 数值、深度和权限。** 普通历史解码、冷重放/归档摘要、写入和 cutback 有不同实际 PY 调用深度，`storage/json.rs` 按入口选择，`history_wire.rs` 仅在 Pydantic HTTP/WS 推断序列化边界执行 254/253 层的 `HistoryToolCall.arguments` 检查，超界快照不改变已发送的 UUID cut。远端工具的独立 `ToolCallRequest.model_dump_json` 254 层边界与 WS 会话事件分开。`provider/tool_json.rs` 将 CPython 十进制输入上限、深对象、JSON 语法错误区分，整数超 `u64` 用私有可逆标量供 Provider、持久记录与远端 socket 使用。普通与特例的语义由锁定 pydantic-core 2.50.5、CPython 的真实入口证据支持。父版两协议混合 140 层和宽整数正负实际宿主、同调用结果、第二 Provider 和重开双视图，远端超时/取消迟到不复活，255 层有可见结果且后继同 socket 正常。默认 tool-only、同名物理连接、作用域和 generation 检查仍在入口；未授权样本宿主零调用。Bash 长模式去掉 Rust NFA 容量门，保留原支持子集及无效规则、拒绝与先命中顺序，用 Xregex 的真实四端和零宽差分交叉核查。Provider 证书严格校验继续执行，默认根快照差异见 Xhttp 原记载。history · 投影深度 · 宿主编码 · 精确回流（`C/verify/phase5/probe-readout.json`） · [权限正则](../Xregex/handoff.md) · [Provider TLS](../Xhttp/handoff.md)
- **N5 Wake、后台和既有策略。** `Wake::claim` 同触发器排他和端点读代际检查分别防止重复认领、归档后投递。独立源可准备及渲染，同目标顺序由早序号的目标计划和每对 source-target 的尾部链收敛。收到确认后继续记账，物理成功但回执丢失时查已确认火次；这与把失败当满载不同。PY `wake/service.py:450–505,525–538,581–615` 的事件下一 tick、静息、投递和失写撤出可对照。已有真实合流的 144 个目标、73 对和重复触发、不同源同目标有序、两条大/小 Wake、重启复读，配合 runtime 的 `WakeCommit` 和盘上证据。审计 4096 含在途、128 条/50 ms、Usage 五秒前缀见证具有锁定 PY `audit/writer.py` 依据。Read 4、workspace 40、Starlette gzip 40、PTY 8、Trace 自己的 plain/gzip 与读和保存步长均有各自的 PY 入口依据。Provider 默认 2000，null 为 HTTPX 100，显式值及空闲复用语义在自己的真实池上验证。真实触发器失败、外部 SQLite lock、取消、派生 working thread 失败留原件。没有在这些同步上发现应以全局额外工位替代的理由。Wake 顺序 · 确认与记账 · 关停 · [D 实证](../D/handoff.md) · B gzip（`B/decisions.md:26`）

- **N6 深历史临界值和通用 aux。** 旧的 1000 层不再用于普通 JSONL 回放、普通 metadata、归档 metadata 或 `pending_compact.json`。`AUX_DOCUMENT_DEPTH=1000` 仍在通用 aux 以及 cutback 的其余 `*.json` 对象分支生效。Rust 的生产调用从该分支读写自有、扁平的恢复凭证，PY `store/file.py:494–512` 的通用入口能接纳更深对象。目前未在本轮找到公开业务生成深通用 aux 的物证。离线 cutback 对一个其余条件均有效、含 1100 层辅助对象的目录仍会失败，保护真正未结凭证的专门拒绝不应随之去掉。另有 Xdeep 真实 9988 层空叶原件，PY 冷目录取浅标题，暖扫取深标题，Rust 取深标题；同输入当前只证最邻近 9986 层普通成功及过去实装的分歧。保留为显式互通范围，待有稳定的冷暖生命周期证据再判定最窄修复。通用 aux · cutback · 临界输入（`Xdeep/handoff.md:17`）

## 验证账目与裁决

- 本轮执行 Git 对象比较、`git diff --check`（R0 和直接父到冻结 SHA 均通过）、工作树状态检查，阅读锁定源码和已有隔离验收。产品树起止均干净。`44562e4` 的 D 独立普通全包 1199 库通过、5 忽略，入口 4 通过，doc 无用例，locked build、fmt、严格 Clippy、注释预算、diff 通过。Fleet 域 106/106，单独插桩 Fleet 映射 89.84%，本次两个有生产映射行模块合计 92.70%。[同 SHA 命令和原件](../D/round5/config/ledger.md) · 库与入口输出（`D/round5/config/logs/full.log:1270`） · Fleet 分母（`D/round5/config/coverage/summary.log`）
- `b903071a` 的 C 私有原盘普通与 LLVM 各 1198 库通过、5 忽略，关键原阈值复验在两版跑完。该父到最终 SHA 差异仅在 Fleet 三文件。保留父版覆盖与慢端、归档、工具事实及真回环记录的归属。最终 SHA 尚无本轮已见的 A 正式四版和整体生产覆盖原件，不能据上游父证据签署最终覆盖门槛，也不能因为未来验收未出而推迟 B1 的源码裁决。父版门禁（`C/verify/phase5/gate-readout.json`） · [A 既有对照边界](../A/handoff.md)
- **本轮结论为阻断。** B1 在正常成功路径可让同一连接可见状态回退，需用真实 owner 和物理写序封闭。S1 至 S6 有独立处置，N3 需明确接口边界。现有证据支持旧额度已移除的多个关键链和各自能完成并按序持久，仍不足以证明所有正常交错、实际依赖和物理取消路径已经对齐。
