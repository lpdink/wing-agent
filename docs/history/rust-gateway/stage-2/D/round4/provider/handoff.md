> 来源 `T/D/round4/provider/handoff.md`，原件第 1–34 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第四轮交接

产品 `1f059066ad8a7eba6a93f9b7f9b7f7e19cbe69ed`，直接父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。独立设施 `50ce2b9e0a5056e0da6e5030e6e00454e0e1a3a9`，来自 C 冻结 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。本轮 R0、锁定 PY、入场和候选分别在独占环境中执行。 [台账](ledger.md) · [决策](decisions.md) · ELF 哈希（`logs/binaries.sha256`）

- **默认池饱和**。额外默认作业仍未入场时，两个 SID 已实际到达上游并 `done`。四个已在途请求分别完成普通终态、gzip、Unicode 大 SSE 和真实截断后重试。通知在重试请求之前，最终文本和 `done` UUID 与文件一致。原在途取消在放闸前真实关闭上游，原 SID 后继完成。 候选混合矩阵（`logs/candidate-matrix/wire.jsonl`） · 分层结果（`logs/candidate-final-provider/wire.jsonl`） · 精确入场（`logs/upstream-evidence-provider/wire.jsonl`） · PY（`logs/python-final-provider/wire.jsonl`）
- **真实工具轮**。入场停在 `tool_call_stream`，候选可在闸内完成 Provider 终态并发布 `tool_call`。真实 Read 文件打开在默认闸释放之后，释放文件才有工具结果、第二次模型调用和 `done`。PY 在默认闸仍关闭时完成相同文件链。 入场（`logs/upstream-evidence-toolflow/wire.jsonl`） · 候选（`logs/candidate-final-toolflow/wire.jsonl`） · PY（`logs/python-final-toolflow/wire.jsonl`）
- **热更与关闭**。直接 Provider 预备在默认阻塞池满时可以发布代替票据。旧准备已被取消且仍停在物理 getter，关停等待闭包释放，对第二个 Provider 的读取从未发生。公开 Rust 热更仍等待前置配置，PY 的 Fleet `discover_hosts` 也实际排队，解除后两边回执成功。独立归档测试用内核 `RLIMIT_NPROC` 在单个进程中造成真实 pthread `EAGAIN`，验证 Provider 返回带原 OS 原因的错误，恢复后同路径通过。 目标测试（`logs/provider-tests.log`） · C 消费与 panic（`logs/lifetime-and-consumer.log`） · 内核故障（`logs/native-failure.log`）
- **物理池回归**。未插观察接线的候选预置 2003 个 SID，2000 条 TCP 同时持有，异池先完成、归还后第 2001 个到达，队中取消零出网。宽值对照 2001 条活跃时第 2002 个完成。 默认（`logs/physical-default/run.log`） · 超宽（`logs/physical-wide/run.log`）

独占 locked build、Provider **93 项**、生命周期和真实消费 **5 项**、fmt、diff 与注释检查通过。严格 Clippy 仍退出 101，诊断全部在 B `session/http/budget.rs`。全包和生产覆盖沿用户要求待跨组组合后统一运行。 构建（`logs/build.log`） · 静态（`logs/source-checks.log`） · 严格 Clippy（`logs/clippy.log`）

待接点是同一锁定 Python 中真实共享的执行段及各自前置。缓存带 usage 记录和报告均有合法默认池依赖。DNS 的 `localhost` 真新连接仍受 Tokio hostname resolver 影响，而 PY 的 uvloop 原生解析可在 CPython 默认池饱和时前进。公开配置重载前置、Read 实际工位及 DNS 路径各自单列，保持 Xhttp r4 的首拨、后续拨号时钟和 socket 池。详见 [反例与必要接线](decisions.md)。

```text
M=T/D/round4/provider
P=$M/facility
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$P/run-test-isolated"
cargo build --locked --bin wing-gateway
cargo test --locked -p wing-gateway --lib provider:: -- --test-threads=2
cargo test --locked -p wing-gateway --lib -- platform::blocking::tests real_config_provider_compaction_loopback --test-threads=2
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
cargo fmt --all --check
git diff --check e259ae67816dbe5a2f39b8a61be2821a6af67bd5..HEAD
python3 -B scripts/ci/comment_budget.py
export PROBE_PY_ROOT=T/C/verify/phase2/python
export PROBE_GATEWAY="$M/candidate-observed/target/debug/wing-gateway"
"$P/run.sh" candidate "$M/logs/recheck-provider" provider
"$P/run.sh" candidate "$M/logs/recheck-matrix" matrix
"$P/run.sh" candidate "$M/logs/recheck-toolflow" toolflow
"$P/run.sh" candidate "$M/logs/recheck-dns" dns
```

OS 故障单测的代码只在验证仓 `native-failure-test.rs`。将其附于最终提交的独立 `git archive` 副本 `provider/tests.rs`，使用 `run-native-failure` 作为 Cargo runner，执行 `--lib prepared_transport_exposes_actual_thread_creation_error`。物理池命令和产品 SHA 见各结果目录 `command`、`product.sha`。 设施说明（`facility/README-provider.md`）
