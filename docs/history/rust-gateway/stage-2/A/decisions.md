> 来源 `T/A/decisions.md`，原件第 1–53 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# A 第一轮独立证据与裁决

PY 3969411147d84ad89946a90a1cc1a3e16a94dc95 为唯一行为依据。R0 a97bd697550c1f79ef5fb9ee933c834252755772。以下为组级合并索引，详细执行位置、作用域和补测为本表组成部分，见 [A1 全表](cap/decisions.md)、[A2 全表及审后补证](control/decisions.md)、[A3 全表](accept/decisions.md)。同一入口多层拒绝分开记录。A2-01 的每 SID 两条慢读证据以该表末尾审后补强和 final 原件为准。A 只交独立验证，不合产品。全部 R1 项待正式候选。

|ID|Rust 位置和执行链|对象、单位、作用域和生命周期|R0 满载行为|PY 路径、证据和不变量|处置和理由|R0/R1 验证和风险|
|---|---|---|---|---|---|---|
|A1-CFG|config/mod.rs:52,282,389 会话装配|每配置服务 4 个阻塞 I/O 工作|首轮 pure 50 创建 45/50，首个 503 前 0 个创建成功|session/manager.py:317、context/manager.py:306 同步构造并保持配置一致，PY 全档均创建成功|删除自创四槽，保留快照一致性|[时序](cap/first-failure.tsv.md)；补抓同档先触发投影，不能据首轮档位推定确定阈值|
|A1-LIVE|agent/history.rs:1000 → history_budget.rs:11|每进程 256 活历史窗口，随 Hydrated|pure 300、500 两次均只创建 256|session/manager.py:317,985 维护活对象与恢复，无此数量门|删除计数拒绝，保留逐出资格、逐 SID 所有权和确认|[矩阵](cap/matrix.tsv.md)，R1 还要看订阅与真实业务|
|A1-STORE/HOPEN/PROJ、A2-03|session/owner/mod.rs:527–598,1361,1415，storage/executor.rs:72，projection.rs:751–792|恢复时存储多处、四个打开槽、两个投影工位|冷恢复 100 的 98 个 503 分别 36、60、2。独立四个文件打开挂起时第五个 503|runtime.py:707–733、session/manager.py:599–674,985–997 同步安装与挂订阅。PY 首次文件调用阻塞事件循环，放行 5/5|删除纯容量拒绝，保留同 SID 唯一安装、generation、历史确认、初始与实时有序接续。存储具体拒绝点待逐项定位|冷恢复（`cap/runs/02-r0/cold/evidence.json`） 与 受控（`control/r0-control-final/summary.json`），R1 第五项须在前四项未放行时进入并可单独完成|
|A2-01/02|session/http/routes.rs:311,531 → http/wire.rs:304–429|慢响应全局 4、每 SID 2，Aside 四个编码位跨业务|第五或第三慢读 503。Aside 同 SID 4/9、跨 SID 4/65 到达并完成|gateway/routes/session.py:655–668,892–953，agent/aside.py:147–173。PY 大历史完整读取，上游屏障 9/9、65/65|删除工位，保留请求 ID 注册查重、取消归属和读取一致性|[双端交错](control/handoff.md)。8/64 内层 Aside 门被遮挡，R1 按两种作用域继续测|
|A2-04/05|platform/ws/registry.rs:126–148，tools/host/remote.rs:151–181|全局连接 256、具名工具挂载 128，注册至清理|匿名第 257 条 503，具名第 129 条升级后欢迎前 1011|gateway/routes/ws.py:84–117 和 gateway/remote_tools.py:73–91，PY 各全部活跃，边界工具调用成功|删除数量上限，保留身份查重、映射、断连清理及反馈归属|[双端原件](control/handoff.md)，R1 复查全体 Pong 和边界业务|
|A2-06/13|session/owner/live.rs:1900，services/wake/mod.rs:937–1066|单事件交接，另有全局队列和结算预算|大源成功持久化但触发器 failed/0，小源 done/1|wake/service.py:451–492、envelope.py:28–51 两目标各一次，信封按 PY 摘要，重启核账|删除无依据的事件拒绝，保留提交后投递、持久结算、防重复和归档协调|大源单事件已证，其他相邻预算仅静态排查|
|A2-07至12|owner/operations.rs、platform/ws/queue.rs、platform/http.rs、gzip.rs、storage/executor.rs|同 SID 状态转换、单连接帧顺序、各层相邻门|归档竞态及独立取消通过，原 Probe 各 20 项通过|session/manager.py:1140–1260，gateway/frames.py:35–39、server.py:690–834|保留活跃归档 409、归档后无迟写、单主回合、ACK、8/16 MiB 分片与帧、每连接 128 MiB 待发字节。额外数量、全局预算无此依据|静态发现与受控实证分级。内部归档移动窗口、真实 OS 故障、相邻门需另证|
|A1-CPU、A3-ENTRY/PROCESS/HOOK/COV/POLICY|容量 verdict.py、Makefile、wing-gateway lib/bin|每测量窗口、每候选独立树及生产单测映射|0.9 核仅保留原判分。R0 冷恢复 100 脚本 ok 与实际 98 次错误并存|固定 PY 脚本，原版和仅 Hook 各 1067 同序节点|按请求与完成证据判读。保留原脚本和默认配置。生产单测 90% 另判|CPU（`cap/cpu.tsv`）、[验收](accept/handoff.md)。Go 进程自行改软 FD，仅带条件对照。准备期无正式 R1 分数|

