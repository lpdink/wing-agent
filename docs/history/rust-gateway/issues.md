# 问题、复盘与重启路线

[总览](README.md) · [来源清单](SOURCES.md)

## 封存时的工作面

| 问题 | 证据与仍需裁决的边界 |
|---|---|
| 普通 HTTP 入站额外门槛 | Hyper 的 100 个头槽、约 417,792 字节未完成头缓冲、请求目标和 chunk extension/trailer 限制，与 `http` 中 `Uri`、`HeaderMap`、`HeaderName` 的表示上限分开记录。已查的库 API 无法在保留当前路由、升级兼容性及共享客户端依赖边界的前提下移除这些差异。Fleet 上游普通响应有后续独立修复，读批、未完成事件、解析槽和字段容器也需要分别判断。[Xin 裁决](stage-2/Xin/final-c512/decisions.md) · [架构报告](stage-2/global/architecture-report.md) · [Fleet 第五轮](stage-2/D/round5/config/handoff.md) |
| DNS 调度残差 | 已提交的取消在真实工作者完成后收尾，记录无迟拨。锁定 Python 的默认原生池为 4 工位、2 个 DNS 同时进入，显式 6 对应 3。Rust 在同样三路请求中均可让 3 路进入 libc。候选 libuv 在创建工作线程失败时会终止进程，仍保留 Rust 可报告系统错误的路径。这个取舍和共享成员的归属尚未得到最终解决。[DNS 处置](stage-2/Xhttp/global-disposition.md) |
| Python 隐式顺序与 Rust 工作归属 | 设置同步段、默认执行器成员、Read、workspace 和 gzip 的来源与持有期不同。应比较取消时实体是否仍持有工作、关联锁的所有者与何时释放。单会话顺序、确认后发布、归档搬移、物理连接既有计费、Wake 源目标顺序均有独立反例和处置。普通输入保存 EIO 的公开状态仍是 Rust 503、Python 500。[D 共享成员与设置](stage-2/D/global-disposition.md) · [C 送达与冷读](stage-2/C/global-disposition.md) · [B 重订](stage-2/B/global/cut/handoff.md) |
| 深层对象与解释器边界 | 通用 aux 的自行设限已去除。9988 层同形标题在锁定 Python 的同一个 worker 上冷时失败、暖时成功，Rust 结果固定。YAML 循环 alias 的回读、正则递归和十进制转换边界各有适用范围。保留实证中观察到的差异与解释器、入口绑定关系。[Xdeep 处置](stage-2/Xdeep/global-disposition.md) · [Xvalues 交接](stage-2/Xvalues/handoff.md) · [Xregex 交接](stage-2/Xregex/handoff.md) |
| 容量改善与性能归因 | R0 首个 503 与后续 R1 的完整创建、订阅和窗口快照是机制证据。mixed 500 曾有 150 个工具回合未见线上终态，另有 350 条设计长流。首尝试 RST、连接复用、额外工具帧、窗内与窗外结果和观测成本都影响性能比较。原始 `capped` 和 `degraded` 标签以及 CPU 中未归因部分仍保留。[容量速查](stage-2/A/formal/fix-cap/matrix.md) · [A1 审后订正](stage-2/A/formal/fix-cap/handoff.md) |
| Wake、夹具和审查缺口 | 正式 Wake 红点发生于默认 Python Probe 的首次读取，时间线显示周期正常到期。Rust 大压缩和 Bash 清理后续只修装夹。Xvalues 的唯一独立审查未落盘，D 部分交接在中断后由组级证据汇总。A 的正式双审属于 `5695c0fa` 批次，冻结版双审属于其各自记录的 SHA，封存 SHA 的完整独占复验未完成。[Wake 与准入](stage-2/A/formal/fix-accept/handoff.md) · [Xvalues 审查处置](stage-2/Xvalues/review-disposition.md) · [D 审查处置](stage-2/D/global-disposition.md) |

## 复盘

这两轮尝试同时重新实现网关和 Agent Runtime，并要求公开协议、持久化、工具、Wake 与资源行为保持可替换。只要深递归的调用栈、事件循环同步段或 libuv 的分类调度被当成必须逐层复刻的规范，工程就会把解释器的实现偶然性转化为新的生产依赖。冷暖标题的分歧、DNS 初始化失败与 Tokio 等待的分歧说明，应该先明确哪些行为影响用户结果，哪些是锁定环境下只能记录的观测，再对未决差异作显式产品裁决。 [跨域裁决](stage-2/decisions-integrated.md) · [Xdeep 冷暖边界](stage-2/Xdeep/global-disposition.md) · [DNS 原生池](stage-2/Xhttp/global-disposition.md)

跨线程与异步边界增加了正确性责任。快照切点和旧流交付可以超车，逻辑取消可能先于实体退场，落盘确认和发布也各有时序。保留 Python 隐含的单所有者、无挂起区间和必要同步，同时删除自行引入的并发配额，要求明确谁拥有线程、队列、连接和持久化确认。跨域审查中的反例证明，独立子域通过以后，仍须在正常入口验证这些交接点。 [全局正确性报告](stage-2/global/correctness-report.md) · [B/C/D 处置](stage-2/global/disposition.md)

多组并行提高了取证覆盖，也扩大了交接成本。重复的决策表、分支间合并和跨阶段复用测试结果让人难以辨认当时状态。B/C 的 Dream 组合流到真实合流才暴露第七次请求前的 1011，C 的双亲接线需要一起保全工具实收、历史和回执语义。A 排程入口与严格门禁的退出码一度相互遮蔽。每个跨域交付应固定候选 SHA、父提交、责任人角色、公开边界、失败项与后继归属，并在同一候选上回收独立证据。 [Dream 交接](stage-2/B/dream/join/handoff.md) · [C 双亲合并](stage-2/C/join/phase5/merge-notes.md) · [A 严格准入](stage-2/A/formal/fix-accept/handoff.md)

## 重新立项时的路线

1. 先取得新授权并重新界定项目边界。选择一条能够由原版客户端和锁定 Python Probe 端到端判定的纵向链路，由独立进程跑通创建、流式提交、工具、终态、重启恢复。HTTP 入站差异若需要改共享客户端依赖或替换传输边界，应在选定架构前单独裁决。 [首轮任务书](stage-1/mission.md) · [Xin 接线约束](stage-2/Xin/final-c512/handoff.md)
2. 为公开语义逐项登记锁定基线、所有者、必要同步、已有资源边界和允许的公开差异。Rust 新资源控制需要用户明确授权。把取消、物理释放、发布顺位和持久化确认写成正常入口的可见判据，先解决跨域接口，再扩大覆盖。 [资源政策](stage-2/prefix.md) · [全局架构处置](stage-2/global/disposition.md)
3. 固定唯一冻结候选，保存原版与仅 Hook、默认门禁、生产覆盖及 harness 退出、容量与时序的同批身份。先保证独立门禁能如实失败，再合并阶段证据。复用历史场景时绑定新候选、可取得的原件和未覆盖项。对最终复验、独立审查报告和缺失证据分别记账，准入由新项目另行裁决。 [正式审查](stage-2/A/formal/review/arch.md) · [最终批台账](stage-2/A/final/ledger.md)
