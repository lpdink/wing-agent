> 来源 `T/C/verify/review.md`，原件第 1–87 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C/verify 独立正确性审查

设施提交 `3151a77ffb3dbe1fd3d490332d18ba59adb30417` 现有证据足以定位 R0 的三道旧门槛。作为 R1 候选准入门禁，需先修复 3 个阻断项。另有 3 项建议和 3 项核实结论。R1 尚未交付。

审查直接读取设施仓初始提交 `d8d96b25df5f2a670d7d376a9b0a75baab3262b8` 和实际 `d8d96b25..3151a77` 差异。初始提交只含 `.gitignore`，差异只新增 `README.md`、`run.sh`、`faults.c`、`verify.py`。产品引用均指 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY 引用均指 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下路径相对各自的仓根或验收目录。

## B · 阻断

### B1 · C-V03 的归档冲突由订阅触发，忙态保护未被检验

- **位置**　`facility/verify.py:480–490,498–510`，`facility/README.md:24`。
- **证据**　`evidence/r0-frozen/wire.jsonl:1013–1015` 的归档响应是 `409 session cannot be released while subscribed`。R0 `crates/wing-gateway/src/session/owner/operations.rs:2844–2884` 先检查订阅，再检查 `active`、`queue` 和 `idle_interrupts`。后一次归档要等 `after-interrupt` 完成且所有订阅已解除，归档态 send 又发生在归档回执之后。PY `libs/core/wing/session/manager.py:1193–1206,1238–1245` 在同一个无挂起区间检查钉住条件、逐出并移动目录。这个区间防止水合或写入插进移动过程。
- **可复验交错**　首轮在 Provider 门上，三条输入已送达，保留订阅发归档。即使 `check_evictable` 的 `active/queue` 分支缺失，订阅分支也会给出原样 409。随后完成回合再解除订阅和归档，现有断言仍会通过。顺序的「归档成功后再发 send」也留不住一个移动开始前已取得旧 owner 的请求。
- **建议**　在同一次 Provider 悬停期间，先显式 unsubscribe 并拿到回执，保持首轮及积压，再归档并核实忙态冲突与两处目录状态；随后关旧 WS、重新订阅并继续中断。对归档后无迟写另设同 SID 交错，先将已进入的写或移动卡在确认点，再让另一操作进入，逐个验证回执、归档字节和 live 路径。可保留 R0 `operations.rs:674` 起的同 SID 状态保护语义，勿为该用例增设跨 SID 配额。
- **验证结论**　原始证据确认了订阅冲突、恢复以及归档后新请求的拒绝。忙态保护被实际响应遮蔽，迟写交错尚未覆盖。

### B2 · C-V03 可以把中断超时后的迟到完成算成主动取消

- **位置**　`facility/verify.py:70–95,489–497`。
- **证据**　R0 `crates/wing-gateway/src/session/owner/mod.rs:1272–1305,1306–1339` 清队列、取消 active token，再等 worker；18 秒退化分支仍可回 HTTP 200，并发出带原丢弃 ID 的非持久化 `interrupted`（`owner/live.rs:136,2384–2396`）。夹具 HTTP 总时限 20 秒，只核对 `dropped_request_ids`，立刻放开旧 Provider，随后只检查新 RID 的收尾及已接收用户列表。PY `libs/core/wing/agent/core.py:753–798` 区分 worker 已退出和取消阶梯耗尽，`libs/core/wing/runtime.py:856–879` 明确退化路径也发出中断事件。
- **可复验交错**　旧 Provider 仍在门上，取消信号丢失或 worker 未停止，控制超时后返回无 UUID 的 `interrupted` 与三个正确的丢弃 ID。夹具放门，旧回合迟到产出终结，后继回合再成功；旧终结不会改变 `committed(records)` 中的用户输入列表。用真实 `lifecycle` 断言对冻结证据做内存回放，将 `interrupted` 去掉 UUID 并在后继前插入旧 RID 的 `done`，用例仍通过。这是夹具反例。
- **建议**　保持旧 Provider 门关闭，验证正常中断事件 UUID 已在历史可见，并让后继到达 Provider、完成且持久化，最后才放旧门作清理。令假 Provider 在等待闸门时能独立观测对端断开，核对旧 RID 没有成功收尾、没有晚到助手响应。原始记录中的 `provider.disconnected` 在 `provider.release` 之后，只说明放门时写 SSE 碰到断链（`wire.jsonl:1024–1027`）。
- **验证结论**　丢弃三条积压、重订后收到事件及后继成功均有证据。正常取消及无迟到提交的断言有可复验缺口。

