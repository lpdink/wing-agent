> 来源 `T/D/handoff.md`，原件第 1–137 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# D 第八轮 · Bash 清理回归交付

`〔本地路径〕`，`refactor/rp-D` 已从指定 `99e6e796039864ea364efabaca82f5f75926b0c1` 快进到 **`31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`**。原工具直属 〔执行身份〕 交付，设施 `e3a6b23041517532d1fa096861a75bed954cf1c5`。仅修改测试装夹，生产行为不变。

原 LLVM 失败（`../C/agent/formal-compact/evidence/llvm-l/stdout.log`） 未打印实际详情。确定性交错（`drain/tools/evidence/diagnostic/stderr.log`） 在同组 PID 〔本地编号〕、〔本地编号〕、〔本地编号〕 已存活时扣住启动回执，首报和 drain 均为启动在途。交付后才进入清理失败注入，回收后仍保留首个清理错误。修正用例等真实 owner 接手后取消，保留原时限和错误可见性，补查同组及首报详情。

常规、原 LLVM 插桩定向各 9/9，locked build、严格 Clippy、fmt、diff、注释和自检通过。既有 Cargo manifest 两条未使用依赖告警保留。未重跑正式全包。隔离短 `〔本地路径〕`，进程无残余。组树、工具树及设施树干净，九直属全部静息，已释放测试占用，留给 A 独占验收。[复验命令](drain/tools/handoff.md) · [台账](ledger.md) · 验收结果（`drain/tools/evidence/acceptance.json`） · 静息（`drain/children.json`）。

# 归档 · D 服务组全局审后交付

`〔本地路径〕` 的 `refactor/rp-D` 交付 **`386e614a20fb82297e03fea187a5ef388fb2bfeb`**。从 `44562e4b166291e3ea8d2415332e04e8a989cde8` 沿直属原 SID 退修，四路真实无冲突合流后两次快进。祖先（`global/delivered-ancestry.log`） · [逐编号及剩余差异](global-disposition.md) · [决策](decisions-01.md) · [台账](ledger.md) · 静息（`global/children-final.json`）。未复审，未推送或开 PR。

- 架 B2.1 真实 512+1 负对照下设置同步阶段、备份与发布可前进。架 B2.2 按真实 loop 默认成员和物理退出共享，保留已接 Memory shield，Usage 按形状、Audit 前缀、语义与实际查询结算。同实例五回调恢复注册顺位。目录两次触发器失败在正常周期恢复，额外快速重投已删除。单放一个工位，其他 19 个实际读仍持有时，五项及 WS 首快照完成。
- 架 S3 对齐可分离 WS 握手和启动时解析，普通 HTTP 独立。正 S2a/b/c 修普通意外 101 代际、可读半关闭、1.0 复用和折行。握手原 〔执行身份〕 三次中断，产品及设施已提交，缺子级三份交接文字。组按门禁原件（`global/terminal/logs/delivered-gates.tsv`）和独立四端（`global/verify/logs/handshake-four-way.json`）验收并登记。
- 精确交付 SHA 的[末次门禁](global/background/catalog/ledger.md)由原执行 〔执行身份〕 单轮完成。标准库 1209 过、5 忽略，插桩 1208 加单列 1 过、5 忽略，均无失败，入口各 4/4。整体 92.06%，D 92.42%。构建、严格 Clippy、fmt、diff、注释及自检通过，18 个公开场景通过。命令（`global/background/catalog/facility/FINAL-CATALOG.md`） · [五档证据](global/background/catalog/global-disposition.md)。
- [首次合流完整独立验收](global/verify/handoff.md)归 `577af613`，[增量独立验收](global/verify/final/handoff.md)归 `8654b941`。两版各有 steer 90 秒和归档 30 秒全包超时，隔离对照见目录同步等待，历史失败原因未完全锁定。后者 Usage 16 案退出 0 后外层脚本退出 2，已单列。冻结和首次合流的 Dream WS 1011 仍待 B/C。[诊断](global/verify/diagnose/global-disposition.md)。
- 未决还包括可读半关闭 PY 默认网关 502 与 Rust 409、成功普通 CONNECT、握手前置解析及响应头表示、断连与显式取消、Usage 现有 SQL 时限、C 混合归档候选及其它 owner 相对顺位。旧矩阵和不同 SHA 的证据未混计。组及九直属树干净，全部直属 idle 或 inactive。

