> 来源 `T/D/verify/handoff-first.md`，原件第 1–52 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 组独立验证交接

**整体验收阻塞。** 指定 D SHA 的 Linux 生产行覆盖率 93.80%，主叠加的关键 HTTP/WS 断点及 D 全部 533 项单测通过。C-entry 与 C-history 尚需合流，Todo 顺序与订阅两个问题仍有实证，Audit 和传输资源边界还有接线缺口。全包测试和 Clippy 仍失败。

## 提交与隔离

| 用途 | SHA |
| --- | --- |
| D 原树 `feature/rp-D-verify` | `c97a381b164b085a689eeb27b7c870d478adb842` |
| 本地 `verify/rp-D-overlays`，D + B + C-history + C-storage + C-agent | `5eca2f590511662bdf6613a476cdd0d49b238323` |
| C-entry 独立叠加，D + B + C-storage + C-agent + C-entry，缺 C-history | `3e1af015e8ea3cc4c48121aa5449341c84e2a548`，树 `869c5e8f1927fff727e691b6b4c9acf5bdaaa3d9` |
| 独立审查用设施 | `63a515d60290b0aab5e823c54eac4a0e38124b38` |
| 审后设施最终提交 | `bddecfe1c5bf29ebf97cf6994f1883457a065820` |

主叠加真实执行了四次 merge。C-entry `e0735f27a25c2df658ca4fcc1944ecbd6c9af403` 在 `session/owner/{live,mod,projection,tests}.rs` 与 `session/owner/tests/{composed/wire,repair}.rs` 六处冲突后中止。独立本地副本从 D+B 真合 C-storage、C-agent、C-entry，避免越权改产品。审后复跑生成 `1c4b24bfe7270d13554eb9016ca3994652523155`，Git tree 对象与初次 entry 树相同。合并结果（`logs/merge.log`） · C-entry 冲突（`logs/merges/C-entry.log`） · 独立叠加（`logs/entry-isolation.log`）

HTTP/WS、工具宿主、SSH、PTY、Provider、存储和故障探针均使用独占回环、HOME、WING_HOME、会话目录和 PID 命名空间。[冻结复现说明](verification/facility-notes.md) · [逐项裁决](decisions.md)

## 关键断点

