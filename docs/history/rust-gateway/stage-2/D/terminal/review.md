> 来源 `T/D/terminal/review.md`，原件第 1–82 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-terminal 独立正确性审查

**验收结论为阻塞。** 终端域有三项直接阻塞：shell 退出时截断已进入 PTY 的写块、对端 Close 越过当前输入消息、默认主目录查找仍受 Rust 依赖的固定 NSS 缓冲限制。JSON 深度和 WS 保活／关闭握手另有两项跨域验收阻塞，已定位到具体输入和接线。证据支持候选移除 viewer、replay、目录任务、全局输入和慢输出等旧终端配额。

审查范围 `a97bd697550c1f79ef5fb9ee933c834252755772..9bd341682dbd29f230a14079c9d8adfe4ced3f76`，生产变更 `64530af97be8ba9d30bdcb68cec9433e846d0b24`。PY 行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。验证设施 `95b4ef94a294809b273c404d6d458109423fe1dc`，工作目录干净。以下 `Rust terminal/` 指 `crates/wing-gateway/src/tools/terminal/`，`PY terminal/` 指 `libs/core/wing/gateway/terminal/`。Linux 为真网关实测，macOS 为源码核对。

## B 阻塞

### B1 · 已进入 PTY 的写块在 shell 退出时被截断

Rust `terminal/service.rs:917–922, 930–936, 949–963`。`pty.status()` 首次报退出时直接丢掉 `staged`。这一刻 `output_open` 可为真，慢 viewer 可让 master 保持打开，遗留进程仍能从原 slave 读完已进入的块。丢掉 `staged` 使消息尾部在任何实际 `write` 错误发生前消失。

同输入真 HTTP/WS 复验用 FIFO 同步。脚本先产生 7 MiB 历史，换成只读回放帧头的 viewer。持有 slave 的子进程先读到 64 KiB 输入的首字节并写入一段 live 输出，然后等待 FIFO。释放 shell 使它退出 7，`/api/terminal/list` 报退出后才释放子进程，期间客户端仍未读完 replay。PY 收到 **65,536 字节**，R1 收到 **18,944 字节**。两次均清理进程，R1 的具体前缀长度取决于内核缓冲。

PY `terminal/pty.py:83–124, 138–146` 在每块开始前检查退出。已安装的 `flush` 继续到块完成、真实写错误或 `close_master()`，独立于 `process.returncode`。`terminal/service.py:159–170` 在输出 pump 的回放、活输出和 EOF 后关闭 master。建议在已知退出时停止接收新块，现有块仍可在 master 存活且可写时推进，保留 EOF／EAGAIN 后正常关闭 master 的顺序。以同一 FIFO 场景验证块内容、`list` 可先见退出、replay→live→exit 和清理。

### B2 · 对端 Close 越过当前已交付的输入消息

Rust `terminal/viewer.rs:59–67, 94–97, 173–201` 和 `terminal/service.rs:1051–1069`。`receive_frames` 在 `viewer.input` 未完成时预读，遇到 Close 立即返回并丢掉写 future。此时当前消息可能还有数个未提交块。合法后续 resize 已改为延后处理，Close 仍能越过该消息。R0 同样存在。

同输入真 HTTP/WS 复验中，raw PTY 读到首字节并通过 WS 报 `input-staged`，随后等 FIFO。客户端发送一条 `A × 131072` 二进制消息，收到 `input-staged` 后发正常 Close，确认收到 1000，再打开 FIFO。PTY 程序在输出任何新字节前计数。PY 收到 **131,072 字节**，R0 和 R1 各收到 **65,536 字节**，全部是原字节的顺序前缀。没有 viewer 接棒或终端 close 参与这一交错。

PY `terminal/routes.py:198–221, 224–231` 在 await 当前 `terminal.input` 返回后才读应用层断开。Uvicorn SansIO `handle_close:371–387` 可先回协议 Close，并把断开排入应用队列。建议维持这一分界，让协议层正常回 Close，应用层等当前已交付消息结算再处理排在后面的断开。仍需保留接棒、终端显式 close、输出任务结束与全局停机各自的取消路径，以及接棒时只保留已 staged 块的规则。回归保留现有接棒用例，并分别覆盖正常 Close 和 TCP 断开，观察实际落到 PTY 的字节。

### B3 · `cwd` 缺省和 `~` 仍可被 NSS 缓冲上限拒绝