## 早期合流验证增补 · 561420da5f8169442d797e7aaa53b6e5924cf6f5

本节沿用第一批 PY/R0 基线与证据，R1 独立实跑。位置、生命周期、各独立交错和原件按 [早期 A1](early/cap/decisions.md)、[早期 A2](early/control/decisions.md) 逐行关联。

|ID|Rust 位置和执行链|对象和持有段|R0 行为|PY 依据与不变量|处置和理由|R1 实证及风险|
|---|---|---|---|---|---|---|
|A1-CFG/LIVE/STORE/HOPEN/PROJ|config/mod.rs:369–399、agent/history.rs:720–738、storage/executor.rs:44–103、owner/mod.rs:493–555,1287–1345|创建、活窗口、恢复、订阅初始投影|配置四工位、窗口 256、存储/冷开/投影 503|session/manager.py:317,985–997、runtime.py:707–733 同 SID 安装一致且初始与实时有序|无额外拒绝依据，保留从安装到确认的顺序|2300/2300 创建、订阅并有同流快照。冷恢复 100/500 均全部窗内成功。两次客户端在 sync 后 init 前发请求，init 均早于对应 delivered 和 turn_started。R0 的 36 次存储错误未细分调用点|
|E-A2-01至06|session/http/wire.rs、owner/mod.rs、owner/operations.rs、agent/aside.rs、ws/registry.rs、tools/host/remote.rs、services/wake/mod.rs|独立与同 SID 响应、恢复、长请求、连接和工具挂载、事件交接与归档|10 项中 8 项偏离|gateway/routes/session.py、gateway/routes/ws.py、wake/service.py、session/manager.py，保持 ID、所有权、ACK、持久化、取消与归档顺序|按旧阈值前置未释放时业务进入和实际终态判断|10/10 通过。跨 4/2 慢响应、4 冷开、4/8/64 Aside、256/128 连接及大 Wake。内部同 SID 双冷开、归档 rename/fsync 细窗和真实 OS 故障未穷举|
|E-A2-07/08|platform/ws/registry.rs:268–290,634–645、connection.rs:517–519,566–587,730–742|单慢连接回收期间正在发送的普通事件帧与 Close|PY 和 R0 原节点均通过|gateway/server.py:785–801 尝试 1013 slow consumer，保留单连接 128 MiB、帧顺序及取消工具帧不得迟发|**待修**。普通写取消后可能封写跳过 Close，内部精确分支尚无日志证明|19/20。慢端第 17 次订阅预期 400，恢复读取却无 Close 帧。健康流已有 ACK、提交和正文，后置终态未检查。保留首跑，待原节点复验|
|A1-UPSTREAM|provider/transport.rs:141,204–258|上游请求首次连接及原有重试|相应高档被旧创建门挡住|PY config/models.py:250–276、provider/transport.py:40、common/with_retry.py，区分真实传输中断与产品策略|不调整重试、端点、负载或池。重置根因待证|pure/mixed 500 各 7/42 次 Provider 侧 RST，均匹配同 RID 后续 200。mixed 500 截止时 5 个 ACK、13 个启动未见，留未知|

