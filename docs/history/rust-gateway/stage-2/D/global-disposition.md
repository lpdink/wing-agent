> 来源 `T/D/global-disposition.md`，原件第 1–63 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# D 服务组全局双审后逐项处置

交付 `refactor/rp-D`，`386e614a20fb82297e03fea187a5ef388fb2bfeb`。工作树 `〔本地路径〕`。唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，精确冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。以[架构原件](../global/architecture-report.md)、[正确性原件](../global/correctness-report.md)原编号裁决。保留 Python 实际作用域、等待方式和正确性顺序。未新增业务额度、全局预算、过载开关或重发。

## 提交与取证版本

| 任务 | 产品提交 | 证据与取代关系 |
|---|---|---|
| 架 B2.1 | `8019ac1affc8c8d1ad079a0e8b85b6707dfaf9f0` | [设置四端](global/provider/global-disposition.md)，discovery 最终归属以合流实测为准 |
| 架 B2.2 | `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`、`c02276f0d2311afbff9ef439bc51afbf70c17317` | [原接线](global/background/global-disposition.md)、[已接读修正](global/background/shield/global-disposition.md)、独立物理核准（`global/tools/final/global-disposition.md`）。已接 Memory 取消以追加修正为准 |
| 正 S2a/b/c、架 S3 普通响应 | `3a90a53c6a0081ac206b7368aed44e9813553ed5` | [分项结论](global/config/global-disposition.md)、四端矩阵（`global/config/logs/matrix.tsv`） |
| 架 S3 握手 | `3ab3138c2fce11b2745e7937f889042d79f5645b`、`c618673a2fb7472edd0c2e50d049a7e826b733f6` | 交付门禁（`global/terminal/logs/delivered-gates.tsv`）、独立四端（`global/verify/logs/handshake-four-way.json`）。原会话三次中断，缺本路三份 Markdown，组级依据已提交产品、设施与组合实测直接汇总 |
| 首次合流 | `577af613db231ad9c7f9c870487549c2d2e97de9` | [完整独立验收](global/verify/global-disposition.md)、复验命令（`global/verify/verification/GLOBAL.md`）、[超时诊断](global/verify/diagnose/global-disposition.md) |
| 架 B2.2 Usage 与同批顺位 | `8654b941fb813bc3cf752a667cfbe2bc90ed53e6` | [增量三端及原冻结](global/background/usage/global-disposition.md)、[独立验收](global/verify/final/global-disposition.md)。取代语义错误提前和五回调并发结论 |
| 架 B2.2 目录失败周期 | `386e614a20fb82297e03fea187a5ef388fb2bfeb` | [五档证据](global/background/catalog/global-disposition.md)、[末次门禁和命令](global/background/catalog/ledger.md)。取代父版跨成功轮累计退避。末次仅变更 ops 维护与相应测试 |

全部祖先见 delivered-ancestry.log（`global/delivered-ancestry.log`）。以下 `global/` 路径相对本文件。原始失败、不同版本的全包及设施均保留。

## 架 B2.1 设置同步 I/O

- R0 另有配置四工位和保存八条准入，进入冻结前已去掉。R0 与冻结在真实 Tokio 默认阻塞池 512 个闭包实占且额外见证已排队时，合法配置读取、保存或重载在同步阶段被挡。PY 的 `gateway/routes/settings.py`、`gateway/routes/system.py` 与 `runtime.py::apply_settings` 在同步段读基线、校验、备份、替换，默认执行器满也到达真实文件操作。512 仅为框架饱和见证。
- 配置工作改用已有原生派发与 TaskTracker。保留指纹复核、写事务、备份与原子替换、发布与退出顺序。四端 32 项见 审计（`global/provider/logs/four-way-audit.log`）。合流后实际读取、SKILL、reload、两次保存、两条 WS 各两代唯一有序事件及 HTTP 指纹、旧指纹 409、无效文档、EACCES 500、断连已接保存和重启对账通过。见 保存（`global/verify/evidence/config-save/wire.jsonl`）、退出（`global/verify/evidence/config-close/wire.jsonl`）。
- PY `gateway/fleet/supervisor.py::reconcile` 的 discovery 是独立的真实 `to_thread`。最终配置文件与备份已替换时，默认执行器满可使 discovery 和整笔回执等待，Tokio 512 满仍可完成 discovery。见 物理阶段（`global/verify/evidence/config-fleet-save-physical/wire.jsonl`） 和 独立组合（`global/verify/final/evidence/config-fleet-save/wire.jsonl`）。B 的 `wire.rs` 替补 core 依赖仍存在，双 WS 实验中未阻挡该回执，未改变 codec 或计费。

