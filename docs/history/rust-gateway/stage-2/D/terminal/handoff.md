> 来源 `T/D/terminal/handoff.md`，原件第 1–56 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-terminal 整组返修交接

整组已审基线 `b601787adb3258bf5029fb66f7e43a089d69e12d` 上新增终端提交 `09aa4f149494516962d22e707a8a32e091143333`，本域冻结设施 `5072b7ceec40b48c9cd9fcfbe8049464db3755ae`。B4 同批 Pong/Close 与停机排空的完整处置和复验见 `group-fixes.md`。B `e212f165` 的 `UpgradeOwner` 接口足够，合流时只需采用既有无额外 grace 的 tracker 排空实现，无需新增接线。D 基线旧 grace 会影响极慢连接的网关退出状态，合流后跨旧 deadline 验收。

# 前轮终端资源与传输交接

当前交付 HEAD `4fbc8eb3ab816ffc3859f06cac86eec32047c97c`，前轮本域交付 `53e78797252fc0da72cf24a418dc08c7be767890`。起点 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。产品改动均在 `crates/wing-gateway/src/tools/terminal/`，本轮冻结验证设施独立 SHA `4ba5787818bf50a9072c1bac5cde520109cbef7a`。

移除终端路由的 32 viewer、4 replay、8 directory 作业、普通 63 MiB 加交互 1 MiB 输入、4 MiB viewer 出站排队、64 KiB HTTP body、1 MiB NSS scratch、五秒输入/出站拒绝和 exit 前最多 128 读的截断。恢复逐 PTY socket 反压、已接手写块的取消顺序和回放后的重绘。保留 PY 的 8 个 PTY 槽位、一个 PTY 只由当前 viewer 交互、16 MiB 入站 WS 消息、64 KiB PTY 分块、8 MiB/5000 行历史和 30 分钟/60 秒回收。

## 复验入口