### B3 · C-V01 的历史核对允许助手记录整条消失和父链断裂

- **位置**　`facility/verify.py:73–79,165–173,363–387,463–466,533–540`，`facility/README.md:28`。
- **证据**　C-V01 核对用户内容、accepted/committed、终态 UUID 和 Provider 请求中的 `role=user`，从未对账助手记录、`assistant_turn` 或 `parent_uuid`。`evidence/r0-frozen/sessions/inbox/history.jsonl:4–6` 存有首轮助手和终态，其中首个 `turn_result` 的父节点是该助手记录。PY `libs/core/wing/context/manager.py:1023–1037` 将消息和事件追加到同一链，`libs/core/wing/agent/react_loop.py:370–383` 从真实模型回复产生助手事件。C-V02 读到磁盘保留 seed 前缀，但假 Provider 只从最后一条用户输入生成结果，冷水合即使漏投影 seed，现有断言仍可通过。
- **可复验交错**　首轮 SSE 已返回，落盘或回放丢失助手节点，后续用户批次和所有终态仍被提交。用实际 `inbox`、`success` 和 `Wire.capture_ack` 断言做内存回放，同时删除首轮助手磁盘行和对应 WS 帧，保留后续悬空 `parent_uuid`，整个 C-V01 仍通过。C-V02 的等价反例是保留 seed 磁盘字节但在 resumed Provider 请求中省去 seed 上下文。
- **建议**　按实际 Provider 调用和同 RID 的 `assistant_turn` 核对磁盘助手内容、身份及顺序，检查所有 UUID 唯一、父节点确实存在且先于子节点。对每个冷 SID 将继续回合的 Provider 上下文或无损 replay 与该 SID 的 seed 用户、助手和终态对账。EIO 可复用这个核对，在同步故障闸里取得失败 `done` 之前的真实字节边界，再验证回滚和恢复后的前缀。
- **验证结论**　冻结证据自身有两条正确的助手记录，75 条历史记录 UUID 唯一且父链完整。当前断言会放行缺失助手和悬空父链的证据。

## S · 建议

### S1 · 将「已收下」「仍积压」「提交后可见」分别绑定到实际观察

- **位置**　`facility/verify.py:149–173,332–383`。
- **证据**　R0 `crates/wing-gateway/src/session/owner/mod.rs:1230–1242` 在同一状态锁区间发 `delivered` 并真实入队，所以结合 R0 源码和日志，可确认越过 64 的旧拒绝。候选门禁前置只断言 `delivered`、首轮未完成和后续最终被消费。内存回放删除全部 `user_message_queued` 帧，C-V01 仍通过。若后续实现先广播并返回 200，把溢出项挂在另一个入口缓冲，首轮结束后才送入 inbox，该交错也能满足这些检查。PY `libs/core/wing/session/manager.py:1718–1727,1772–1793` 的 `delivered` 与入队之间无挂起点；PY `libs/core/wing/session/session.py:826–844` 和 R0 `owner/projection.rs:453–470` 都公开了 `pending_user_messages`。
- **可复验交错**　另一个可漏检窗口是 publish ACK 后才写入或完成同步，WS 读任务直到文件写入之后才调度。`capture_ack()` 随后读到记录便通过。若读取恰好赶上另一个批次写入不完整的一行，`records()` 又可能把已确认的 ACK 误判为失败。PY `libs/core/wing/agent/event_sink.py:160–166` 先调用持久化再广播。R0 `crates/wing-gateway/src/storage/disk.rs:527–550` 在写入、flush、sync 全成功后才确认。
- **建议**　首轮悬停时逐个核对排队帧和定点 replay 的完整 `pending_user_messages`（RID、内容、顺序）。保留现有读盘检查，另外以实际同步调用闸门验证 ACK 先后事务边界，记录操作及目标记录，并给可能正在写入的无关尾部与已确认前缀明确边界。拒绝项在稳定观测点应无送达和入队帧。RID 竞赛可用两种合法正文复核，按 200 响应归属检查唯一获胜正文。
- **验证结论**　R0 的 64 条积压和重复 RID 一胜一败成立。当前方法证明客户端处理 ACK 时字节可读，提前发布后碰巧及时落盘的反例仍可能通过。