# 归档 · D 服务组第五批交付

取本地 `refactor/rp-D` 的 **`44562e4b166291e3ea8d2415332e04e8a989cde8`**，唯一父提交 `b903071aa789558e7da4205fe176a073fe834d96`。设施 `05567bb748c7b5145ddc3cfe542c7192654ada44` 独立冻结。原 Fleet SID 返修，未复审。D 和 config 均已快进，工作树干净，下属静息，未推送或开 PR。

[原编号及处置](decisions-01.md) · [四端实测](round5/config/decisions.md) · 原始命令（`round5/config/verification/README.md`） · [门禁及首败](round5/config/ledger.md) · [调度](ledger.md)

本轮只改 `config/fleet/` 的 `headers.rs`、`headers/response.rs`、`http.rs`。纠正第三批的同名头归因。Hyper 的 Exact 解析缓冲、有限解析槽和按总行数预留名称索引会额外拒绝合法响应。现有下游能交付同名重复值。由于客户端 builder 无法接入已有解析器，Fleet 在同一连接租约内自行流式写请求，让原有 ResponseWire 直接交付响应头和正文。没有提高阈值、合成删头后的中间响应或改动客户端、入站与 Cargo。

- 70 KiB 单字段（`round5/config/fixed-head-wide/run.log`）和两个合计 72 KiB 的字段均 200。64 KiB 仍为 TCP 读批。同一 100 KiB 前缀后，事件完成（`round5/config/fixed-head-complete/run.log`）为 200，继续未完成（`round5/config/fixed-head-incomplete/run.log`）为 502 且同目标 WS 退役，与 PY 一致。
- 98,339 B 原样本（`round5/config/fixed-head-repeat/run.log`）与散布不同值的同名样本（`round5/config/fixed-head-order/run.log`）均 200。逐值核对 32,768 项、Content-Length 和正文 `x`，同目标 WS 继续回显。R0、入场均 502。
- 上传、早应答、流式正文、103、CONNECT、取消、复用、池满异目标、合法分块和 trailer、错误尾段、截断及 EPIPE 按[分项交接](round5/config/handoff.md)验证。风险集中在普通请求编码及响应读取的连接交接，实际流和租约已回归。普通意外 101 的 502 保持原有 Rust 行为，同目标 WS 在 PY 退役而 Rust 仍存活。
- 全包（`round5/config/logs/full.log`）库 1199 过、0 败、5 忽略，入口 4/4，配置 106/106。locked build、严格 Clippy、fmt、diff 和注释检查通过。Cargo 有四项既有依赖提示。配置测试覆盖（`round5/config/coverage/summary.log`） Fleet 2548/2836（89.84%），两个有生产映射的变更模块合计 508/548（92.70%）。本轮未重算全仓生产覆盖。

**待决**　`HeaderName::from_bytes` 在 65,535 B 名称通过，65,536 B 时 PY 200、Rust 502。任意不同字段名索引与跨名全序仍受出站表示限制。真实回环 EPIPE 两端均 502，保住读端的独立 HTTPcore 仍可读已发 409。B 入站第 101 项 431 另属外域。[反例与实际接口](round5/config/decisions.md)。

---

# D 服务组第四批交付归档

本地 `refactor/rp-D` 交付 **`6f875fcca82e8ffcd9a40414f57c65e8dd67dc35`**，指定上游 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。本轮仅涉及 tools、services、provider 的调度与测试。沿原 SID，无复审。五个产品提交无冲突合入，组合设施 `35aec7afd9db08023f7bedd1723a3353e3522ae9` 另存。九名直属均已静息。未推送、未开 PR。

祖先链（`round4/ancestry-first.log`） · [台账](ledger.md) · [分域原编号](decisions-01.md) · [终验与首败](round4/verify/handoff.md) · [四端对照](round4/verify/decisions.md) · 原始命令（`round4/verify/verification/ROUND4.md`）

## 可复核的组合结论

C phase2 五套原规模场景通过有效断言。实际占满 512 个 Tokio 阻塞工位，另有见证闭包排队。PY 与 R0 历史对照取 C 原件，本轮精确入场与组合按各自 SHA 保存。下述组合进展均在放闸前核准。时序（`round4/verify/logs/timeline-readout.json`）