## 架 B2.2 真共享、阶段和退出

锁定 CPython 3.12.13 每 loop 的默认公式 `min(32, (os.cpu_count() or 1) + 4)`。本机在线 16 核，单核 affinity 下仍为 20。`platform/default_executor.rs` 以 runtime ID 标识同一执行器，组合根跨代持有。Unix 用在线 CPU。同步闭包用原生线程，异步工作由真实文件或 SQL owner 持有工位至物理结算。线程复用方式与 CPython 有别。两个 runtime 独立，没有把 20 或 512 当业务额度。

R0 原混合/服务及旧拒绝见 C 原矩阵（`../C/verify/phase2/records/summary.json`） 和 [末次 R0 原件索引](global/background/catalog/global-disposition.md)。冻结在 20 个真实 Memory SQL 读仍被扣在返回前时允许多个异类作业提前结束。PY 和合流用相同输入同时见证真实排队、单放一个后异类依次完成，其余 19 个仍实占。见 独立复算（`global/tools/final/logs/acceptance.json`）、共享对照（`global/verify/logs/comparison-shared.tsv`）、末次取消（`global/background/catalog/evidence/shared-cancel/wire.jsonl`）。

| 细项 | 物理边界与验收 |
|---|---|
| 列表、订阅、最终 FILE | `gateway/routes/session.py`、`gateway/session_list.py` 的查询投影及完整请求后的真实上传进入共享。保留原代际、body 暂存和文件 owner。有效 WS token 初始快照可与五回调共用唯一释放工位。排队 FILE 取消无迟写，活动请求先离开时工位到实体退出才归还。同 SID 相同内容重传幂等，异内容 `-2`，跨 SID 字节独立。非目录父路径 PY 500、Rust 409 仍有差异。配置切换时初始列表曾见 409，稳定代际另验通过 |
| Memory、Trace | `memory/sqlite.py::_submit` 对已接读 shield。PY、修前 `bb871c9a`、合流三档区分 TCP 断连、业务 504 和关停，修前已接读被跳过，PY 与修后仍进 SQL。显式任务取消另验，预取消不接新作业。在途 Rust 查询保留 SQLITE_INTERRUPT、清理及后继复用。Trace 发现、读取与投影共享，写入和确认分离。见 [shield 三档](global/background/shield/global-disposition.md) 和 独立断言（`global/tools/final/global-disposition.md`） |
| Glob、CacheLedger、Fleet | `glob.py::_newest_first` 只有真实 rg 返回后的排序共享。`context/manager.py` 记账与查询经真实 SQLite 回执，同 SID 正文、账本、终态顺位保留，另 SID 无 usage 可先完成。Fleet discovery 入池，真实 EAGAIN 500 后可恢复。Read 专有 4、workspace AnyIO 40、Memory 与 Audit writer、witness、Metrics、设置读取实测可先行。旧 Tokio 512 饱和与新共享池饱和分开见 旧闸（`global/verify/final/evidence/old-tokio/wire.jsonl`） 和 真实共享（`global/verify/final/evidence/shared-cancel/wire.jsonl`） |
| 健康及降级 Usage | PY `gateway/routes/usage.py` 先做形状校验，`runtime.py::usage_report` 先 flush Audit 再判语义。冻结健康也提前，`577af613` 语义 400 提前。`8654b941` 起形状 422 直接返回，其余每请求借一次真实工位。真实 Audit 已提交但前缀未确认时，PY 与修后合法和非法语义均 503，放行后分别 200、400。排队 9.976 秒仍成功，活动超时或 TCP 断连后仍持工位到实体退出，成功归还后才编码。见 复算（`global/verify/final/logs/final-readout.json`）、审计（`global/verify/final/evidence/combined-audit/wire.jsonl`） |
| 周期顺位 | PY `background/scheduler.py::_run_due_jobs` 同批顺序 await。`577af613` 在目录 SQL 未结算时已删除 spill。`8654b941` 起同实例按目录回填、归档压缩、DB 回收、spill 清理、Usage rollup 逐项完成。cursor 等待在工位外，事务在内，独立 Memory 可先行。末次 单工位（`global/background/catalog/evidence/combined-periodic-single/wire.jsonl`） 核目录行、gzip 原文、spill、built 和用量、WS 初始列表。回收进入真实回调，小库未触发 VACUUM |
| 目录失败及退出 | PY `background/session_catalog.py` 首 tick 后每 86400 秒。冻结与 `577af613` 失败后 1 秒重投，`8654b941` 跨成功后第二次失败为 2 秒。末次删除快速重投和累计计数。受控时钟跨日、真实 SQLite 触发器，首次失败和成功后再次失败均无提前写，下一正常周期恢复两行并核初值和幂等。shutdown 200 后实体尾仍在，放闸后无迟写且退出。见 五档复算（`global/background/catalog/logs/catalog-readout.json`）、关停（`global/background/catalog/evidence/catalog-shutdown/wire.jsonl`） |

