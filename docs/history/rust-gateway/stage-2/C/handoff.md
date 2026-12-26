> 来源 `T/C/handoff.md`，原件第 1–134 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# C 组交付

## 正式 R1 · A3 正确性 B1 / 架构 B1 大转义样本退修

当前 `refactor/rp-C` 为 **`99e6e796039864ea364efabaca82f5f75926b0c1`**，唯一父 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。仅 agent/tests.rs 的 Disk::write_aux_owned（`agent/formal-compact/product.diff`） 缓冲测试 JSON 写出并检查写入和 flush，后续保持 `sync_all`、同目录 `persist`、回读、guard 和通知顺位。生产路径先聚合字节，未动生产、PY、A、依赖或测试规模、并发、期限及断言。两树和独立设施干净，原 〔执行身份〕 已静息。

**目标验收通过，LLVM 整包另有一项失败。** 用两种正式 strace 命令在独立重建的原 R1 上都复现了第二样本的 10 秒 `Elapsed`，修后定向和整包的原用例均过。无 ptrace 计数显示 37,749,153 B 候选从 6,291,555 次 `write` 降至 4,610 次，16,777,634 B 候选从 100 次降至 3 次。独立 GDB 阶段测量显示第二样本默认编码至 fsync 入口由 3206.017 降至 169.118 ms，LLVM 从 3232.540 降至 169.458 ms。原件、时钟口径与两次回读见 [处置表](global-disposition.md)、对账（`agent/formal-compact/readout.json`） 和 [命令](agent/formal-compact/commands.md)。

- 默认库首批 1221 过、1 败、5 忽略，独立工具用例因深目录超出 Unix socket `SUN_LEN` 失败。仅缩短隔离目录，同盘同 ELF 对照 1222 过、0 败、5 忽略。两次原压缩用例均通过。首份（`agent/formal-compact/evidence/final-default-lib/stdout.log`） · 短路径（`agent/formal-compact/evidence/default-l/stdout.log`）
- LLVM 库 1221 过、1 败、5 忽略。`tools/builtin/tests.rs:3091` 的 `bash_drain_retains_the_group_across_failed_cleanup` 未匹配 `subprocess cleanup temporarily blocked`。未重跑，成因未判定，交 Manager 归口。两套 bin 各 4/4，doc 退出 0，锁定构建和静态检查通过。LLVM 原件（`agent/formal-compact/evidence/llvm-l/stdout.log`） · [门禁](agent/formal-compact/checks.tsv.md)
- 本次为 Rust 网关单包实测。原 A3 准入状态不变，最终统一 SHA 的全域 `make` 和 A 正式采集待上级安排。[台账](ledger.md) · [〔执行身份〕 交接](agent/handoff.md)

## 全局双审退修 · 前阶段交付

