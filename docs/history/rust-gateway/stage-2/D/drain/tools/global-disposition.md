> 来源 `T/D/drain/tools/global-disposition.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D · Bash drain 回归处置

| 原项 | 结论 | 实证 |
|---|---|---|
| `bash_drain_retains_the_group_across_failed_cleanup`，原 `tools/builtin/tests.rs:3091` | 原测试把子进程写完 PID 当成 Rust 已收启动回执。真进程可先运行，`process::start` 仍在 `launch` 分支等待。此时取消，首个 `Unavailable` 按原契约报告启动仍在途。原测试要求该返回已是后续清理注入错误，因而存在竞态。 | `evidence/original/llvm-l-1286-1295.log` 保留首败。原日志仅含断言。`evidence/diagnostic/stderr.log` 以真实进程树和持闸交错确定性复现了同一详情断言。 |
| 同项 · 所有权与通知顺序 | 注入场景里真实 shell、worker、leaf 都生存于同一 PGID。持住启动回执后取消，先收到 `subprocess launch still pending after cancellation`，首次 drain 同样 `Unavailable`，真实清理错误尚未注入。交付回执后确实进入注入点，第二次 drain 返回真实注入详情 `subprocess cleanup temporarily blocked`。释放清理闸后完成回收，保留首个清理错误为 `Internal`，无 `late` 写入。 | `evidence/diagnostic/{stdout,stderr,exec}.log`、`facility/launch-publication-diagnostic.patch` |
| 同项 · 锁定基线 | PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 用 `start_new_session=True`，创建返回后注册打断 hook。取消路径杀整组、回收读任务并继续传播取消。真组对照中 3 个进程同 PGID，锁定 helper 令 shell 返回 `-9`、三个都停止、无迟到输出。R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 已有启动先通知、清理详情替换 Pending 和最终告警机制，旧测试也只等 PID 文件，另查 permit。R0 为源码对账，`tools/drain.rs` blob 与起点一致。 | `evidence/source/`、`evidence/python-group/launcher.log`、`evidence/provenance.log` |
| 同项 · 交付 | 测试装夹在 `Process::settle` 取得清理闸时发出一次就绪回执。测试同时等真实 PID 和回执再取消，核对首条和 drain 报告同一注入详情，继续保留进程存活、未释放调用和最终清理断言。释放后在原 3 秒内直接等待任务追踪器，接着一次 drain，去掉装夹的轮询。清理注入和生产 retry 间隔、错误与所有权行为保持原样。 | `evidence/candidate.diff`、`evidence/{default-tests,llvm-tests}/stdout.log` |

产品 `31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`，独立设施 `e3a6b23041517532d1fa096861a75bed954cf1c5`。此次覆盖目标和相邻回归，未重跑原 formal 整包。原 LLVM 首败的实际字符串未被原 harness 打印，固定交错给出受控的同断言反例。
