> 来源 `T/D/round3/wake/handoff.md`，原件第 1–18 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Wake 第三批交接

产品 `43c3d44312ed7789473228617f2cc4bbca28d94a`，唯一父提交 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。四个改动文件均在 `crates/wing-gateway/src/services/wake/`。`verification` 冻结于 `dc5c5f048a2626700e17992578bf34d4cf56cd4d`。原 A/control 经独立复制，适配只有启动器的 Python 源定位和二进制来源登记。命令见 `verification/ROUND3.md`，逐项对照见 `decisions.md`。

## 产品修复与实证

- Wake 将已经发布的序号用于共享目标的入箱顺序。先前信号的订阅已知时只查看对应目标，尚未完成准备时在真实 SQLite 注册中判断共享目标。端点租约同时保护新登记的激活边界。跨来源等待在较早输入入箱时结束，同源同目标的原收据依赖和单触发器认领继续有效。真实冷读屏障时，`561420da` 的后 Ask 在早 Done 之前进入共享目标，交付后顺序恢复。放行前，独立目标完成真实 Provider 回合。共享目标的 ACK 原 ID、持久事件、完整 Provider 上下文及 SQLite 逐条吻合。原倒序（`wire-before/cold-order-open.log`） · 修后（`wire-after/cold-order-open.log`）
- 144 项逐目标匹配 WS delivered 和 queued/accepted、SQLite `done/1`、持久消息和原始 accepted 事件、各自独立可辨识的 Fake Provider 调用。Python、R0、集成前后各 144/144。新提交和 Python 均核对 73 个受控集中终态及后续 73 个终态，每目标一次；R0 第一次 send 有九个文件存储 503。72 个控制体仍被扣住时第 73 项独立登记成功，放行后 73 项完整持久。R0 独立项 503，前 72 项有 8 项未入场。144 行对账（`wire-after/strict_fanout.log`） · 73 对对账（`wire-after/concentrated73.log`） · 控制（`wire-after/controls.log`）
- 真实同触发器竞争在同一较早目标输入已排队且尚无历史时确认再次源完成，四版均一次入箱确认、一次原历史、一次实际目标 Wake 模型调用、一次扣次。真实同源异目标 Ask、单轮多个 Ask 对账、未放行 33 个时第 34 个目标先完成、大控制体及完整历史列表通过。竞争（`wire-after/same-trigger.log`） · 独立目标（`wire-after/disjoint.log`） · 列表（`wire-after/payloads.log`）
- 原 A/control 9,437,212 字节结果和 23 字节正对照在交付版各一次目标调用，重启后均 `done/1` 且原历史逐字相同。R0 大源已经成功持久化，大目标 `failed/0`，模型调用为零。相同设施的真实归档竞态通过。30 个 stock Wake HTTP/WS 场景通过，含关闭、恢复与真实错误。真实冷读通过使用独占短路径 Unix socket。A2 原样（`a-control-runs/after/summary.json`） · Stock（`wire-after/stock.log`）

## 最终门禁和交界

- `cargo build --locked --bin wing-gateway`、`cargo test --locked -p wing-gateway --lib services::wake::` 及 80 项插桩 Wake 组件通过。Wake 生产行 `3885/4265`，91.09%；区域 `4030/4740`，85.02%。`cargo fmt --all --check`、注释预算、`git diff --check` 及提交钩子通过。Cargo 使用两工位。命令均为独立环境执行。相关测试（`final-wake-tests.log`） · 覆盖率（`final-coverage-summary.log`）
- 全包 `cargo test --locked -p wing-gateway -- --test-threads=4` 1151 通过、7 失败、5 忽略。跨域首败包括 Agent Aside、Compaction，Provider 默认池 2001，两个公开 replay 测试、C 1025 条 steer 和 storage 归档移动。这七个真实样本用入场二进制定向复验，Aside、Compaction、首次超 128 MiB replay 的 HTTP 等待和 1025 steer 仍失败。Provider 2001、另一大 replay/refresh、600 对 resolve/open 在该次入场的独立复验通过，全包第一次失败仍保留。由 B/C/Provider 各自归属在最终实际树复查。全包原件（`final-full-tests.log`） · 入场定向复验（`baseline-outside-tests.log`）
- 严格 Clippy 为 101，十项既有 dead-code 位于 B `session/http/budget.rs` 与 D provider `TokenCount::storage_bytes`，对应 C 架 B5/正 S3、D 交接正 B10。真实 ingress、history 表示、C 工具顺位及后台 SQLite 端口接线仍各按归属处理。严格检查原件（`final-clippy.log`）

生产成本随确实待分类和待入箱的唤醒增加。未知早来源在共享目标查一次受实际数据库所有权保护的订阅关系，真实读取失败仍可见。规模证据限于列出的独立实验，最终全域门禁继续以真实组合 SHA 测量。
