> 来源 `T/C/join/global-s1/mechanism.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 全局正确性 S1 · 存储 worker 的实际生命周期

工作树 `refactor/rp-C-merge`，冻结父 `44562e4b166291e3ea8d2415332e04e8a989cde8`，交付 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`。适用全局正 S1 与全局架构 N 的存储空闲线程观察。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。本项保持同 SID lane、不可取消的物理写收尾、原已接纳 cleanup 及真实 OS 错误。原存储和 owner ACK 等业务代码继续归各原项。产品提交（`product-commit.log`） · 父链（`product-parents.log`） · 源码索引（`source-parity.log`）

## 源码裁决

- 冻结 `storage/executor.rs::Blocking::start` 先复用 `idle`，新线程完成作业且无待接管 cleanup 时再登记 `idle` 和永久 `recv`，只有关停拿走空闲 sender 才释放。共享 tracker 同时计数执行中的 worker 和即将／已经转成空闲的线程。R0 走共享 Tokio 阻塞池，8/2 前后台准入、64 接受项是不同的旧规则，池的 idle worker 另有默认回收路径。现场 R0 的四个冷开 TID 在短观测窗仍在，且第五个 resume 在 Owner 边界 503，不能把它归为 storage 8 工位实测。
- Python `gateway/routes/session.py::resume_session` 调用同步恢复一段，`store/file.py` 的文件打开与回放在实际主循环 TID。公开同输入使唯一主线程卡在真实 open，其它请求（含健康探针）已经发出，但无后续 open/完成，直到放闸。独立于此，PY `gateway/routes/session.py:451,587,743` 与 `gateway/routes/usage.py`、`memory/sqlite.py` 的 `to_thread` 路径属于已有默认执行器。锁定 CPython 默认池成员保留 D 的原对照，PY 主线程 TID 和该进程原生 libuv worker 不能按线程名推定为专用存储工位。本改动聚焦 Rust 文件 worker 的物理退出。Python/R0/冻结源码（`source-parity.log`） · [D 默认执行器](../../../D/round4/verify/handoff.md)
- 修订 `Blocking::start` 每份独立作业仍可启动原生线程。`Workers::active` 在状态锁内只计成功启动且仍承诺接管 cleanup 的 worker；tracker 独立承载实际物理工作、结果丢弃、panic 及 shutdown 跟踪。完成作业后同一状态锁先取既有异常 cleanup，取不到时立即扣除接管资格并退场。无待工作时无等待，普通工作不借异常队列。
- **失败先发生**：线程创建返回 EAGAIN，状态锁仍见至少一个可接管 worker，就在同一锁下把已接收 cleanup 加到原 FIFO。现有 worker 完成或 panic 后取出这条工作，结果随原 oneshot 结算。即使 waiter 已 drop，闭包仍运行。**退场先发生**：最后 worker 先在同锁下从 `active` 移除，此后即使该原生线程和 tracker token 仍在，也不会接收新 cleanup。真实线程创建失败直接返回原 OS error，现有关停/回迁仍可区分未完成的清理。确定性测试把实际线程停在扣除资格与 tracker 退出之间，锁定这一边界，并用真实 Linux `RLIMIT_NPROC=0` 强制两边的创建失败。
- `Jobs` 仍先停止和排空 actor，再关闭 blocking admission 并等待 tracker。已入队的 cleanup 由承接者消化，关闭仅禁止新工作。取消检查仍在 job 开始前，已经执行的 job 保持物理所有权，即便 token 取消且 caller future drop。原错因不透明时由现有 `settle` 报 worker failed；实际 syscall/OS 创建失败保留 source。磁盘 fork 清理由原 actor 继续上报失败及关停结果。

本项的权衡是一次普通独立作业一次线程创建（已有异常 cleanup 可就地接管）。历史峰值 TID 已退，不据此推断 libc 栈缓存或 RSS 同步回落。没有新增共享等待、闲置时限或资源配额。整个网关仍可能受真实 OS 进程、栈、fd 与 IO 限制。架 B2 中共享默认执行器的调用方归属、全局正 S6 的 metadata ACK、Xdeep aux 和 B WS 均由各原任务验收。
