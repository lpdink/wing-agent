> 来源 `T/D/terminal/group-fixes.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-terminal 整组审查后返修

产品起点与整组审查 SHA `b601787adb3258bf5029fb66f7e43a089d69e12d`，本域提交 `09aa4f149494516962d22e707a8a32e091143333`，冻结设施 `5072b7ceec40b48c9cd9fcfbe8049464db3755ae`。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。整组正确性 B4 分同批控制帧与完全背压停机。架构 N2 的 PTY 槽位、当前 viewer、历史回放、已进入 PTY 写块及回收约束均保留。架构 B1 列的 Fleet 两端传输归 config/Fleet，本提交不改。

| 项 | 处置与可验证证据 |
| --- | --- |
| 正 B4，同批 Pong | 锁定 Uvicorn 0.55 的 `websockets_sansio_impl.py` 在 `data_received` 的同批逐帧处理 `handle_events`，普通事件仅令下一次传输读暂停。`uvloop 0.23.0` 的 `loop.pyx::__loop_alloc_buffer`、`includes/consts.pxi` 给真实 plain TCP recv 批大小 256000。终端 `wire.rs::BatchIo/poll_batch` 按这项 I/O 分块接收并迭代取完当前批，即使 Tungstenite 因之前拆帧只提供很小的可用余量；`viewer.rs::receive_frames` 在有已入批应用帧期间暂停新 socket 读，按原序交付 PTY。未新增应用消息数或字节拒绝。 |
| 正 B4，同批 Pong 的前后对照 | 先把 128 KiB 写阻塞在 raw PTY FIFO，再用一次 TCP write 发送短数据、匹配 Pong、第二条短数据和客户端 Ping。已审 `b601787a` 在约 20 秒发 1011，PY 收到同批控制后约 20 秒发下一次 Ping；测到后续单独写入的 Close 仍等应用批排空。冻结设施 `same-batch-pong` 要求修复版同样成功并按 `A×131072 + BCDE` 核验落盘、换 viewer 后可交互。另用 `same-batch-close` 在同一批序列里发送两个数据帧和 Close，要求原始 Close/EOF 在释放 PTY FIFO 前可见，随后仍收到完整记录、进程可回收。 |
| 正 B4，完全背压停机 | `Wire::stop` 先驱动已交给 socket 的应用帧排空，按序发 1012 后半关闭，应用 Close 已接纳时只排完已有内容。停机结束 Ping 与 10 秒 Close 应答等待，排空不设新截止。近邻 `UpgradeOwner::register` 与 B `e212f16510ff7af4463c3bf171876cd430964012` 均为同样的升级 IO + stop token 签名。B 的 `platform/http.rs` 在停机 join HTTP 后对同一 tracker 执行 `background.close(); background.wait().await`，可直接承接终端的真正 drain；无需新接口或 Cargo。 |
| 正 B4，完全背压停机前后对照 | 已审构建在发送端背压时退出，只交付 2,138,091/7,343,544 字节回放，缺尾帧及 1012。PY `shutdown` 先排先前传输字节，再发 1012 且没有关闭应答计时的等待。冻结 `slow-shutdown` 并行打开健康 socket、已发 Close但未应答的 socket 和卡在 7 MiB 回放帧头的 socket。退出前健康连接先收到 1012，旧 Close 不重发，慢连接明确未排空时进程仍在。恢复读取后核对全部 7,340,032 个数据字节、历史尾、1012 和 EOF，最后核对 shell PID 回收。 |

本域本轮保留接线风险：`b601787a` 自带较旧平台实现，`platform/http.rs::serve_owned` 仍有整体升级 drain deadline。它到期后记录错误并继续 `upgrades.wait().await`，所以本域仍可保存数据与进程生命周期，但慢于旧 grace 的合法连接在 D 原树会影响整个进程收口状态。B `e212f165` 直接等待 tracker，删掉这一平台级行为。等待远端长期不读取本身是已核实的 Python 停机行为。真正的 EOF/RST 仍结束连接；B 与 D 真实合流之后应重复此探针并跨旧平台 grace 核验退出状态。没有把 B 合入本域祖先。

当前平台与 Uvicorn/uvloop 执行环境不能保证 TCP 任意拆包等同，`same-batch` 证据用真实本机单次写入可容纳的连续帧；另增 Rust `small_decoder_buffers_preserve_the_same_read_and_pause_the_next_one`，验证解码器只提供小块时仍消耗完整物理批、暂停后来单独写入的字节。平台真实旧上限索引与 macOS 验证另见原 handoff。

## 复验入口

- `verification/run-group-terminal-probe.sh reviewed <label> same-batch-pong slow-shutdown`，`logs/group-b4-first-reviewed.log`。
- `verification/run-group-terminal-probe.sh py <label> same-batch-pong same-batch-close slow-shutdown`，`logs/group-b4-final-py.log`。
- `verification/run-group-terminal-probe.sh r1 <label> same-batch-pong same-batch-close slow-shutdown` 通过 `TERMINAL_PROBE_BINARY` 指向最终 elfs。原门禁的旧三套真实终端场景同时重跑，日志 `logs/group-b4-live.log` 与 `logs/group-b4-combined.log`。
- `verification/rust-checks.sh {tests,coverage} group-b4-final-<mode> <worktree>`，`verification/live-coverage.sh group-b4-combined <worktree> group-b4-final-coverage`。各日志前缀 `logs/group-b4-*`。

### 旧平台宽限与真实对端断开

D 原树 `platform/http.rs` 的 5 秒 `SHUTDOWN_TIMEOUT` 交叉已实测。同网关的可写连接先收 1012，慢连接持续完整背压 5.5 秒。后台日志出现 `WebSocket shutdown timed out; waiting for active upgrades to finish cleanup`，恢复读取后仍完整接到 7,340,032 个数据字节、尾帧、1012、EOF，进程回收全部 PID 并以 **1** 退出。独立 `shutdown-peer-abort` 让客户端在同样背压停机阶段主动断开，PY 和 Rust 都释放终端且 Rust 退出 0。`logs/group-b4-extra-r1.log`、`logs/group-b4-extra-py.log` 留存对照，合入 B 后应在真正整合 SHA 保持相同断点和字节证据并验退出 0。

标准和插桩网关各通过 17 项 HTTP/WS 场景，额外在标准网关通过两项真实断连和跨五秒平台宽限的场景。常规与插桩各 40 项通过，Build、Clippy、fmt、diff 与注释门禁通过。合并覆盖的 LLVM report 聚合行 90.94%。用生产 ELF 的 LCOV 行坐标筛掉 test-only 代码，合并命中 1735/1896（91.51%），见 `runs/group-b4-combined/coverage-production.txt`。已清理本域执行进程，所有探针记录的 shell PID 无残留。