- [工具](round4/tools/handoff.md) 与 [Provider](round4/provider/handoff.md) 合流后，真实 Read 物理打开、同 call ID 结果、第二请求和 `done` 按序完成，两个 SID 也均成功。保留 4 个专用扫描和 AnyIO 对应的 40 个 workspace 工位。排队取消未打开文件，运行取消后等物理退出才归还。两条上传各见 2 MiB 暂存 FD，断连无迟写，另一条内容完整。别名 Write、Edit 按序，跨 SID 可独立写。Glob 正常跑完 rg，排序仍等默认池。带 usage 的记账等到放闸，随后读回 91 token。
- [后台](round4/background/handoff.md) 分离 Memory 请求解析、Metrics 采集、Usage 编码与真实 SQL，保留 Audit 独立提交、丢确认见证和关停。Trace 已投影片段可提交。[终端](round4/terminal/handoff.md) 合流工具后实际回收滞留进程并应答关闭，未误杀已脱离会话的进程。[Wake](round4/wake/handoff.md) 的两个独立目标均实际到达 Provider、成功收口并各记 `done/1`。真实线程创建失败、物理 COMMIT 和关闭按[组合分表](round4/verify/decisions.md)核准。
- 未加观察接线的标准网关通过真锁 66 GET、40 写入及重启 106 行，Audit 4096 FIFO，Wake 144/144、73 集中及复发、同目标顺位、9,437,212 字节大源与小源各一次。Provider 默认 2000 条 TCP 和第 2001 等待、异池先完成、显式 1/23、null 100、超宽 2001/2002、两类取消均通过。C 的 64 项 Todo 顺序通过。[真实结果](round4/verify/handoff.md)

## 尚未对齐的执行阶段

1. D-provider-33（`round4/provider/dns/handoff.md`） 具名直连和代理仍会等 Tokio 默认池，`localhost` 新连接可复现。数字地址直通。PY 的 uvloop 使用进程共享的原生 libuv 工作线程，默认实测 4 个中允许 2 个同时做 DNS，测试进程显式 6 时为 3。排队取消也可能进入 libc。需要共同原生解析入口、取消与关停归属。未添加 Provider 私有额度或引入新的运行库。原拨号顺位、真实失败与连接时钟已核验。
2. [列表、上传最终写、Memory 读取和健康 Usage 查询](round4/verify/decisions.md) 在组合版均早于锁定 PY 放行。实际执行归 C 文件和数据库端口，需要和组合根统一核对共享成员、Trace 读取、缓存、Glob 后排序及停止时的物理借还。未在入口添加占位等待，未将本机 20、40 或 512 套成统一上限。公开配置 reload 另有配置及 Fleet 前置。按需原生作业会消耗实际线程和内存，内核失败保持可见。

## 组合门禁

locked build、格式、diff、注释及自检通过，相关 485/485、入口 4/4。全包首轮（`round4/verify/logs/standard/tests.log`） 1172 过、1 败、5 忽略，C steer 夹具拒收真实 WS Ping，入场同项可复现。严格 Clippy（`round4/verify/logs/standard/clippy.log`） 退出 101，B `session/http/budget.rs` 九项未用定义。D 生产行覆盖（`round4/verify/logs/d-production/summary.log`） 29836/32190，92.69%。插桩首轮（`round4/verify/logs/d-production/tests.log`） 1170 过、2 败、5 忽略，另有 B 首次大回放公开订阅超时。冷顺位首次装夹缺 `WAKE_GATE_LIBRARY` 未启动网关，补齐同一真实闸后保留原断言通过。早期首败与观察差异均见验收台账。

---

# D 服务组第三批交付归档

取本地 `refactor/rp-D` 的 **`4e652ec14ecc5ca234ae6071dea22de61830fe78`**。从指定的 `561420da5f8169442d797e7aaa53b6e5924cf6f5` 出发，含 C、B、D、Xhttp、Xregex。合并双亲（`round3/ancestry.log`） · [逐项决策](decisions-01.md) · [调度台账](ledger.md) · [组合验收、命令与原件](round3/background/ledger.md) · 归档身份（`round3/background/merged/logs/source.sha`）。中断后仅恢复原后台 SID，四个原提交和设施均保留，无复审，未推送或开 PR。九个直属已静息。

## 组合版验收