剩余边界包括 Uvicorn 的 TCP 断连与显式 Task.cancel 不同，Rust 队中 list、FILE、Usage 可因断连撤销。Rust 现有 Usage 活跃 SQL 五秒时限和冷 rollup 通知有别于 PY。自动归档仅候选扫描在 PY 入池，C 的 `archive_stale` 混有终检和移动，未给整个混合入口加闸。逐出、PTY、Trace 等其他 owner 与这五项的全局相对顺位未变。Rust stop 会跳过后续周期回调，PY 完成本批再观察停止。

## 架 S3 握手与普通响应表示

- 本地 `/ws`、`/ws/term`、Fleet 下游及 Fleet 上游由 `3ab3138c`、`c618673a` 处理。R0 和冻结本地未按环境判握手，冻结上游已有部分语义。启动一次解析 `WEBSOCKETS_MAX_NUM_HEADERS`、`WEBSOCKETS_MAX_LINE_LENGTH`、`WEBSOCKETS_MAX_BODY_SIZE`，按锁定 PY 的 128、8192、1048576 默认及宽整数、十进制数字保护判定。仅可见 HTTP/1.1 真实 WS 升级请求进入 `downstream_handshake_rejection`，核重建请求行、头行和计数、实体与路由语义，保留鉴权、Origin 和普通 HTTP 分离。16 MiB 数据消息边界单独核准。
- 四端记录（`global/verify/logs/handshake-four-way.json`） 每端 18 档启动，PY 和合流各 177 个公开请求，R0 和冻结各 202 个，Fleet 上游各 38 案。负、零、精确计数、非法启动、普通 HTTP、上游拒绝响应、握手取消和对端退出均有原件。见 本地（`global/terminal/final-local/run.log`）、上游（`global/terminal/final-upstream/run.log`）、组合抽验（`global/verify/final/evidence/gated/run.log`）。框架先于握手处理导致 101–128 头 PY 101、Rust 431，URI fragment 丢失样例 PY 414、Rust 101，重复 Content-Length PY 400、Rust 101。负行长 PY EOF、Rust 414。未扩大普通 HTTP 规则或改客户端。
- 普通 Fleet 上游 `3a90a53c` 保留 70 KiB 单值、98339 B 的 32768 个同名值按序、100 KiB 未完成事件判定、分块和 trailer。R0 重复值案失败，冻结及返修通过。`http 1.5.0` 的 `HeaderName::from_bytes` 65535 B 可表示、65536 B 失败。`HeaderMap` 24576 个异名正控，第 24577 个失败，PY 合法样例仍 200，Rust 502。跨名 `a,b,c,d` 变 `a,c,b,d`，同名内保序。已避开满索引重写 CL 的 panic。Axum 当前响应接口缺少有序原始字段列表，保持待决。见 [API 及线序证据](global/config/global-disposition.md)、物理头部（`global/verify/logs/physical-headers.tsv`）。