取 `refactor/rp-C` 的 **`33a3340870ec4e1e0f5632ae627df0403db27362`**。共同基线 `44562e4b166291e3ea8d2415332e04e8a989cde8`。第一亲 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6` 修正 S1，第二亲 `9f1841587b42a8ba45a0fe5462bd7d081ce097df` 修正 S6，无冲突合并。三名原直属 〔执行身份〕 均已静息，四树干净，无复审与推送。[逐编号处置、证据与剩余差异](global-disposition.md) · [台账](ledger.md)

- **S1**　五个 SID 的真实冷读仍在门内时第六个独立 SID 已完成。活网关上冻结版留存六个存储线程，合流版六个均退出。真实创建失败保留 errno 11 与 503，恢复后可读。最后一个工作者退场和 cleanup 接管在同一锁下裁决，无新增工位限制。[实证](join/global-s1/verification.md)
- **S6**　普通输入校验通过后先选取 `delivered`，保存成功才入箱。真实 metadata EIO 时 Provider 零次、旧 metadata 和历史不变，同 RID 重发仅执行并确认一次。普通 EIO 的 HTTP 映射保留 Rust 503、PY 500。定向 Ask 与内部 Wake 的既有失败语义差异列入处置表。普通送达的顺位取代旧 C-E16 两事件成组发布结论。[实网四端](entry/global-s6/report.md) · 合流对照（`verify/global/probe-readout.json`）
- **独立终验**　普通、LLVM 库各 1202 过、0 败、5 忽略，入口各 4/4，五项大样本与六项 HTTP/WS 均过，锁定构建及静态门禁通过。覆盖 92.06%，入口 LLVM 映射有一处函数数据不匹配，库无此警告。原 1024/1025 steer 71.84 / 67.00 秒，归档轮转 20.02 / 27.85 秒。插桩归档余量约 2.15 秒。首次超限回放、刷新、恢复和取消通过。实测节点（`verify/global/gate-readout.json`） · [独立验证](verify/handoff-01.md)

未改 D 共享池成员、Xdeep aux 或其他并行组的实现。上批工具实收及 128 MiB 观测保留在各自 SHA，以下为历史记录。

## 第五阶段交付 · 历史结果

取 `refactor/rp-C` 的 **`b903071aa789558e7da4205fe176a073fe834d96`**。直接父为可单独集成的双亲提交 `82fa09652293462f863481d47a061d3bdfd36520`，第一亲 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`，第二亲 `d0941683c53ecc11a9d3904b7496767dca10c9d3`。原接线 〔执行身份〕 在新树 `rp-C-merge` 真合并，原 Agent 追加远端精确编码，原验证者在最终提交独立终验。工作树干净，全部直属子树静息，无复审和推送。[双亲、三方冲突与语义合并](join/phase5/merge-notes.md) · [台账](ledger.md) · [决策](decisions.md)

唯一冲突 `owner/tests/composed/wire.rs` 保留通用帧读者、同载荷 Pong、8 秒业务期限、错误与业务断言，沿用 B 的订阅参数。首次测试编译发现第一亲过时 metadata 测试引用，已改接 `read_metadata`，仍断言旧值。合并提交的 34 项定向通过。[双亲验证](join/phase5/verification.md)

**上一阶段远端宽整数和 B 的超限回放未决均已在本次产品版本验证通过。** 远端调用经 `OwnedDocument` 传递，原生 writer 精确输出。原客户端、审批、截止、写回执和每连接事件计费规则不变。五版对照共 52 例，交付 17 例通过，13 个实收帧仅归一动态 `call_id` 后与 PY 逐字节一致。独立复验两协议各 6 项通过。宿主收到裸 `±18446744073709551617` 和 140 层混合结构，实际返回值、后继 Provider、物理历史与 HTTP/WS 冷开一致。迟到结果未入历史，未授权零调用。[五版矩阵](agent/phase5/comparison.tsv.md) · [独立 12 项](verify/phase5/remote.tsv.md) · [五版复算](verify/phase5/five-version-recomputed.tsv.md)

| `b903071a` 最终验收 | 原件与结果 |
|---|---|
| 普通及 LLVM | 普通（`verify/phase5/standard.log`） 与 插桩（`verify/phase5/coverage/unit-lib.log`） 各 1198 过、0 败、5 忽略，入口各 4/4。普通 doc 退出 0，另跑 5 项重样本（`verify/phase5/agent-heavy.log`） 全过。生产覆盖（`verify/phase5/coverage/report.json`） 61169/66431 行，92.08%，门禁退出 0 |
| 原规模和期限 | 1024/1025 steer 为 58.14 / 59.36 秒，300 对归档恢复和 600 对解析与历史打开约 14.88 / 14.22 秒。首次超限回放、65 MiB 初始和刷新均过。节点（`verify/phase5/gate-readout.json`） · 夹具（`verify/phase5/unchanged-tests.sha256`） |
| 真实待发计费与顺序 | 首投影仍扣住，慢端 31 帧持费 130034967 字节，下一帧 4194677 字节使合计超 134217728，慢端收到 1013。健康端依磁盘 UUID 顺序收齐 33 个 4 MiB Write 事实与预期终态。同 SID 后续事实和无关 SID 均推进，快照去重、errno 11 通过。四项复算（`verify/phase5/probe-readout.json`） |
| 真实盘回放与静态 | 134218621 字节原盘（`verify/phase5/b-real-replay.log`） 冷读全部 8 条，订阅 HTTP 200、WS 1013、健康端完成、同名重连。锁定构建、fmt、双亲及直接父 diff、注释、严格 Clippy（`verify/phase5/clippy.log`） 均通过 |

