> 来源 `T/D/wake/handoff.md`，原件第 1–48 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Wake 交付

最终产品提交 `e7369f4221710113d544dce1782842b18283603a`，审查基线 `c0ec0e879145fd52ac795b13a2a2294b81cd1747`，相对 R0 只动 `crates/wing-gateway/src/services/wake/` 六个文件。隔离验证设施最终提交 `543c0381a2ec48fed1bea2afe6ddc3e78ba97293`，位于本材料目录 `verification/` 的独立 Git 库。规则与详细结果见 `decisions.md`，调度与审查台账见 `ledger.md`。

Wake 移除了事件计量、控制/分发/计账工位、HTTP 大小和并发拒绝、历史列表大小和分页拒绝、图遍历预算、停滞/失败/归档账本上限。跨不同目标可在旧工位被扣住时继续执行。提交仍由同源顺序、每触发器 claim、每端点归档互斥、SQLite 事务和已有 C 回执一起保护。转述用户策略与保留依据都在逐项表。

## 命令和结果

- `CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --locked --bin wing-gateway`。R0 和 R1 退出 0，日志 `r0-build.log`、`r1-build-final.log`。
- 同一构建环境运行 `cargo test --locked -p wing-gateway --lib services::wake::tests`。R0 71 通过，R1 插桩 74 通过。最终普通构建日志 `r1-wake-tests-final.log`，基线 `r0-wake-tests.log`。
- `cargo fmt --all --check`、`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings`、`git diff --check`、`python scripts/ci/comment_budget.py` 全部通过。`r1-fmt-final.log`、`r1-clippy-final.log`、`r1-comment-budget.log`、`product-commit.log`。Cargo 额外输出了现存清单 `image`、`tracing-appender`、`walkdir` 未使用诊断，Clippy 退出 0。
- `RUSTFLAGS='-C instrument-coverage' LLVM_PROFILE_FILE='<材料>/wake-%m-%p.profraw'` 同命令运行 Wake 用例，`llvm-profdata merge -sparse` 和 `llvm-cov report` 输出 `coverage-report.log`，`coverage-wake-summary.log` 从原始报表汇总 Wake 九个生产文件，行覆盖率 3704/4081 = 90.76%，区域覆盖率 84.61%。
- `verification/run-stock.sh <py|r0|r1> <独立结果目录>`。`WAKE_WORKSPACE`、`WAKE_PY_TREE` 与 `WAKE_R0_TREE` 对应 ledger 的三棵树。三版各 30 真实 Wake 场景通过，包括重启补偿/重对齐、归档联动、Ask/Done 静息、失效目标、wing.db 为目录。日志 `probe-py.log`、`probe-r0.log`、`probe-r1-final.log`，原始 HTTP/WS/Provider 和进程日志在各探针的 artifacts。
- 相同环境变量下 `verification/run-wire.sh <py|r0|r1> <controls|payloads|large_done|fanout> <独立结果目录>`。对照 `wire-v3-{py,r0,r1}/` 共 12 次全过。R0 只让 64 个后续 body 到达、并发独立请求 503，PY/R1 72 个确认 `100 Continue` 时独立请求 200，放行后 73 条真实 ACK 和持久登记。R0 第五个不读响应的列表 503，PY/R1 五个均 200。2,097,655 字节/190 层输入、1,200,000 字节单行及完整 68,420,142 字节列表，R0 拒绝，PY/R1 成功。614,420 字节源 WS Done 在 PY/R1 目标收到、落历史并记账一次，R0 已收口却失掉 Wake。R0 后页等待前页，PY/R1 第 34 位目标在前 33 位 provider 尚未放行时完成，各版最终 34 个目标均仅写一次。

## 跨域待决

- C 持续存在 R0 SQLite 主库和 usage reads 的 64 项队列及 1 秒排队期限，适用于 Wake 查状态、注册、领取和落库。`wire-v2-r1/controls.log` 实际记录 72 个请求体同时放行后 `503 SQLite queue is full`，同方案第三次运行 73 份均成功。此竞态还在，完整集成要用冻结脚本原规模复验。保留 SQLite 单所有者和原子事务，Wake 不加移位限制、不吞错误。
- C `session/owner/mod.rs:703` 每 SID 32 项 Wake handoff，`live.rs:1419` Ask `try_reserve` 与 Done 保序路径仍在各自独占区。处理其容量时继续按现有 `accept_done` transfer callback、Ask epoch、关停排空和既有 `WakeWrite` 语义接线，由专职 〔执行身份〕 合入 C 并复验。Wake 的接口和数据库形状未变化。
- B `platform/gateway.rs` 停止顺序保持先停止 Wake 分发，再关闭会话，再让 Wake 收完失败并最后退出数据库。真实 HTTP、WS 验证仅用 Probe 独立端口。B 的 WS 帧和每连接排队策略随其模块自身交付，Wake 没有新增专属接线。
- 简化为一次 SQLite 读取和完整列表 JSON 编码后，内存随返回内容增长。集中事件、图、账本亦按实际工作量分配。真实 I/O 错误、合法请求值域和业务超时继续保留。

## 独立审查与返修

审查仅一轮，SID `〔会话标识〕`，看初次提交 `c0ec0e879145fd52ac795b13a2a2294b81cd1747`。`review.md` 结论需返修，三 B、两 S、一 N。台账中已将 `wing wait` 与相同 SID 的整支静息 done 合并收口。

