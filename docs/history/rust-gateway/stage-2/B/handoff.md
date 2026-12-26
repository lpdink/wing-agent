> 来源 `T/B/handoff.md`，原件第 1–94 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# B 全域合流 Dream 1011 交接

**供 A 独占验收的产品 SHA `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`**。本地 `refactor/rp-B` 从 `431cbc7b27f281bf9551df0f1ecd6971433a4373` 快进三笔，原直属 `〔会话标识〕` 已静息，验证进程已退出。设施 `de83a88a9377f3155684b3253f43bf1eba0e4071`，129 项摘要已核。未复审、未推送。

- D 原脚本在全域合流标准网关首次复现六轮成功、第七次 Provider 200 后等通知时 WS 1011。`Bus::publish` 丢弃专用终态结算闭包。修后由 Dream 原任务通过生产弱引用等待实际准入，再发通知。普通 Bus 与专用 HTTP Aside 各保持自身发布和回执归属。输入首败（`dream/join/logs/base-original.log`） · 修后原版（`dream/join/logs/joined-original.log`） · [逐项处置](dream/join/decisions.md)
- 真实 HTTP/WS 六案全过，核六轮 ACK、正文、成功结果、唯一 done 及磁盘 UUID。第七次 Dream 的开场、增量、终态、保存通知按序。SQLite 一条 note、六条审计，重启 ID 相同。无订阅、后继连接、独立 Aside、Provider 错误、取消、关停均验证。真实派发故障保留受影响 WS 1011，独立端仍能收到通知。[原件及复验命令](dream/join/handoff.md)
- 锁定 build、fmt、严格 Clippy、注释预算、diff 检查及 114/114 关键回归通过。保留 Cargo manifest 既有提示。128 MiB 精确及 +1 由真实 TCP 回归验证。Dream 使用原规模，未另造 128 MiB 回复。本轮未跑整包，不沿用下方历史整包作为本次结果。门禁（`dream/join/resume/joined-gates.status`）

---

# B 全局双审后交接

**可合入 `0f9a20163a1558b4072417d070f754c212c19220`**。本地 `refactor/rp-B` 已由冻结版 `44562e4b166291e3ea8d2415332e04e8a989cde8` 快进。原直属 〔执行身份〕 `〔会话标识〕` 已静息。无复审、无推送。三阶段独立设施 `d11aafd93bfc91159b866b2b04618f6029ddc66c`、`503ab996b9ddb030043e06a00f52cff70e72fc02`、`587d261f20c220f06be5130a8ecf5290823eb656`。以 [全局逐项处置](global-disposition.md) 和 [最终实证](global/cut/handoff.md) 为准。[台账](ledger.md) · [组表](decisions-01.md)

- 正 B1、架 S1 已修。成功重订后收到 `working` 快照、各一次正文及终态，后继重订确认 `idle` 与两条同内容独立历史。旧独有、新独有和交集按原发布顺位交付。撤销能恢复旧流。已获资格的会话、全局、定向、列表普通事件沿同物理连接排序，独立连接推进。直接必要的 `boundary/event.rs` 仅调整内部顺位与回归。未改握手、Hyper 入站、客户端及公开协议。
- 正 S5 已修。真实 12,583,371 字节结果在成功通知、未被认领时取消，由原生线程持任务计数完成析构。架 B3 的持续小帧饥饿未复现，冻结源码首帧即检查工具队列。保留原调度并加回归，240 个小帧待发时第 1 帧后工具已实际到达，回包落盘。
- 最终 33×4 MiB Write 五种窗口、128 MiB 精确及 +1、实际 1013、原分片三轮、529、256+256、默认 512、65 工具、慢 Aside、A 八项及深历史均过。PY 同输入的两个全量连接在同步突发时均达 1013，额外终态连接正常，排空时点差异见逐项表。按实际资格对候选收费，不增加配额。
- 独立域 130/130，入口 4/4，串行 LLVM 库 1206 过、5 忽略。普通库 1204 过、2 失败、5 忽略，1025 steer 和归档轮转触及原截止，留存于 普通包（`global/cut/logs/final-suite-lib.log`）。Gateway 生产行 91.74%，B 库 90.48%。锁定构建、fmt、严格 Clippy、注释预算和差异检查通过。架 S3 由 D 处理，Hyper 入站另裁。