本轮无产品门禁红项。真实磁盘延迟会波动。Cargo manifest 仍有 `image`、`tokio-stream`、`tracing-appender`、`walkdir` 四条既有提示。B 计费观测在最终 SHA 的专用导出副本使用独立冻结接线，普通、LLVM、实际回放和远端实测均未加观测闸门。两次设施预检失败均早于网关启动，原件保留。隔离进程已全部回收。[复现与观测边界](verify/handoff-01.md) · 进程回收（`verify/phase5/process-cleanup.log`）

## 第四阶段交付 · 历史结果

取本地 `refactor/rp-C` 的 **`831de151f223ce6222a5e30c42f018a64cc0be7d`**，直接父为指定 `1635e1ab62ebc44050dd69021dcf9437c56deee5`。原 Agent 单提交退修，原验证者独立验收，无复审。组树、实施树和验证树干净且同 SHA，已收齐整支 done。仅改 Agent、Provider 和工具消费，包括 Memory 请求参数的安全释放。未改审批、鉴权、命令解释、B 独立任务计费、Xdeep metadata/pending、Cargo 或协议，未推送。[台账](ledger.md) · [分项决策](decisions.md) · [实现与验证命令](agent/phase4/commands.md) · [独立终验](verify/handoff-01.md)

**已交付的范围**。OpenAI SSE、Anthropic 增量及实际非流式 HTTP 保留 140 层参数和 `18446744073709551617`。Anthropic 流式初始 input 按 Python 忽略。流式直播、实际工具、磁盘、后继 Provider 及 HTTP/WS 冷开已对账。19 个隔离工具场景各执行一次，另复算五份 PY 原件。Bash 批准后真实写盘，拒绝与取消无写盘，Grep 使用宽整数命中。64 Todo 仍为 32/32。四版对照（`agent/phase4/comparison-release.tsv`） · 副作用复算（`verify/phase4/effects-audit.json`） · 顺序回归（`agent/phase4/todo-release.log`）

**两处需要区分的失败**

- 远端宿主能收到 140 层实参。宽整数直发仍未对齐。PY 原值送达，Rust 在派发前明确报错，宿主收到零调用。历史和后继请求仍保留精确值。`RemoteCall.arguments` 经过 `platform/ws/registry.rs` 的普通 `Document`，`wire.rs::direct_frame` 的标准序列化无法无损发送宽整数。待远端写入方与 B 计费在汇合时贯通精确编码及首次 poll 语义。Rust 原件（`verify/phase4/effects/delivery-openai-remote-wide/runtime.log`） · PY 原件（`verify/phase4/effects/py-openai-remote-wide/runtime.log`）
- 所测 Write 在 251 层可确认，252 与 1100 层均与 PY 一样先产生文件副作用，再因历史序列化失败而无已确认工具对。冷开后同 SID 可继续。40000 层和 4301 位整数样本在执行前失败。[边界证据](agent/decisions.md) · 独立复算（`verify/phase4/effects-audit.json`）