## 第三轮正式验收及组审处置

受验 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。沿用首轮固定 PY、R0、Go、仅 Hook SHA。以下索引与各域分表共同构成正式决策表。正式批和补采批的观察边界分别有效。双审后以 `fix-*` 的口径订正优先，所有原始 verdict、首错、时限、业务断言、原脚本和候选保持不动。

|ID|Rust 位置及执行链|作用域和生存期|R0 / PY 依据及不变量|本轮处置、验证和风险|
|---|---|---|---|---|
|A1-CFG/LIVE/HOPEN/PROJ/STORE|`config/mod.rs`、`agent/history.rs`、`session/owner/mod.rs`、`storage/executor.rs`|构造、活历史、恢复、订阅至初始快照|R0 pure 50 首拒前 0、共 46/50，300/500 上限现象 256。PY 同步构造与安装、确认后发布，见 [容量表](formal/cap/decisions.md)|R1 18 档全部建齐且订阅关联快照，两个 500 恢复档均 500 个成功落盘。R0 本次冷 100 止于 99 个创建，早期 98 个订阅拒绝不可混用。不同 SID 并发与同 SID 单活安装分别判定|
|A1-UPSTREAM/CPU|`provider/transport/http_client.rs:269–324` 分配及 `Lease::drop` 归还，WS 进度经过 `provider/decode.rs`、`agent/stream.rs`|单次上游尝试、连接生命周期、每一进度帧|PY `provider/transport.py` 和锁定 httpcore 保留连接语义。R0 已有工具空终标生成路径。Go 仅性能参考|158 个 RST（`formal/cap/provider-resets.jsonl`） 和同 RID 后继 200 分列。监听压力有原件，未定逐连接内核分支。Go 复用、R1 额外工具终标和 Tokio/WS 热点有证据。归还锁持有不能代表入池排队，[诊断](formal/cap-extra/decisions.md) 未给出全部 CPU 因果份额|
|A2 控制及顺序|`session/http/wire.rs`、`owner/operations.rs`、`platform/ws/connection.rs`、`tools/host/remote.rs`、`services/wake`|在途响应、冷开、Aside、连接与工具归属、触发结算和归档|PY 首轮 10/10，R0 2/10；保留 PY 每连接 128 MiB、8/16 MiB 分片及帧、单连接帧序和终态所有权|[正式受控](formal/control/decisions.md) 10/10、20/20。慢端 1013 已实证。大 Wake 与小 Wake 重启均一发，归档后无写入。未对所有内部 rename/fsync 窗口作保证|
|A2 组合|`platform/gzip.rs:25–71,102–131,222–245` 与 `platform/default_executor.rs:23–55,63–128`|单块 ≥128 KiB 的实际压缩工件，独立于默认 executor 的 `asyncio.to_thread` 工作|R0 gzip 16/8 门无同源依据。锁定 Starlette 1.10.0 每循环独立 40，CPython 3.12.13 默认线程 `min(32, cpu_count+4)` 本机 20。PY FileStore 实例写锁更早串行|[S4 补证](formal/fix-control/decisions.md) 跨 16、40 持闸时第 41 个在释放一项后进入。R1 20 上传持闸时冷开与大块 gzip 完成。PY 上传试验第二条未到 fsync 闸，不能宣称两侧都以此占满 20。仍需按对象写入、归档和提交顺序保留必要同步|
|A3 双树、默认、覆盖|`wing-gateway` release、默认 Python、lib/bin 单测、Fleet 与 Hook 路径|每个监听、每个原断言和每一生产映射行|固定 PY 与仅 Hook 两树各 1067 同序。R0 1032/34/1、1062/4/1。既有 30 个 Hook 例外不扩大，四个非 Hook 原红保留|[正式门禁](formal/accept/decisions.md) 双树同数，`make check` 过，`make test` 退出 2。生产映射数值达标，lib 101，严格门禁未通过|