---

# B 第四阶段交接

**可合入 SHA `d0941683c53ecc11a9d3904b7496767dca10c9d3`**，本地 `refactor/rp-B` 已快进。合并提交 `4c79c33d6e0788b13b1b2bb492aaeb6eff25573c` 的第一亲 `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`、第二亲 `9cca8103bc218f2910c521a83451aaed8e4742d2`。原直属 〔执行身份〕 `〔会话标识〕` 在独占新树 `rp-B-merge` 完成，已静息。外部设施 `90a50837312966f4055063888be2cd432cd6f92b`。无复审、推送或 PR。前轮 C 独立工具任务未决由本节更新。父链（`phase4/join/merge/parents.sha`） · [五处冲突与逐项裁决](phase4/join/decisions.md) · [完整验收](phase4/join/handoff.md) · [组表](decisions-01.md) · [调度台账](ledger.md)

## 本轮实证

- 前轮 33 次 4 MiB `Write` 计费为零的反例已修复。`Journal::publish_fact` 持 tip 完成持久确认和发布选择，释放后等待实际帧准入，writer 独立推进。首投影仍门控时慢端持费 130,034,626 字节，下一帧 4,194,666 字节触发原 128 MiB 边界，放门前收到 `1013 slow consumer`。健康端依落盘 UUID 收齐 33 份内容与终态，无关 SID 独立完成。另一交错中第一项准入被扣住，第二项同 SID 事实已经落盘并完成准入。真实 errno 11 保留落盘事实、故障订阅 1011 及健康端错误终态。压力（`phase4/join/resume/integration-fact-pressure.log`） · 锁外等待（`phase4/join/resume/integration-fact-tip.log`） · 故障（`phase4/join/resume/integration-fact-errno.log`）
- 保留深历史和宽标量编码、实际连接顺序、有效快照的去重切点，删除孤立 HTTP budget。9986 层同字节冷开、两种 fork、释放和重开通过。两个上游原重回放测试独立、普通整包、LLVM 整包均通过。另以 134,218,621 字节真实历史核对 HTTP 200、WS 1013、独立健康 ACK 与完整终态。原版分片场景三轮各 3/3。跨 SID、重订、候选激活和取消、65 工具、529、256+256、默认 512 及 A 八项均有记录。原生首回放（`phase4/join/resume/integration-real-oversized.log`） · 三轮（`phase4/join/resume/integration-frames-audit.log`） · 组合（`phase4/join/resume/integration-tcp.log`）
- 域测试 123/123，入口 4/4。普通库（`phase4/join/logs/integration-suite-lib.log`） 1183 通过、2 失败、5 忽略，1025 steer 和归档轮转分别触及原 90 秒及 30 秒时限，归 C。历史同名失败的直接原因未必相同。串行 LLVM 库（`phase4/join/logs/integration-suite-coverage-tests.log`） 1185 通过、0 失败、5 忽略。B 库生产行 90.22%，入口 98.18%。锁定 build、fmt、严格 Clippy、注释预算和双亲差异检查通过，保留四条 manifest 提示。
- 并发且有实际收件人的工具事实可能各需一次原生编码工作。尚未确定接收资格的候选和待判定刷新保留上轮语义。Xdeep 既有的 aux/metadata 深值、9988 层冷热标题及生成工具参数边界仍见[原交接](../Xdeep/join/handoff.md)。

---

# B 第三阶段交接

