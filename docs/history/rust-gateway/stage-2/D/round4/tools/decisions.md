> 来源 `T/D/round4/tools/decisions.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第四轮增量决策

PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，本轮 `f495a9741d0b3d014ff2cf70bb71363299a9753e`。旧原件保留。 [C 原判据](../../../C/decisions.md) · [C 阶段二交接](../../../C/verify/handoff-01.md) · [D 前轮交付](../../handoff.md)

| 原项 | 对象及实际生存期 | 本轮处置 | 待决 |
| --- | --- | --- | --- |
| 正 S3、架 S1、D-tools-2 | `read.py::_scan_pool` 的 4 个专用扫描 worker。`files.rs` 取得同限 permit 后在原版又排全局 Tokio。| 用现有 native blocking 启动机制实际执行扫描。等待许可先选取消，物理开始前重查取消。取消运行中的调用可返回，其扫描 permit、FD 和 shutdown tracker 仍随闭包。只允许工作退出才放下一个。 | OS 线程创建失败仍可见。当前按需启动线程复用已有设施，4 是同时执行扫描的作用域。 |
| 正 S3、架 S1、D-tools-17 | `workspace.rs` 四条同步 handler 和 FileResponse open/seek/read/close，锁定 AnyIO 同一个默认 40。Starlette 大块 gzip 有独立 40，媒体 Response 是另一条路径。| 所有 workspace 原 permit 留在实际阻塞操作，流每块在传递前归还。去掉对共享 Tokio 队列的前置依赖，原 descriptor 重验、Range、close 与错误映射仍由本域负责。冒泡 gzip 走原 B 层。 | 分别记录 Python 分步借还与 Rust descriptor 一次打开、按段 seek+read 的实现区别。gzip 保留 B 原实现。 |
| 正 S3、架 S1、D-tools-22 | `glob.py` 的存在性探测与 subprocess 不经过默认池，rg 后 `_newest_first` 才用 `asyncio.to_thread`。本机 Python 3.12 默认 20 与 C 的会话列表/cache、最终上传等共享。 | Rust preflight、rg 启动和收组从公共 Tokio 排队解耦。Glob 后排序保留共享路径和真实等待。排序等待取消后停止排队交付，物理作业仍跟踪。 | 当前 Glob 实际仍是 Tokio 的共享队列，和 PY 默认池成员及归还语义还未对齐。不能为 D 私建一个 20 工位池。 |
| 正 S3、架 S1、D-tools-18/19/22 | Starlette 收完 `request.body()`，只有 FILE 最终 `runtime.upload_file` 用 `to_thread`。Media 校验和底层调用在其 async handler 同步段。Rust 上传 native staging 只持请求暂存所有权，文件提交到 C generation-bound capability。 | 暂存实际磁盘读写从公共队列脱离。保留早期声明长度预检、EOF 当前配置、原代际复验、断连、真实 ENOTDIR 和提交回执。Media 校验、打开和流式物理读取复用卸载机制。 | C 文件端口仍在其既有物理执行器内。Rust 在 Tokio 全满时可提交，PY 在自己的默认池满时最终写等待。根接线需把真实 C 末段、Glob 后排序、列表/cache 等按同一作用域接入，不能将等待放在暂存或把媒体算进该池。 |
| D-tools-8/21 与原 B2 | PY Write/Edit 和 ReadImage 默认段无 `to_thread` 挂起。`bash.py` 和 `rg.py` 用真正的 asyncio subprocess；进程树扫描、跨重启归属为 Rust 正确性实现。 | 文件目标识别和实际变更持有原批次顺位、路径别名锁和 Diff ACK。只替换物理执行出口。子进程启动的原 owner 仍管 pipes、真实等待和回收，句柄进入 Tokio 只用于注册异步子进程。进程检查及未发布 Bash spill 删除物理作业独立。 | C 排序和 B 协议未变。Provider 全链仍可能在工具入场前等待。跨域整体验收按原工具规模执行。 |

Host 注册投影、图片探测和打开、workspace NSS 都仍在 tracked blocking 作业中执行。WS 工具宿主每代连接、writer 与 pending RPC 归属使用原撮合和关停流程。B 保活、出站压缩、传输路径无需本域接线。运行中的物理 IO 有既有追踪，真实失败报告沿其原错误族。 锁定依赖与路由库存（`logs/py-inventory.log`）

原负例刚性保留。R0 workspace 8 持有时后继和 stat 均 503。入场的 40 等候行为成立，但 Read/Workspace 和上传均受 Tokio 饱和影响。候选闸前关闭和物理写读因果已按阶段单列。 [四端原始结论](handoff.md) · 复算（`logs/readout.json`）
