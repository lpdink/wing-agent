> 来源 `T/D/round3/wake/ledger.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Wake 第三批台账

原实施 SID `〔会话标识〕`，直接上级 `〔会话标识〕`，原登记 `〔执行身份〕`。第三批原任务和回执 `task.md`、`run.json`、`info.json`。工作树 `〔本地路径〕`。第三批起点 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，终点 `43c3d44312ed7789473228617f2cc4bbca28d94a`，唯一父提交为起点。没有新派或复审。

| 事项 | 提交或证据 |
| --- | --- |
| PY/R0/入场 | `3969411147d84ad89946a90a1cc1a3e16a94dc95`、`a97bd697550c1f79ef5fb9ee933c834252755772`、`561420da5f8169442d797e7aaa53b6e5924cf6f5`。`binary-bindings.sha256` 记录 Rust 二进制身份，`python-order.log` 为已锁定解释器、依赖和执行链。 |
| 第三批验证 | `verification` 的 `dc5c5f048a2626700e17992578bf34d4cf56cd4d`。Rust 冷读屏障用独占短路径 Unix socket，公开 HTTP/WS 在独立 loopback、PID、HOME、WING_HOME 与会话目录。 |
| 原 A/control | `a-control` 为旧冻结设施的独立副本。启动适配 `32eb05c98fb8eef4fa1f34a1561b5fb478f0d73b`，原断言保留。四个新运行及源 SHA 在 `a-control-runs/`。 |
| 负对照 | `cross-source-before.log` 在同一受控 SQLite 回执交错中出现后源提前 claim。`wire-before/cold-order-open.log` 为真实后 Ask 先入共享目标。首轮 stat 拦截未达实际 open，`wire-before/cold-order.log` 与候选同名文件留存。第一次候选选择测试导入缺失见 `product-wake-tests.log`。 |
| 通过证据 | `final-wake-tests.*`、`final-coverage*`、`wire-after/`、`a-control-runs/after`。 |
| 待整合门禁 | `final-full-tests.*`、`baseline-outside-tests.*`、`final-clippy.*`。首轮完整退回结果保留，向各域交接点见 `handoff.md`。 |