本地 `refactor/rp-B` 已从 `561420da5f8169442d797e7aaa53b6e5924cf6f5` 快进至 **`9cca8103bc218f2910c521a83451aaed8e4742d2`**。原直接 〔执行身份〕 `〔会话标识〕` 已静息。原有两笔提交和审查均保留，没有新派人、推送或 PR。最终产品与执行树干净，外部验证设施 `54ecfc7b047c2fdcb6a24a2be7ab6ac8c8fa8657`。此前同项结论由本节和 最终验收（`phase3/join/eligible/handoff.md`） 更新。另见 [决策表](decisions-01.md)、[台账](ledger.md)、[中断恢复](phase3/join/handoff.md)、普通发布（`phase3/join/admission/handoff.md`）。

## 仍需跨域接线

**C 独立工具任务仍能绕过 128 MiB 的前置计费，阻断全域验收。** 真实 33 次 `Write` 每条 `diff_content` 正文 4 MiB。事实已持久化，健康端依 UUID 收齐，慢端首投影门内待发账仍为 0。同输入实证（`phase3/join/eligible/resume/external-tool-pressure.log`）。`agent/history.rs::Journal::publish_fact` 在持有 journal tip 时同步调用 publish，调用者是 `agent/tools.rs::Invocation::emit` 所在的独立 Tokio 任务。应在 tip 内完成持久确认和有序选择，释放后由该任务等待真实分帧准入。需保留 UUID、Ask 与工具顺序及真实失败。该处属 C 授权域，B 未改 Agent 代码。候选激活前与刷新投影尚无法判定回放身份时也可能保留原稿，这些内容待取得接收资格才收费。

## 合入接口与验证

- `SocketSubscription`、`PublicationTurn` 和同物理实例单次发布身份控制同连接跨 SID 顺序及前缀切点。`ActivateSubscription` 交回锁外结算动作，`ReplayEligibility` 确定历史及工具配对。`ConnectionRegistry::admit_live_event` 按实际分片收费至写完或弃置。未改变公开线形，已删除孤立 HTTP budget。普通轮次、成功绑定及独立 Aside 均用 33×4 MiB 复验，首投影门内已收到 1013。未激活取消和已过滤的 65 个工具结果均零编码。真实后继进入一次，独立健康端进展和持久化已验证。已确认资格的决策（`phase3/join/eligible/decisions.md`）
- A E-A2-07/08 在合流首版真实复现 `rcvd=None`。已开始的普通帧在既有回收窗口内收口后送 `1013 slow consumer`，真实错误、取消工具半帧继续封写。最终 release 的原版 `test_frame_chunking.py` 三轮各 3/3，均核两个健康端唯一 ACK、各 120 个顺序片段、完整历史与终态。验收审计（`phase3/join/eligible/resume/receipt-final-frames-audit.log`）
- 十二项组合（`phase3/join/eligible/resume/transport-gates.status`） 包括 529 在途、256+256、默认 512、关停与重订。A 八项覆盖同 SID 第三、独立及冷开第五、匿名 257、具名 129、Aside 同 SID 9 和跨 SID 65、取消。真实 50,001 分支、68 MiB 和 C 88,081,389 字节原件、17 MiB 输入、8/16 MiB 分片、128 MiB 及 +1、系统 EAGAIN 均有记录。慢端仍阻塞时 HTTP 成功。132 MiB 的单一超额终态触发该订阅连接 1013，合法 9 MiB 终态与 HTTP 逐字相同。
- 每个普通轮次和每个 Aside 调用各占一个原生线程。65 个 Aside 同时到 Provider 时进程 89 线程，之前 24。16 会话 96 轮 HTTP 单订阅、WS 单订阅、双订阅的 wire 与 owner 合计创建为 288、288、465，上一轮为 576、576、1271。p95 分别从 286.11、279.32、279.33 ms 变为 300.82、287.40、285.63 ms。单机样本成本和 gate 细节见 原件索引（`phase3/join/eligible/handoff.md`）。
- 最终普通和串行 LLVM 库各 1156 通过、2 失败、5 忽略。既有 Agent `aside_tests::real_config_and_provider_loopback` 和 `compaction::real_config_provider_compaction_loopback` 失败。1024/1025 steer 本轮均通过。入口 4/4，B 库覆盖 7059/7796（90.55%），入口 54/55（98.18%）。锁定构建、fmt、注释预算、差异检查通过。严格 Clippy 仍报 D `provider/token_count.rs:99` 未使用 `storage_bytes`。最终状态（`phase3/join/eligible/resume/receipt-final.status`）、普通库（`phase3/join/eligible/logs/receipt-final-lib.log`）、LLVM（`phase3/join/eligible/logs/receipt-final-coverage-tests.log`）、Clippy（`phase3/join/eligible/resume/receipt-final-clippy.log`）。