### S2 · 扫描观测应标明调用阶段和失败对象

- **位置**　`facility/faults.c:54–79`，`facility/verify.py:401–408,430–467,578`。
- **证据**　故障夹具按 SID 与文件名截获第一次 `read/pread64`，没有记录具体调用、偏移或扫描阶段。R0 `crates/wing-gateway/src/session/owner/history.rs:80–102,150–175` 恢复时已会打开快照以读版本；`storage/session.rs:993–1013` 则把实际记录流交给 `storage/scan.rs:307–320`，后者进入 `storage/executor.rs:176–213` 的 background 工位。独立负对照支持该版本读取点的归因。正对照将另两条故意留在开文件闸，单凭该轮的两条读命中无法给出第三条扫描会被挡住的反事实。
- **可复验交错**　候选将一个前置探测 `pread` 移到保留的限并发之前，六个 SID 都可命中新闸；之后逐个放闸，靠原有两工位也能逐个完成。另一个实验竞态发生在 `wait_for_gate` 给第三个读开始独立计时，同时已占闸的 HTTP 请求共享相同的 `ClientTimeout(total=20)` 量级；较早请求超时可能先取消整个 TaskGroup，把预期的 `scan-2` 闸门失败变成上游 `TimeoutError`。
- **建议**　在 R1 静态核对命中在实际扫描路径中的位置，令底层命中记录 `read/pread64`、偏移及定位证据，并锚定同一批扫描的处理阶段。把已命中请求的等待寿命和下一道闸的观测期限分开，超时报告 SID、阶段、当时仍持有的闸及是否收到 HTTP 响应。分别记录扫描闸未命中和暖 SID 能否完成，避免用其中一项替代另一项。
- **验证结论**　R0 `scan-2` 的现有负对照确由闸门观察器超时，未见 HTTP 503 或提前完成。对候选重新排序的首读及其它调度周期，尚未验证归因稳定性。

### S3 · 负对照的收尾可掩盖原失败，且缺少进程回收证据

- **位置**　`facility/verify.py:112–137,296–303,567–592,617–622`，`facility/run.sh:16–24`。
- **证据**　正对照记录 `gateway.exit`，但三个负对照的 kill/wait 无对应日志。清理先打开所有闸，再立刻 kill gateway，已命中 handler 还要给 C 注入器写 `+`、`drain` 并 `wait_closed`。清理阶段的异常可能取代顶层失败，`runner.cleanup()` 位于只在正常路径执行的位置。R0 `crates/wing-gateway/src/storage/executor.rs:197–219` 的 `spawn_blocking` 在外层等待者取消后仍可能持有正在运行的闭包，因此负对照故障时，C 端连接可真实处于悬停状态。
- **可复验交错**　第三条扫描观察超时，进入 `finally` 时前两条各有一个 Unix socket 等待回复。`release()` 设置事件，Python 随即发 SIGKILL，等待中的 handler 按调度次序向已关闭的对端发送，`drain()` 或 `wait_closed()` 可抛 `BrokenPipeError`/`ConnectionResetError`。`gather` 可把它变成顶层错误，或 handler 抛错时跳过 `discard()`。`--kill-child` 和 PID 1 退出提供最终回收，负对照记录无法独立证明清理的准确次序。
- **建议**　把预期的 kill 后 socket 关闭收在清理路径，确保 handler 从集合移除、Provider runner 在任意退出路径收尾。分别记录场景首个失败和实际 gateway wait 返回码，据此复核负对照，并在预期失败时核对命名空间内无残留子进程。
- **验证结论**　已存 stderr 保留了三个原始失败原因，未见清理异常。清理交错是可达风险，未重新运行或检查现有进程。

## N · 核实结论

### N1 · 三道旧资源门槛和同 SID 正确性同步的证据独立成立