### 唯一组双审逐项处置

[正确性报告](formal/review/correctness.md) 和 [架构报告](formal/review/arch.md) 原文保留。退修由各原执行会话完成，无复审。

|审查项|裁决、补测与仍待办|
|---|---|
|正确性 B1、架构 B1|**仍阻断**。`agent/compact/tests.rs:95–97,4409–4463` 的第二个大转义样本。默认与 LLVM 均等 `aux_written` 10 秒超时。正式原件见 guard、未见候选回读。两份原 ELF 独立定位通过，默认夹具大样本编码写出约 3.206 秒。不能替代正式失败；保持 PY 先存后发布与确认顺序。[两种失败及分段](formal/fix-accept/handoff.md)|
|正确性 B2|**仍阻断默认门禁**。Python 周期正常到期后 48 ms 投递，早于首次读取，恢复只见一次性补偿。无证据说明 Rust 错误补发。保留默认失败和原 5 秒周期。时序（`formal/fix-accept/evidence/wake-chronology.json`）|
|正确性 S1、S2|以[容量勘误](formal/fix-cap/handoff.md)替换原交接和架构报告里“500 条长流”的分类。350 长流、140 线上启动的工具轮、10 仅盘上启动的工具轮均未观察终态。核实 R1 各 mixed 交错多 900 个空工具进度终标，未见重复执行。每事件 CPU 分母为冻结驱动实际收到增量，配对口径另列|
|架构 S1|外层旧 `series.sh` 仅排程，严格裁决使用新入口。原批读回实退 1，完整成功、缺项、中间失败、隐藏失败、审计异常等验证通过。退出原件（`formal/fix-accept/evidence/strict-original.json`）|
|架构 S2、S3|[交错表](formal/fix-cap/analysis/recheck/interleaved.tsv.md) 补节奏、原判、观测成本、投递及整轮尾延迟，区分锁归还实际测点和未测准入。对未插桩主因保留不确定性|
|架构 S4|[组合取证](formal/fix-control/handoff.md) 两侧大块 gzip、慢历史、独立请求和后继入场通过。PY 上传持闸失败原样列入，不能由该样本认定默认线程池行为相同|
|架构 S5|旁路统一同流同 SID/RID 唯一明确成功；缺失、不明、重复、冲突等 5 项合成回归通过。90 档窗内数和 22 个首错不变。验证（`formal/fix-cap/setup/verify.log`）|
|架构 S6|[锁复现](formal/fix-cap/handoff.md) 三组异目录独立输入输出逐次一致；[控制复现](formal/fix-control/handoff.md) 同树新输出成功，重名保护通过；[全量复现](formal/fix-accept/handoff.md) 新副本路径绑定和 plan 成功，原批审计离线重算，无全量重跑|
|正确性 N、架构 N1/N2|微秒并列按物理包序裁决，锁百分位 nearest rank，纯流 500 驱动 482612 帧、近似包窗 482613。A1 实采 106 份活体联合快照另缺 4，A2 33/34，默认 Python 一次换端口前退出原因未证。后批观察不回填前批。正常批 RID 字节相等不能定位 fsync 时点|