Rust `terminal/routes.rs:122–145` 经 `dirs` 7.0.0 进入 `dirs-sys` 0.5.0 `src/lib.rs:33–68`。`HOME` 缺失时，当前 UID 查找只调用一次 `getpwuid_r`。单位为单条 passwd 记录的 scratch 字节，默认来自 `_SC_GETPW_R_SIZE_MAX`，负值时取 512。`ERANGE` 与未找到都返回 `None`，终端 HTTP 映射为 400。候选已修 `~user` 的 `getpwnam_r`（`routes.rs:158–189`），固定设施的 NSS hook 也只拦该具名入口。

同输入实测采用独立 mount namespace 给 `/etc/passwd` 绑定临时普通文件，分别用正常记录启动真网关，给两个进程去掉 `HOME`。正常记录上 `cwd` 省略和 `cwd="~"` 均为 200。网关启动后把同 UID 的 GECOS 加长到 65,536 字节，保持有效 home 路径，系统 `_SC_GETPW_R_SIZE_MAX=1024`。PY 两案仍为 **200**，R1 两案为 **400** `could not determine home directory`。第一次直接用长记录启动时，R1 在开始监听前已退出，最终采用启动后改变同一 NSS 记录的方案测到终端路由。

PY `terminal/routes.py:124–131` 通过 `Path.home()` 或 `expanduser()` 到 CPython 3.12.13 `pathlib.py:1198–1202, 1398–1408`、`posixpath.py:270–295`，当前 UID 使用 `pwd.getpwuid(os.getuid())`，真 NSS 可返回长记录。建议在现有 offload 中覆盖当前 UID 的 `ERANGE` 增长路径，按实际无记录、真实 libc 错误或真实分配失败处理。保留 `~user` 的具名语义。默认主目录与网关启动处如共用相同依赖，终端修复与启动接线一起交接。

### B4 · JSON 深度差异实质拒绝 PY 接受的终端请求和 resize（B/D 接线）

Rust `terminal/routes.rs:267–297` 与 `terminal/viewer.rs:155–167` 使用 `serde_json` 1.0.154 `src/de.rs:63, 1371–1392`。128 是单个 JSON 文档的嵌套深度预算，耗尽时 HTTP 422，WS 静默当作 `Ignore`。该路径绕过了通用事件 WS 的解码入口。D-terminal-18 已记下静态差异。

同输入实测在有效 create 和有效 resize 各加一个未知字段。字段值为 150 层数组。HTTP create 为 PY **200**，R0/R1 **422**。WS 后续二进制命令实际 `stty size` 为 PY **37 101**，R0/R1 **24 80**。PY `terminal/routes.py:81–86, 110–142` 经 FastAPI 的 `request.json()` 到 CPython JSON，以 Pydantic 处理字段。WS `terminal/routes.py:232–243` 经 `json.loads` 后读取 resize 字段。PY 也有真实递归保护，150 层在可接受范围，HTTP 与 WS 两个证据均成立。

建议由共享 JSON 接线负责人和终端共同采用能够安全处理 PY 接受深度的解析路径，验证完整 JSON、现有字段校验和 PY 实际失败边界。终端 HTTP `document` 和 WS `next_input` 都需要接入。保留堆栈安全有据，保留当前 128 层产品拒绝仍需 PY 依据或授权。

### B5 · 终端 upgrade 缺少 PY 保活及 Close 应答阶段（B/D 接线）

Rust `terminal/routes.rs:229–236` 直接走 `UpgradeOwner` 和 `viewer::serve`，与通用 `/ws` 连接 driver 分离。`terminal/viewer.rs:59–97, 107–126` 无服务器 Ping，在发出 Close 后立即释放 socket。`platform/http.rs:512–516, 809–816` 在升级后跳过 HTTP 写空闲截止，不能用该截止解释终端行为。交接 D-terminal-19 正确列为待决。

同输入裸 WS 实测中，无数据、无 Pong 的 viewer 上，PY **19.999 s** 发 4 字节 Ping，**40.000 s** 发 `1011 keepalive ping timeout`。R1 到 **22.003 s** 仍无 Ping。另一个 viewer 上 HTTP 显式 close 终端，两版均发送 Close 1000。客户端故意不回 Close，PY **9.999 s** 后 TCP EOF，R1 **0.000 s** 即 EOF。长期无响应的旧 viewer 在 R1 也可能持续被 `reap` 豁免（`service.rs:998–1007`）。该分支与一个真正持续可响应的慢消费者不同。

