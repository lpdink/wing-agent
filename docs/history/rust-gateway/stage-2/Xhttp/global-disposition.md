> 来源 `T/Xhttp/global-disposition.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xhttp 全局审查处置

冻结提交 `e27e3c587f6fea8eb802e864c0980f91c120b44e`，直接父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。本轮针对 DNS，代码差异限 `crates/wing-gateway/src/platform/mod.rs`。 提交与工作树（`libuv-dns/logs/final-tree.log`） · [交接](libuv-dns/handoff.md)

| 条目 | 处置 | 可核验结果 |
|---|---|---|
| 架构 S2，PY 原生共享成员 | 查明真实调用与工作种类。 | 锁定 uvloop 调用异步 `uv_getaddrinfo` / `uv_getnameinfo`；两者共享 libuv SLOW_IO。实测反查在两个被占的正查后等释放。测试显式提交 `uv_queue_work`，记录同一原生池的其余工位。锁定生产网关中未找到应用侧反查调用，Memory、Usage、列表、FILE 相关 Python 独立执行路径见审计与 D/C 原件。 审计（`libuv-dns/logs/native-source-audit.log`） · 反查（`libuv-dns/logs/final-python-native-reverse/run.log`） · [D 分段](../D/round4/verify/decisions.md) · [C 实证](../C/verify/decisions.md) |
| 架构 S2、正确性 S4，原生物理准入 | 共享调度待决，保留可恢复 OS 错误路径。 | PY 默认 4/2，显式 `UV_THREADPOOL_SIZE=6` 为 6/3。三路真实请求进入 libc 为 PY 默认 2、显式 6 为 3、Rust 两种环境均为 3。静态链接的 libuv 1.52.1 在首次提交时遇 `pthread_create` 的 EAGAIN 会终止本进程（134），1.53.1 发布源仍然调用 `abort()`。这是依赖的进程生命周期阻碍。 静态复现（`libuv-dns/logs/libuv-init.log`） · 默认池（`libuv-dns/logs/python-native/run.log`） · 显式池（`libuv-dns/logs/python-native-six/run.log`） · 三路原件（`libuv-dns/logs/matrix-summary.jsonl`） |
| 正确性 S4，提交后取消 | 已修复。 | 已提交的 DNS 持有物理作业跟踪，等待方取消只丢结果。锁定 PY 在真实原生队列内、Rust 在线程取得闭包前分别中断，之后各自只解析一次、零迟拨，后继同 SID 恰一次上游。Rust TID 实际退出。 PY（`libuv-dns/logs/final-python-dns-python-queued-cancel/wire.jsonl`） · Rust（`libuv-dns/logs/product-dns-queued-cancel/wire.jsonl`） |
| 两条审查共同的基础回归 | 已验证。 | 512 个阻塞工位实测含旧路径反例、冻结父版与候选四条具名首跳和数字地址；连接时钟、实际地址序列、关停和 `EAI_SYSTEM/EACCES` 已落在正式二进制。严格 Clippy、locked 构建、104 域测试和 13 项代理/TLS 通过，Provider 生产行 4486/4921（91.16%）。 [回归与原件](libuv-dns/handoff.md) |
