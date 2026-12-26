> 来源 `T/D/round3/background/ledger.md`，原件第 1–49 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第三轮台账

原背景执行 SID `〔会话标识〕`，父 SID `〔会话标识〕`。原始 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，精确入场 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。本域提交 `414bf6927e90d385269cd6a00373afc38327d79c`，设施 `988f57da0e2e798abecd0b427e7ead925e768eb7`。

以下相对路径均以 `T/D/round3/background` 为根。产品树位于 `〔本地路径〕`。

## 本域提交与对照

| 门禁 | 结果 | 原始路径 |
| --- | --- | --- |
| `cargo build --locked -p wing-gateway` | 通过，Cargo jobs 2 | `build-final.log` |
| 冻结同一 lib 测试二进制运行 `services:: storage::database:: storage::cutback:: --test-threads=4` | 246 通过 | `related-exact.log` |
| `cargo test --locked -p wing-gateway -- --test-threads=4` | 1157 通过、2 失败、5 忽略。两项均在精确入场复现 | `full-close-fixed.log`、`baseline-full.log` |
| `cargo test --locked -p wing-gateway --bins -- --test-threads=4` 和 `--doc` | 4 入口通过，doctest 0 | `bins-final.log`、`doc-final.log` |
| `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | 退出 101。与本域精确入场同十项未用定义，另有 Cargo 依赖提示 | `clippy-final.log`、`baseline-clippy.log` |
| `cargo fmt --check`、注释预算、`git diff --check` | 通过。提交钩子重新验证格式 | `fmt-final.log`、`comment-budget-final.log`、`diff-final.log`、`product-commit.log` |
| 66 GET / 40 真实写，合并前后和实际 PY | 0/66 → 66/66，PY 66/66。40 个不同 origin SID 回执、人为设置的 SQLite trigger 造成真实回滚、断连及重启 106 行均对账 | `wal-baseline-sid.log`、`wired-wal-final.log`、`wal-python-final.log`、各自 `*-gateway*.log` |
| 真实 WS / Dream / Audit | 6 个有序回合，Dream 1 条、Audit 6 条重启读回 | `wired-ws-final.log`、`wired-ws-gateway-final.log` |
| 真库 Audit 压力、对照和 shutdown | 4096 条与 FIFO 逐行核对，额外 1 条拒绝。入场真实 Main/Usage 各自阻塞后的两段证据。新双端口同时在途见证、真实 BUSY、完整 cutback 在相关套件 | `audit-pressure.log`、`audit-baseline.log`、`python-sqlite.log`、`related-exact.log` |
| 隔离与复验 | 私有 PID、网络、mount、短 AF_UNIX、HOME/WING_HOME/XDG、清除会话身份 | `isolation.log`、`verification/round3.md` |

首败保留于 `check-first.log`、`wal-wired-first.log`、`related-first.log`、`full-first.log`、`full-final.log`、`wal-python-first.log`、`wal-python-second.log`、`python-import-first.log`、`python-import-second.log`、`python-deps.log`、`audit-pressure-first.log`、`isolation-first.log`。其中本域实际修复为 Dream 构造调用、Catalog 取消测试闸在 Main 的正确接线、Usage 降级文案以及双 writer 同时关闭的 WAL sidecar。其余夹具首败记录了解析、依赖、探针挂钩和类型自检的修复。产品判据保留于最终测试。

## 组合提交验收

提交 `4e652ec14ecc5ca234ae6071dea22de61830fe78`。`merged/source`、`merged/audit-source`、`merged/coverage/source` 均来自同一提交的 `git archive`。Audit 压力的测试文件仅加入单独验收归档。`merged/logs/source.sha` 包含提交、父和树，`merged/logs/gateway.sha256` 绑定普通二进制。Wake、Provider 和 Fleet 的独立 Git 副本 SHA 位于 `merged/logs/*-fixture.sha`。锁定 PY 的 `.venv` 复制到 `merged/runtime/py`，导入位置和依赖版本见 `merged/logs/python-env.log`。

| 门禁或场景 | 组合版结果 | 原始路径 |
| --- | --- | --- |
| locked build、相关 tests、入口 | `cargo build --locked -p wing-gateway` 通过。精确库测试二进制 `services:: storage::database:: storage::cutback:: --test-threads=4` 248/248。`cargo test --locked -p wing-gateway --bins -- --test-threads=4` 4/4 | `merged/logs/build.log`、`merged/logs/related.log`、`merged/logs/entry.log` |
| 全包 | `cargo test --locked -p wing-gateway -- --test-threads=4` 1162 过、3 败、5 忽略 | `merged/logs/full.log` |
| 静态门 | `cargo fmt --all --check`、`scripts/ci/comment_budget.py`、`git diff --check` 和归档相对该 SHA 的 diff 均通过。严格 Clippy `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 退出 101，仅 `session/http/budget.rs` 九项未用定义 | `merged/logs/fmt.log`、`merged/logs/comment.log`、`merged/logs/diff.log`、`merged/logs/clippy.log` |
| Memory / Trace / Audit | 真外锁内 66/66 GET、40 跨 SID POST 等锁，释放后收到全部回执，重启 106 行。Trace 四类快照、分段、真断连中断、独立 witness 丢回执、SQLite 真 BUSY、半载告警、五秒 flush、cutback 通过。真实 Audit 压力 4096 个回执按 SID/行 ID FIFO，第 4097 条拒绝，其他三口放闸前可读 | `merged/logs/memory.log`、`merged/logs/memory-gateway.log`、`merged/logs/related.log`、`merged/logs/audit-pressure.log` |
| 真实 WS | 六个有序回合，Dream 单条、六个 Audit 事实重启读回 | `merged/logs/ws.log`、`merged/logs/ws-gateway.log` |
| Wake | 144 项 WS/历史/SQLite/Provider 精确对账。73 项集中与 73 项复发各自收口。9,437,212 字节与小对照各结算 1 次。同目标顺序和异目标放闸前完成 | `merged/wake/strict_fanout/run.log`、`merged/wake/concentrated73/run.log`、`merged/wake/large-wake/summary.json`、`merged/wake/shared_target/run.log`、`merged/wake/cold_order/run.log` |
| Provider | 默认 2000 条真 socket 和正确正文前缀同时存在。第 2001 条进 in-flight 等同池，异池可先完成。释放后排队请求真抵达。显式 1、23 和 null 100 的真实边界均通过 | `merged/provider/physical-default/run.log`、`merged/provider/physical-one/run.log`、`merged/provider/physical-explicit23/run.log`、`merged/provider/physical-null/run.log`，各场景另存 `command`、`gateway.sha256` |
| Fleet | batch、batch-split、batch-watermark 通过。17 个碎片同批 Pong，下一批等待背压释放，续读无损。合法分块扩展完整 `xxxxx`，LF trailer 完整 `data`，未完成过长和冲突 trailer 可见断流 | `merged/fleet/{batch,batch-split,batch-watermark,chunk-http,trailers-lf,trailers-incomplete,trailers-malformed}/run.log`，各场景另存 `command.txt` |

组合普通运行使用 `CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。Cargo 测试经冻结 `isolate.sh` runner。组合真实网关接线用冻结 `gateway_wal.py`、`gateway_ws.py`，Wake 用 `round3_cases.py`、`cold_order.py` 以及 `wake-control/control.py --case large-wake`，各从独占网络和 PID 启动。Provider 用 `run-probe r1 physical ... --limit {default,one,explicit23,null}`。Fleet 用 `run-fleet.sh ... <case> --fleet-fixed`。组合边界保留原用例的规模和断言，并使用 `merged/source/target/debug/wing-gateway`。命令形式见 `verification/round3.md` 和各冻结副本附带 README，组合实际入口由上述路径替换。

组合普通二进制的公开 Trace 故障与重启证据见 `merged/logs/trace.log`、`merged/logs/trace-gateway.log`。插入真实 SQLite 触发器后错误可见，原已提交前缀持久，解除触发器并重启后补齐且去重。独占短 AF_UNIX socket 和命名空间记录为 `merged/logs/isolation.log`。组合 doc-test 为 0 项，见 `merged/logs/doc.log`。

### D 生产行覆盖

组合 `merged/coverage/source` 用复制的既有 `coverage-rustc` 运行 `cargo rustc --locked -p wing-gateway --bin wing-gateway --message-format=json -- -C instrument-coverage` 和 `cargo test --locked -p wing-gateway --lib --no-run --message-format=json`。`merged/coverage/binaries.sha256` 和 `*.sections` 绑定两个插桩产物。插桩库直接经隔离 runner 执行 `--test-threads=4`。插桩网关经历现成的 `gateway_background.py`、`gateway_http.py`、`gateway_ws.py` 三个真实场景，均成功。

`llvm-profdata merge --sparse` 使用原始 `merged/coverage/raw/*.profraw`。`llvm-cov export --empty-profile --format=lcov` 用生产二进制取分母，`llvm-cov export --object=<live-bin> --instr-profile=<merged.profdata> --format=lcov` 组合单测与线上探针计数。按旧 D 口径保留 `crates/wing-gateway/src/(config|provider|services|tools)/`，`production-coverage.py` 去重文件行。

覆盖 `29,763/32,082` 行（92.77%），background `7,445/7,955`（93.59%）。插桩库 1163 过、2 败、5 忽略，失败为 Aside 和 Compaction。此次运行的 shell 在测试返回失败后受 `errexit` 结束，原始 `tests.log` 保留失败结果。覆盖和导出分别通过。原始路径为 `merged/coverage/{build.log,test-build.log,tests.log,live-background.log,live-http.log,live-ws.log,production.lcov,combined.lcov,summary.log}`。