PY `gateway/server.py:580–585` 的实际默认入口选 Uvicorn 0.55.0 的 `websockets_sansio_impl`（`auto.py:7–21`）。`config.py:206–209`、SansIO `:310–369, 439–440, 462–467, 516–528` 针对单连接在 accept 后约 20 秒 Ping，按匹配 Pong 等 20 秒，发出 Close 后每连接等对端最长 10 秒。发送 Close 前先等 `writable`，10 秒计时不能代替慢 socket 的发送等待。建议共享 WS 接线显式覆盖 `/ws/term`，区分协议控制帧、协议定时、应用输出和已经解除的 viewer/PTY 所有权。保留 stop 可取消的真实 flush，补测无 Pong、正常 Close 应答、迟延应答和慢 socket 停机。未测到永久不写的 TCP 会被 PY 立即回收，源码也没有这一保证。

## S 建议

### S1 · 对齐 PTY syscall 失败的归属，并覆盖真正的 errno 分支

Rust `terminal/process.rs:158–178` 的 redraw 使用 `tools/process.rs:427–438`，只消化 `ESRCH`。`io` 对 `TIOCSWINSZ` 和 redraw 的其余信号失败统一 `?`，随后整个终端移出 registry 并回收（`terminal/service.rs:465–490, 938–942`）。同时 `set_size` 在 ioctl 前更新公开尺寸，ACK 使用 `()`，等待方忽略 worker 丢失 ACK（`service.rs:802–807, 1031–1048`，`viewer.rs:72`）。例如前台组 `SIGWINCH` 返回 `EPERM` 时，PY `terminal/pty.py:126–136` 抑制 `tcgetpgrp`／`killpg` 的 `OSError`，普通 resize 的真实 ioctl 错误仍由 `terminal/service.py:137–139` 在更新尺寸前传播。其 pump 错误由 `service.py:145–174` 记录，路由只清 viewer（`routes.py:198–221`）。建议先把可忽略的 redraw 失败与真实 ioctl 失败分开，再让 ioctl 结果准确决定对应尺寸的发布和 viewer 状态。信号错误的触发是源码推导，本轮没有制造 `EPERM` 注入作为实证。

候选针对 PTY 写 `EIO` 停止整条输入消息有 PY 依据（`pty.py:89–98`）。插桩明细 `coverage-lines.txt` 中 Rust `service.rs:957–959` 为零执行。现有真实错误证据对应的是 shell `execve` 失败及槽位归还、NSS 失败和协议错误。建议为写 `EIO`、非 EIO 的 write/ioctl 失败及后续 viewer 可见行为补独立场景。现有 cleanup gate 和 panic 钩子检验 owner 恢复，不能替代 syscall 断言。

### S2 · 增加退出后仍背压的同输入证据和独立回放持有证据

`terminal/tests.rs:961–1008, 1125–1145, 1805–1890` 分别证明四个阻塞拼接时第 5 个可接棒、shell 已退出但背景进程持 slave 时仍发 exit、viewer 接棒时旧已 staged 块先于新输入。现有场景未把 shell 退出、慢 replay、已 staged 输入合在一个交错内，也未验证对端 Close 的应用顺序。`verification/probe.py:269–306` 把 33 个 socket 暂留在同一终端的回放帧头。进入第 33 个升级及健康替换者的完整业务已证实。这与 4 个阻塞拼接的屏障是两条独立证据。建议保留两者并加入 B1/B2 的真实输入记录。PY 参考分别是 `terminal/service.py:145–170` 的 pump 顺序和 `terminal/pty.py:83–124` 的在途写所有权。

### S3 · 共享 transport 与阻塞执行仍需集成证据