- [后台 414bf692](round3/background/handoff.md) 完成 Memory 和 Trace 只读快照、Audit 独立 writer 与独立 witness。外部 SQLite 写锁内 GET 入场 0/66，PY 与组合均为 66/66。40 个 origin SID 的 POST 放锁后各确认一次，重启 106 行。Trace 故障可见，前缀持久，重启去重。Main 与 Usage 同时在途未挡住独立审计提交与丢回执确认。4096 条含在途按 FIFO 落库，4097 拒绝。原并发关闭发现 WAL 残留，互斥仅用于两个写连接的关闭，cutback 通过。锁内实测（`round3/background/merged/logs/memory.log`） · 压力（`round3/background/merged/logs/audit-pressure.log`） · 关停与见证（`round3/background/merged/logs/related.log`）
- [Wake 43c3d443](round3/wake/handoff.md) 修复冷读期间多源共享目标的发布倒序，Done 先于 Ask 入箱，独立目标放闸前完成。144 个目标逐个核对 WS、历史、实库和实际 Provider 调用。73 对集中与再触发通过。9,437,212 字节与 23 字节结果各一次，重启均为 `done/1`。扇出（`round3/background/merged/wake/strict_fanout/run.log`） · 集中（`round3/background/merged/wake/concentrated73/run.log`） · 顺序（`round3/background/merged/wake/cold_order/run.log`） · 大源（`round3/background/merged/wake/large-wake/summary.json`）
- [Provider ab30d296](round3/provider/handoff.md) 核实 Xhttp 合流配置并清理无调用者的存储估算。公开网关预置 2003 会话，实际持有 2000 条上游 TCP，第 2001 条进入等待，异池先完成，正常 EOF 后等待者到达。排队取消零出网，活跃取消有上游 EOF。显式 1、23 和 null 100 均过。组合实网（`round3/background/merged/provider/`） · 原分支 PY/R0/入场与新证据（`round3/provider/logs/physical-audit.json`）
- [Fleet 59a1a511](round3/config/handoff.md) 按真实帧处理上游流控，12 MiB 慢写跨批 Pong、17 碎片同批控制帧和暂停恢复通过。五个 4096 字节扩展和 32769 个合法短 trailer 交付完整，冲突与过长未完成 trailer 可见断流。组合实网（`round3/background/merged/fleet/`）

## 门禁与交界

组合版 locked build、248 项相关测试、4 项入口、fmt、diff、注释通过。D 生产行 29763/32082，92.77%（`round3/background/merged/coverage/summary.log`），口径为 config、provider、services、tools。独立插桩库 1163 过、2 败、5 忽略（`round3/background/merged/coverage/tests.log`），失败为 Aside 和 Compaction，未单存退出码。

普通全包（`round3/background/merged/logs/full.log`） 1162 过、3 败、5 忽略。C 的 Aside 成功值仍期待拒绝，Compaction 等待尚未消费的 Retry，B 首次大回放的公开订阅超时。三项均有入场同类失败，超时根因仍需确认。严格 Clippy（`round3/background/merged/logs/clippy.log`） 退出 101，B `session/http/budget.rs` 九项未使用定义。[入场及交界](round3/provider/decisions.md) · B 回放入场（`round3/config/logs/baseline-full.log`）。

普通 HTTP 头仍有独立边界。B 入口 Host 加 100 短头返回 431。Fleet 的 32768 个 LF 短头加 Content-Length 在 100 KiB 内，PY 200、Rust 502。需贯通上游和 B 下游有序重复字段表示。真实 EPIPE 两端网关均 502，保住读端的独立 HTTPcore 能读取 409。[最小反例与接口](round3/config/handoff.md)。未动 B 入站、C 工具顺位、Xdeep 深历史、Xvalues 深配置与宽数。后续由 Manager 统一协调这些交叉点。

---

# 第二批交付归档

本轮请取 `refactor/rp-D` 的 **`137e319be999f329ca937ac1add695c2512c9726`**。直接基线 `9e39af82ff9666dd13209277ace1d085657c6ef0`（D+B）。没有合入 C。下方第一批交接和之前试合 SHA 只保留作历史对照。原 SID 退修，未复审。工作树干净，直接分支全部静息，无 push、PR。相关 [台账](ledger.md)、[逐项总表](decisions-01.md)、最终验收（`round2/verify/gate/handoff.md`）、原始命令（`round2/verify/gate/verification/GATE.md`）。