---

# B 第二阶段交接

本轮交付 `b1e8efb23912f9467397fe3378376a7bcbdc506d`，`refactor/rp-B`，本地树 `〔本地路径〕` 已核对干净。D+B 上游 `9e39af82ff9666dd13209277ace1d085657c6ef0`。HTTP `515bff4b` 和 WS `688da4be` 真合并至 `46676d4a`，接线在其上追加一笔。三位原直接 〔执行身份〕 均静息，未复审、未推送。仅 gateway 直接使用锁中已有的 `zlib-rs` 0.6.9，多一条依赖边。未改旧客户端、D、C、RetryPolicy 或业务协议。[台账](ledger.md) 和 [逐项决策](decisions-01.md) 的第二阶段为最新状态。下方第一阶段内容保留用于追溯。

## 本轮结论

**HTTP 解析仍阻塞，整包有 3 项失败。** WS 入站、D+B 具名连接、NSS、设置收据和线程复用已实测。原始日志和复验命令见 [HTTP](phase2/http/handoff.md)、[WS](phase2/ws/handoff.md)、[接线](phase2/join/handoff.md)。对应外部设施 Git 为 `313b89f84115dece9658fa72b29aaa737cb7d993`、`c19be6c61317181ea21934f6edb93efafbf3d542`、`81e4dd7acb2c850f71a73024d4acb81cdd5aac17`。

| 原项 | 实测和处理 |
|---|---|
| 正确 B4、架构 B6、B-http-07/B02、B-join-G05 | 最终 Rust（`phase2/join/logs/tcp-delivered.log`） 和 PY（`phase2/join/logs/tcp-py-locked.log`） 对照。150 头和 425984 B 字段仍 431，65535/65536 B target 仍 414/414，PY 对应 200、200、200/400。17000 B trailer/extension 及跨块累计仍提前读失败。产品新增分段、重复头顺序、trailer、pipeline 鉴权 TCP 断言。隔离实验消除上述反例，但 24577 个不同头（`phase2/http/logs/experiment-map.log`） 触及 HeaderMap 表示限制，PY 26000 仍通过。共享替换进入旧客户端依赖树，网关单独引源导致 Uri 与 OnUpgrade 类型冲突（`phase2/http/logs/dependency-identity-verified.log`）。在最小变更、保留旧客户端和禁整库搬入条件下未合该实验。需依赖层专职接线同时处理解析和类型身份，不得只调大阈值 |
| 正确 S4、架构 S6、B-WS-G06、A ws-257/ws-named-129 | 真实网关（`phase2/join/logs/ws-delivered.log`） 同持 129 具名和 257 匿名，重名与鉴权、释放重连、独立请求通过。入站协商及字典参数、解压累计 16 MiB/+1、压缩与未压缩续帧超剩余额度在收 mask 与正文前 1009。保留出站 8/16 MiB 与每连接实际 128 MiB。协商后本端出站仍可发未压缩帧，欢迎帧 RSV1 与 PY 不同。旧客户端重组窗和原关停码保持 |
| 正确 S6、架构 S4/S7、B-join-P03 | B/D NSS（`phase2/join/logs/delivered-nss.log`） 2 MiB 账号记录及 EIO 通过。两次设置提交（`phase2/join/logs/settings-ordered.log`） 的事件与收据指纹有序。慢写精确持有 128 MiB，第三次保存的失败进入 HTTP 收据与诊断，健康端仍收到事件。保留同步准入和顺序依据 |
| 正确 S1、架构 S5、B-join-P01/P02 | 仅同一订阅连续就绪事件复用已完成作业的线程，等待生产者即释放。减少分片信封重复编码。无共享工位或新额度。16 会话 96 轮实测（`phase2/join/logs/isolated-performance.log`） 明文、压缩协商、双订阅活跃线程创建 2496→578、2496→577、4896→1038，CPU 各下降 0.06–0.10 秒，吞吐变动约 1%。双订阅 p95 559→588 ms，p99 652→683 ms，不推断持续吞吐改善。独立 HTTP、WS、工具、冷 feed 仍可产生线程，真实 EAGAIN、取消、关停、两种 512 门控均有验收 |

