> 来源 `T/C/entry/global-s6/report.md`，原件第 1–32 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 全局正确性 S6 · 普通 send 的 metadata ACK

原 C-entry `〔会话标识〕`，冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，修后 `9f1841587b42a8ba45a0fe5462bd7d081ce097df`。独立实网设施 `2bff50c26d2ef051c59d7e9530be777d23627301`，四端正式运行均绑定该设施提交和各自产品 SHA。四端运行、每个物理闸门、HTTP 和 WS 相对时钟、验收事件和 Wake 持久记账均可由原件复核。[全局 S6](../../../global/correctness-report.md) · 四端汇总（`matrix.json`） · 测量设施（`fixture/README.md`）

## 普通发送实证

| 端 | metadata `fsync` 注入 EIO | 失败的 `delivered` | 同 RID 重发与再次重复 |
|---|---|---|---|
| PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 500 | 同步放入 WS 连接 FIFO，释放闸门后客户端实收 1 条 | 200，持久接受 1 次，随后 400 |
| R0 `a97bd697550c1f79ef5fb9ee933c834252755772` | 503，正文含 errno 5 | 0 条 | 200，持久接受 1 次，随后 400 |
| 冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8` | 503，正文含 errno 5 | 0 条 | 200，持久接受 1 次，随后 400 |
| 修后 `9f1841587b42a8ba45a0fe5462bd7d081ce097df` | 503，正文含 errno 5 | 1 条，本次在 `fsync` 入闸前客户端已收到 | 200，持久接受 1 次，随后 400 |

每端使用公开 `/api/session/send`、同一 SID/RID/正文、订阅和真实回环 Provider。在同一台 Btrfs/NVMe 上，按实际打开的 fd 匹配选定会话目录的 metadata staging 文件，并核对文件正文包含 `last_interaction`。门控消费一次 `.s6-arm`，让成功物理 `fsync` 或提交前注入 `EIO`，没有给 history append 或 Rust metadata proof 施加故障。四端故障后 `metadata.json` 与历史字节和原件一致，公开 GET 仍为 idle、无标题、无消息。四端故障期均无 `user_message_queued`、`user_message_committed`、`turn_result`、`done`，真实 Provider 零调用。Python 另证进程内 title 与 interaction 回滚。修后 owner 测试在保存闸门中和错误结算后分别断言进程内 metadata 和收件状态。PY 原件（`results/py-locked/timeline.jsonl`） · PY 进程内回滚（`results/py-locked/py-rollback.jsonl`） · R0 原件（`results/r0/timeline.jsonl`） · 冻结原件（`results/frozen/timeline.jsonl`） · 修后原件（`results/fix/timeline.jsonl`）

Python `_schedule_send` 在进入 metadata `fsync` 前约 0.293 ms 返回真。同步写闸阻塞其事件循环，释放后客户端实收，在本次 `fsync` 入闸后约 0.431 ms，到达 HTTP 客户端 500 之前。修后 Rust 在 `fsync` 入闸前约 0.147 ms 实收。该样本的到达时刻取决于读写调度。产品只同步选择订阅并保留发布顺位，随后立刻尝试 metadata 写入。队列入场、`user_message_queued` 和持久接受仍依赖原提交链。128 MiB 每连接计费、writer 和物理连接事件顺位由原通路处理。PY 队列观测（`results/py-locked/py-enqueue.jsonl`） · 四端单调时钟（`matrix.json`）

放行成功写入的另一条独立用例在实际文件闸门内发同 RID 并取消首个 HTTP 客户端，四端待释放后均只有一条 `delivered`、一次 Provider 执行、一条用户历史和一条按 `origin_request_id` 核对的持久接受记录，竞争重复提交返回 400。HTTP 客户端取消的观测与网关业务结算分开。owner 测试还验证保存调用挂起时保住 SID gate 与 RID claim、取消等待中的重复请求、原 caller 取消后仍结算真实保存错误、失败释放及重发。无效空正文 400、缺失会话 404 和成功后重复 400 均无额外 `delivered`。owner 测试另验证已有会话的 generation fence 操作不选取 `delivered`。修后故障与竞态原件（`results/fix/timeline.jsonl`） · 回环请求原件（`results/fix/provider.json`）

## 定向 Ask 和内部 Wake

定向 Ask 的 metadata EIO 在 PY 返回 500 并保留 waiter，两个 `delivered` 对应故障答复和同 RID 重发，最后实际只答复一次。R0、冻结和修后均返回 200，答复已交给 waiter，后续 metadata EIO 以现有错误日志可见，只有一条答复 `delivered`。四端 Ask 最终均有原题和答复的持久结算，Provider 各两次，答复不进入普通输入队列。PY Ask（`results/py-locked/timeline.jsonl`） · Rust 修后 Ask（`results/fix/timeline.jsonl`） · Rust 网关日志（`results/fix/runtime/gateway.log`）

Wake 实际由同一源会话 `done` 触发两个目标。故障目标没有历史或 Provider 执行，持久状态都是 `failed` 和 `fire_count=0`。PY 故障目标收到 `delivered`，Rust 三端均无。健康目标四端均收到 `delivered`，产生带 `sender=wake` 和源 SID 的提交消息以及 `done`，Provider 各一次，SQLite 保持 `done` 和 `fire_count=1`。Rust 的 Wake 继续在 metadata ACK 后成组发布。故障路径的 PY HTTP 500 / Rust 503 和 Ask/Wake 的既有差异单独列示。Wake 实网和持久状态（`matrix.json`）

## 装夹与门禁

`git archive` 导出锁定 PY 和 R0，使用新证据目录的依赖、二进制、配置、PID/网络挂载、HOME、WING_HOME 和 TMPDIR。网关地址均为私有 loopback。Rust 两个初始并行构建因同一 Cargo 副本的原生归档输出冲突退出，保留首败；隔离冲突产物并串行重建后两个锁定构建退出 0。Python 首批因 500 连接关闭而中止后续 GET，随后两版装夹分别发现用户记录本身不含 RID、空会话不在公开列表。正式设施改为独立 HTTP 连接、核对可持久接受事件、从 metadata 及 PY 进程观测互动时间。上述原件保留，四端正式设施均一次执行。首次 PY 现场（`results/py/run.log`） · 历史记录断言初稿（`results/py-matrix/timeline.jsonl`） · 空会话公开列表初稿（`results/py-formal/timeline.jsonl`） · 初始 Rust 编译（`build/r0.log`） · 串行编译（`build/r0-serial.log`） · 冻结重建（`build/frozen-serial.log`）

Rust 锁定构建、161 个 owner 用例、单独原规模 1024/1025 steer、fmt、diff 和注释预算通过。owner 包含归档与恢复取消、提交中的 HTTP 取消、未确定 metadata 围栏和 Wake 持久确认。原规模测试使用 `TMPDIR` 对应 `/dev/nvme0n1p5[/@home]` 的 Btrfs，86.98 秒通过原有 90 秒限时，先完成 1024 和 1025 条公开 ACK，再逐项核对持久接受、每批一条合并用户消息、真实 Provider 和后继回合。86.98 秒这一轮的余量约 3 秒，整体全包/插桩仍按原分工由合流验证者执行。验证命令（`build/commands.txt`） · 构建（`build/locked-build.log`） · owner（`build/owner.log`） · 原规模（`build/steer.log`） · 注释预算（`build/comments.log`）

严格 Clippy `--all-targets -- -D warnings` 退出 0。定制 Cargo 另报告四条 manifest unused dependency 提示。产品工作树与独立设施工作树均干净。私有网关、Provider 和测试进程已经结束，本轮证据目录的进程扫描剩余 0。Clippy（`build/clippy.log`） · 进程清点（`build/process-audit.log`） · SHA（`build/fix.sha`）