## 本批实测及处置

- [配置和重试](round2/provider/handoff.md) 对应正 B5/B7 与架 B3。移除旧 u32 预算、i32 延时和 40 步指数截断。保留 Python 的默认、显式、业务取消和真实浮点边界。真实 429 退避时独立 SID 先完成，原 SID 取消后只有一次上游调用，后续回合成功。具名连接数、单图大小和 Anthropic max_tokens 的宽整数实际到达设置、磁盘和上游。两次 settings 保存的两条 WS 各按序收到一次通知，备份、断连、旧指纹 409 和真实 EACCES 500 通过。没有改 Cargo、锁和客户端。`provider/transport.rs` 的连接数与重试消费同 Xhttp 文件相交，需在合并时保留当前显式/默认/null 与超 u64 精确设置语义。
- [Fleet](round2/config/handoff.md) 及 WS 环境值（`round2/config/limits/handoff.md`） 对应架 B1、正/架 S2。40,000 项显式配置下 32,769 个附加头及首帧成功，原拒绝体逐行校验与同批 Pong 已修。锁定 PY 与最终候选各测 38 案，三个环境值都能用 2^80。普通上传阶段、真实截断、取消、关闭与回执已核对。原 Fleet 分表中首个 SHA 多了一位，Git 实际为 `0a5bfa12af2220e2820ae06eeccd0b3dd1233f8b`，最后增量为交付 SHA。
- [NSS](round2/tools/handoff.md) 与 最终网关验证（`round2/verify/gate/decisions.md`） 覆盖缺 HOME 的 65536 字节 UID 记录，默认和绝对 WING_HOME 冷启动、运行时切换、roots、PTY、Fleet 发现和代理通过。两次装夹因私有 〔本地路径〕 遮蔽 venv 或结果目录未到产品，原件保留，修正验证路径后原断言通过。真无记录的部分错误映射仍有差异。
- A2-05、06、13（`round2/verify/gate/logs/candidate-a2/summary.json`） 具名 129/129、387 个 Pong，第 129 名真实注册及调用成功。9,437,212 字节大 Wake 与小源各一次目标模型调用，重启后 SQLite 和历史均确认 `done/1`。同输入 R0 为第 129 名欢迎前 1011、大源 `failed/0`。
- **终验门禁仍有失败。** 最终设施 `1256eda6fc8e037c0f58008e80e14a9ad4d1a7e0`。构建、Clippy、格式、注释、diff 通过，配置 99、Provider 74、入口 4 项均通过。全包库 1060 过、3 败，分别是 Aside 旧容量预期、Compaction 在拉取 Retry 前等待、ReadImage 撞旧 C 存储容量。D 生产行 28587/30675（93.19%），插桩首轮另有订阅 HTTP 超时，原始非零结果保留。全包（`round2/verify/gate/logs/standard/tests.log`） · 覆盖（`round2/verify/gate/logs/d-coverage/summary.log`）

## 本批未决与跨域范围

1. [配置表示的合法反例](round2/provider/decisions.md) 包括 `max_retries=2^64`、135 层业务 `extra_body` JSON/YAML、共享 YAML alias 和 `18446744073709551617` 自由整数。前三类拒绝，最后一项上游变近似浮点数。受通用 WS 数字、设置树及 YAML 递归读写与别名展开影响。需精确表示、保留图身份、栈安全投影和释放的联合方案。不能直接放开深递归或启用全工作区任意精度。非有限延时的端到端合法性仍待核。
2. 父版 dff5d8f8（`round2/verify/final/handoff.md`） 与 PY 真实 429 帧喂给 R0 生产客户端，`u64::MAX` 的 Notice 在两边均因 `expected i64` 丢失，继续收到同一请求的文本、成功结果和 done。CLI 均退出 0。35 项 PY 夹具、15 项 Rust wire、API 客户端 82 单测、11 集成和 3 doc 均过。同形内部数值标记的合法用户对象和凭据脱敏通过。最后增量只动 Fleet 握手，上述完整矩阵按父版登记。
3. Fleet 真实边界（`round2/config/limits/decisions.md`） 仍有跨读批 Pong 在下游背压时关 1011，需能观察原始合法数据帧的接口。负值、零值及非法环境在 B 入口和启动的语义不同。普通 HTTP 入口 Host 加 100 个头时 431，Fleet 上游 32769 项容器失败，五个 4096 字节 chunk 扩展或过多 trailer 会断流。真实 EPIPE 两端均 502，单独保住读端时 HTTPcore 能读到 409。归属及原件见 [普通 HTTP 反例](round2/config/handoff.md)。
4. 父版 73 个控制登记均持久，但 144 扇出按 WS 和历史严格对账仅 64/144，SQLite 和文件存储分别拒绝。大单源断言单独通过。依本轮指派，C 合入、Memory/Trace 读口与 Audit 专有写口/见证留待下一批。Xhttp、Xregex 另有专人。第一批其余待决未经本轮实测的仍按原归属保留。