库测试（`phase2/join/logs/final-lib.log`） 和插桩各 1062 通过、3 失败。三项是 `real_config_and_provider_loopback` 仍期望旧拒绝、`real_config_provider_compaction_loopback` 的 retry discard 等待超时、`read_image_uses_generation_bound_s2_file_store` 的 storage queue is full。均在接线起点 `46676d4a` 和交付版本单独复现，归属见 [同错及命令](phase2/join/handoff.md)。入口 4/4，doc、锁定构建、Clippy、格式、注释与 diff 通过，保留四条 manifest 诊断。库生产行（`phase2/join/logs/final-coverage.log`） 6870/7585（90.57%），main（`phase2/join/logs/main-coverage.log`） 54/55（98.18%）。

529 混载（`phase2/join/logs/wire-529.log`） 完成全部尾部、真实会话与落盘。慢 WS 下 Aside 仍约 2 秒 HTTP 504。C 尚未合入，Hub 重订、大历史、Aside 与残留模块按指令留到下一批。D 的 RetryPolicy 归其原任务。

# 第一阶段原件 · B 平台和会话入口交接

本地可合入 `26ead0c9c9b80b81e96042e8516948ade7391076`，`refactor/rp-B`，`〔本地路径〕`。起点 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。只改 B 独占范围。工作树干净，未推送。组内验收通过，**全局放行仍有跨组阻塞**。证据均位于 `T/B`。涉及 C、D 的实证使用 B 分支上 R0 对应实现，不能据此推断其他组新版本的结果。

## 实施和验收

- HTTP 连接、预留、回收、反馈、响应持有、会话各类编码工位及按 SID 限制已移除。初始前缀在提交锁外准备，提交时核对身份和取消。WS 删除连接/订阅条数、跨连接预算、机械槽位和编解码工位。保留单 writer、代际、回执、真实 OS 错误、8/16 MiB 帧语义和逐连接 128 MiB 真实待发字节。PY 支持的 gzip、日志、JSON 解析、实例锁和必要时序见 [逐项表](decisions-01.md)。
- [最终复验及准确命令](join/pool-fixes.md)。`join/probe` 独立设施 `4b814e05880833bcf52ed654e3a283ec4ec34c22`，不合产品。`cargo build --offline --locked --bin wing-gateway`、全包库 1001/1001（`join/logs/wire-pool-delivered-lib.log`）、二进制 4/4、doc、Clippy `-D warnings`、fmt、注释预算、R0..HEAD diff 检查通过。既有 manifest 未用依赖诊断三条。B 库生产行 6471/7134（`join/logs/wire-pool-delivered-coverage.log`），入口 54/55（`join/wire-pool/delivered-main-coverage.log`）。早轮环境权限、并行重链接、usage 和归档超时记录保留在各步报告，最终固定工件整包和插桩均通过。
- 529 在途（`join/wire-pool/delivered-529.log`） 时真实会话普通 ACK、70 KiB Ask、错误 waiter、interrupt、18 行持久化、529/529 尾部、原根重启回放通过。大帧回归覆盖 65 MiB 初始和 refresh 经受控 owner、真实 HTTP/WS writer 及重组和后继。257 条 WS、精确逐连接字节/+1、慢读独立、取消、重订和部分写均有实际测试。R0 和各控制门证据见 [http](http/handoff.md)、[ws](ws/handoff.md)、[session](session/handoff.md)、[接线](join/handoff.md)。
- 组审后先修取消，再据实测移除 B 热路径默认阻塞池等待。门控 256 HTTP + 256 WS（`join/wire-pool/delivered-native.log`） 及 另占满 Tokio 512（`join/wire-pool/delivered-shared.log`） 时独立 HTTP、WS 输入、feed、工具回执在释放前均完成。按作业原生线程派发带来启动成本和 OS 线程耗尽风险，256 个热连接小请求抽样仅覆盖局部。实测 pthread EAGAIN（`join/wire-pool/delivered-fault.log`） 保留 errno，HTTP 500、WS 1011，健康端继续。取消与关停等待运行作业及结果析构，活动请求可能延长排空。