| 场景 | R0 / D 原树 | 主叠加观测 |
| --- | --- | --- |
| Wake | R0 的 144 项最终全达，controls 为 64 个 100、8 个 503，独立请求 503。D 原树 144 项只有 64 个完成、42 active、38 failed | 144 条 WS 和历史对账，全 `done/1`。72 个 HTTP body 保持挂起时独立请求 200，放开后 73 条 ACK 和持久登记。24 组同触发器重复注册及两次完成，历史各一条。另过大 Done、坏行、独立 Ask 及前 33 个仍阻塞时第 34 个完成。审后原 30 个 stock 真网关场景全过。Wake 原件（`logs/overlay-wake.log`） · 30 个 stock 场景（`logs/overlay-wake-stock/run.log`） |
| 工具 | R0 远程 256 成功、41 个旧 quota 失败。D 原树 297 项进入、231 成功、66 个 WS 入站失败 | 9 宿主 297 项全成功、逐条正文匹配并持久。前 16 个回调仍被持有时第 17 个进入，17 条按模型顺序落盘。8 项同目标 Write 与混合别名各五轮通过，独立文件先于 FIFO 放行提交，完成及取消实收 131078/65536 字节。真实断连、暂存回收和其它冻结工具用例通过。64 Todo 有独立阻塞，见下。工具原件（`logs/overlay-tools.log`） · 审后补跑（`logs/overlay-extra-tools.log`） |
| ReadImage | D 的原 16 项同 SID 测试保留并失败于 `storage queue is full` | 原组件测试和真实 16 张不同 PNG 的 WS 工具回执与 HTTP 逐字节读回均通过，缺图走真实文件错误且无媒体。初次探针误以回执到达顺序匹配文件，已改用 `tool_args.path`、媒体 ID 和原始字节严格核对。HTTP/WS（`logs/overlay-tools-confirm/tools-read-image.log`） · 原强断言单测（`logs/gate-confirm/read-image-unit.log`） |
| Provider 网络、容量和重载 | R0 的 17 MiB 正文被 agent 流预算拒绝。2001 和 4097 的 R0 规模负例均提前在公开 create 命中 `agent history live window capacity exhausted`。锁定 PY 缺省池 2000 | 原 65 MiB SSE 注释、5 MiB 业务事件和另测的 17 MiB **实际正文**均通过。终帧与历史正文 17,825,792 字节逐字节一致。缺省 2000 个上游持有时第 2001 个等待，独立池先完成并在取消后放行队尾。4096 个逻辑调用在途时，已持有上游单连接，第 4097 个异 Provider 公开请求完成。`null=100`、显式 1、换代、真实 EOF/截断、401/429 和取消通过。101 响应头及 `2^63` 重载用例复现与 PY 的差异。正文（`logs/overlay-provider17-confirm/provider-body17.log`） · 容量及差异（`logs/overlay-provider.log`） · R0 公开负例（`logs/r0-provider-public.log`） |
| Fleet、配置和终端 | R0 Fleet 480 进入、36 个 503。锁定 PY 确认版 516 | 六条独立隧道的 516 个请求全部抵达且仍卡在上游时，第 517 个公开代理请求完成。正文逐项对应，SSH PID 和控制目录清理。Fleet 原有池、真实断开 502、配置备份、设置 reload、文件及 WS 均通过。终端原 6+4+4 个真实场景在 D 插桩和主叠加通过。Fleet（`logs/overlay-config/fleet516.log`） · 配置（`logs/overlay-config.log`） · 终端（`logs/overlay-terminal.log`） |
| 后台、Audit 和日志 | Audit 共享 writer/witness 问题可从 D 和叠加源码追到组合根 | 真网关重启后核对六条 Audit 事实。Usage、Memory 真 SQLite trigger 失败、trace 健康前缀和重开补尾通过。单独运行的 7 个 audit 测试、9 个日志测试通过，含真实 SQLite BUSY、回执丢失和 sink 失败的组件覆盖。普通 tracing 4096/64 两 sink 共用 FIFO，长行不截，关闭排空。健全路径通过与专用端口缺失分别记录。后台（`logs/overlay-background.log`） · Audit（`logs/gate-confirm/audit-tests.log`） · 日志（`logs/gate-confirm/logging-tests.log`） |

## 门禁与覆盖

- D 原树 532 项 D 单测通过，唯一 D 失败是同 SID ReadImage。全库首次有一个设置用例超过 60 秒，已结束自有命名空间。带时限全量复跑设置用例通过，库 982 过、4 败，失败为 ReadImage、Aside、Compaction 和一次 Storage archive 操作超时。隔离设置及余量复跑不再出现该 Storage 超时，其它三个保持。D 构建、fmt、Clippy、diff、注释和自检通过。Clippy 输出既有四条 manifest 依赖提示。D 门禁（`logs/d-bounded-checks.log`） · D 测试原件（`logs/d-bounded/tests.log`）
- 主叠加两轮全包结果一致，库 1067 过、3 败、4 忽略，二进制 4 过。D 533 项全部通过。失败在 Aside 仍期待旧 256 KiB 拒绝、rewind 仍期待旧 200 万行拒绝，以及 Compaction 在消费下一包前等 Provider 重试，子进程屏障超时。Clippy 因 8 处 dead code 违规阻塞。build、fmt、diff、注释、自检通过。审后门禁（`logs/overlay-reviewed-checks.log`） · 全包（`logs/overlay-reviewed/tests.log`） · Clippy（`logs/overlay-reviewed/clippy.log`）
- D 插桩生产行 27,960/29,808，93.80%。分域为 background 93.73%、config 93.45%、provider 95.18%、terminal 92.22%、tools 95.18%、wake 92.00%。分母由生产 ELF 重新加正常 rlib 对象得到相同结果。比例包含失败路径已执行的生产行，插桩测试与公开探针的非零状态独立保留。审后确认坏 burst 仍令覆盖命令退出 1，纯复算返回 0。D 的 90% 行目标达成，未以此替代叠加最终覆盖。最终复算（`logs/d-coverage-final.log`） · 审后门禁补证（`logs/gate-confirm/coverage-live-exit.log`）

