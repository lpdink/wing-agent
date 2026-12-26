> 来源 `T/A/early/control/decisions.md`，原件第 1–33 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 早期 R1 决策及证据

唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。旧限制对照 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。早期合流候选 R1 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。PY 和 R0 数字引用首轮冻结原件。只依据本轮 release 现场给 R1 结论。

| ID | R1 Rust 位置和执行链 | 对象、单位、作用域、生命周期 | R0 满载行为 | PY 路径和不变量 | R1 处置依据及验收点 |
| --- | --- | --- | --- | --- | --- |
| E-A2-01 | `session/http/routes.rs:318–331` → `session/owner/operations.rs:357` 历史快照 → `session/http/wire.rs:299–331` 阻塞卸载和响应 | 全局历史响应资源曾持有到 body 析构。另有每 SID 独立计数，历史视图仍受已确认前缀约束 | 独立第五、同 SID 第三条分别 503 `session response encoder is busy` | `gateway/routes/session.py:655–668` → `runtime.py:771–785` 同步选取并序列化历史。历史快照不能读到尚未确认的对象 | 取消四和二这两个资源工位。保留历史确认、快照一致性、真实传输错误。需在前面接收端仍为零窗口时核对后继完整大响应，RST 和放读后对账 |
| E-A2-02 | `session/http/routes.rs:45–55` → `session/owner/mod.rs:493–575` → 文件恢复与 `storage/executor.rs` | 五个不同 SID 的冷恢复。每 SID 安装锁从查重、恢复到安装，存储在阻塞工作线程 | 四个文件打开阻塞，第五个 `/resume` 503 `too many histories are being opened` | `gateway/routes/session.py:140–165` → `session/manager.py:599–674` 无挂起区安装一个在场实例。同步文件打开会暂时占住事件循环 | 取消全局工位。保留每 SID gate，取锁后重新查内存实例，避免冷开两次造成同一日志两写者。R1 应在前四个文件闸仍关闭时完成第五个的真实打开、恢复和历史读取 |
| E-A2-03 | `session/http/routes.rs:534–560` → `session/owner/operations.rs:2454–2531` → `agent/aside.rs:75–108` → Provider | 原全局 HTTP 4、每 SID 8、Agent 全局 64 各在不同层。请求 ID 到控制任务和取消，作用域为同 SID | 第 5 条 HTTP `503 session response encoder is busy` 掩住后两层 | `gateway/routes/session.py:892–953` → `agent/aside.py:147–173` 同步查重、快照、登记，再起异步 Side 任务。相同 ID 覆盖会导致旧任务失去取消归属 | 取消三个资源门。保留登记与状态快照的短原子区，同 SID 同 RID 400。长 Side 等待在 gate 外。须同 SID 9 与跨 SID 65 都先到 Provider 再统一放闸，检查正文、终态和无历史副作用。独立中断只结算指定 SID |
| E-A2-04 | `platform/ws/mod.rs:61–73,253–282` → `platform/ws/registry.rs:141–184` → `platform/ws/connection.rs` → `tools/host/remote.rs:128–174,315–331` | 匿名连接注册生存期，具名 WS 的注册再经独立 ToolHost 映射。每连接 writer 串行 | 第 257 个匿名 HTTP 503；第 129 个具名在 101 后给 1011 `tool host attachment unavailable` | `gateway/routes/ws.py:84–127,207–220` → `gateway/remote_tools.py:73–91` 无挂起登记 ID，按映射归属断开。ToolHost 的当前代际拥有自己的 pending 调用 | 取消两级计数。保留身份查重、角色校验、每连接 writer 和 ToolHost 代际。两个边界均需全体存活和边界真实 ACK、正文、持久化。具名还要证实注销只清理关闭的 ToolHost |
| E-A2-05 | `session/owner/live.rs:1781–1830` → `services/wake/mod.rs:892–1001`、`services/wake/envelope.rs:9–35` → 触发器提交 | 大结果所在的单事件 handoff 至目标结算，触发器生命周期；对用户显示的 2000 字摘要是独立契约 | 9,437,212 字节源已完成，handoff 拒绝导致 `failed/0`，小源 `done/1` | `wake/service.py:451–538` enqueue task 并逐触发器推进，`wake/envelope.py:22–59` 摘要。只允许一次有效结算，完成前须有源终态 | 取消单事件资源拒绝，保持 source/target 和已确认、领取、目标提交、计数以及重启语义。按目标严格验证来源、摘要、持久历史和重复计数 |
| E-A2-06 | `session/owner/operations.rs:1560–1840,2786–2792` → `session/owner/mod.rs:114–141`、`session/owner/live.rs:1460–1565` | 会话工作态守卫、归档位置迁移、待处理输入和逐 SID 锁 | R0 也应拒绝活跃归档，完成后允许归档，拒绝归档后的写 | `session/manager.py:1140–1167,1193–1260` 同一事件循环段内判定、移出内存和移动目录。先收口才能移动，避免旧回合迟写 | 保留正确性同步。归档活跃 409、放闸后可归档、归档后发送 404 且历史原字节，是同一条应用链的交错见证。模板切换、在途加入、ACK 和队列取消用冻结 Probe 交叉确认 |
| E-A2-07 | `platform/ws/mod.rs:61–73,273` → `platform/ws/wire.rs:25`、`platform/ws/queue.rs:15,147–174` | PY 8 MiB 分片软阈值、16 MiB 单帧/实际入站消息阈值、128 MiB 每连接待发事件字节、同连接发送顺序 | 原版大帧、重放、慢端三项原测试 R0 过。R0 曾另有全局或条数门 | `gateway/frames.py:35–39,176–213`、`gateway/server.py:82,690–745,788–834`，锁定 Uvicorn 的 websockets Sans-I/O 入站。分片到齐前不得被该连接的后续事件插队 | 保留对应 PY 的限制和单连接顺序。资源对齐只按实际作用域推导。原版用例证实 8.5 MiB 内容重组和受控慢端交错，不能外推所有边界 |

