> 来源 `T/D/round4/wake/ledger.md`，原件第 1–14 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Wake 第四批台账

原执行 SID `〔会话标识〕`，直属 `〔会话标识〕`。独占工作树 `〔本地路径〕`。本批说明及原投递 `task.md`、`run.json`、`info.json`。

| 事项 | 冻结身份或本批运行 |
| --- | --- |
| 源身份 | PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，产品 `79206a90d772088fc392a8183fb4261471329ef2` 以入场为唯一父提交 |
| 设施 | `facility` 从 C `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 独立复制，冻结 `5ddd842e4389feee3838837a91ee10a223457615`。原样独立副本 `verification` 为 `dc5c5f048a2626700e17992578bf34d4cf56cd4d`，`a-control` 为 `32eb05c98fb8eef4fa1f34a1561b5fb478f0d73b` |
| 构建 | 原盘 `build.log`、`build.exit`。观察构建 `observed-{before,after}-build.*`，本机 Cargo 通过各归档自己的 `target/debug/wing-gateway` 导出。代码比较 `overlay-{before,after}.diff`，ELF `binary-identities.sha256` |
| 饱和首败 | `matrix-py` 的 launcher 将 venv 解释器解引用成裸 Python，缺 AnyIO。`matrix-{before,after}` 第一次误从本树 target 复制未接观察的 ELF，本机 Cargo 忽略 `--target-dir`，没有 socket。随后 `physical-*` 首次实际跑通闸门，共用对账误把 `sender=wake` 的 user 行和 accepted event 行视作同一类别。上述日志全部保留。复算修正为分别各一条并核对 accepted UUID/RID、消息正文。有效入场负例 `witness-before` 仅在最终判定 0/5 失败，放闸后业务、物理和正常关闭均完成 |
| 饱和实证 | `witness-py` 和 `witness-after` 退出 0，`witness-before` 退出 1。原始 `wire.jsonl`、网关日志、每 SID 物理内容及 SQLite 在各目录。薄复算 `matrix-readout.json` |
| 真实 OS 失败 | `native-route-failure` 原盘 Linux 内核 EAGAIN、断连 422、恢复后唯一有效数据和关停。`native-dispatch-failure` 保留真实系统拒绝后的 Done 和 timer 的 `failed/0` 与零目标 Provider 调用。`worker-tests.log` 四项原生线程取消、panic、保持和复用测试 |
| 前轮不变量 | `isolated-regressions/{strict_fanout,concentrated73,shared_target,same_trigger,cold_order,controls,ask_order,payloads,stock}.log`。`a-{after,py,r0}/summary.json` 和各自原样 `large-wake/`。候选另跑原 `archive-race`。`regressions/` 为原样启动器首跑，`isolated-regressions/` 明确额外清除父进程模型身份变量，九项原判据均过 |
| 静态与交接 | locked build、80 Wake、4 原生执行器、fmt、diff、注释及提交钩子成功。严格 Clippy 101，九项 B 死代码。整包生产覆盖与同矩阵由组合 SHA 统一执行 |