| 最终门禁 | 实证 |
|---|---|
| 普通原盘 | 库 1192 过、5 忽略，bin 4/4，doc 退出 0（`verify/phase4/standard.log`）。另跑 Agent 重样本 5/5（`verify/phase4/agent-heavy.log`）。两种构建均通过 6 个新参数节点，1024/1025 steer 为 57.51 秒与 58.44 秒（`verify/phase4/steer-and-regressions.json`） |
| LLVM | 库 1191 过、1 败、5 忽略，唯一失败是 B 域大回放订阅 HTTP 超时（`verify/phase4/b-replay-evidence.log`）。普通同项过，具体阻塞层未定位。生产映射 60311/65419 行，92.19%（`verify/phase4/coverage/report.json`），覆盖命令因该测试退出 1 |
| 静态 | 锁定构建、fmt、diff、注释和严格 Clippy（`verify/phase4/clippy.log`） 均退出 0。仅四条 Cargo manifest 依赖警告，上一批 budget 诊断本次未复现 |

本阶段未含 B r5 和 Xdeep 并行修订，合流后仍需复核 WS 直发、计费和回放。下方为历史交付，门禁结果按各自 SHA 区分。

## 第三阶段交付 · 历史结果

本地 `refactor/rp-C` 取 **`cf9d724a5a70a82b90ba29cfa9585f59cbb682ce`**。指定上游 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` → 原入口 `d614cd81f22a50078d127a76540f1d6036296096` → 原接线 `cf9d724a`。仅两笔提交，6 文件，干净快进。原 storage SID 两次执行前中断，未改文件，原 owner/存储接线 〔执行身份〕 独占完成。原 verifier 复核。所有直接下属静息，无复审、无推送。未碰 B 的 `owner/stream`、WS 和 HTTP、Xdeep 的历史和 Agent、D 执行器。[台账](ledger.md) · [编号与判据](decisions.md)

**C 正 B1 已通过普通及 LLVM 原盘高水位。** 原 `steer_batch.rs` 与指定上游逐字节一致（`verify/phase3/steer-fixture.sha256`），两批共用原 90 秒。测试读者在原单帧 8 秒内刷新同载荷 Pong。Owner 完成每项 metadata 后有序发布两个独立事件。同 SID Gate、持久确认与查重不变。两次独立整包实测均通过全部 1024/1025 条 HTTP/WS 确认、正文次序、逐条落盘、唯一合并、第二次真实回环 Provider 和跟进回合。末 ID 两批均拒，首 ID 在 1024 拒绝、1025 实际复用。

| 样本 | 普通原盘 | LLVM 原盘 | 原件 |
|---|---|---|---|
| `e259ae67` | 20.145 秒误拒 Ping | 20.115 秒误拒 Ping | [分段与控制帧](entry/phase3/report.md) |
| `d614cd81` 入口修复 | 81.276 秒通过 | 90.020 秒到期，未收齐第二批 ACK | 原失败（`entry/phase3/runs/final-disk-llvm-untraced/stdout.log`） |
| `cf9d724a` 定向 | 53.436 秒通过 | 56.284 秒通过 | [接线实测和同机对照](join/phase3/verification.md) |
| `cf9d724a` 独立整包首跑 | 80.17 秒通过 | 56.62 秒通过 | 两套六个业务检查点（`verify/phase3/steer-result.json`） |

`Live::save` 的两个暂存文件同步是直接影响 ACK 的接线点。两版采样各 10415 次成功 fsync，交付版 2059 对实际重叠共 10.755 秒，三个目录屏障仍逐一完成。保存、验证旧记录及临时文件身份后发布 proof。新增单笔临时同步线程，创建失败仍报 IO 错误。原盘延迟随负载波动，独立普通样本余量 9.83 秒。存储回归 137/137，LLVM metadata 5/5，覆盖替换、真实错误、取消、归档和离线回迁。[事务和故障边界](join/phase3/mechanism.md) · 屏障复算（`join/phase3/sync-chain-check.json`）

**整包仍有 B 域红项。** 普通和 LLVM 库各 1173 过、1 败、5 忽略。唯一失败均为 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket` 的 `/api/session/subscribe` 客户端超时，具体阻塞层未证实。严格 Clippy 仍报 `session/http/budget.rs` 九处生产 dead_code，测试编译重复三处。生产映射行覆盖 58930/63785（92.39%），收集器因测试失败退出 1。两套整包顺序执行，隔离进程均清零。普通（`verify/phase3/standard.log`） · 插桩（`verify/phase3/coverage/unit-lib.log`） · 覆盖（`verify/phase3/coverage/report.json`） · Clippy（`verify/phase3/clippy.log`）

