> 来源 `T/D/tools/handoff.md`，原件第 1–79 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-tools 交接

## 整组返修当前交付

产品 `767ee0502c5133045dca4397e823b18d960bf213` 基于已审 `b601787adb3258bf5029fb66f7e43a089d69e12d`。冻结验证设施 `6821e324c79d28f0460418f2302261b2b55bf020`。返修范围及实证见 [group-fixes.md](group-fixes.md)。

- 文件和图片上传按 EOF 后当前代的配置裁决真实字节。注册投影接受深未知字段并检查 JSON 语法。业务 `default` / `items` 的深树及精确宽整数等待共享表示。
- C 准备倒序以 2 Todo + 1 独立 Write 的真实 HTTP/WS 用例重现。冻结夹具对照验证有序首次入 D 恢复完成提示，独立 Write 仍先完成。需要 C 的生产接线及 B/C 当次订阅实合验收。
- Bash 编译上限的两种有界失败与底层无上限 API 已实测，待 Cargo 接线。工作区 40 的成员和物理借还已核对，`asyncio.to_thread` 的根级共享能力待 B/C/D 接线。

build、fmt、Clippy、diff 与注释预算通过。工具测试 173 通过、1 失败，唯一失败为原 16 项 ReadImage 同 SID 回归的 C `storage queue is full`。插桩生产行 5,492/5,778（95.05%），仍复现同一 C 失败。最终产品 ELF 的真实 HTTP/WS 探针退出 0，差异项按逐项确定性判据记录。 最终门禁（`logs/group-clean-checks.log`） · 真实网关（`logs/group-clean-wire.log`）

## 前两轮记录

上一续修轮产品提交 `a7c53d4532b333468aba04d10ebdc48484f63fcf`，追加于 `6a8dbb71a6029b712ae1b7887b4af49e394c4b25`，含 `3d8ac1a2da46e0bd03089b0024bd53d90e3df7cd` 与审查基点 `3927f32e17c515a44c0c273a2d2e658b7db3bbd7`，起点 `a97bd697550c1f79ef5fb9ee933c834252755772`，独占产品树 `〔本地路径〕`。验证设施独立仓库 `04591508dc803fdbcd8f245e3978127ac0f425ba`。逐项判据见 [decisions.md](decisions.md)。

## 独立真实网关

三端以 `.venv` 中的锁定依赖、独立 PID 和网络命名空间、独立 HOME/WING_HOME/会话、新回环端口及假 Provider 验证。运行 `verification/run.sh py|r0|r1`，支持按案例选择。每次打印原始 gateway.log 的路径，总控记录在 `logs/*-wire*.log`。

| 路径 | PY / R0 / D-tools R1 |
|---|---|
| 上传和注册请求体 | 前置收到了 100 Continue 的请求保持不结束。第五个与随后独立请求分别为 PY `100/200`、R0 `503/503`、R1 `100/200`。超出 Python 文件字节限制三端均 400。完整文件按回执路径核对，断开未完成体无落盘 |
| 远程注册 | 宿主 129 / 128 / 129。R0 仅首个注册过，另三个请求 503。R1 与 PY 注册 132 项，接受累计 340 KB、129 项请求和单描述 300 KB，拒绝重名冲突且注册原子 |
| 远程 pending | 单宿主预先 33 / 32 / 33。9 宿主预先 297 / 256 / 297，在回复放行前计数。逐一以对应 tool 结果事件确认释放后，PY/R1 297 正确结果落盘，R0 256 成功、41 旧 quota 失败。断连三端均给出 `remote tool call aborted` 且注销定义 |
| 突发回包 | 未节流版本单独保留。PY 297 条成功，R0 41 条旧 quota 拒绝。R1 前审查前各轮分别有 99、198、297 条 WS 入站队列中止。审后最终 ELF 中 165 成功、132 条 `WebSocket input queue full`，297 条工具结果均落盘。该结果是 B 未接线前的集成失败，逐一 ACK 的验证用于定位传输边界 |
| Bash 真实子进程 | 保持已进入程序的独立回环屏障。9 / 8 / 9 个进程先到达，放行后统一对 9 条工具消息与 PID 消失 |
| workspace 和会话媒体读 | 64 个前置 workspace 流、8 个前置媒体流保持打开时，额外读取 200 / 503 / 200。PY/R1 补核实际正文与 workspace 206 Range |
| 真实文件和搜索 | `Edit` 对 16 MiB+4 字节旧文件成功 / R0 失败 / 成功，真 WS 完整窗口和物理内容匹配。`Write` 旧文档事实 16,777,220 / 65,536 / 16,777,220 字符。Grep 正文结果 50,001 / 50,000 / 50,001，验证完整 WS 工具结果先发而历史保留独立截断 |