## 审查逐项处置

审查 SID `〔会话标识〕`，报告需返修。`wing wait` 与随后整支静息 done 属同一直接子轮次。审查员复制并校验两个 Rust 二进制后独立重放主要路径，用冻结日志复核构建及测试，覆盖率独立复算。设施修正版已提交，未重审。[独立审查](review.md) · 长等产物（`reviewer-wait-01.json`）

| 审查项 | 处置与接线 |
| --- | --- |
| B1 | 主叠加重复 64 Todo 后再次 `Lagged`。C-entry 合流需删订阅 128 条、16 MiB 和上游快照/入箱额度，保留 B 每连接 128 MiB、因果绑定和显式失败。因与 C-history 六处冲突，另做真合的 entry 支树复验。 |
| B2 | entry 支树全部 64 项持久成功，却只有 20/32 个状态转换提示，独审 18/32，固定后设施再执行原样场景为 20/32，整条设施以 1 退出。C-agent 的 `compute().await` 先于 D 排号，`join_all` 只保证返回数组顺序。应由 C/D 接线在准备前登记同资源调用顺位，保持真正独立文件先行以及失败、取消的占位结算。原五轮文件成功样本保留。 |
| B3 | 组合根将主 writer 和 Usage read 口同时交 Audit。Python 使用专用连接，五秒 flush 是读端前缀栅栏。R1 整批五秒 deadline 可在真正 SQLite 操作前到期，250 ms 切片与共享 lane 相关，保留实际 SQLite BUSY 与未知提交的独立验证能力。交接专用 WAL 写端、见证读端及三种确定性屏障。 |
| B4 | 101 个头与 `2^63` 的公开差异复现并保留差异判据。Provider/Config/Cargo 接入精确值和合法深层 JSON，按 PY h11 的字节隐式边界处理头解析。YAML alias／深度及同类上游头部余项见 D-config 的决策表。 |
| B5 | Bash 受信配置模式仍可能因 256 KiB 编译量进入确认，删除显式配置后还有库的 10 MiB 默认。保持语法、安全许可和真正不匹配处理，交有权限的实现接线者处理既有底层库限制。 |
| B6 | 审后完整门禁重跑复现三项全包和 Clippy。旧配额断言应保留原规模并改验完整成功，Compaction 改实际可达的屏障并保留取消、首块、错误及重试顺序。清理无调用定义前核对仍用于 inline/offload 的估算。 |
| S1 | 独立复查锁定 AnyIO `CapacityLimiter(40)` 的事件循环 RunVar、Starlette FileResponse thread path 和 CPython 3.12 默认 executor。应核对每个实际调用者和借还边界，覆盖不同业务共用工位，以及 retained Read 4 工位。接线待组合根。 |
| S2 | 设施已分开记录并传播失败，加上 R0 正文、entry 批次与 Todo，扩充六域复跑索引。隔离 wrapper 对本次独占根做 EXIT 回收，实际退出码 37 保留且目录计数不增长。故障运行原件保留。entry 审后套件 owner 146 过、1 败，公开用例只剩 Todo 失败，命令总退出码 1。验出独立终态与已审替代树的 Git tree 对象一致。审后 entry 门禁（`logs/entry-final/run.log`） |
| S3 | 9 个日志组件测试补证，明确普通 tracing 的共用 FIFO 与 stderr 启停直发。Rust 创建日志线程失败会降级到另一个无界 stderr 信箱，PY 正常初始化仍集中在 `_LogQueue`，CLI 横幅直发。保留可见故障，fallback 真实线程启动失败的跨语言路径仍待专职接线人验。 |

本轮产品范围为验证，B1–B6、S1、S3 的产品处置交后续集成。复验最终 D SHA 时，以原规模重新验证 entry+history 实合、Todo 32 次转换、Audit 专用接线、配置与传输剩余边界，以及标准测试、Clippy 和整体生产覆盖。