- `platform/http.rs:46, 61–70, 180–195, 211–229, 541–617` 同样覆盖 `/api/terminal/*` 和 `/ws/term`。默认 512 普通连接、16 reserve socket、480 活动 data 请求，满载可停 accept、等晋升、503 或回收 HTTP idle socket。HTTP headers/body/write 的 30 秒进度截止也在 B 的入口。已升级 socket 绕开 HTTP write 截止，但仍持有 `WritingSocket._lifetime` 的连接 permit，直到 socket/upgrade 释放。PY `gateway/server.py:580–585` 使用 `uvicorn.run` 默认 `limit_concurrency=None`，HTTP `timeout_keep_alive=5` 属已完成请求后的空闲阶段，入站 body 的 64 KiB flow-control 高水位是暂停读取直到消费。B 应覆盖终端路由穿越共享旧上限后的真实业务和独立终端进度，并单独核对 PY 的 HTTP/WS 握手解析范围。当前 33 个升级证据仅跨终端旧上限。
- `main.rs:58` 的 Tokio 1.54.1 `runtime/builder.rs:324` 缺省 512 个 blocking threads，作用域为共享 runtime，不单给终端拒绝。满载时 `probe_directory`、replay、startup 与其他阻塞任务共享排队。PY 目录查验和 history 拼接在各自的事件循环无挂起段中执行，未见同作用域的 512 工位策略。保持 blocking offload，跨域核对共享队列能否被挂起任务长期遮蔽及接线处置。现有 8/9 和 4/5 屏障没到共享边界，未把 512 认定为 PY 对齐。
- `terminal/routes.rs:81–101` 只在显式 `session_id` 时进入 `SessionAccess::resources`。C 的 `session/owner/mod.rs:1639–1663, 1785–1792` 冷路径先 resolve，再取得 files 和 metadata。PY `terminal/routes.py:116–123` 只走 `session/manager.py:1639–1649` 的 workspace 查询。请在 C 的收口验证冷会话显式 `cwd`、隐式 workspace 和真实读取失败，避免把与 workspace 无关的取文件/排队条件叠加到终端创建。此提交未改该调用。

## N 细节与保留依据

- **8 个 PTY 与 create 串行。** `terminal/service.rs:300–375, 400–439, 514–532` 的对象是单网关的 PTY 生命周期，单位为 PTY。PY `terminal/service.py:184–218, 259–284` 对 live＋closing 限 8，达到上限先 reap，在 `_create_lock` 内复查，锁跨 `Pty.spawn` 到发布。仍满返回 HTTP 409。7 个 live 时两个 create 并发，首个真实 exec 失败不占槽，后一个仍能启动。Rust 在同一创建临界区保留首个未发布启动的 permit，其他启动不能在首个结果前通过。许可到 cleanup 成功才归还。`tasks` 注册与关闭在同一 registry 锁下，防止 stop 线程观察已 drain 后还有新任务注册。取消 HTTP owner 已在启动期间测试，Python shutdown 的等创建锁与 Rust 的 tracked owner 清理路径分别有源码依据。
- **唯一 viewer、reap 和 output 读权。** `service.rs:162–174, 290–297, 588–627, 754–799, 827–870, 985–1019` 的 registry→screen 锁序保护 attach、close/reap、当前 lease、历史快照和后续 read 的提交边界。删掉身份检查会让晚到的旧 `drop` 摘掉替换者。删掉快照与 read/append 共用的边界会让 chunk 落在 replay/live 缝隙或重发。PY `terminal/service.py:90–124, 141–170, 227–257` 先取消并等待旧 pump 后换 viewer，在无 await 的区间 append，然后只在该 socket 当前发送完成后再读，reap 各项间会挂起且对每个候选复查。Rust 每 viewer ready 确认、单出口顺序和相邻锁粒度有上述依据。`Output` 虽使用 unbounded channel，单 viewer 的 Data 只在 ready 时投递，ready 由该 viewer 写完后恢复。退出前读取终止于真实 EOF/EAGAIN，历史作为单终端 8 MiB／5000 行滚动并保留标记，PY `terminal/history.py:6–11, 24–68` 同对象、单位和行为。
- **写块和 resize。** `service.rs:726–749, 949–963, 1031–1070` 的 64 KiB staged 粒度及等待 ACK 保护同一 PTY 的字节顺序和已接手块的存活。PY `terminal/pty.py:16, 83–124` 每 PTY 一次 `_stage_input`，屏蔽调用方取消并等待前块。满时按内核 writable 恢复。Rust 跨终端无共享写预算。`Resize` 的 FIFO 与 ACK 防止同一 viewer 下一条输入越过该次 ioctl，PY `terminal/routes.py:224–243` 与 `pty.py:126–136` 在 resize 返回前不取下一条。`mpsc(1)` 是同一个协作入口的交接槽。仍需处理 B1/B2 的阶段差异。
- **保留的协议及回收值。** `terminal/routes.rs:229–255` 的 16 MiB 入站消息与帧边界按无压缩的入站消息核对。PY Uvicorn `config.py:206` 和 websockets 17.4 `protocol.py` 逐帧按剩余的消息空间解析，满载是消息超限 1009，作用域为每条入站消息，和出站 replay 或全网关队列无关。维度 1–500 属 PY `terminal/routes.py:36–37, 239–255` 的校验。每终端无人附着 30 分钟、退出无人看时可收，周期与首轮 60 秒，见 PY `terminal/service.py:20–25, 220–257`、`background/terminal_reap.py:18–44`。PID／FD owner 和信号身份守卫防止迟到的清理误杀复用的 PID，保留实际 cleanup 失败的可见性。
- **记录校正。** D-terminal-18 的依赖精确版本据候选 `Cargo.lock` 为 `tokio 1.54.1`、`serde_json 1.0.154`。早期 `r1-test-ns.log` 有一次慢 viewer marker `Elapsed(())`（33/34）。最终真实黑盒和常规、插桩各自通过。失败日志没有给出具体 marker，不能从它推定根因。