# 第一批服务组交付与合并要求（历史记录）

本地 `refactor/rp-D` 交付 **`c8d85cc0ded818ab77f460deb45829c722764291`**。从 R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 起仅改 `crates/wing-gateway/src/{config,provider,services,tools}`。全部直接分支静息，工作树干净。**全局验收仍阻塞**。分域逐项判据和原始测量见 [总表](decisions-01.md)，直接 SID、原模型、派发时刻、各次合入与证据见 [台账](ledger.md)。

验证专用 `cbe0dc166ccb048c85589887904875161e325251` 在上述 D 之上实际合入 B `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`、C `4d9534c2b315c00529343730eea2c127db4f4007`。仅用于验收，Manager 应取 D 交付 SHA。验证设施独立库 `verify/verification` 最终 `7c4f6665bcbbdefd48058e3293c801c22e26f7c1`。详见 [终验报告](verify/handoff.md)、原始日志（`verify/final/logs`）、[命令](verify/verification/facility-notes.md) 和 [验证单审](verify/review.md)。

|门禁|D 交付|B/C 试合|
|---|---|---|
|构建、格式、diff、注释|通过|通过|
|Clippy|通过，另有既有 Cargo 依赖提示|10 项 dead code|
|全包库 / 入口|996 过 3 败 / 4 过|1099 过 2 败 4 忽略 / 4 过|
|D 单测|545 过，ReadImage 在 C 原存储排队处失败|546 全过，16 项同 SID 严格断言及真实内容回读均过|
|D Linux 生产行|28338/30260，93.65%|28234/30260，93.30%|

真实试合中，Wake 144 目标全为 `done/1`，73 个控制登记、24 组集中完成、三个 Ask 顺序和 30 个 stock 场景通过。远程 297 次突发回包全部正确落盘，第 17 项在前 16 项仍等待时到达。普通写与混合别名五轮、不同文件先完成、取消清理通过。Provider 真正文 17,825,792 字节重启后完全匹配。默认池持有 2000 时第 2001 等待，null 按 100，显式 1、宽正数与热重载正确。4096 个逻辑调用未结束时第 4097 个异 Provider 先完成。Fleet 六隧道 516 项仍挂在上游时第 517 项完成。终端跨 5.5 秒背压后完整交付 7 MiB 回放和 1012，进程退出 0。并行插桩记录过一次大 replay 订阅超时，同负载单独插桩通过。未实测 macOS PTY。

## 唯一整组双审与处置

审查对象 `b601787adb3258bf5029fb66f7e43a089d69e12d`。两位 〔执行身份〕 的 [正确性](correctness/report.md) 和 [架构](arch/report.md) 均要求返修。六个原 SID 追加修复并补测，没有复审。下表的正、架分别引用两份报告。各域 `review.md` 为单审，处置在各自 `handoff.md` 或 `review-disposition.md`。

