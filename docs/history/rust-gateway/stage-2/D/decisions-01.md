> 来源 `T/D/decisions.md`，原件第 1–67 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)
>
> 原件分段 **1** · [2](decisions-02.md) · [3](decisions-03.md) · [4](decisions-04.md) · [5](decisions-05.md)

# D 服务资源逐项总表

## 第八轮 · D-tools-3 的 Bash 清理回归

`99e6e796039864ea364efabaca82f5f75926b0c1` → `31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`。只调整 `tools/builtin/{mod,process,tests}.rs` 测试装夹。原 `bash_drain_retains_the_group_across_failed_cleanup` 在 PID 已写出、Rust 尚未接到启动回执时取消，可能先看到启动在途 `Unavailable`。首次通知只证明有未完成工作。交付回执后注入清理失败才出现指定详情，进程组回收后 `Internal` 仍保留首个清理错误。R0 已有这两个阶段，`tools/drain.rs` 与入场相同。锁定 PY 实组对照证实整组终止与无迟写。保留原清理语义和所有权，不改变进程配额或重试策略。

测试同时等待 PID 和 `Process::settle` 取得清理闸的回执，核三 PID 同组再取消。要求首报包含指定错误、drain 详情完全一致、调用未结束且进程仍存活。放闸后在原三秒内等任务结算并一次 drain，最终告警与调用错误均须带原详情。常规与 LLVM 各 9/9。[原件及取证边界](drain/tools/global-disposition.md) · 时序反例（`drain/tools/evidence/diagnostic/stderr.log`） · [验收](drain/tools/ledger.md)。

## 2026-12-26 全局双审后决定

精确冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，交付 `386e614a20fb82297e03fea187a5ef388fb2bfeb`。本节与[逐编号处置](global-disposition.md)更新下方同项历史结论。各轮原始证据保留。

| 原项 | 决定 | 验收与风险 |
|---|---|---|
| 架 B2.1 | `8019ac1a` 将设置同步读写移出 Tokio 默认阻塞队列，保留写事务、指纹、发布、断连后的已接提交 | [配置四端](global/provider/global-disposition.md)及[合流](global/verify/global-disposition.md)。discovery 在下项真实共享，双 WS 顺序核准 |
| 架 B2.2 | `bb871c9a`、`c02276f0` 按锁定 PY loop 执行器与实际阶段共享。已接 Memory 读屏蔽等待者取消，保留在途 SQL 清理和物理释放。非成员独立 | 独立复算（`global/tools/final/global-disposition.md`）。20 和 512 分别为本机观测与负对照。线程形态、断连撤销与 C 归档候选有边界 |
| 架 B2.2 追加 | `8654b941` 恢复形状、Audit 前缀、语义和 SQL 顺位，五条同批维护回调按单实例注册顺序 await。`386e614a` 按 PY 首 tick 和日周期调度，删除额外快速重投与跨成功计数 | [Usage](global/background/usage/global-disposition.md)、[目录五档](global/background/catalog/global-disposition.md)。未串行化独立请求，未给混合归档加闸 |
| 架 S3 | `3ab3138c`、`c618673a` 仅对可见 WS 握手使用 PY 原环境和线路条件，`3a90a53c` 保留普通上游 h11 完成判定 | 握手四端（`global/verify/logs/handshake-four-way.json`）、[响应表示](global/config/global-disposition.md)。Hyper 前置头数、URI、重复长度、负行长、异名容量、超长头名与跨名原序仍有差异 |
| 正 S2a/b/c | `3a90a53c` 意外 101 退役目标代际，写错同交换读取、坏连接退出，HTTP/1.0 不回池，折行保留字节 | 真实 TCP（`global/verify/logs/physical-http.tsv`）。半关闭可读时 PY 网关 502、独立 HTTPcore 和 Rust 409。普通成功 CONNECT 仍有差异 |

[末次精确门禁](global/background/catalog/ledger.md)与[历史诊断](global/verify/diagnose/global-disposition.md)分开计。前两版全包超时原件保留，旧 Dream 1011 待 B/C。

## 第五批 Fleet 普通上游响应，2026-12-26 03:59 +08

本节更正第三批 D-config-17 关于同名响应头的归因。依据 [Xin2-04/05](../Xin/final-c512/decisions.md)、分层原件（`../Xin/final-c512/logs/repeated-response.log`） 和[四端复验](round5/config/decisions.md)。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，本轮入场 `b903071aa789558e7da4205fe176a073fe834d96`，交付 `44562e4b166291e3ea8d2415332e04e8a989cde8`。