| 审查项 | 处置与复验 |
| --- | --- |
| [B] 同源异目标 Ask 等旧 Done | 来源保持预检顺序，分发为每个 `(source,target)` 安排先后。独立目标可以进入，交叠目标保留之前的输入和记账顺序。隔离 `disjoint` 证实 R0 在屏障释放前没有目标 Ask，PY 和返修 R1 已见 Ask 的 WS 接收及实际落盘。三版两个相关触发器最终均为 `done/1` 和 `active/1`。组件验证同源同目标的后继保持顺序，最新 Done 和下游静息改用有业务交集的触发器屏障。 |
| [B] 历史坏行被当空列表 | 同一 SQLite 快照完整 projection，SQL/行读取错误独立映射为 503，打开/绑定库不可用的既有降级仍返回 200 空。36 条旧记录中最旧一条坏 BLOB，对照 PY 500、R0 和返修 R1 503。正常 active 空列表仍 200，修复坏行后完整 36 条可读。 |
| [B] 144 目标跨 C 漏投 | 范围外阻塞，保留直接证据及强断言。审查 R1 为 64 `done/1`、49 `active/0`、31 `failed/0`，返修 R1 为 64、38、42，PY/R0 各 144 `done/1`。SQLite 主库/读队列满，及 `storage/executor.rs` 文件存储队列满，分别见两份原始网关日志。返修版 `controls` 在独立 peer 已 200 后放行全部 body，另出现两个 `503 SQLite queue is full`，71 个 ACK 对应 71 条持久注册。由专职 〔执行身份〕 合入 C 后，冻结的 `fanout144` 和 `controls` 原规模断言必须通过。 |
| [S] 五秒组件等待不稳 | 270 条集中 Ask 与 270 个失败项保留原负载。关键入口仍用受控屏障，最终断言利用 SQLite 实际提交通知而非固定短窗，30 秒只作为测试的挂死保护并报告具体 SQL 断言。 |
| [S] 列表等待固定十秒缺 PY 依据 | 保留只等待当前过滤命中且开始写入的回执，按结算、请求取消或 Wake 关闭结束。40 个匹配读取跨 11 秒仍等写确认，无关列表已成功，结算后读取均同一 `fire_count`。保留状态读取和会话投递各自既有业务时限及 SQLite 忙锁处理。 |
| [N] B/C 接缝验证 | B `platform/http.rs` 共享 data 480、连接 512 与 C 单 SID 32 handoff 由对应域处理和集成验证。C 还需去除已真实触发的共享文件队列，保留文件写原子性、会话 owner 和 shutdown drain。 |

返修脚本冻结在 `verification` 的追加提交 `543c0381a2ec48fed1bea2afe6ddc3e78ba97293`。使用 `unshare -Urnp --fork --mount-proc bash -c 'ip link set lo up && exec "$@"' bash` 包装 `run-wire.sh` 或 `run-stock.sh`。`repair-wire-{py,r0,r1}` 保留复验，`repair-regression-wire` 保留四项复跑，`reviewer-evidence` 收录审查实证。返修 R1 的 30 个 stock 真网关场景全部通过（`repair-stock.log`）。

最终提交 Wake 生产代码行覆盖率 3730/4103 (90.91%)，区域覆盖率 3897/4593 (84.85%)。普通测试及同一二进制复跑均 76 项通过，最终插桩 76 项通过。报表和验收日志在 `repair-final-*`，标准二进制构建 `repair-build.log`。Rust 格式、Clippy、差异和注释门禁均通过。

## 整组双审返修

整组返修产品提交 `d8aadbbdac6efa48b021971f7df7064fd26c0211`，冻结设施 `bd78ee2e46a66a784484a17ae52be738ab524efc`。本轮从整组审查基线 `b601787adb3258bf5029fb66f7e43a089d69e12d` 快进后的原工作树继续。D-wake 产品返修处理正 B1，复验正 B10 的 Wake 接缝。`group-fixes.md` 给出原交错、生产修法、冻结命令、真实结果和正/架跨域归属。冻结脚本新增 `group-before.patch`、`group_cases.py` 和 `group-repro.md`。

原 B1 测试让 H 查到订阅者后扣住 SQLite 回执，在冲突源登记租约下排 A/B，A 延后后释放租约。原规则送出 H/B/A，修后送出 H/A/B。旧活动 revision 下保持 A/B 的源序，独立来源继续推进。真 HTTP/WS 核对单轮三个同目标 Ask 及 24 个集中完成、重复触发器登记与再次完成。

D 原树仍由 C 端口拒绝 144 目标中的 80 条，本轮为 43 SQLite、37 文件存储。只读复跑原验证叠加二进制完成 144 条 WS、历史和 SQLite 记账。该通过结论属于已记录 SHA 的叠加；实际最终合并树须重过 144 扇出、72 控制及单 SID handoff，按 `group-fixes.md` 保持跨区接缝与合并门禁。

最终 Wake 标准构建、78 项组件测试、78 项插桩测试、Clippy、格式、注释和差异检查通过。生产行覆盖率 91.07%。最终二进制的 30 个 stock 网关场景通过。严格的 144 目标扇出在独立树维持 C 队列拒绝证据，既有集成叠加 144/144；完整原件保存在 `group-release-*` 与 `group-wire-overlay`。