原始记录 PY 容量（`logs/py-wire-v2.log`）、R0 容量（`logs/r0-wire-v2.log`）、PY 文件和断连（`logs/py-wire-extra.log`）、R0 文件和断连（`logs/r0-wire-extra.log`）、R1 全案例（`logs/r1-wire-v3.log`）、R1 早期突发原始失败（`logs/r1-wire.log`）。R0 ELF `c6388e886f806351185d40d6376e1a17ec3e6d5ee2f27522c33591298044deee`，审查 ELF `8bb2b0e7bcd65cb754bfa12b52df9a8f84c006b1347c3309fc050d7e0e17efcc`，审后最终 ELF `bd0a4417b586bf437930c3ab0abae59d79a5883f86a890316c7aca504288cac9`。

## 集成接线

- **B，WebSocket**。`platform/ws/connection.rs::serve` 的 `mpsc::channel(inbound_slots)` 与 `Budget::with_shared` 接在 Host 之后。`reader` 对 `incoming.try_send()` 失败关闭 1013，触发 `HostConnection` 在途批量失败。B 应按 Python 消除未经授权的入站拒绝，保留同连接解析与完成顺序、关闭代际、每连接事件字节、帧界限、真实错误和工具 deadline/cancel。`platform/ws/registry.rs` 的 `ToolHostWriter::try_send` 使用出站 admission，`connection.rs::prepare_frames` 涉及全局 `tool_encode=1`。需要在已集成二进制用 `remote_global_burst` 复验全部 297 条真实结果成功，并将验证脚本的 `ws_input_queue_full` 跨域期望作为故障判据。
- **B，HTTP**。工具原 90 秒请求体总时限已删除，Host 关闭主动唤醒已接收 body 的 handler。`platform/http.rs` 上游还有 `body_idle` 与其它 socket/数据策略，PY Starlette 内容校验、本体中断和关闭语义由 B 核对。工具 `Host` 契约支持关闭与调用生命周期。整组审后枚举到四条同步 workspace handler 与零同步依赖。Starlette FileResponse 分步借用相同 AnyIO 工位，Health 及 Fleet 为异步，gzip 大块另有自己的 limiter。作用域及借还屏障见整组返修。
- **C，存储**。真实 `read_image_uses_generation_bound_s2_file_store` 同 SID 16 个独立正文触发 `storage/session.rs::at` 的 `SESSION_ADMITTED=8` 与 `lane.queue.try_acquire_owned`，`Capability::run` 从 `write_media` 到该路径。应移除未授权队列拒绝，保留 `lane.order`、会话代际以及媒体 ID 同字节幂等。PY 上传文件 `store/file.py::write_file` 用 `_file_lock` 确保同名命名和归档冲突，Rust 可按相同文件身份和归档不变量锁定。原测试仍严格要求 16 个结果与媒体全量核对，不能以恢复 ReadImage 限流绕过。
- **C，Agent/工具输出**。后续 `ae4b18b6` 已改 `join_all`。用该 C 源与 D 前后版本组装实测，D 入场在五轮均保持模型顺序。D 现于首次调用中登记顺序，保证同批已解析的文件按入场次序进入对应路径锁，Todo 同 SID 原子更新也按入场次序执行。这一组装对照中，64 个 Todo 获得 32 项正确提示。整组 `5eca2f59` 已引入可逆序的 prepare，独立 entry 支树为 20/32。当前接线、确定性交错与原第 17 项证据按各自版本见整组返修。`agent/spill.rs` 截断只用于持久化和模型，C 仍需核实存储摘要、spill `WRITERS=32`、`Jobs` 预算和 closure 所有权。
- **跨域默认 CPython 执行器**。`tools/builtin/glob.py`、`gateway/routes/session.py::upload_session_file` 等通过 `asyncio.to_thread` 共用每事件循环默认的 `ThreadPoolExecutor`。冻结 Python 3.12.13 `concurrent/futures/thread.py` 用 `min(32,(os.cpu_count() or 1)+4)`，上队列等待，全局共享对象包括会话查询、后台、context 与 memory trace。本域删除各自 4 工位，没有以多个代理池替代。需要根接线才能复刻共享，不可为所有 Rust IO 另设统一预算。
- **D-fleet 与 SDK HTTP**。冻结 httpx 0.29 `_config.py` 默认 100 活跃连接、20 keepalive。SDK `wing_sdk/host.py` 生效是每 `ToolHost._register_tools` 的短命 client，仅一个 POST。`wing_sdk/http_client.py::GatewayClient` 是持久客户端，`timeout=60` 只限定调用方 client，不是 Gateway 连接额度。Fleet Python `_PROXY_LIMITS` 显式复用 100/20，每 host 当前 SSH generation 独立，`timeout=httpx.Timeout(None, connect=host.timeout)` 的 pool 等候无时限，健康探测另有 client。Rust `config/fleet/{supervisor,http}.rs` 的 per-host 100 try-acquire 立即 503 与该池语义不同，全局 512 和 Fleet WS 工位无此依据。D-tools 不写该树。
- **权限边界待决**。已去除 Bash 4096 字节正则源串和 64 KiB 字面 lookaround 输入门槛。保留现有匹配语法和保守许可路径。256 KiB 编译预算仍改变可用性，regex 1.13.2 的 `RegexBuilder` 仅接受 `usize`，省略设置得到另一项 10 MiB 拒绝。需有权改 Cargo 的接线者使用已有锁定 `regex-automata` 的底层 `nfa_size_limit(None)`，并回归现有权限匹配。见下文实证。