入口 4/4、doc、锁定构建、fmt、diff、注释通过。单独五项 Agent 大样本 5/5，冻结 HTTP/WS 6/6，沿用旧独立入口。两套全包均清除有效与边界能力，六项原设施未额外使用 setpriv。上轮 Todo 和池调查归原 SHA。五项（`verify/phase3/agent-heavy.log`） · 六项（`verify/phase3/six-audit.json`） · [复现与原件](verify/handoff-01.md)

## 第二阶段交付 · 历史结果

取本地 `refactor/rp-C` 的 **`0052d747dc7ffeaac4af65863fa02047d3ad5170`**。完整上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，双亲 `840140574216e26b46dc32e29fe268c81ef29fe4` 和 `4c6768296c46515afc4685f2685116d50a754701`。9 个文件，限 Agent、工具顺位、测试及 `provider/token_count.rs`，未改 Cargo、协议、PY、旧客户端和其他组专有接线。无冲突真合并，工作树干净，未推送。本轮沿原 SID 退修，无复审。Provider 中断后仅续中断的原验证 SID，保留两支已完成提交、原日志与失败。

**工具顺序已修，整包与严格静态门禁仍有失败。** [原编号和决策](decisions.md) · [台账](ledger.md) · [Agent 实验](agent/handoff.md) · [Retry/Aside 定向验证](join/phase2/verification.md) · [复验命令](verify/handoff-01.md) · [逐域执行器实证](verify/decisions.md)

| 对照与验收 | 本轮结果 |
|---|---|
| D 正 B2、架 B5、D-tools-8 | 64 Todo 在 PY 32/32。R0 物理 24/32 且 WS Lagged，D 旧 18/32 和 22/32，本轮上游首测 18/32、逐 ID 冻结基线 16/32。[原始对照](agent/decisions.md)。合并版 64 项 WS、公开历史与物理结果逐条一致，32 次转换均位于正确位置，2 次上游调用、71 条物理记录、唯一成功 done。复算（`verify/phase2/final-0052d747/todo-audit.json`） |
| 准备并行、失败和取消 | 受控交错（`agent/phase2/gate-delivery.log`） 中首项暂停，后项完成准备，独立 Write 提交并发布，另一 SID Todo 完成，随后首项释放。同文件 Write/Edit 别名、八个 Diff、真实目录失败、FIFO 中断后已写字节、远端和参数拒绝均验证。矩阵（`agent/phase2/delivery-wire.log`） · 远端（`agent/phase2/delivery-selection.log`）。顺位传递依赖现有 SessionTools 在同一任务转发至 Builtins，日后若在此前跨任务派发，须传递该票 |
| D 正 B10、架 B5/B7、C 正 S3/架 B5 | 同输入复现原失败。Aside 262145 字节规则保持全文及快照。Compact 九条 SSE、真实断流和 Retry 重置 ACK 前后次序及取消通过，保留落盘检查。删孤立 token 容量估算及旧 Agent adapter。真实 token 往返、16 张 ReadImage 均通过。[定向命令与原件](join/phase2/verification.md) |
| 最终整包 | 锁定构建（`verify/phase2/final-0052d747/build.log`） 成功，原盘库（`verify/phase2/final-0052d747/standard.log`） 1158 过、1 败、5 忽略，退出 101。入口 4/4、doc、fmt、注释和 diff 通过。另跑的 5 项（`verify/phase2/final-0052d747/agent-heavy.log`） 全过，涵盖默认 512 工位下的真实 Ask 与历史、待压缩候选、256 MiB 活跃链、9 份常驻快照及拓扑计量 |
| 独立验收 | 六项 HTTP/WS（`verify/phase2/final-0052d747/six-audit.json`） 全过，72 条积压、73 唯一落盘、两类六冷开及独立暖进展、取消归档、EIO 和关停均已核。验证设施版本和复现见 [验证交接](verify/handoff-01.md)。生产行覆盖（`verify/phase2/final-0052d747/coverage/report.json`） 58436/63247，92.3933%。插桩库 1157 过、2 败，覆盖收集器仍非零 |