## 正 S2 各子项

以下均为 `3a90a53c6a0081ac206b7368aed44e9813553ed5`。见 四端与回归矩阵（`global/config/logs/matrix.tsv`）、合流物理对账（`global/verify/logs/physical-http.tsv`）、[后续独立抽验](global/verify/final/global-disposition.md)。

| 编号 | 同输入故障、修复范围与剩余差异 |
|---|---|
| S2a | 普通意外 101 均映射 502。R0 和冻结同 target WS 留存，PY 与修后只退役对应 target 代际。扣旧请求替换后释放迟到 101，新代与异目标仍回显。103 后最终 200、正常 WS 及 CONNECT 拒绝 409 保留。普通成功 CONNECT 仍为 PY 空 200、Rust 502 |
| S2b | 写错后停止上传，在同一交换读实际响应。真实 EPIPE、SHUT_WR 可读时修后 409 `kept`，故障 fd 关闭且不回池，无重试。R0、冻结及锁定 PY 默认网关同注入均 502，只有独立保持读端的 HTTPcore 1.0.9（`global/verify/logs/httpcore-control.log`） 对照取得 409。SHUT_RDWR 全断均 502。下游取消、上传源中断见 EOF、关停时实际进程和隧道先退出。读写错误仍可见。端到端半关闭差异保留 |
| S2c | 连续六请求 TCP 身份，R0 `1/2/3/4/5/6`，冻结 `1/1/1/1/1/2`，PY 和修后 `1/2/3/3/3/4`。HTTP/1.0 显式 keep-alive 仍不回池，1.1 依完整结算及 close。折行 R0 拒绝、冻结错误压空白，修后与 PY 字节同为 `aa   bb\t\t cc`，续行 NUL 仍 502 并退役 |

## 门禁、历史失败与交界

- 精确 `386e614a` 由原执行 〔执行身份〕 分阶段单轮验收。标准（`global/background/catalog/logs/standard.log`） 库 1209 过、0 败、5 忽略，入口 4/4。插桩（`global/background/catalog/logs/coverage.log`） 主库 1208 过、5 忽略，单列断连设置 1/1，入口 4/4。整体生产行 61515/66817 即 92.06%，D 30519/33022 即 92.42%。锁定构建、严格 Clippy、fmt、diff、注释及自检通过。[18 个场景与命令](global/background/catalog/ledger.md) 含 WAL 66/40、重启 106 行、Audit 4096 FIFO、Trace 确认和重启。
- `577af613` 的[独立完整矩阵](global/verify/handoff.md) 另含 144/73 Wake、同目标顺位、大 Wake、Provider 2000+1、独立池与 null/显式/超宽、取消和 EOF、64 Todo 及旧 C 真实 512 闸。`8654b941` 的[独立增量](global/verify/final/handoff.md) 包含设置、握手、Fleet、Usage 和周期。Usage 16 案各退出 0，运行中修改后续 Fleet 参数导致外层语法错误退出 2，保留逐案结果及外层异常。未将早期完整矩阵记作末次全量重跑。
- `577af613` 和 `8654b941` 的标准与插桩各 1207 过、2 败、5 忽略。`integrated_steer_uses_durable_receipts_past_recent_window` 第 1025 项到 90 秒，`resolve_and_history_open_are_stable_during_archive_moves` 到 30 秒。冻结及首次合流的各一次非插桩隔离诊断（`global/verify/diagnose/logs/readout.json`） 分别 75.94/87.97 秒和 16.80/26.41 秒，见 C metadata、目录及归档同步等待，未见 B2 互等。末次两套均过，保留时序风险，未证明历史超时已根治。
- 冻结及 `577af613` 的公开 Dream 六回合仍 WS 1011 `session subscription ended`。[诊断](global/verify/diagnose/global-disposition.md) 实见 `live publication admission stopped`，从 `session/owner/stream.rs:570` 到 `platform/ws/connection.rs:1080`。普通 Bus 结算闭包丢弃为源码线索，未锁定实际帧。B/C 发布结算与关闭交界待决。DNS 归 Xhttp，存储 idle、metadata 归 C，连接计费和 codec 归 B。
