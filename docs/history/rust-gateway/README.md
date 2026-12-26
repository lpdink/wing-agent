# Rust Gateway 两轮实验历史

**两轮 Rust Gateway 实验均已暂停并封存。这里是实验历史存档，供追溯与参考。归档不授予上线许可，不开启 PR，也不合入产品。**

| 阶段 | 产品与基线 | 封存结论 |
|---|---|---|
| 第一轮 · 原生 Rust 替换实验 | Rust `a97bd697550c1f79ef5fb9ee933c834252755772` | S1 第十三轮正式替换准入失败。默认检查与测试通过，默认 Probe 仍运行 Python。对 Rust 的双树全量各有失败，独立原生证据另计。见 [S1 第十三轮交接](stage-1/S1/handoff13.md)。 |
| 第二轮 · 资源行为对齐实验 | 初次正式候选 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。封存产品 `31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`。 | 初次正式准入失败。后续两笔仅为测试装夹，最终 SHA 的独占复验中断、未完成。见 [正式验收](stage-2/A/handoff.md)、[严格判定与故障归因](stage-2/A/formal/fix-accept/handoff.md)与[最终批台账](stage-2/A/final/ledger.md)。 |
| 锁定的 Python 行为基线 | `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 第二轮按锁定 Python 的行为与产品授权裁决资源策略。Go 仅作部分场景的性能参照。见[专项任务书](stage-2/mission.md)和[跨域裁决](stage-2/decisions-integrated.md)。 |

[逐件来源清单](SOURCES.md) · [筛选范围、脱敏和追溯](METHOD.md) · [按问题阅读](issues.md)

## 发起提示词草稿

两份纯文本附录收录了最初发起两轮任务所用的提示词草稿，仅供复盘。实际进度和结论以 Arch 当时的执行台账及各轮交接为准。

- 第一轮原生 Rust 替换实验。[发起草稿](appendices/manager.txt) · [实际执行台账](stage-1/ledger.md)
- 第二轮资源行为对齐实验。[发起草稿](appendices/resource-parity.txt) · [实际执行台账](stage-2/ledger.md)

## 第一轮 · 原生替换

- [任务书](stage-1/mission.md) · [职责和依赖](stage-1/interfaces.md) · [跨域裁决](stage-1/decisions.md) · [阶段台账](stage-1/ledger.md) · [集成约定](stage-1/integration.md)。原生进程替换保留原客户端、协议、磁盘与配置，实验决定舍弃用户 Python Hook。S1 将原版和仅改 Hook 的树分别测量。
- S1 第[九](stage-1/S1/handoff9.md)、[十](stage-1/S1/handoff10.md)、[十二](stage-1/S1/handoff12.md)、[十三](stage-1/S1/handoff13.md)轮是第一轮来源目录实际留存的四份交接。第十三轮原版 `1032/34/1`，仅 Hook `1062/4/1`，共有四项失败为三条 Python 日志路径和一条 Python coverage 断言。生产映射 `58,563/63,360`，`92.4290%`，本批普通和插桩均通过。第十二轮的 Ask Wake 与文件列表失败在第十三轮转绿。
- 第一阶段还保留了现存的波次任务、真实链路方案、追加和返修约定。台账提到的其他轮次正文、分组交接和独立验证原件，在指定第一阶段来源中没有随档，仍可按归档页中保留的来源名追溯。

## 第二轮 · 资源行为对齐

[主台账](stage-2/ledger.md) · [冻结候选正确性审查](stage-2/global/correctness-report.md) · [冻结候选架构审查](stage-2/global/architecture-report.md) · [全局处置](stage-2/global/disposition.md)

| 域 | 阅读入口 |
|---|---|
| A · 独立验收、容量与性能 | [总交接](stage-2/A/handoff.md) · [容量速查](stage-2/A/formal/fix-cap/matrix.md) · [正式正确性审查](stage-2/A/formal/review/correctness.md) · [正式架构审查](stage-2/A/formal/review/arch.md) · [最终批台账](stage-2/A/final/ledger.md) |
| B · HTTP、WS、会话入口 | [总交接](stage-2/B/handoff.md) · [决策表](stage-2/B/decisions-01.md) · [全局处置](stage-2/B/global-disposition.md) · [重订与发布顺位](stage-2/B/global/cut/handoff.md) · [Dream 组合流](stage-2/B/dream/join/handoff.md) |
| C · 会话执行、持久化、所有权 | [总交接](stage-2/C/handoff.md) · [决策表](stage-2/C/decisions.md) · [全局处置](stage-2/C/global-disposition.md) · [存储](stage-2/C/storage/handoff.md) · [独立验证](stage-2/C/verify/handoff-01.md) |
| D · Provider、配置、工具、Wake 与后台服务 | [总交接](stage-2/D/handoff.md) · [决策表](stage-2/D/decisions-01.md) · [全局处置](stage-2/D/global-disposition.md) · [末轮交接](stage-2/D/round5/handoff.md) |
| 横切问题 | [Xin 入站](stage-2/Xin/final-c512/handoff.md) · [Xhttp 传输与 DNS](stage-2/Xhttp/handoff.md) · [Xdeep 深层对象与存储](stage-2/Xdeep/handoff.md) · [Xvalues 值语义](stage-2/Xvalues/handoff.md) · [Xregex 正则兼容](stage-2/Xregex/handoff.md) |

### 正式候选与封存提交

初次正式候选 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 跑完四版 72 个容量主档、12 个 500 会话交错档和 6 个诊断档，另有补证。受控业务 `10/10`，选定原版 Probe `20/20`。双树全量原版 `1032/34/1`、仅 Hook `1062/4/1`，两树 `make test-probe` 均退出 2。`make test` 失败。LLVM 生产映射 `61,719/67,061` 即 `92.0341%`，但插桩库 harness 退出 101，覆盖门禁失败。严格准入退出 1，排程器退出不能替代门禁结果。[验收交接](stage-2/A/handoff.md) · [九十档终态表](stage-2/A/formal/fix-cap/analysis/recheck/outcomes.tsv.md)

正式批的 Rust 大压缩样本在默认测试池和插桩库中均发生 10 秒等待超时，单跑通过。默认 Python Wake 检查首次查询落在正常周期到期之后，原失败保留，时间线未显示 Rust 重复补发。`99e6e796039864ea364efabaca82f5f75926b0c1` 只调整测试 Disk 对大样本的缓冲写出，`31ea7c1a3ac8925d909410f771b036c8ea5c6e8f` 只调整 Bash 清理回归试验的接管与取消时序。两笔后开启的最终 SHA 全量独占复验已中断。前一候选的失败与观测各自成立，均不能代替封存 SHA 的最终验收。[A3 处置](stage-2/A/formal/fix-accept/handoff.md) · [C 夹具交接](stage-2/C/handoff.md) · [D 末轮决策](stage-2/D/decisions-01.md) · [暂停记录](stage-2/ledger.md)

## 复盘与重启路线

过度复刻解释器调度，把冷暖栈余量和原生线程池的差异带进了产品替换。跨线程、异步和取消路径上的故障则暴露出所有权交接必须明确到实际工作结束、持久化确认和事件发布。分组验证接近收口后，Dream 仍在真实合流时暴露 1011，说明跨组交接要明确共同候选、接口责任和未结问题。

若日后获得新的立项授权，先缩小到一条可用锁定 Python 基线对照的公开端到端链路，明确必要同步和既有资源边界，再裁决 HTTP 等已知差异。所有验收在同一冻结 SHA 上独立进行，逐项记录失败、未覆盖和中断。现有证据与详细路线见[问题索引](issues.md)。
