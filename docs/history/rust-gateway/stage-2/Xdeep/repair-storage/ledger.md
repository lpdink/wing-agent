> 来源 `T/Xdeep/repair-storage/ledger.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 深层存储返修台账

- 工作树 `〔本地路径〕` 起点先快进至 `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`。交付提交 `aa26842c1908af8383645f992b138ecdd4b3c7aa`，父链包含 `79fa8519`、`8509db10`、`c567372d`。提交前已有 `python/` 未跟踪目录，验收及提交未使用该目录。 快进（`logs/fast-forward.log`） · SHA（`delivery.sha`）
- 测试独立 PID、网络、HOME、WING_HOME、临时会话根，Cargo 两 jobs。Python 源码 `3969411147d84ad89946a90a1cc1a3e16a94dc95` 从 Git 生成在本证据目录。测试进程只访问环回 fake Provider 和合成会话。 隔离入口（`isolated.sh`）
- R0 与旧合并 SHA 的两条失败在 join 证据中存在，本轮对 `09fe92d1` 和 Python 又用相同新文件独立复验。修复后 130 层 pending 原字节保留、自动应用产生唯一重写与一次所断言的上游调用。1000 层 metadata 的 list/resume 恢复为 200，1500 层样本完成更新、保留创建快照、归档复原与二次冷开。 三路读边界（`logs/depth-comparison.tsv`） · 实网关往返（`logs/update-and-reopen-after.log`） · 已确认压缩（`logs/confirmed-apply-after.log`）
- 冷线程单测指定 128 KiB 栈，覆盖近 Python 深度的迭代投影及释放、原字节、精确计数、坏已知类型、真正坏 JSON 和 40000 层处理。Storage 套件覆盖新落盘、冷读、回切、旧新图像确认、恢复 guard 及失败后状态。 验收脚本（`run-release-checks.sh`） · 覆盖脚本（`run-release-coverage.sh`）
- 最终 SHA 锁定构建、fmt、`git diff --check`、注释预算和严格 Clippy 通过。Storage 141、compact 5、owner 回卷 1、Fleet 单跑 1 项通过。真实网关 6 项通过，四类带基线的输出逐对象相等。 构建（`logs/release-build.log`） · 锁定域测试（`logs/release-checks.status`） · storage 原件（`logs/release-test-storage_.log`） · 逐对象比较（`logs/release-comparison.log`） · Clippy（`logs/release-clippy.log`）
- 最终插桩全包 1183 过、3 失败、5 忽略。失败为 steer 和两条真实 HTTP 回放，与 join 基线插桩失败名单相同。增量覆盖 96.7%（323/334），LLVM 报告 1 个函数映射不一致，门禁通过。普通域和单跑结果见独立锁定验证。 覆盖门禁（`release-coverage/patch.log`） · 全包（`release-coverage/suite.log`） · 行统计口径（`release-coverage/gateway-lines.log`） · 旧合并点插桩（`../join/coverage/suite.log`）