|编号与执行段|旧行为与 PY 依据|处置、实测和边界|
|---|---|---|
|Xin2-04、正 S2，`http.rs` → `ResponseWire::section`|HTTPcore 每次读至多 64 KiB，h11 提取事件后仅在仍需数据时检查是否大于 100 KiB。Hyper Exact 还会把 64 KiB 变为解析缓冲上限。70 KiB 单字段和 38+34 KiB 两字段 PY、R0 均 200，入场 502|保留 TCP 读批，去掉重复头解析。修后两案 200。恰 100 KiB 前缀在下一批完成（`round5/config/fixed-head-complete/run.log`）时 200，下一批仍未完（`round5/config/fixed-head-incomplete/run.log`）时 502 并撤销同 target WS，与 PY 一致。R0 后案补终止符后仍 200|
|Xin2-05、架 S2，`headers/response.rs` 头解析及转发|98,339 B 原 LF 样本中有 32,768 个 `x:` 和 Content-Length。R0 和入场 502。解析槽和 Hyper 按行数预留名称索引都有额外拒绝，末端可逐项保存同名值|按实际字段增长解析槽，`HeaderMap::try_append` 逐项追加。原样（`round5/config/fixed-head-repeat/run.log`）和异值同名（`round5/config/fixed-head-order/run.log`）均为 200，32,768 项逐值保序，正文 x、同 target WS 完整。此前将行数视为 HeaderMap 同名值上限有误|
|Xin2-06、正/架 S2，`Wire`、`Exchange`、`Lease`|Hyper 客户端未开放接入既有解析器的接口。PY 普通上传结束再读头，消费正文后才能复用连接，真实截断和取消不可吞|单租约内流式写请求，已有 ResponseWire 交付真实完整头及正文，无合成代理头。100+1、异目标、上传、早应答、取消、空闲淘汰、103、CONNECT、chunk/trailer、真实错误见回归（`round5/config/logs/review-final.log`）。普通意外 101 都返回 502，PY 会退役同目标 WS，Rust 保留入场行为|
|D-config-17 表示边界|PY 真实接受 65,536 B 字段名，只有两个字段，整头不足 100 KiB。R0、入场与交付均 502|65,535 B 成功（`round5/config/fixed-final-head-name-at/run.log`），65,536 B 失败（`round5/config/fixed-final-head-name-repr/run.log`） 位于 `HeaderName::from_bytes`。任意异名索引增长及跨名逐行原序仍需出站接口支持。入站 431 另属 B|

[源、命令与首败](round5/config/ledger.md) · [完整实证和待决](round5/config/handoff.md)。本节未重验其他域历史待决。

## 第四批，2026-12-26 00:39 +08

本节更新同编号调度结论。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，本轮入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，组合 `6f875fcca82e8ffcd9a40414f57c65e8dd67dc35`。原件见 C 三端矩阵（`../C/verify/phase2/records/summary.json`）、依赖及默认值（`../C/verify/phase2/records/py-inventory.log`）、[组合四端表](round4/verify/decisions.md)、实际时序（`round4/verify/logs/timeline-readout.json`）、复验命令（`round4/verify/verification/ROUND4.md`）。满池指各自默认执行器上的真实作业仍在物理等待，另一个见证未进入。20 与 512 是这台机器上的实测值，不作为业务策略。

