> 来源 `T/D/global/provider/global-disposition.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 架 B2 第一条 · 设置及资源 I/O

交付 `8019ac1affc8c8d1ad079a0e8b85b6707dfaf9f0`，冻结入场 `44562e4b166291e3ea8d2415332e04e8a989cde8`。范围为 `config/` 的非 Fleet 部分。双审中的其余共享执行器条目各由原归属交付。

| 原编号与阶段 | 锁定 Python 依据及实测 | 冻结和 R0 | 返修处置 |
| --- | --- | --- | --- |
| 架 B2 第一条 · 设置读取、掩码和资源预览 | `gateway/routes/settings.py::settings_get/settings_status` 同步调用 `read_document` 和投影；`gateway/routes/system.py::resolve_agent` 同步运行模板和 skill 读取。真默认执行器 20 个物理 holder 加待入见证时，设置 `open`、`SKILL.md` `open` 在闸内进出，读回正确指纹、密钥掩码和技能名 | 512 个实 Tokio holder、额外闭包待入后，真实配置派发进入默认队列。文件闸保持关闭，释放后 HTTP 才应答。R0 源码另有配置 I/O 四工位和保存八条准入；这些旧产品额度从入场已经去掉 | 配置 `work` 复用 `platform::blocking::spawn`，在同一状态读栅栏下登记 `TaskTracker`，启动后的物理闭包继续持有令牌。独立读取、解析和资源内容在默认池满时成功。原已开始读取取消与 shutdown 回归通过。 设置读（`logs/bound-fixed-config-read/wire.jsonl`） · 技能（`logs/bound-fixed-config-skill/wire.jsonl`） |
| 架 B2 第一条 · 保存持锁、备份、原子替换、重载 | `runtime.py::apply_settings` 在第一次相关 `await` 前读取指纹、保留密钥、验证、写 `.bak`、原子替换主文件并重取指纹。`system.py::reload_system` 先同步配置读和模板安装。关闭 Fleet 的等输入仍使用正常公开路由 | 冻结版公开保存在 `SetRequest::decode` 的配置提交上已排队；公开 reload 拿到了事务并把磁盘读交给同一队列。R0 保存解码后取得事务，将实际保存提交到默认队列。三者都以相同输入验证物理文件阶段 | 事务仍由 `serial` 所有，磁盘工作和指纹复核改走原生派发，已取得写事务的独立任务等实际结果。保留原 `.bak` 和主文件切点检查、逐版本字节、确认后可见、失败处理和 `settlement` 的提交顺位。旧指纹 409、无效文档 200/`ok:false`、实际 EACCES 500；拒绝前后主文件及备份字节一致。 冻结保存（`logs/bound-frozen-config-save/wire.jsonl`） · R0 保存（`logs/bound-r0-config-save/wire.jsonl`） · 返修重载（`logs/bound-fixed-config-reload/wire.jsonl`） |
| 架 B2 第一条 · 默认 Fleet discovery | `config/models.py::FleetConfig.enabled` 默认 true。`gateway/fleet/supervisor.py::reconcile` 用 `asyncio.to_thread(discover_hosts, …)`，闸内仅提交，闸后实际进入。设置备份和主文件替换已完成时，默认 Fleet 仍让真实 HTTP 回执等待 | 冻结和 R0 的读盘或解码更早排队，首个物理切点还未到 Fleet；解除后完整回执 | 返修把真实配置 I/O 提前至闸内。使用实际默认 Fleet 时，发现任务仍在 Tokio 默认队列等候，闸后进入。此处归 Fleet 原实现。 默认 Fleet PY（`logs/bound-python-config-fleet-save/wire.jsonl`） · 默认 Fleet 修后（`logs/bound-fixed-config-fleet-save/wire.jsonl`） |
| 架 B2 末段 · B 同步 WS 编码交接 | 锁定 PY 在事件循环同步编码入连接 FIFO。关闭 Fleet 的试样中，两条不同物理 WS 各收到真实 `settings_changed` 两代且顺序一致，两个 HTTP 收据指纹与事件值逐项相符 | 初始配置派发是冻结设置保存的实际首阻，放行后有原回执 | 修后同样 512+1 闸内已取得两代事件和两个 HTTP 回执。`wire.rs::event_frames` 的 Tokio `block_in_place` 会把替补 core 提交给默认 executor，调用者在本线程实际执行编码。此负载中未形成实际前置等待，证据范围为这两个广播及连接，较长同步编码的 core 可用性仍归 B。 双 WS 与 HTTP（`logs/bound-fixed-config-save/wire.jsonl`） |
| 架 B2 第一条 · 业务取消与退出 | 真实客户端取消发生在 `.bak` 的 `os.replace` 之前，SIGTERM 到达时主文件仍旧；放闸完成替换，进程回收，保存版本经另案重启复读 | 两个 Rust 对照在已开始保存且 HTTP 对端取消时仍等实际完成，原备份和新主文件可回读 | 同一物理闸内 Rust `/api/shutdown` 返回 200，已接写事务尚持有；释放后等待实际替换，进程退出无残留。独立重启同目录核实新指纹，两个 SID 和同 SID 后续请求都见正确系统提示。产品已有双代重叠、发布失败回执、已取消等待和归属回归继续通过。 断开与退出（`logs/bound-fixed-config-close/wire.jsonl`） · 同目录重启（`logs/bound-fixed-config-restart/wire.jsonl`） · 相关单测（`logs/delivery-tests.log`） |

原生线程启动失败与作业 panic 仍经同步结果回传，新增路径保留底层 `io::Error` 为错误来源。实际物理线程由现有执行器按需创建，发生真实 OS 线程资源不足时可见内部错误。此项公开实测覆盖真实文件系统权限失败，不把它当作线程创建失败覆盖。归档观察只使用进程内影子 socket 和真实系统文件调用，不进入产品。