|审查项|判定和实证|后续接线|
|---|---|---|
|正 B1|[Wake](wake/group-fixes.md) 租约冲突逆序 H/B/A 已固定为 H/A/B，独立来源仍进展，三次记账。|保留同目标顺序、同触发器 claim、端点归档与回执。|
|正 B2、架 B5|[工具](tools/group-fixes.md) 消除入场后解析重排。C 侧准备仍可在入场前逆序。真实 64 Todo 全落盘但仅 18/32、22/32 正确，PY 为 32/32。|C `agent/tools.rs` 在可挂起准备前登记顺位或确保按模型下标首次进入 D。保留准备并行、失败取消结算、同文件别名和无关文件并发。见工具有序及倒序两份夹具。|
|正 B3|两类上传保留声明长度预检，EOF 按当时配置裁决实际字节。升限 200、降限 400、断连清理均验。|已修。|
|正 B4|[终端](terminal/group-fixes.md) 处理同批匹配 Pong、数据和 Close，停机排空实测通过。D 单独使用旧 B 的宽限仍退出 1。|试合 B 后退出 0。|
|正 B5、架 B3|[配置](config/group-fixes.md) 与 [Provider](provider/group-fixes.md) 接通正 u64 的连接数、单图限制和 Anthropic token 字段。69 字节图片按 68 及 69 精确分界。|跨 Cargo、B `RetryPolicy` 与 D 仍需无损承载 `2^64`，处理 `max_retries=4294967295` 和 `max_retry_delay=2147483648.0` 等已实测差异。保留真实时间与业务约束。|
|正 B6、架 B2|当前 Reqwest 会拒绝 101 个附加短头。显式 23 连接的闲置淘汰与上游早响应也有实测差异。|需专职 Cargo/HTTP 〔执行身份〕 处理保留 TLS、代理和错误分类的底层传输，按 h11 未完成事件字节、分阶段读写和物理连接进退实现。见 [依赖证据](provider/group-fixes.md)。|
|正 B7、架 B3|终端、注册、Provider 未消费的深元数据可跳过并校验语法。实际消费字段、设置深 JSON、YAML 及共享 alias 仍有拒绝。|Cargo 与 B/C/D 需栈安全解析、精确值传递、共享 YAML 表示及保存再读的联合接线。|
|正 B8、架 B4|长字面和 lookaround 长度已解除，Bash 正则 256 KiB **仍在产品**。去掉覆盖后库默认 10 MiB 在同一合法模式也失败。|由专职 Cargo 〔执行身份〕 接入锁定 `regex-automata` 的无 NFA 容量门槛接口，沿用既有权限判定。正反例与非法模式见 实证（`tools/logs/group-clean-regex-engine.log`）。|
|正 B9、S4、架 B6|[后台](background/group-fixes.md) 删除整批写期限和切片让行，保留真实 SQLite 等锁与五秒 flush。两轮饱和告警及半载恢复、坏行拆分、重启和见证回归通过。|**接线阻塞**。C 已有 `Storage.memory_reads`，D 独立基线缺该口。真合并后须连同 C 测试调用方一起改 Memory 与 Trace 读路由。锁写时 66 个 GET 先完成 0 个，释放后 66 个全成。Audit 仍需 C 专用 writer 和独立 witness，B 构造器和 D Ops 端口一起接入。具体构造器、角色和关停要求见后台清单。|
|正 B10、架 B5/B7|试合后多数链路已验证，原 D 仍受 R0 存储与入站限制。全包共同失败为 Aside 仍期待旧 256 KiB 拒绝及 Compaction 在消费 Retry 前错误等候。|C 更新原规模成功断言与真实 ACK 前屏障。合入 C 后 `TokenCount::storage_bytes` 最后一个用户 `agent/compact/mod.rs:194` 已消失，此时需删除该定义。另 9 项为 B `session/http/budget.rs`，见 Clippy（`verify/final/logs/final-integrated/clippy.log`）。最终全包重验。|
|正 S1|发布后不再用事务锁跨 Fleet 等待，B 可先落盘，原字节备份和有序一次通知均验。|保留发布互斥和代际。|
|架 B1、正 S2、架 S2|Fleet 保活、两端关闭、环境取值、非空早响应和取消已修。B 日志正常 FIFO、长行及 drain 在叠加验证。|仍有 32769 个重复头、极端 trailer、早写失败、WS 拒绝体解析及极端写背压下控制帧待核。B 线程启动失败 fallback 同样需核实。|
|正 S3、架 S1|锁定依赖实测同步路由仅四条 workspace，AnyIO 共享 40 与 Read 专有 4 保留。|隔离 PY 中 `asyncio.to_thread` 默认执行器实测 20。Glob、上传、会话列表等需跨组合根核对同池成员与生命周期，不可硬编码为统一额度。|

架 N1/N2 所列正确性同步和原策略保留，依据见逐项表。所有未决均交跨域集成处理，尤其不可通过恢复已删配额令失败消失。此次未改 Cargo、B、C 或旧树，未推送或开 PR。