## 总合流必须核收

| 项 | 复现和下一步 |
|---|---|
| C/B 同实例重订 | 一次发布两次送达（`join/wire-pool/delivered-overlap.log`），旧白名单独有事件进入编码后丢失（`join/group/old-only.log`）。C `Hub::publish` 和 B `Registry::commit_session_binding`、`Client::forward` 需以单次发布身份或等效顺序切点交接，按同一实例 FIFO 处理交集、旧独有和新独有。文本、请求 ID 和可空 UUID 均不能替代发布身份。按 [复验说明](join/group-fixes.md) 跑 `probe/overlap.py --expect-once` 和 `probe/group_old_only.py`，补取消、替换和旧独有先于新前缀 |
| C 原生 owner | 68,162,806 B 冷历史 get/replay 503（`join/group/native_projection-final.log`），慢 WS 健康端已收到 Aside 结果而 HTTP 2.004s 后 504（`join/wire-pool/delivered-529.log`）。C 清投影、stream 及 2s fence 对答案的覆盖，保留真实传输结算。查最后引用再清 `session/http/budget.rs`、相应 tests、mod。运行 `probe/native_projection.py`、`probe/runtime_tcp.py`，将旧拒绝断言换成真实完整读取、刷新及权威答案 |
| 传输依赖 | PY（`join/group/transport-py-stock.log`） 和 Rust（`join/group/transport-rust-stock.log`） 的 150 头、425984 B 字段、65535 目标、17000 B trailer/extension、permessage-deflate 和续帧声明超剩余额度时点有差异。Hyper/http 与 tungstenite 需由依赖归属接线。保持背压、合法性与升级，不以更大固定值规避。客户端 64 MiB/1024 片窗口按范围未改。进程关停码沿用 R0 1001，PY 1012。已部分写时保活过期可能 EOF/reset，见 [WS 返修](ws/group-fixes.md) |
| D 和跨域 | 第 129 个具名 host 在 D attach 1011。`boundary/provider.rs::RetryPolicy` 与 D pool/transport、C agent notice 需一起处置 显式重试数值（`join/group/retry-stock-final.log`）。D 另核原生 NSS、显式 body、audit 和工具错误链。`settings_changed` 是同步准入收据接缝，实测（`join/wire-pool/sync-settings.log`） 已确认 HTTP 依赖真实结果。若变更为异步须和 D 一起迁移，不能提前报成功。C/D 自有共享池调用由对应领域验收 |

## 审查记录

[台账](ledger.md) 含六位直接 SID、续派时刻、模型、通知、工作树和各 SHA。四个 Executor 各自一次独立单审，原件为 [HTTP](http/review.md)、[WS](ws/review.md)、[会话](session/review.md)、[接线](join/review.md)。唯一组双审针对 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，见 [正确性](correctness/review.md) 和 [架构](architecture/review.md)。均要求返修。原 SID 逐项处置见 [HTTP](http/group-fixes.md)、[WS](ws/group-fixes.md)、[会话](session/group-fixes.md)、[合流](join/group-fixes.md) 及 [调度最终处置](join/pool-fixes.md)。未复审。确认所有直接下属整支静息，无待答 Ask。