### 未决与归属

1. **组合测试**。原盘与插桩的 1024/1025 steer 用例在 `session/owner/tests/composed/wire.rs:158` 因收到真实 Ping 失败。中断原验证者只在独立导出副本冻结控制帧诊断（`verify/phase2/steer-ping-0052d747/test-only.patch`），设施 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。保持 8 秒单帧和 90 秒总期限，处理三个 Ping，1024 批次逐项确认、物理前缀、第二次 Provider、窗口和后继回合完成。1025 在全部公开 ACK 检查点前触发总时限，不能定位最后输入序号或归因，整批仍待验证。诊断原件（`verify/phase2/steer-ping-0052d747/diagnostic.log`）。未修改仓库读者，未将独立诊断计入通过。B 的超大初始 replay 原盘通过，插桩的 subscribe 超时，原因尚未证实。插桩失败（`verify/phase2/final-0052d747/coverage/unit-lib.log`）
2. **严格 Clippy**。本次授权的 `TokenCount::storage_bytes` 及 Agent 孤立代码已清理，余下九处 lib 诊断均在 B 独占 `session/http/budget.rs`，包括五常量、`charge/charge_event`、`check_replay_event`、`WsEvent`、`event_resident_bytes`。仍有调用者的线程分流探测须保持执行语义。严格日志（`verify/phase2/final-0052d747/clippy.log`）
3. **共享执行器**。本轮按机制调查，未添加统一预算或修改执行器策略。锁定 CPython 本机默认池为 20，实际成员和工作期见三端矩阵（`verify/phase2/records/summary.json`）。它与 Read 的专有 4、AnyIO workspace 40 和 gzip 独立 40 分开。`0052d747` 占满 Tokio 512 时列表、热历史、两 SID 输入确认、取消与直达文件存储能推进。Read 在原四许可外仍等 Tokio，独立 workspace、上传暂存、Provider 准备和终态也有等待。工具端建议令原四个实际扫描工作者承载 Read，保持真实取消与物理完成。完整工具轮最先阻于 Provider 暂态之后的终态准备，不能归因于 Agent 入口。Glob 排序、上传最终存储、列表和缓存与 PY 默认执行器的成员、阶段仍有差异。见 最终混合（`verify/phase2/f52-matrix/wire.jsonl`） 和 工具轮（`verify/phase2/f52-toolflow/wire.jsonl`）。B 负责传输与重订，D 处理 DB 读及审计，深历史 B6 另交 Xdeep，未与并行修订合流。

## 第一阶段交付与历史证据

下文的 SHA、门禁和待办只对应首轮工作树，第二阶段以本文件上半部分为准。

本地 `refactor/rp-C`，工作树 `〔本地路径〕`，交付 **`799ac0264302c6fe1f68ace4c996f8040a8467d5`**。基线 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。23 个提交含双亲合并，77 个文件限 C 专有路径。组树干净，未推送。可用于全域集成，**不能据此判定已实现全域对齐**。深历史 B6、传输/服务装配及严格 Clippy 仍阻断最终验收。

[逐项决策](decisions.md) · [台账](ledger.md) · 合并祖先（`join/s1-final/ancestry.log`） · [整组正确性](correctness/review.md) · [整组架构](arch/review.md) · [接线与复验命令](join/handoff.md) · [冻结验收命令](verify/handoff-01.md)

## 终验

