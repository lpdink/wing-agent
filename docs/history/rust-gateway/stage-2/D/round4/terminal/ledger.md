> 来源 `T/D/round4/terminal/ledger.md`，原件第 1–72 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D terminal 第四轮台账

| 身份 | 值 |
|---|---|
| 原 〔执行身份〕 SID | `〔会话标识〕` |
| 原直接父 SID | `〔会话标识〕` |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772` |
| PY | `3969411147d84ad89946a90a1cc1a3e16a94dc95` |
| 本轮入场 | `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` |
| 本轮产品 | `a56d0bc32f91ddc53583b9281fe806471e160ac6` |
| 独立设施起点 | `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` |
| 独立设施冻结 | `5ed80d347a25a8b38ae9c650faced1a6458c2f7d` |

`entry.tar`、`candidate.tar`、`python.tar`、`r0.tar` 为完整 Git 归档。`entry-src` 与 `candidate-src` 是各自的 disposable 观察版，八处接线及一个模块在 入场差异（`logs/entry-overlay.patch`）、终版差异（`logs/candidate-overlay.patch`）。源码、ELF 和六轮复算（`logs/terminal-evidence.json`） · 构建校验（`logs/builds.sha256`） · R0 归档和原队列调用点（`logs/r0-terminal-sites.txt`）。锁定 Python venv 单独复制，源码逐字校验无差异，观察由新设施加载。uvloop 源（`logs/uvloop-subprocess.txt`） · Uvicorn 选择（`logs/uvicorn-loop.txt`） · 运行版本（`logs/python-runtime.log`）。

从工作树运行以下命令，`M` 是本目录，`F="$M/facility"`。所有网关和测试用新 PID、网络和 mount namespace 启回环，独立 HOME、WING_HOME、临时目录和 session 路径，身份清空。控制 socket 相对当前目录绑定。Cargo jobs 2，关闭 incremental 与 debug info。归档及门禁日志记录无剩余隔离 PID。

```text
F="$M/facility"
(cd "$M/entry-src" && "$F/final-isolated.sh" "$M/entry-build" cargo build --locked --bin wing-gateway)
(cd "$M/candidate-src" && "$F/final-isolated.sh" "$M/candidate-build" cargo build --locked --bin wing-gateway)
"$F/terminal-run.sh" "$M/py-run-first" python
"$F/terminal-run.sh" "$M/entry-run-first" entry "$M/entry-src/target/debug/wing-gateway"
"$F/terminal-run.sh" "$M/candidate-run" candidate "$M/candidate-src/target/debug/wing-gateway"
"$F/terminal-run.sh" "$M/py-census" python '' census
"$F/terminal-run.sh" "$M/entry-census" entry "$M/entry-src/target/debug/wing-gateway" census
"$F/terminal-run.sh" "$M/candidate-census" candidate "$M/candidate-src/target/debug/wing-gateway" census
python3 -B "$F/terminal-audit.py" "$M"
"$F/terminal-gates.sh"
"$F/terminal-regressions.sh" "$M/stock-regressions" "$M/wing-gateway-stock"
(cd "$M/coverage-src" && "$F/final-isolated.sh" "$M/coverage" "$F/terminal-coverage.sh" "$M/coverage")
```

| 原输入同窗 | holders / 额外作业 | 默认池放行前 | 放行后 |
|---|---|---|---|
| PY（`py-run-first/wire.jsonl`） | 20 个不同物理 TID，额外未进入 | 目录 HTTP 400、startup HTTP 200、replay 元数据和完整前缀、exec ENOENT 400 | 三个 PTY 回收，状态与 side effect 核对，网关退出 -15，无残留 |
| 入场（`entry-run-first/wire.jsonl`） | 512 个不同物理线程，额外未进入 | 三点已提交，三点物理入口均未出现。已有 PTY 的真实 resize 后 read/write 和 list 可完成 | 同输入回执/数据完整，退出 7 与 PID 清理，见证实际进池 |
| 终版（`candidate-run/wire.jsonl`） | 512 个不同物理线程，额外未进入 | 四个公开结果均完成，三处物理入口出现。same SID 的历史 replay 和目录失败、跨 SID 的真实 startup 与持续读写均在闸内 | 原 replay 前缀、尺寸和输入字节、final-output 后 exit 7、各关闭回执、PID 均通过 |
| PY census（`py-census/wire.jsonl`） · 入场 census（`entry-census/wire.jsonl`） · 终版 census（`candidate-census/wire.jsonl`） | 同各自默认池 | PY 先关停所测 PTY，Rust 都在共享 census 未进而留存 stranded PID | 两个 Rust 原 owner 在放行后回收 stranded 和 shell，逃离会话的父进程由 fixture 回收，三组均无隔离 PID 残留 |

R0 保留原历史反例及相同旧夹具的 [前轮证据](../../terminal/handoff.md)。本轮同输入的差分基线是完整入场提交，预期首个差异是 C holder 未放行时目录、启动与回放无物理入口，不将该等待误报成 HTTP 拒绝。六组物理矩阵均通过各自正负断言。实网 `startup` 在目录之外另有可见门，旧版其目录已完成才开始占满默认池。

## 首轮故障记录

- 原盘首次运行旧 NSS `default-home` 时，`setpriv --bounding-set=-all` 让夹具自己的 `mount --bind` 在到达产品前失败。保留 首错（`stock-regressions/review.log`），隔离补测仅保留私有 mount namespace 的 `CAP_SYS_ADMIN`，同四个请求全 200，长记录 65,536 字节，解析出同一路径。NSS 原断言补测（`stock-home-fixture/home.log`）
- 正在运行 shell runner 时原盘 NSS 装夹纠正写入了同一脚本，导致 transport 和 group 的执行重入同一个输出目录，`FileExistsError` 覆盖了首次驱动 stdout。各网关原日志仍在。此处计装夹失败。冻结后在新目录使用同输入保存两批 stdout。transport 重入（`stock-regressions/transport.log`） · group 重入（`stock-regressions/group.log`） · 独立 transport（`stock-transport/transport.log`） · 独立 group（`stock-group/group.log`）
- 新的 5.5 秒合流用例首次沿用了旧分支要求出现 timeout 日志的断言，已抵达真实停机阶段并停在该断言。保留旧分支的原断言，合流条件要求旧日志缺席，并增加退出 0 的正向判据。完整原字节和协议顺序断言均执行。首轮旧日志断言（`stock-group/group.log`） · 合流 5.5 秒（`logs/stock-integrated-drain.log`）
- 原盘全包首先失败于 `session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window`，`composed/wire.rs:158` 拒绝真实 16 字节 Ping。全包 1170 过、1 败、5 ignored，退出 101。C 在 `0052d747` 同项曾记录该失败。本轮仅以未接线的 `e259` 归档执行同项对照。原盘首败（`logs/full.log`） · C 原件（`../../../C/verify/phase2/final-0052d747/standard.log`） · 入场对照（`logs/entry-steer.log`）

`entry-stock-src` 从 `entry.tar` 新解出，以 `final-isolated.sh entry-control env CARGO_TARGET_DIR=<新目录>/target cargo test --locked -p wing-gateway --lib -- --exact session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window --nocapture --test-threads=1` 复现同一 `composed/wire.rs:158` 合法 Ping，退出 101，无剩余 PID。入场源码原样测试（`logs/entry-steer.log`）

`terminal-run.sh <新目录> python '' census-fixed` 对未来 tools 合流的成功断言作正对照，实测 holders 20、额外作业仍等待、物理 census 已执行、原会话成员消失，公开 close 已应答。`census-fixed` 在 Rust 组合后用同样效果判据和原相同 gate。正对照（`py-census-positive/wire.jsonl`）

三版替换 viewer 的 binary replay 逐字等同 `RESET + ready:terminal-a\r\n + input:old-history:83x28\r\n`，Rust 入场晚于放行，PY 和终版早于放行。三条实帧（`logs/exact-replay.json`）
C PY 原始矩阵（`../../../C/verify/phase2/py3/wire.jsonl`） · C 入场原始矩阵（`../../../C/verify/phase2/u3/wire.jsonl`） · C 合流原始矩阵（`../../../C/verify/phase2/f52-matrix/wire.jsonl`）

## 最终普通与插桩门禁

| 项 | 结果及原件 |
|---|---|
| 构建、终端、入口、doc | locked build（`logs/locked-build.log`） 0，终端 42/42（`logs/terminal-final.log`） 0，入口 4/4（`logs/bin.log`） 0，doc（`logs/doc.log`） 0。终端首版 41/41 后追加了断连后 replay 的物理 drain 断言。 |
| 严格检查 | Clippy（`logs/clippy.log`） 101，B `session/http/budget.rs:8–12,21,53,66,109` 九项库诊断、三项库测试诊断。fmt、diff、注释预算 1389 文件 / 0 违规皆 0。全部退出（`logs/normal-exits.tsv`） |
| 19 项公开旧场景 | 普通与生产插桩各 19/19，附加的合流宽限场景包括。普通首轮夹具错误保留，场景逐项指向通过证据。完整清单（`logs/live-scenarios.json`） |
| 生产覆盖 | 实际生产 ELF 与带覆盖映射的 rlib 成员的 union 提供分母，1170 项普通插桩通过、入口 4、原 ignored Agent 5 的实际命中取交集。全包 58,875/63,734 行（92.38%），终端只用单测为 1,702/1,934。加入 15 份真网关 profile 后终端 1,778/1,934（91.93%）。插桩库仍有同一 steer Ping 失败，收集器依此退出 1。首次只做离线 terminal 复算时 LCOV 的相对路径导致空交集，保留首错，纠正路径解析后用同一原 profile 复算。全包生产报告（`coverage/report.json`） · 插桩退出（`coverage/test-exits.json`） · 终端生产报告（`coverage/terminal-report.json`） · 离线首错（`logs/coverage-live-first.log`） |

```text
LLVM_PROFILE_FILE="$M/coverage/live/%p-%m.profraw" \
  "$F/terminal-regressions.sh" "$M/coverage-regressions" "$M/coverage-src/target/debug/wing-gateway"
python3 -B "$F/terminal-coverage-report.py" "$M/coverage" "$M/coverage-src"
```

产品提交钩子使用缓存 Ruff 0.17.6 与 `UV_NO_SYNC=1`。产品和设施工作树干净，核对物理矩阵、全包、旧实网与插桩均已回收隔离进程。产品 status（`logs/product-status.txt`） · 设施 status（`logs/facility-status.txt`）