- **位置**　`facility/verify.py:332–369,401–469`，`facility/faults.c:54–79`。
- **证据与核验**
  - C-V01 正对照 `evidence/r0-frozen/wire.jsonl:275–298,450`。同 RID 两个 HTTP 请求均先发出，再收到 200 和精确的重复 ID 400；首轮开闸前有 64 条积压，随后 `065–072` 都收到 `session inbox is full`。最终 65 条输入、2 个成功回合、2 次 Provider 请求。候选模式负对照 `evidence/r0-negative-C-V01/wire.jsonl:274–285` 在 `065` 得到相同 503，对应 `verify.py:353` 和 `:286`，stderr 是该断言；随后出现的 Provider 完成是清理放门。R0 `owner/live.rs:317–359` 将 RID 排重和容量检查分开。小输入累积量远低于同分支的字节门槛，精确触发的是 64 条。PY `agent/inbox.py:67–93,99–109,142–146` 有活动 ID 和 1024 项近期 ID 窗口，普通输入的 deque 直接追加。测试样本覆盖活跃期排重，近期窗口及逐出后生命周期未测。
  - C-V02A 正对照 `evidence/r0-frozen/wire.jsonl:605–631,712`。四个不同冷 SID 命中真实 open 且保持悬停，另外两个返回 `too many histories are being opened`，暖 SID 的 `done`（629）先于首个开闸（631）。候选负对照 `evidence/r0-negative-C-V02A/wire.jsonl:158–172` 在第五个 `cold-4` 被同一 503 拒绝，尚未启动 `cold-5`；stderr 精确走 `wait_for_gate` 的提前 HTTP 完成分支。R0 `owner/mod.rs:527–578` 先独占 canonical SID，随后才尝试全局四 permit。PY `gateway/routes/session.py:145–166` → `runtime.py:433–446` → `session/manager.py:624–662` 在同一步完成同 SID 查询、水合和注册。保留同 SID 状态保护有直接依据：A、B 同时看到 SID 无 owner 时若没有负责该 SID 的串行段，两者都可构建并注册活 owner。全局四 permit 控制跨 SID 的资源占用。
  - C-V02B 正对照 `evidence/r0-frozen/wire.jsonl:867–898,938–983` 先确认 owner 层的四占用两拒绝，再让 `scan-0/1` 到达实际读闸。其余两个停在 open，暖 SID 的 `done`（896）先于释放首个扫描（898），随后四个 SID 保留各自前缀并继续。早期定位 `evidence/r0-dev04/wire.jsonl:535–543` 使用当时标签 `cold`，两个命中后第三个 HTTP 请求无响应、约 20 秒后观察超时。冻结候选负对照 `evidence/r0-negative-C-V02B/wire.jsonl:157–165` 对实际读闸复现，两条已持有，`scan-2` 已请求但无闸命中和 HTTP 响应，`scan-3..5` 尚未请求。R0 `storage/scan.rs:260–278,307–320` 和 `storage/executor.rs:9–15,176–213` 把读调用放在两个 background permit 之后。扫描 cursor 自己的锁保护下一段读取位置和行缓冲，等待两个不同 SID 的 background 工位属于跨 SID 资源控制。冻结 PY 的对应同步水合路径没有这层固定工位策略。上述三个负对照的退出 1 来自任务给定记录，三份 stderr 与 `run.failure` 均与各自原因相符。
- **建议／处置**　保留现有三项确切负对照和暖 SID 的业务完成证据，按 S1/S2 补足候选因果链。六个冷 SID 和 72 条积压是有限工作负载；R1 仍须用源码核实是否提高阈值、后移限制或保留更大的默认为政策。此设施新增的闸门、deadline、16 MiB 读取设置只作用于验收进程，未发现它向产品新增配额或要求删除正确性同步。

### N2 · 实际文件同步 EIO 和 HTTP 关闭均有阳性证据

- **位置**　`facility/faults.c:82–108`，`facility/verify.py:288–294,514–564`。
- **证据与核验**　C-V04 的实库通过 `fsync`/`fdatasync` 返回 `-1` 和 `errno=EIO`，仅匹配测试根下指定 SID 和最后一条 `done`。二进制和注入库动态符号相符。R0 `storage/session/append.rs:283` 经 `storage/disk.rs:521–550,565–572` 写入、同步失败并截回；`owner/live.rs:2241–2265` 因 `done` 失败抑制成功确认。`evidence/r0-frozen/wire.jsonl:1085–1091` 的一次实际命中后，两条 WS 都按顺序收到无 UUID 的错误结果、500、`done`。物理历史前五条保留已写入的成功 `turn_result` 和助手记录，失败 `done` 缺席，恢复成功回合追加在其后。C-V05 的 `wire.jsonl:1139–1148` 与 `gateway.log:4–5` 对应 HTTP 回执、WS 1001、进程由 SIGTERM 退出、服务 `settled=true`、丢一条积压，且 Provider 门到进程退出后才释放。R0 `platform/startup.rs:829–843` 在关闭服务及日志清理后打印该标记，`owner/live.rs:2508–2554` 先 drop 队列再等 worker。冻结 PY `agent/core.py:800–835` 也在关闭时置 closing、清队列并收口旧 worker。
- **建议／处置**　保留真实注入与双订阅观察，按 B3 补故障前字节边界。当前 C-V04 只测试正常截尾后的 EIO 可见性，C-V05 覆盖有积压的可控关闭。无法从记录判定失败回滚、唤醒交接、飞行中的磁盘工作与 shutdown 互锁表现。

