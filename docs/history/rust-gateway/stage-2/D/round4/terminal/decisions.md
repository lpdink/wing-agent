> 来源 `T/D/round4/terminal/decisions.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D terminal 第四轮决策

原执行 SID `〔会话标识〕`。入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，产品 `a56d0bc32f91ddc53583b9281fe806471e160ac6`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。[原逐项表](../../terminal/decisions.md) · [C 判据](../../../C/verify/handoff-01.md) · C 原池矩阵（`../../../C/verify/phase2/f52-matrix/wire.jsonl`） · 本轮复算（`logs/terminal-evidence.json`）

| 原编号 | PY 精确作用域与必要等待 | 入场实证与处置 |
|---|---|---|
| D-terminal-11、17、18 | `terminal/routes.py:110–140` 是 async handler。SID 工作目录解析后，`expanduser`、`absolute`、`is_dir` 在无挂起段完成。FastAPI 对 async handler 直接 await，仅 sync handler 走 Starlette/AnyIO。目录探测，无业务共享工位。 | 此前 R0 只有 8 个探测许可，原 NSS 对照在旧台账。入场已有取消和 tracker，但实际探测仍等 512 个共享 Tokio holders。现按作业启动原生线程，取消在探测入口复查，保留目录 OS 错误 400、worker 故障 500 和物理 drain。 |
| D-terminal-1、14、18 | `terminal/service.py:184–241` 满 8 时先清理，`_create_lock` 内重查并从 `Pty.spawn` 到发布，保留 closing 所占。`pty.py:29–52` 在所属 loop 做 `openpty`、FD/尺寸设置和 `create_subprocess_exec`。uvloop 0.23.0 `loop.pyx:2799–2869` 调 `UVProcessTransport.new`，`handles/process.pyx:72–153` 调 `uv_spawn`、读 preexec 错误管道。 | 观察闸位于 HTTP handler 的目录成功与 `create` 之间。池占满后放通，入场 startup 已提交、未到 `open_pair`。现该作业由终端原生线程运行，并仅为 `AsyncFd` 和 Tokio Child 注册进入同一 reactor。保留创建锁、8 个 PTY 和所有权，等待请求撤销不进入物理启动，已启动由原 owner 接收并清理。真实 exec ENOENT 仍 HTTP 400 `[Errno 2]`。 |
| D-terminal-4、8、18 | `terminal/service.py:145–170` 发送 `attached`，同步执行 `TerminalHistory.replay`，再发送二进制、刷新和推进实时流。`history.py` 8 MiB / 5000 行只约束保留历史。单终端有快照与后续输出的顺序。 | R0 附着曾有 4 个拼接许可。入场取消配额后仍等 Tokio，现快照仍按原 `Screen` 临界区固定，拼接在独立原生作业，发送、接替、输出、exit 沿原 viewer。断连后已开始的拼接由 shutdown 等到结算，panic 可见于 1011。 |
| D-terminal-6、8、14、20、21、25、26 | `pty.py:54–127` `add_reader/add_writer`、在途 shield 和单次实际写确认。`service.py:145–170` 输出先于 exit。Uvicorn 的接收批、Close、连接排空见原判据。 | PTY 实际读写、resize、replay/输出/exit 帧、协议维护、清理和回收算法仍走原入口。真实行进和旧流断言见台账。 |
| D-terminal-14、18，tools 交界 | Python explicit close 用 `pty.py:148–185` 的独立 `/bin/ps` 子进程再以同会话过滤，普通 shutdown 走 HUP grace 和 shell group。 | Linux 启动一个逃离会话的活父进程及留在原会话内的子进程。两版 Rust 在 `tools/process.rs::live_members` 已提交而未运行，HTTP close 未完成、stranded PID 仍存在。PY 默认池仍满时实际 census 已执行、HTTP close 完成且该 PID 已回收。放行后两版 Rust 关闭完成并清理原会话。`tools/process.rs` 由 tools 域处理。 |

按需原生作业直接承载目录、PTY startup 或 replay 拼接。它们各自维持原来的准入边界，TaskTracker 的 token 随物理闭包，从线程构造到闭包清理。线程启动失败由真实 `io::Error` 进入原 worker 故障报告。已有 viewer 断连时，尚未进入的拼接可跳过，已进入则仍被跟踪。各业务锁及许可基于状态正确性或锁定 PY 的 PTY 上限。实际 OS 线程数、内存与资源上限由操作系统决定。macOS PTY 本轮只保留编译条件，动态实证为 Linux。