- 同一产品 SHA 的独立设施 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`，真实隔离网关和可控 Provider。R0 同输入在第 65 条积压、第五个冷恢复、第三个扫描读闸受阻。R0 原件（`verify/evidence/r0-final/wire.jsonl`） 和负对照复算（`verify/evidence/final-audit.json`）。最终候选首次六项全通过，原始协议与闸门（`verify/evidence/final-799ac026/frozen/wire.jsonl`）、时序和物理历史复算（`verify/evidence/final-799ac026/audit.json`）。首轮悬停期间同 SID 积压 72 条，共 73 条唯一输入有序持久化，重复 RID 仅一个成功。打开和扫描两种实验各有 6 个冷 SID 同时进入，暖 SID 在任一冷闸放开前完成，6 个分别恢复完整上下文并完成后续调用。取消及断连、归档期间竞争、双订阅 EIO、关闭全部通过，进程回收。
- `cargo build --locked --bin wing-gateway` 和 原盘全包（`join/s1-final/full-nvme.log`） 1012 库、4 入口通过，5 个另跑的重样本（`join/s1-final/heavy.log`） 全过。生产映射行 57569/62128，92.6619%，owner 91.82%、Agent 92.66%、storage 91.35%。插桩分母与明细（`join/s1-final/coverage/report.json`）。fmt、diff、注释检查通过。严格 Clippy（`join/s1-final/clippy-strict.log`） 退出 101，四处跨域未使用声明；诊断运行（`join/s1-final/clippy-diagnostic.log`） 仅放行 dead_code，不能替代严格门禁。
- 受审提交 `4d9534c2` 上的 30 秒轮换超时证据留存。返修后原 300 对归档/恢复、600 对并发解析/打开历史实盘 15.22 秒。无降低负载或修改原检查。输入与终态两类 fsync EIO（`join/s1-final/input-eio.log`） / 终态回滚（`join/s1-final/terminal-eio.log`） 及 17 个 Ask 断连与取消（`join/s1-final/cancel-asks.log`） 覆盖原件均在最终 SHA。

## 唯一整组双审处置

两份报告均针对 `4d9534c2` 并要求返修，原 SID 分别追加修订，无复审。实施单审与逐条结果见 [入口](entry/handoff.md)、[历史](history/handoff.md)、[Agent](agent/handoff.md)、[存储](storage/handoff.md)、[接线](join/handoff.md)、[独立设施](verify/handoff-01.md) 的审查段及同目录 `review.md`。

| 报告编号 | 处置与实证 |
|---|---|
| 正确性 B1 | `242f1dc3` 分离活跃提交凭证与近期查重窗口。基线已确认 1025 条后误 fence，修后 1024 和 1025 条实测（`join/s1-final/integrated_steer_uses_durable_receipts_past_recent_window.log`） 均按序入盘一次，第二次 Provider 收到完整合并正文，后继 `done` 成功，保留未知写的处理 |
| 两份 B2 | `c7337f12` 收窄归档切面。A 元数据慢读（`join/s1-final/b2-metadata.log`）、标题读取（`join/s1-final/b2-title.log`）、索引修复阻塞（`join/s1-final/b2-repair.log`） 时 B 均完成 ACK，反向等待、取消、旧代拒绝及新旧题名与时间对账见 [接线 B2](join/handoff.md) |
| 架构 B1、S3 | `d1d93cf6` 去掉大小写折叠导致的独立 SID 锁耦合，真实别名与同名认领仍受保护。真 HTTP 门控（`storage/group-fix/ready-case.log`）、别名（`storage/group-fix/ready-native-alias.log`） 和原盘组合套件通过 |
| 两份 S1、正确性 S2 | `866bd0a3` 逐节点短借用和 fork 转换，`242f1dc3` 订阅与发布，`c7e03979` Agent，`799ac026` 工作区与数据库关闭。长链受控交错（`history/s1-delivery-owner.log`） 覆盖旧 cut、同 SID 新提交、异 SID、取消与 EIO。默认 512 工位全占及单工位（`join/s1-final/pool-probes.log`） 未放闸即完成 Ask、写确认、冷开、目录规范化和 SQLite/Storage 真关停。B/D 入口另核 |
| 正确性 B3、架构 B3、S2 | B 负责公开 HTTP/WS、大响应、同连接次序与去重。详见下节，C 的局部通过无法代替联合验收 |
| 架构 B4、B7 | D 负责 Memory 和 Wake 实际装配，Audit 需同步核实 |
| 正确性 S3、架构 B5 | B 的 `session/http/budget.rs` 中 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes`，D 的 `provider/token_count.rs` 中 `TokenCount::storage_bytes` 待对口处置，合流后重跑严格 Clippy |
| 架构 B6 | 阻断，见下节。初期仅按 CPython 约 1000 层估计的保留理由已被真实对照推翻 |
| 架构 N1 | spill 提示与实际均为 PY 64 MiB，数值重复，后续随 receipt 或 writer 接口统一来源。未为此细节改动跨域契约 |