## 独立审查处置

唯一 Reviewer `〔会话标识〕`，审查提交 `3927f32e17c515a44c0c273a2d2e658b7db3bbd7`。报告 [review.md](review.md)，结论需返修，已收到整支静息 done。

| 审查项 | 处置与证据 |
|---|---|
| B1 Bash 已读正文在 deadline 被取消 | 分开 pipe read grace 与调用取消。已经接收的 UTF-8 输入继续等待真实 spill 写结果，已排空 EOF 仍能确认，取消/关机沿调用 token 回收。测试在进程结束后跨旧期限持有四种 spill 操作。真实 HTTP/WS 探针拦下工具输出文件的实际写入。PY 和最终 R1 都保留并读回 100,001 字节，审查版本文件为零且先发出取消后的工具结果。见 `logs/{py,review}-slow-spill.log`、`logs/postreview-wire.log` |
| B2 C/D 同目标有序提交 | D 已修并与 C `ae4b18b6` 实测。`logs/final-order-trace.log` 对同一次批次记录了入场、解析、排队与取锁。修前 C+D 五轮有三轮逆序，修后零轮。真实同文件名及符号链接混合 Write/Edit 五轮通过，原子写及 Diff 保持同一源序。独立文件在 FIFO 写入仍被持住时完成，实际中断回执和部分数据对账见后文 |
| B3 B 入站和请求体边界 | 最终 ELF 突发证据 132 条 WS 队列失败，平滑确认 297 条成功，`remote_global_burst` 输出 `successes`、`capacity_failures` 和 `ws_input_queue_full` 分开计数。B 30 秒 body idle 有源码证据，公开探针未动态跨 90/30 秒 |
| B4 C 图片存储和批次 | 原真实 16 项同 SID 用例单一失败，保留 16 个结果成功和内容比对。Reviewer 真网关证明第 17 项需要等待已有项完成，接线见上 |
| B5 组合根共享池 | 继续保留 Read 的 4 工位与工作区 AnyIO 对应的 40 个同步工位。共享跨类别的准确作用域交组合根，未证明跨类别饱和 |
| S Grep 整数边界 | 接受 `2^63`、`2^64-1`，负数和布尔保持 PY 语义。三端实测见 `logs/*-review-inputs.log`。超出 serde 可解码整数的保真仍属 Provider 边界 |
| S Bash safe regex | 对已证明等价的纯字面移除 4096 字节限，覆盖同样长的许可与拒绝。regex 实现权限差异仍列待决 |
| S 大 Grep 格式化 | 按行格式化及合并移入已跟踪 blocking 工作。在逐行整理与交结果前查取消，保留完整字节和原行数。保留 9 MiB 及 50,001 行的工具回归 |
| S 不弱化旧阈值 | 真 FIFO 达到可见写入后持住 1.25 秒再取消，保留 inode、实收字节与 UTF-8 尾。真实 40 MiB Edit 结果核对文件与四个窗口。Ask 每个已入 waiter 有测试期限。挂起注册使用完整 `Tools::routes`，验证外层 tracker 也收口。额外真实上传提供 2 MiB 不完整 body，观察到暂存 inode fd，断连后 fd 消失且目标 404，见 `logs/{py,r0,r1}-staging.log` |
| N Burst 记录 | 已打印历史总条数、成功正文数、旧工具 quota 失败及 B 入站失败，样本不能把历史条数当成功数。见 `logs/postreview-wire.log` |

