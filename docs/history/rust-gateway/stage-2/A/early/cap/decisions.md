> 来源 `T/A/early/cap/decisions.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 早期 R1 容量对照决策

本轮运行 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，唯一行为对照为 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。R0 拒绝来自首轮已封存取证。R1 的证据来自本轮独立原包，没有受控挂起点。

| ID | Rust 位置和执行链 | 对象、单位、作用域、生命周期 | R0 满载行为 | PY 路径和不变量 | 处置和理由 | R0/R1 验证和风险 |
|---|---|---|---|---|---|---|
| A1-CFG | R0 `config/mod.rs:52,282,389`，早期 R1 `config/mod.rs:369–399` | R0 每配置服务四个工作 permit，跨配置 I/O 生命周期 | R0 pure 50 创建 45/50，首个 `configuration I/O capacity exhausted` 前创建成功 0 | `gateway/routes/session.py:111`、`runtime.py:391`、`session/manager.py:317` 和 `context/manager.py:306` 同步建立会话和读取资源。请求内配置快照、初始化与发布顺序须一致 | 同语义无四工位拒绝。R1 仍追踪配置任务及停机状态，阻塞工作走阻塞执行环境 | R1 pure 和 mixed 全部创建 50/300/500，HTTP 创建观察到 32 个同时已发未响应，未见原拒绝。该 32 来自冻结工装。阻塞池极限及跨挂起因果仍待受控测试。 |
| A1-LIVE | R0 `agent/history_budget.rs:11` 和 `agent/history.rs:1000`，早期 R1 `agent/history.rs:720–738` | R0 进程级 256 个存活历史窗口，持有期跨窗口存活 | R0 pure/mixed 300 与 500 档均只创建 256。pure 500 含 `agent history live window capacity exhausted` | `session/manager.py:317,985` 由 store、归属与逐出语义管理会话。保留同 SID 单活、确认先于可见、归档后禁止迟写 | 已见 R1 路径在读历史及构造结果时取消检查，未见旧 live permit | R1 pure 300/500 全量建会话、订阅、预热启动及窗内正文。pure 500 第 256/257 个 `turn_started` 相隔约 0.005 ms，500 个在首个结果前均进入。自然负载不能代替受控交错。 |
| A1-STORE | R0 `storage/executor.rs:72,149–154` 和 `session/owner/mod.rs:527,1361`，早期 R1 `storage/executor.rs:44–103` | R0 多个存储 job 和字节准入共用文案，具体拒绝调用点各异 | 冷恢复 100 的 98 个 503 中 36 个是 `storage queue is full`，首错同族 | `runtime.py:707–733`、`session/manager.py:985–997` 在同步段完成加载与路由。恢复确认、存储错误及取消应保留 | R1 工作池在缺少空闲工位时尝试建立独立线程，保留停止、关闭与错误回传。观测不裁决其他配置和真实 OS 故障交错 | R1 冷恢复 100/500 的订阅完整 200 和同流窗内成功终帧均为 100/500。冷恢复 500 观察到 495 个并存未响应订阅。R0 36 个存储错误的具体调用点仍未辨明。 |
| A1-HOPEN | R0 `session/owner/mod.rs:214,571–575`，早期 R1 `session/owner/mod.rs:493–515,518–555` | R0 四个历史打开槽，持有期在已保存会话恢复或带 stage 的 fork | 冷恢复 100 有 60 个 `too many histories are being opened` | PY `runtime.py:729–733`、`session/manager.py:985–997` 的查载、恢复和挂路由无挂起。Rust 同 SID 二次查找和 generation 同步防止两个对象各自接管 | R1 加锁后二查、取消和 generation 检查仍在源码。旧历史打开四槽未在当前打开路径出现 | R1 冷恢复两档全部完成。不同 SID 实录支持业务并发推进，同 SID 冲突、fork 和归档交错留给正式验证。 |
| A1-PROJ | R0 `projection.rs:751–792`，早期 R1 `session/owner/mod.rs:1287–1345` 和 `projection.rs:696–712` | R0 两个读投影工作槽，生命周期覆盖初始投影计算 | R0 pure 50/200 原参补抓在创建齐后返回 `session read projection is busy`，冷恢复另有两个同族 | PY `runtime.py:729–733,1231–1249` 的挂路由和快照接续，以及 `gateway/server.py:650–706` 的单连接发送顺序 | R1 挂订阅和捕获切点仍在同一状态锁范围内，计算、发送及取消按新路径执行 | R1 2,300 个订阅 200 均有关联快照。两条冷恢复中业务请求在 sync 与 init 之间发出，但 init 早于同 RID 的 `delivered` 与 `turn_started`。尚未干预快照和实时事件交错。 |
| A1-UPSTREAM | 早期 R1 `provider/transport.rs:141,204–258`，回环 Provider `POST /v1/chat/completions` | 默认 Provider 连接配置保留。连接中断属于独立的上游传输阶段 | 旧创建拒绝的对应高档未进入业务窗口 | PY `config/models.py:250–276`、`provider/transport.py:40` 与 `common/with_retry.py` 是默认连接配置和重试口径来源。保持真实网络错误 | 本轮未触碰连接池和重试策略。分列实际 RST、既有重试与上游 200 | R1 pure/mixed 500 分别有 7/42 次 Provider 侧 RST，无 HTTP 状态或正文。均有同 SID/RID 的原生重试日志和后继 200。根因待归因。 |
| A1-CPU | 冻结 `scripts/capacity/verdict.py` 与旁路 `/proc` | 原 0.9 平均核经验线，另保留有效核、线程、RSS、FD 和工装 CPU | R0 多个指定档未进入可比业务窗 | 资源策略须有 PY 行为依据。CPU 与工装观察只解释本机本窗 | 保留原 verdict，分开量化宿主、网关、驱动和 Provider/协调者 | R1 纯流和混合 300/500 标为 `capped`，冷恢复 500 为 `degraded`。无安静交错数据，无法作正式性能排序或策略结论。 |

[本轮逐档](matrix.tsv.md) · 阶段与并发（`milestones.tsv`） · [R0 既有决策](../../cap/decisions.md) · 上游首错（`upstream-first-failure.tsv`）