## 全域必须联合处理的事项

1. **普通文件深历史**。`storage/json.rs` 仍拒绝超过 1000 层。保留现场只因单独启用已复现进程崩溃，该限制没有同语义 PY 依据。不要合入 `refactor/rp-C-storage-deep-candidate` 的 `420466cd73c0091a7a82457e2e5e0083cd54b981` 单独提交。锁定 Python 3.12.13 `_json` 在不同调用栈有不同递归余量，1100、1500 和 9986 层合法。四万层在普通读路径跳过该行、写入触发整批零追加。C 当前 1100/1500 返回 500。独立候选虽然解决存储内迭代处理，9986 层同字节输入仍在 D `catalog::log_time`、C `index_source` 和 Agent `Window` 递归释放崩溃。按 [最小接线与原生矩阵](storage/handoff.md)、同字节对照（`storage/b6-native/exact-comparison.log`）、字段原型（`storage/b6-native/raw-projection-exact.log`） 由跨域集成 〔执行身份〕 贯通 `boundary/storage.rs` 的 `HistoryLog::records` 和 `HistoryLine.record`，覆盖 D catalog/trace、C fork 两遍读取、Agent/owner 释放与 B 投影编码。复验合法样本、坏行、关闭、取消及原始字段保真。不能用统一阈值近似。
2. **B 传输**。将 C `owner/stream.rs` 的目标选定与 B `boundary/event.rs`、`session/api.rs`、`session/http/routes.rs`、`platform/ws/` 的连接级交付接在一起。独立 SID feed 各自物化之后才计费可能漏计或乱序。以同一物理连接确认初始与后继、refresh、重绑、写中帧一次计费；实测 128 MiB 与加一、其他连接进展、8 MiB 分片、16 MiB 单帧、正常 EOF 排空与错误可见。核对 `session/http/replay.rs` 的 64 条配对假设，用 65+ 工具结果与晚发事件验证。当前 C 仍引用 `http::budget::event_resident_bytes_bounded` 作 `stream.rs` 执行路径判定，删除旧模块时需接通。最终 88,081,389 B 冷开（`join/s1-final/replay-boundary.log`） 成功，R0 外围 GET 和 initial replay 仍 503。架构报告还有 50,001 个分支和 68 MiB 重放的真实 PY 对照。核对新 B 候选再判定剩余差异。
3. **D 服务**。正常 Memory 读取与 trace 查询使用 C `Storage.memory_reads`，初始化写入仍归 `memory_db`。保留真实事务，持写锁期间完成读和 40 次写入的对照见架构 B4。核实独立 Audit writer 与 WAL 关闭，Wake 完整终态在摘要前不得因大小被拒，实测超过 512 KiB 的事件到目标确认及取消、归档后无迟写。Provider 保留 PY 连接池默认、显式与 null 语义。

C 运行成本随真实历史、等待订阅和并行任务增长。文件空闲线程可保留到关闭，Agent 和投影按需创建线程，每套 SQLite 所有者有一条仅用于 join 的线程。真实 EAGAIN、描述符、磁盘、内存和调度条件仍会影响执行。未给这些资源新增策略。未在本树合并 B/D 或替代 A 的全域验收。