## 验证与结果

- 审查人执行 `git rev-parse HEAD`、`git status --short --branch`、`git diff --name-only a97bd697550c1f79ef5fb9ee933c834252755772..9bd341682dbd29f230a14079c9d8adfe4ced3f76`、同范围 `git diff --check`。HEAD 正确，工作树干净，八个改动文件均在 `tools/terminal/`，diff 检查退出 0。`git -C <材料>/verification rev-parse HEAD` 和 status 核对冻结设施。`sha256sum <材料>/wing-gateway-r1` 为 `7b27979d46aefa41c15c53d6f4fe6740b70c896db9f0d5cb6857234117899378`，与 `r1-build-and-live.log` 一致。
- 已有 `cargo build --locked --bin wing-gateway` 通过。`verification/rust-checks.sh tests verified-tests <产品树>` 对应 `logs/r1-tests-verified.log` 最终 **38 通过**，`verification/rust-checks.sh coverage verified-coverage <产品树>` 同过滤器 **38 通过**，Linux 终端生产源码**行**覆盖率 **90.13%（1570/1742）**，region **84.30%**，未收集 branch coverage。`logs/r0-test-ns.log` 为 R0 **35 通过**。已有 clippy `--locked -p wing-gateway --all-targets -- -D warnings` 完成，有三条既有 manifest unused dependency 提示。fmt `--all -- --check` 退出 0，注释门禁 0 违规。此轮核读日志，未自行重编译。
- 冻结设施 `verification/run.sh {py,r0,r1} final-<variant> shape upgrades input-volume paused-output input-stall`，Rust 两版另跑 `directory`，对应 `logs/blackbox-final-{py,r0}.log`、`logs/r1-build-and-live.log`。82,053 字节 HTTP body 为 PY/R1 200、R0 413。8 个 live 时三版第 9 个为 409，真实 exec 失败为 400。第 33 个升级为 PY/R1 101、R0 503。5×16 MiB 为 PY/R1 五份完整 SHA、R0 三份和两次拒绝。慢输出 PY/R1 收到 12 MiB 和 exit 7 且另一终端先有业务进度，R0 1013。输入停顿 PY/R1 在 5.75 s 后解闸并校验全帧、R0 约 5 s 1013。NSS 八个工作已进 FIFO 后，第九个 R1 200、R0 503，具名用户请求 2 MiB scratch 为 R1 200、R0 400。原始 gateway 日志另在 `runs/final-{py,r0,r1}/<scenario>/gateway.log`。PY 的目录并发部分是源码核对，冻结目录探针没有跑 PY。
- 补充黑盒的启动命令为 `unshare -Urmpnf --mount-proc --kill-child`，namespace 内 `ip link set lo up`、清编排变量，以 `<材料>/baseline/py-src/.venv/bin/python -B -u -` 执行内联驱动，只读加载 `verification/probe.py` 的 `Gateway`、WS 与 raw 帧助手。B1 使用 `Frame(Opcode.BINARY, b'A' * 65536).serialize(mask=True)`、三类 FIFO 屏障和 `/api/terminal/list`。B2 使用 `ws.send(b'A' * 131072)`、`read_until(input-staged)`、`ws.close(1000)` 再解读端 FIFO。B3 在 mount namespace 内 `mount --bind "$临时目录/passwd" /etc/passwd`，先正常记录启动、再改同 inode 的 UID 0 记录并 POST 两种 create。B4 在有效请求追加 `"extra":` 加 150 层方括号，随后二进制 shell 命令 `stty size`。B5 用 raw TCP 禁止自动 Pong 和 Close 应答，分别测空闲连接和 HTTP close 后的帧/EOF。各完成场景的 Gateway 清理报告 `unreaped: []`，测试进程及临时隔离目录均已清理。逐项观测值见 B1–B5。

**置信度。** 对 Linux 直接阻塞及两处已测接线差异为高。对 syscall 错误分流和共享池边界的静态判断为中高，缺少对应真实 errno 与共享满载实测。macOS 的 PTY 行为、B/C 集成结果和共享 JSON 安全边界仍待验证。