|原编号与分表|真实执行段、R0 或入场|PY 依据与处置|组合实证和未决|
|---|---|---|---|
|正 S3、架 S1、D-tools-2/17 [工具](round4/tools/decisions.md)|`builtin/files` 扫描在专用许可后还要等 Tokio，`host/workspace` 同样。R0 第九个 workspace 和 stat 返回 503|`read.py` 4 个扫描工位，AnyIO 的 40 个同步工位归四个 workspace 路由和 FileResponse。保留各自原有工位到物理退出，去掉第二层无关等待。Starlette 大块 gzip 独立|成员（`round4/verify/evidence/members/wire.jsonl`） 第五个 Read 等、排队取消未打开，运行取消早返回且物理退出才归还。workspace 第 41 与 stat 等待，Read 可先完成。压缩（`round4/verify/evidence/compression/wire.jsonl`） identity 与解压字节相同|
|D-tools-8/18/19/21/22、原 B2 [工具](round4/tools/handoff.md)|`builtin/search`、`host/routes`、`process`。R0 rg 前等，入场暂存前等。旧阶段真实文件端口可独立完成|`glob.py` 仅末段排序进默认池，`session.py` 仅 FILE 最终持久化进默认池。分离 preflight、子进程和暂存。保留目标路径别名锁、批次顺位、提交及代际检查|排序（`round4/verify/evidence/matrix/wire.jsonl`） rg 退出后等待。两个 2 MiB FD（`round4/verify/evidence/staging/wire.jsonl`） 在 EOF 前成立，断连无迟写，ENOTDIR 503。同 SID 顺序及跨 SID 进展（`round4/verify/evidence/mutations/wire.jsonl`）。C 最终写仍早于 PY|
|D-terminal-1/4/8/11/14/17/18 [终端](round4/terminal/decisions.md)|`terminal/service` 和 `tools/process`。入场已提交的目录、PTY、回放均未进入。单终端版的关闭仍待扫描|PY 目录、创建至发布、重放在无挂起段，终端关闭独立检查真实 PID。保留 8 个 PTY 和创建锁、前后顺序、关闭归属。实际工作由原生线程承载|组合 census（`round4/verify/evidence/terminal/wire.jsonl`） 关闭 200、原会话滞留进程回收、已离开该会话的进程未误杀。独立版 7 MiB 慢端回放完整|
|C 正架 S1、D 正 S3、D-provider-28–32 [Provider](round4/provider/decisions.md)|`generate_call`、`transport`、`pool`。工具轮 R0 只到 turn_started，入场只到 tool_call_stream，Provider 分支单独到 tool_call|PY 请求构造、解压和事件消费不使用默认池。分离预备、流消费和终态，保留逐事件拉取、Retry ACK、连接租约、关闭和代际保护。`CacheLedger.record` 与报告确属默认池|完整回合（`round4/verify/evidence/toolflow/wire.jsonl`） 物理打开、唯一结果、第二请求和 done 均先完成。账本（`round4/verify/evidence/provider/wire.jsonl`） 已出网，放闸后读回 91 token。公开 reload 仍有配置前置|
|D-provider-33 解析（`round4/provider/dns/decisions.md`）|`connector::dial` 具名直连和代理仍经 Tokio `lookup_host` 等默认池。数字地址直通|uvloop 调同一 libuv 1.52.1。实际 4 个共享原生 worker 中 DNS 同时 2 个，显式 6 时 3 个。已提交的取消仍可能进入 libc。独立线程或 Provider 私有额度都会改变物理准入|组合（`round4/verify/evidence/dns-localhost/wire.jsonl`） 和 PY（`round4/verify/evidence/py-dns-localhost/wire.jsonl`）。Rust 松闸才出网，PY 先完成。需共同原生解析入口和生命周期，保留 Xhttp r4 时钟、首拨和地址顺序。未改解析器|
|正 B9、架 B6、D-background-1/2/3/7/8/9/10/11 [后台](round4/background/decisions.md)|`memory/routes`、`ops/routes`。R0 服务矩阵全等，入场 Memory 读与 Audit send 可先行|PY body 解析、Metrics、Usage 最终编码不等默认池。分开实际计算和 SQL，保留五秒前缀屏障、writer/witness、事务、业务取消和关闭顺序。Python Memory 读和健康 Usage 查询确属共享执行器|服务（`round4/verify/evidence/services/wire.jsonl`） 与阶段（`round4/verify/evidence/stages/wire.jsonl`） POST、Metrics 和 Audit 真回合先行，GET 和健康 Usage 也先行，后两者与 PY 不同。真实 SQL owner 在 C，禁止假排队|
|D-background-5/12/13 [后台](round4/background/handoff.md)|`memory/trace/worker` 已投影段和 `dream/generation` 已就绪回复在入场等待|PY Trace 读和投影保留默认池依赖，已投影段归专用 writer，Dream 笔记解析独立。保留 pending cursor、保存栅栏与重启结算|Trace（`round4/verify/evidence/trace/wire.jsonl`） 闸内可提交。Dream 以同一已就绪回复单独验证。读快照和停机 join 的默认池成员待组合核对|
|正 B1/B10、C 架 B7、D-verify-1、A2-06/13 [Wake](round4/wake/decisions.md)|`wake/routes`、`dispatch` 编解码和信封。R0 大源 failed/0，入场饱和 0/5|PY async 路由和信封构造不经默认池。计算与发布认领分离，保留同目标次序、确认和关闭|组合（`round4/verify/evidence/wake-held/wire.jsonl`） 五项均先行，两个目标真实出网及 done/1。故障（`round4/verify/evidence/wake-dispatch-fault/wire.jsonl`） 线程创建失败可见，目标零调用|

跨域共同执行器仍需核实 C 列表、FILE 最终写、数据库实际读与 Usage 查询、Glob 末段、缓存和 Trace 的共同竞争及物理归还。原生工作线程有真实创建失败与内存成本。当前组合未动配置、平台、C、Cargo 或任何客户端。门禁与首败按[当前交接](handoff.md)结算。