- `verification/run.sh py final-py shape upgrades input-volume paused-output input-stall`，日志 `logs/blackbox-final-py.log`。
- `verification/run.sh r0 final-r0 shape upgrades input-volume paused-output input-stall directory`，日志 `logs/blackbox-final-r0.log`。
- `verification/run.sh r1 final-r1 shape upgrades directory input-volume paused-output input-stall`，随 `cargo build --locked --bin wing-gateway` 的二进制摘要一起写到 `logs/r1-build-and-live.log`。
- `verification/rust-checks.sh tests delivered-tests <产品树>`，交付 SHA 常规测试 38 项通过。R0 同过滤器 35 项通过，见 `logs/r0-test-ns.log`。
- `verification/rust-checks.sh coverage delivered-coverage <产品树>` 插桩测试 38 项通过，单测行覆盖 89.37%。`verification/live-coverage.sh delivered-combined <产品树> delivered-coverage` 合并十项真实生产路径后，LLVM 23.1.5 Linux 终端生产源码行覆盖 90.43%（1625/1797），region 84.56%。覆盖汇总 `runs/delivered-combined/coverage.txt`。
- `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`git diff HEAD^ HEAD --check`、注释门禁均保留命令日志。Clippy 的 Cargo manifest 项 `image`、`tracing-appender`、`walkdir` 为现有 unused dependency 提示。
- 用独立 PID/net/mount/user namespace、loopback、HOME/WING_HOME/TMPDIR/session 路径，清除测试进程的编排身份，保留 gateway 原始 stdout/stderr 与断点运行日志。早期探针调试结果保存在 `logs/blackbox-first-*`、`logs/blackbox-{py,r0,r1}.log`。最终结果用上面 `delivered` 标签的日志。目录 NSS hook 只作用于同一隔离探针的子进程，不进入产品。

## 独立审查和逐项处置

Reviewer `〔会话标识〕` 已静息，一轮正确性审查，审查候选被判定阻塞。报告 `review.md`，派发及整支静息收口见台账。按报告修复后自验，没有重审。

| 审查项 | 处置 | 证据 |
| --- | --- | --- |
| B1 | shell 退出立即解除未开始的输入接收，已开始的 64 KiB 可以继续向仍有读端的 master 推进，直到完成、真实写错或 master 随输出 EOF 关闭。 | 慢回放用 FIFO 控制，已确认 list 报 exit 7 后再释放读端。旧候选记 18,944 字节，PY/修复后完整 65,536 字节先落盘，再按回放、live、exit 顺序观察。 |
| B2 | 当前已接收输入先结算，再交给应用层 peer disconnect，保留协议层正常 Close 应答和终端显式取消、接替、stop 的边界。 | 正常 Close 在线收到 1000 后才解闸；另做 TCP abort。审查候选两案均未完成整个消息，PY 和修复版均完整落盘 131,072 字节。 |
| B3 | 终端的默认主目录和 `~` 改用支持 `ERANGE` 扩展的当前 UID 查询，并与 `~user` 共用原生查找。 | 独立 mount namespace 中无 HOME，已启动网关面对同记录的 65,536 字节 GECOS，旧候选两案 400，PY/R1 两案 200 且 cwd 正确。 |
| B4 | 终端 HTTP create/close 与 WS resize 在本域采用 RawValue 模式。保留 JSON 语法、已知字段的类型校验、后出现的重复键。 | 真网关 300 层未知字段，旧候选 HTTP 422、`stty size` 为 24×80，PY 与 R1 HTTP 200、`stty size` 为 37×101。Linux 单测另验证 4096 层未知字段不会栈溢出。CPython 的极深内置递归保护依调用栈而变；终端 Rust 按语法迭代处理，没有另设数值限制。 |
| B5 | 终端独立 upgrade 恢复 Uvicorn SansIO 20 秒 Ping、匹配 Pong 后继续、20 秒无匹配则 1011、正常发出 Close 后等应答至 10 秒、停机结束握手及可写 socket 发 1012。 | 原始 socket 真网关测到旧候选 21 秒内无 Ping、Close 立即 EOF，PY/R1 对应 20 秒与约 10 秒。匹配、错及缺失 Pong、慢回放、带活动 PTY 的 peer Close 和超时，以及延迟 app Close 和停机均单独复验。 |
| S1 | 把真实 resize/write 错隔离到相应 viewer，同时有可见错误。仅已成功应用的 resize 发布尺寸，后续输入等 ACK。回放后的重绘采用当时最新已应用尺寸，抑制 redraw 的 signal 错。 | 隔离真实 PTY 上以 syscall 注入验证 EIO 停止整帧但后续输入可用，EPERM write 关闭该 viewer，EIO ioctl 不更改尺寸也不销毁 PTY，SIGWINCH EPERM 下仍能回放与交互。另有自然 exec ENOENT 和进程回收。 |
| S2 | 保留四个真实回放任务阻塞和 33 个握手的独立证据，补 B1/B2 FIFO 场景。 | 新 `replay` 测试还在回放门关闭时用 HTTP list 确认可接受 resize，解闸后同终端 `stty size` 保持该值。 |
| S3 | 属 B/C 的共享满载验证和冷 session 接线已定位。 | 终端自有 32/4/8 等阈的测试覆盖已经完成，共享入口和 runtime 的超旧值需要集成树复验。 |

复验命令 `verification/run-review-probe.sh {py,reviewed,r1} <fresh-label> staged-at-exit disconnect-input default-home`。`r1` 可追加 `pty-errors`。`reviewed` 明确绑定未返修的被审二进制，避免把正向结果写进反向基线。最终 build、clippy、原 6 项真网关与审后 4 项真网关见 `logs/delivered-build-live-clippy.log`，常规测试见 `logs/delivered-tests.log`，常规插桩加真实 gateway 的生产覆盖见 `logs/delivered-combined.log` 与 `runs/delivered-combined/coverage.txt`。审查者的 B4/B5 实测方法与原始观测值见 `review.md`。

## 跨域和待决

- 无需变更 `tools::routes`、`Tools::terminals`、`Terminals` 公开接线或 Cargo。本提交只与 D 的其他工具 owner 共享普通停机 tracker。B 的 `platform/http` 连接、活动请求与通用 timeout 会叠加至 `/api/terminal/*` 和 `/ws/term`，由 B 统一核对其资源规则。
- C 的 `SessionAccess::resources` 仍供 `session_id` 存在性和 workspace 获取，只有明确提供 session_id 才命中。安装路径＋会话 ID 校验及 auth middleware 沿用既有接口。
- `/ws/term` 用本域 `routes.rs` 与 `wire.rs`，与通用 `/ws` driver 入口分离。先前完全背压立即放弃回放的差异已由整组 B4 返修。恢复读取后写完已接纳回放、发 1012 并完成连接，旧 Close 确认阶段在网关 stop 结束。当前 D 基线的整体 grace 和 B 实合接线见文件顶部。
- Tokio 1.54.1 的共享 blocking pool 默认 512，B 的 HTTP 连接与活动请求工位仍是共享集成面。实际 Uvicorn SansIO 默认允许可选 permessage-deflate，Rust 此终端入口沿用现有不协商该可选扩展的行为。本轮验证使用没有扩展协商的原始 socket；16 MiB 消息限值未改。macOS 分支由源码核对，本轮 Linux 没有真实 macOS PTY 可运行。
- 终端默认主目录已移除 `dirs-sys` 单次缓冲上限。真实同 UID 长 NSS 记录在网关启动前即出现时，审查者也在既有 B/config 启动路径看到失败。启动根路径与工具目录解析如复用 `dirs::home_dir()`，由接线负责人核对相同 NSS 语义，禁止全局引入替代上限。
- B 的共享入口需要在平台 512 普通连接、16 reserve 和 480 data 请求旧阈被跨过后跑终端业务。C 的显式 session_id 冷 lookup 要分别覆盖已有显式 cwd、缺省 workspace、真 I/O 错误，不把和 workspace 无关的排队加回该路由。可复用本域的真实 FIFO 验证，不复用本域 evidence 作为集成门禁通过凭证。

- 最终交付 SHA 的标准 build、38 常规测试、38 插桩测试、10 项非插桩与 10 项插桩真网关场景、Clippy、Rust/Python 格式与 diff/注释检查均完成。独立网关全部报告 owned shell PID 无残留，最终门禁进程均结束。

## 本轮复验入口

- `verification/run-transport-probe.sh {reviewed,py,r1} <fresh-label> json-controls keepalive close-handshake shutdown`。三路日志 `logs/b4-b5-before-reviewed.log`、`logs/b4-b5-final-py.log`、`logs/b4-b5-final-live.log`。这里 `reviewed` 指前轮交付后的 `53e78797`，用来精确对照本轮两项差异。`logs/b4-b5-slow-stop-py.log` 有 Python 完全背压停机证据。
- `verification/rust-checks.sh tests b4-b5-tests <worktree>`，`verification/rust-checks.sh coverage b4-b5-coverage <worktree>`，`verification/live-coverage.sh b4-b5-combined <worktree> b4-b5-coverage`。各级原始日志对应 `logs/b4-b5-*.log`，时钟由真实 socket 收发观测。标准与插桩二进制分别跑前轮十项场景与本轮四项场景。

- 终端常规与插桩各 39 项通过。合并真实网关测试后 Linux 生产源码行覆盖率 **91.06%（1762/1935）**，单测插桩为 87.34%。两种二进制的 14 个真 HTTP/WS 场景全部通过，所跟踪的 shell PID 均已回收。`cargo build --locked --bin wing-gateway`、Clippy、Rust/Python 格式、diff 和注释门禁通过。二进制 SHA256 见 `logs/b4-b5-binaries.sha256`。

标准和插桩网关各通过 17 项 HTTP/WS 场景，额外在标准网关通过两项真实断连和跨五秒平台宽限的场景。常规与插桩各 40 项通过，Build、Clippy、fmt、diff 与注释门禁通过。合并覆盖的 LLVM report 聚合行 90.94%。用生产 ELF 的 LCOV 行坐标筛掉 test-only 代码，合并命中 1735/1896（91.51%），见 `runs/group-b4-combined/coverage-production.txt`。已清理本域执行进程，所有探针记录的 shell PID 无残留。