审后构建、fmt、Clippy、diff 和注释检查通过。普通工具测试 **161 通过、1 失败**，唯一失败是 C `storage queue is full`。最终命令与原件目录由 postreview-checks.log（`logs/postreview-checks.log`） 给出，审前与早期失败日志也保留。

审后插桩覆盖率 **5,420/5,700，95.09%**。插桩工具测试仍仅失败于 C 的同 SID 存储额度。覆盖命令与原件以 postreview-coverage.log（`logs/postreview-coverage.log`） 为准。

## B2 后续复验

D 的 `Builtin::invoke` 在任何子任务启动前登记 file 的 `(session_id, request_id)` 次序与 Todo 的 session 次序。目录解析仍并行在阻塞线程执行。file 先等待当前批次的未识别目标按序登记到路径锁，在第一次 poll 路径锁以后立即释放批次登记权。取得路径锁后的读取快照、原子发布和 Diff 事实确认仍在同一所有权中。已经确认不同目标的调用无需等待其它目标完成。取消可释放排队项，即使其只读解析尚未返回，关停仍跟踪该阻塞任务。悬空叶符号链接可先识别锁键，父目录存在性仍在取得锁后复查。

| 实证 | 结果 |
|---|---|
| C `ae4b18b6` 与 D 修前组装 | 五轮 D 入场均 `0…7`，取锁三轮乱序。例如首轮 `0,1,2,6,3,7,4,5`。这次无需跨区传参数即可修复 D 所造成的逆序 |
| C `ae4b18b6` 与 D 修后组装 | 五轮排序全通过。最终样本四轮解析乱序，五轮均按 `0…7` 注册锁、取锁、发布内容并落盘最终 `7` |
| 未插入日志的最终 D、C+D 组装、PY | 各自五轮真实别名 Write 均按序，五轮混合 Write/Edit 均按序。混合用例开头创建目标父目录，后续交替走悬空叶别名。每轮核对每项 success、完整 Diff 链、最终磁盘和别名 inode 类型。各端同批 64 条 Todo 消息，32 项 pending→completed 提示均按索引 |
| 独立目标和取消，最终 D 与 C+D | 真实 API 观察 FIFO 先写入且仍阻塞时，独立文件的事实与成功回执先返回并可读。完成路径实收 131,078 字节，先写的 131,072 字节与排队别名的 6 字节连续准确。中断路径实收 65,536 字节，与部分写入事实和持久结果逐字节相符，排队别名无事实也无字节，独立文件保持已提交 |
| 大白名单，PY、旧 D、最终 D | 4106 字节模式与 65,546 字节 lookaround 输入，PY 和最终 D 自动通过，旧 D 进入人工确认。邻近未匹配命令均要求确认。现有解析语法与审批流程保留 |
| 正则编译待决，`^printf yes(?:[xy]{500000})?$` 对 `printf yes` | PY `re.search` 命中。现行 builder 返回 `CompiledTooBig(262144)` 并进入人工确认，删除自设调用再用原 builder 默认仍产出 `CompiledTooBig(10485760)`。同已安装 `regex-automata` 以 `nfa_size_limit(None)` 编译后命中正例并拒绝 `printf no`。没有以更高大小值掩盖此项 |

逐阶段原件 锁序（`logs/final-order-trace.log`）、C+D 修前（`logs/join-before-wire.log`）、最终 D（`logs/order-final-final-wire.log`）、最终 C+D（`logs/join-after-final-wire.log`）、PY（`logs/order-python-wire.log`）、正则引擎（`logs/order-regex-engine.log`）。每份协议日志首行记录隔离网关原始日志位置。`verification/assembly.sh` 只在本材料子目录以 `git archive` 组装固定的 C/D 源并添加取证日志。最终 D ELF `cd7eadb79f412821b901e24b1c00673fc60b0a8dddc702117bab179456642935`，C+D 取证 ELF `55013030a0f692980858b68e4c6d69f2c2a326d4ddb0585d2c228868d6f470f2`。

最后门禁 order-checks.log（`logs/order-checks.log`） 含命令和普通工具测试 **166 通过、1 失败**。唯一失败仍为 C storage 单 SID 容量，当前 R1 沿用独占域的 Rust R0 其他模块。order-coverage.log（`logs/order-coverage.log`） 为 **5,490/5,770，95.15%**，插桩测试同一 C 失败。build、fmt、Clippy、diff 和注释预算通过。该轮只验证 C `ae4b18b6` 与 D 入场后的同目标次序。整组异步准备与 B WS、C 存储继续等待接线。既有唯一审查报告保留原结论，本轮未再次派审。