## 第三批完整上游，2026-12-25 23:27 +08

本节更新下方同编号结论。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，完整入场 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，组合 `4e652ec14ecc5ca234ae6071dea22de61830fe78`。各行的原始路径、原件和命令见对应分表与[组合台账](round3/background/ledger.md)。

|原编号与分表|执行链、范围与旧行为|PY 依据或交错及处置|新实证与边界|
|---|---|---|---|
|正 B9、架 B6、C 架 B4/B7、D-background-2/3/6 [原表](background/decisions.md) [增量](round3/background/decisions.md)|`services/mod.rs` → Memory GET/browse/search。R0 32 个任务后 503。入场已经移除名额，但外锁占写者时仍 0/66|`memory/sqlite.py` 按只读 URI 开读，写入保留真实单写事务与接纳后结算。接 `memory_reads`，schema 和写入留 `memory_db`|锁内旧快照（`round3/background/merged/logs/memory.log`） PY 与组合 66/66，40 个不同 origin SID 的写入只在放锁后确认，重启 106 行。真实回滚通过|
|D-background-12/13、C 架 B4/B7 [增量](round3/background/decisions.md)|`memory/trace/store.rs` 原读写共用写端，见原表 R0 额外 visit 及分段预算|四类查询用只读快照，分段、索引与游标的事务提交顺序保留，断开可中断在途读|故障（`round3/background/merged/logs/trace.log`） 与快照（`round3/background/merged/logs/related.log`）通过，已提交前缀持久，重启补齐去重|
|正 B9/S4、架 B6、D-background-6/8/9/11 [增量](round3/background/decisions.md)|`database::open` → `gateway` → `Ops`。旧 Main 阻塞会挡审计，Usage 读会挡丢回执见证。R0 另有 16 KiB 分配量限制，已去除|按 `audit/writer.py` 独立 writer，独立只读 witness 确认未知结果。保留 4096 含在途、128 条或 50 ms、回落 2048 重新告警、Usage 五秒 flush。双写者并发 close 实际遗留 WAL，互斥限于关连接|旧反例（`round3/background/audit-baseline.log`） 压力（`round3/background/merged/logs/audit-pressure.log`） 首败（`round3/background/full-first.log`）。Main 和 Usage 均在途仍能提交与确认，无重复。4097 拒绝，4096 条 FIFO，关停及 cutback 通过|
|正 B1/B10、D-wake-21、D-verify-1、A2-06/13、C 架 B7 [增量](round3/wake/decisions.md)|`services/wake/dispatch.rs` → 共享目标。R0 大源 failed/0、集中 73 有拒绝。R0 独立 144 实验通过，旧 D+B 父版 64/144。完整入场冷读闸下 Ask 超越 Done|保持 PY 同目标发布次序。准备未结束时核实真实订阅交集，跨来源仅等较早输入入箱，保留同触发器认领和同源回执|原倒序（`round3/wake/wire-before/cold-order-open.log`） 组合（`round3/background/merged/wake/cold_order/run.log`），异目标先完成。144 逐项、73 两轮、大/小各一次均通过。未知来源需额外查订阅|
|正 B6/B10、架 B2/B7 [增量](round3/provider/decisions.md)|配置 → Xhttp 物理池。R0 预置 1749 项 503，零上游。R0 101 个附加响应头失败，空闲主动断开|保留 PY 每池默认 2000、显式值、null 100 和释放时机，清理 `TokenCount::storage_bytes`，加强排队取消断言|物理复算（`round3/provider/logs/physical-audit.json`） 组合（`round3/background/merged/provider/physical-default/run.log`）。2000 持有，第 2001 等待，异池先完成，释放后到达。1、23、null 通过。超宽、重载、空闲见原分支|
|架 B1、正/架 S2、D-config-12/17 [增量](round3/config/decisions.md)|Fleet 上游 WS 和普通 HTTP。R0 额外 WS/HTTP 拒绝，入场慢写跨批 1011、五段扩展在第二字节后截断、大量合法 trailer 断流|按 Python websockets 实际数据帧 16/4 暂停恢复，处理同批控制帧。按 h11 校验扩展与 trailer，保留真实错误|组合（`round3/background/merged/fleet/`） 12 MiB 跨批 Pong、17 碎片、五个 4 KiB 扩展、32769 个短 trailer 通过。普通响应头 32769 仍 502，B 入口 101 仍 431。详见[分层反例](round3/config/handoff.md)|

组合全包及严格 Clippy 仍有 B/C 归属失败，见[交接](handoff.md)。工具顺位、深历史和深配置宽数分别留 C、Xdeep、Xvalues，本节不覆盖其结论。