### N3 · 已使用隔离与默认配置，三项小样本没有撞上其它可见入口门槛

- **位置**　`facility/run.sh:14–24`，`facility/verify.py:214–240,263–269,567–580`。
- **证据与核验**　入口新建输出目录，`env -i` 后重建 HOME，gateway 单独使用 WING_HOME、WING_SESSIONS_PATH、TMPDIR；user/net/PID/mount namespace、专用 `/proc`、仅启用 loopback、动态端口。Python 主进程检查自身 PID 1 和无继承 WING 变量。正负对照第 2 行记录测试专有 HOME/会话目录与 net/PID namespace。未见访问真实网关或会话。测试不变更 OS 或 Provider 资源门槛。R0 `session/http/routes.rs:45–55,77–118` 的两条主入口无 `reserve_mutation`；`session/http/mod.rs:69` send 的 16 MiB body 限额、`platform/http.rs:61–71` 的 512/480 TCP 实例、`owner/mod.rs:207–215,308–337` 的会话操作限制、存储 foreground 8/总准入 64（`storage/executor.rs:9–15,80–87`）都未被这些小请求耗完。冻结 PY `config/models.py:250–261`、`provider/transport.py:40–50` 的 Provider 默认 2000 与 `null` HTTPX 回落不受此次观测挑战；同时仅一条悬停加暖 SID 的 fake SSE。原始记录启动时 fd soft 16384。本夹具的串行投递/独立冷 SID 数量不证明边界组、Provider、高请求数或全局字节限制的整体对齐。
- **建议／处置**　保持隔离和默认配置。用合并 SHA 复核该样本下的默认限制叠加，再结合各域决策表核查该样本未触及的控制项。命名空间为实验中的进程与网络隔离，文件仍靠专用路径隔离。

## 审查命令与结果

- `git rev-parse HEAD` 得 R0。`git -C "$facility" show d8d96b25df5f2a670d7d376a9b0a75baab3262b8` 确认初始提交；真实 `git diff`、`git diff --stat` 和 `git diff --check d8d96b25..3151a77` 均核对，`diff --check` 无报错。`git show 3151a77:<file> | cmp - <file>` 确认 4 个工作文件与审查提交一致。
- `git show`、`git grep` 按完整 R0/PY SHA 追踪 HTTP → owner → 存储、ACK、取消、归档、关闭和相关默认配置。冻结 R0 build 日志为成功。`sha256sum` 核实 R0 二进制为 `c6388e886f806351185d40d6376e1a17ec3e6d5ee2f27522c33591298044deee`，与冻结正对照、三个负对照、dev04 日志一致。正负对照的 `faults.so` 摘要相同。`readelf --dyn-syms --wide` 核实对应 libc 符号导入及注入库导出。
- 通过提交对象执行 `python3 -B` 的 AST 解析、`sh -n`、`cc -x c -std=c17 -Wall -Wextra -Werror -fsyntax-only -`，均成功。用 Python JSONL 只读核算事件、RID、UUID、父链、错误次序与终态。冻结正对照 6 项 `case.pass`、`run.pass`、空 stderr。三个负对照均有 `run.failure` 和匹配 stderr。用提交中的函数在内存回放 C-V01/C-V03 冻结观测，原样通过，删除助手记录及对应帧、删除排队帧、或者模拟非持久化中断与迟到旧终态也通过。内存回放只验证断言能力，未注入产品变更。
- **置信度**　R0 三旧门槛、真实 EIO 和观察到的归档 409 来源为高；反例可由真实断言离线重现，候选的具体实现及竞态尚无运行证据。未重新启动任何网关，未运行 R1、未动态重放 archive/send 竞态、ACK 提前发布、fault handler 清理竞态、底层扫描阶段迁移、同 SID 冷水合竞争或更大规模的默认限制交叠。除本报告外无交付写入。