Rust 路径相对于 `crates/wing-gateway/src`，PY 路径相对于 `libs/core/wing`。此表不为未实测的其它资源门授予保留依据。旧 R0 的逐项分析见首轮 `A/control/decisions.md`。

## 实跑裁决

| ID | R1 结果、首错和风险 |
| --- | --- |
| E-A2-01 | 双窗口场景均绿。`r1-control/slow-history/wire.jsonl:64–69` 为独立第五条请求、完整 200 和四条零窗口再取证。`slow-history-same/wire.jsonl:19–22` 为同 SID 第三条和前两条仍零窗口。两个场景均 RST 一条后再读 200，剩余三条或一条放读后完整比对。此次读使用 `identity`，其它通用读取、压缩及上游文件大小门未单独触发。 |
| E-A2-02 | `r1-control/cold-open/wire.jsonl:107–124` 证实四个不同 TID 先到，随后第五个 TID 独立到达并先放自己的闸。第五个 resume 和 GET 均 200，GET 早于另外四条解闸。5/5 历史原字节不变。观察到的是被拦截 libc open 包装器和放闸后实际业务返回。同 SID 冷安装的内部竞争由源码说明，未在这组异 SID 冷开中单独注入。 |
| E-A2-03 | `aside-same/wire.jsonl:33` 放闸前 9/9，`aside-global/wire.jsonl:262` 放闸前 65/65，HTTP 完成数相同。两组完整核对上游业务问题和答案，同 SID 确认重复 ID 400、唯一 Started/Done、物理历史与 metadata 无变化。`aside-cancel` 一项 409/failed，另一项直到自己的闸开放才 200/done，独立 SID 未迟写。冻结三条 Aside Probe 通过。 |
| E-A2-04 | 匿名 257、具名 129 条分别在边界接入后、边界回合后全部响应唯一 Pong。四个边界回合都看到 `delivered → user_message_committed → assistant_turn → turn_result → done` 并对账历史。具名追加在边界 socket 注册、调用与持久化远程工具，断开后自己的定义消失且 `held-2` 仍归原 host。普通 ToolHost 断开回归也通过。慢端 Close 回归单独见下。 |
| E-A2-05 | 两个源真实完成。9,437,212 字节大源与 23 字节小源各一条目标调用，目标提交和 `done` 按 RID 配对，并与来源、信封和物理历史对账。重启复读两条均 `done/1`，无 `last_error`。未将该单大事件结果外推队列组合、Ask 或归档所有交错。 |
| E-A2-06 | `/api/session/archive` 在受闸且公开状态 `working` 时返回 409，放闸终态持久后退订可归档；后继发送返回 404 `session_archived`，归档前后的 1886 字节历史完全一致。原 Probe 的并发两次模板切换、拒绝输入无 Ack、工作态中途订阅、排队输入取消和继任回合均通过。内部 rename/fsync 断点没有被本轮夹具控制。 |
| E-A2-07 | 大事件重组与重放两条 Probe 通过。慢 WS 场景的两个健康流分别已 ACK、持久提交并收到正文数据，`backlog_exceeded` 的回收计数断言通过；慢端却在 `test_frame_chunking.py:296` 收到断开而无 Close，`ConnectionClosedError(None, None, None).rcvd == None`。第 17 次慢端订阅请求为预期 400 `client not connected`，前 16 次为 200。因首错停在 Close，原场景后置的两条健康流终态、正文全量及释放检查未执行。 |

## E-A2-08 慢端关闭待修

- 实证。PY/R0 上轮原 Probe 均通过 `test_slow_connection_is_recycled_while_live_streams_continue`。早期 R1 的同节点首跑失败，记录在 `r1-probes/junit.xml` 和 `run.log`。`slow-peer-readout.json` 从原件提取请求顺序、已成功数和健康端首帧；`http.jsonl` 中可见待发字节 `8,922,551 → 17,845,102 → 0`。最后一次 `/metrics` HTTP 200。原 Probe 已执行并通过 `backlog_exceeded == 1`，其 HTTP 文本快照在 8192 字节处截断，无法从快照单独重放该指标行。
- 具体交错。同一 socket 正在写普通 replay 数据帧时，`platform/ws/registry.rs:268–290,634–645` 在本连接超出 PY 已有字节预算后置 `SLOW` 并取消 `closed`。R1 `platform/ws/connection.rs:566–587,730–742` 可能取消已经开始的普通 `sink.send`，将 writer `clean` 置假并封写。`:517–519` 随后跳过 `close_socket`。R0 普通写遇到 backlog 仍经 Close 路径，取消工具帧则防止后续 flush 发送陈旧结果。PY `gateway/server.py:785–801` 注销后在既有等待内尝试发送 `1013 slow consumer`。本轮客户端原件确认没有收到 Close，默认日志未记录 `clean` 或 socket flush 的内部返回，精确分支为源码支持的待证归因。
- 待决。在可恢复读入的既定交错中，使普通事件已经启动的帧在协议安全边界收口并发送 Close，保持单连接帧序及已取消工具帧不得由后续 flush 泄出的同步。保持 Python 此处的每连接 128 MiB 与真实 IO 失败行为。首轮和本轮的独立失败证据均保留。复验最小入口是原 `test_frame_chunking.py::test_slow_connection_is_recycled_while_live_streams_continue`，本轮没有二次打该节点。
