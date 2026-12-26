> 来源 `T/C/verify/handoff.md`，原件第 168–253 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)
>
> 原件分段 [1](handoff-01.md) · [2](handoff-02.md) · **3** · [4](handoff-04.md)

## 1024/1025 steer 单项定因续验

沿原 SID 仅启动一次定向原测试的独立诊断。产品 `0052d747dc7ffeaac4af65863fa02047d3ad5170`；装置 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。用产品 commit 完整 `git archive`，逐一对照 1499 个普通文件，仅导出副本中 `crates/wing-gateway/src/session/owner/tests/composed/wire.rs` 有变化；`steer_batch.rs` 字节原样。环境和 Cargo 依赖及产物在 `phase2/steer-ping-0052d747/`，命名空间隔离，回环及无额外 DAC 能力按上轮 `final-isolated.sh` 配置。身份（`phase2/steer-ping-0052d747/identity.log`） · 差异（`phase2/steer-ping-0052d747/test-only.patch`） · 内容校验（`phase2/steer-ping-0052d747/archive-check.log`）

```text
P=T/C/verify/phase2
D="$P/steer-ping-0052d747"
cd "$D/source"
"$P/facility/final-isolated.sh" "$D/run" cargo test --locked -p wing-gateway --lib -- --exact \
  session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window \
  --nocapture --test-threads=1
```

读取一条业务帧仍共用同一个原 `WAIT=8s`。合法 Ping 由 Tungstenite 排入同载荷 Pong，夹具在等待范围内显式刷新；合法 Pong 继续读。JSON 解析、预期业务帧类型及 Binary、Close、断开、协议错误的原失败路径保持同一个判据。三个 16 字节 Ping 实际刷新 Pong。1024 段已经验证所有独立 HTTP ACK 与每项 WS `delivered`、`queued` 及正文，等待期间重复 RID 拒绝，无提前的第二个 Provider 请求。解闸后有 1024 个物理接受事实及恰好一个完整合并 user 消息，第二个真实回环 Provider 收到完整顺序文本，原轮成功与 `done`，最近窗口首尾 400、跟进回合实际 Provider 和 `done` 都过。业务结果（`phase2/steer-ping-0052d747/diagnostic.log:297`）

1025 段已经开始，最后一条控制帧记录显示当时正在等 `delivered`。在打印全量公开 ACK 检查点之前，外层既有 90 秒总时限 `steer_batch.rs:59–63` 到达（子进程 90.01 秒，父进程 90.02 秒，退出 101）。这不足以定位超时时正等待哪一条请求，也不足以把耗时归给某一层。1025 的解闸、落盘内容、第二次 Provider、近期窗口首 ID 再用及跟进仍待证。该诊断超时与原盘及插桩日志保留，各自口径不合并。未重跑整包、五项、六项、池矩阵和 Todo。退出回收 PID 列表为空。超时与退出（`phase2/steer-ping-0052d747/diagnostic.log:303`） · 原包红项摘要逐字校验（`phase2/steer-ping-0052d747/preserved-red.log`）

## 第三阶段 · `cf9d724a` B1 steer 原盘终验

产品 `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce` 由干净 `0052d747dc7ffeaac4af65863fa02047d3ad5170` 快进，直接父 `d614cd81f22a50078d127a76540f1d6036296096` 的直接父为指定上游 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。候选、入口修复及指定上游的 `steer_batch.rs` 字节一致。相对前轮 `0052d747`，上游只为该夹具新增两个审计依赖参数，原 90 秒总限、1024/1025 两批、每条 HTTP/WS 回执、原文、顺序与业务断言一致。源码用最终 Git 导出。旧原盘、插桩与单项定因三份日志的摘要校验通过。快进（`phase3/fast-forward.log`） · 夹具摘要（`phase3/steer-fixture.sha256`） · 前轮差异（`phase3/steer-fixture-upstream.delta`） · 旧原件校验（`phase3/prior-evidence-check.log`）

| 门禁 | 首跑实证 |
|---|---|
| 普通原盘全包 | lib 1173 过、1 败、5 忽略，退出 101。steer 的真实测试子进程 80.17 秒完成，两批六个业务检查点齐全。全包止于 lib 后，独立补跑 bin 4/4 及 doc 0 节点均退出 0。全包（`phase3/standard.log`） · bin（`phase3/bin.log`） · doc（`phase3/doc.log`） |
| LLVM 插桩和全生产映射 | lib 1173 过、1 败、5 忽略，bin 4/4、Agent 忽略样本 5/5。steer 的真实子进程 56.62 秒完成，同样有六个业务检查点。49 份测试 raw profile 对真实生产 rlib + 可执行入口的零次映射取交，207 个生产文件 58930/63785 行（92.39%），owner 91.82%、Agent 92.66%、storage 91.32%。计数、映射及 `profdata` 均已落盘，lib 红项使总出口为 1。插桩 lib（`phase3/coverage/unit-lib.log`） · 生产映射（`phase3/coverage/production-zero.lcov`） · 统计（`phase3/coverage/report.json`） · 验收出口（`phase3/coverage.log`） |
| 单跑五个 Agent 大样本 | 5/5。`real_asks_and_history_settle_while_the_default_blocking_pool_is_full`、`resident_pending_compaction_candidates_cross_the_old_global_budget`、`active_replay_over_256_mib_preserves_first_and_last_messages`、`nine_active_snapshots_cross_the_old_resident_byte_budget`、`replay_no_longer_rejects_a_topology_above_the_global_charge`。原日志（`phase3/agent-heavy.log`） |
| 冻结六项 HTTP/WS | 6/6。活跃 inbox 积压写、冷打开与冷扫描分别跨会话推进、取消与归档、EIO 确认前缀、关停均通过。72 条排队输入及首输入复算为 73 条唯一记录。锁定生产 ELF SHA-256 `3676dc77cf88fdcefede571e0dd15353553eabf4ff8f5eb9584c1a2c98821389`。原协议（`phase3/six/wire.jsonl`） · 物理复算（`phase3/six-audit.json`） · ELF（`phase3/wing-gateway.sha256`） |
| 构建及静态门禁 | 锁定构建、fmt、相对 R0 的 diff、全仓注释 1388 文件零违规。严格 Clippy 退出 101，B `session/http/budget.rs` 生产 9 条、测试重复 3 条，没有 lint 豁免。构建（`phase3/build.log`） · fmt（`phase3/fmt.log`） · diff（`phase3/diff.log`） · 注释（`phase3/comments.log`） · Clippy（`phase3/clippy.log`） |

两轮 steer 保留测试子进程和实际回环 HTTP/WS、FileStore、真实 OpenAI SSE 请求。子进程两批均先确认全部逐条入队及 held Ask 重复拒绝，再确认按顺序的持久接受事实、唯一合并记录、第二次上游原文和成功 `done`。末 RID 均仍被拒绝，首 RID 在 1024 被拒绝并用新 RID 完成后继，在 1025 被实际复用并完成后继。普通样本距期限 9.83 秒，盘负载变化仍可能影响余量。双轮检查点（`phase3/steer-result.json`）

两套全包的唯一首错均属 B 回放订阅 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket`。`tests/mod.rs:152` 记录 `POST /api/session/subscribe` 的客户端 `TimedOut`，具体阻塞层仍待定位。严格 Clippy 的同域未使用 budget 声明仍待处置。两次全包依次运行，均在真实 `/dev/nvme0n1p5` Btrfs，会话与临时目录分别私有，回环网络、PID/mount namespace 和 HOME/WING_HOME 隔离，清除了编排变量。冻结隔离入口在两套全包的测试进程启动前清除全部有效及边界能力。冻结六项使用各自 user/PID/net/mount namespace、私有目录和原故障注入设施，沿其既有入口执行，该入口没有额外的显式 `setpriv` 步骤。进程全部回收，六项网关走原关停路径，主机扫描无本轮残留。产品与两棵外部设施树均干净。普通首错（`phase3/standard.log`） · LLVM 首错（`phase3/coverage/unit-lib.log`） · 普通隔离（`phase3/isolation.log`） · LLVM 隔离（`phase3/coverage-isolation.log`） · 六项原盘（`phase3/six-mount.log`） · 回收（`phase3/process-cleanup.log`） · Git 状态（`phase3/git-cleanup.log`）

```text
S=T/C/verify
P="$S/phase3"
R="$S/phase2/facility/final-isolated.sh"
cd "$P/source"
"$R" "$P/normal" cargo build --locked --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$R" "$P/coverage-env" env RUST_TEST_NOCAPTURE=1 "$P/coverage/run"
"$R" "$P/normal" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$R" "$P/normal" cargo test --locked -p wing-gateway --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway --doc
"$R" "$P/normal" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
"$P/six-facility/run.sh" parity "$P/wing-gateway" "$P/six"
python3 -B "$S/phase2/facility/final-six-audit.py" "$P"
```

隔离设施 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`，冻结六项 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`。覆盖执行与复算使用上轮冻结副本原字节，所有本轮产物在 `phase3/`。未重复运行失败用例或上轮 Todo 与默认池矩阵。设施校验（`phase3/fixture-files-check.log`） · 首跑时序（`phase3/timestamps.log`） · 原件清单（`phase3/primary-evidence.sha256`）

## 第四阶段 · `831de151` 独立终验

从干净 `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce` 快进 `831de151f223ce6222a5e30c42f018a64cc0be7d`，直接父 `1635e1ab62ebc44050dd69021dcf9437c56deee5`。三者的 steer 原夹具 SHA-256 均为 `fcda163161b0ec88575b5340226736d39fdfc8f02ca71c989e03a6973a3e1852`。生产源码从当前 Git 对象导出，锁定构建的工具验收 ELF SHA-256 为 `01c45337611fef82903ae932160dfb6a0d8787f37b950f201fd5544be0421b2e`。前轮原件摘要均验证通过。提交链（`phase4/identity.log`） · 夹具（`phase4/steer-fixture.sha256`） · ELF（`phase4/wing-gateway.sha256`） · 前轮原件（`phase4/prior-evidence-check.log`）

| 门禁 | 首跑结果 |
|---|---|
| 普通原盘 `cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture` | 退出 0，库 1192 过、5 忽略，bin 4/4，doc 0 节点退出 0。原件（`phase4/standard.log`） |
| LLVM 库、入口和重样本 | 库 1191 过、1 败、5 忽略，bin 4/4，插桩 Agent 重样本 5/5。唯一红项 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket` 于 `/api/session/subscribe` 超时，普通同项通过。未重跑，具体阻塞层待定位。首错（`phase4/b-replay-evidence.log`） · 插桩 lib（`phase4/coverage/unit-lib.log`） · 入口（`phase4/coverage/unit-bin.log`） · 插桩重样本（`phase4/coverage/unit-ignored.log`） |
| steer 与生成输入回归 | 普通子进程 57.51 秒、LLVM 58.44 秒。两种构建各有六个原业务检查点，两批完整核对逐条 ACK、顺序落盘及单一合并、第二次回环 Provider 的精确原文、首末 RID 与 1025 首 RID 再用、后继 `done`。六个生成参数回归在两种构建均过，含实际非流式双协议、串流初始块、宽整数、错误形状、栈安全、真实副作用与拒绝确认切点。节点与行号（`phase4/steer-and-regressions.json`） |
| 生产 LLVM 映射 | 49 份测试 profile，214 个生产文件，60311/65419 行（92.19%）。owner 91.86%、Agent 92.71%、storage 91.23%。完整映射与合并 profile 已生成。冻结覆盖门禁按库测试红项退出 1。映射（`phase4/coverage/production-zero.lcov`） · 报告（`phase4/coverage/report.json`） · 门禁（`phase4/coverage.log`） |
| 五项独立 Agent 重样本 | 5/5，25.51 秒。含 `real_asks_and_history_settle_while_the_default_blocking_pool_is_full`、`resident_pending_compaction_candidates_cross_the_old_global_budget`、`active_replay_over_256_mib_preserves_first_and_last_messages`、`nine_active_snapshots_cross_the_old_resident_byte_budget`、`replay_no_longer_rejects_a_topology_above_the_global_charge`。原件（`phase4/agent-heavy.log`） |
| 构建和静态检查 | 锁定构建、fmt、相对 R0 diff、注释（1395 文件、0 违规）、严格 Clippy 均退出 0。Clippy 仍有四条 Cargo manifest unused-dependency 警告，分别为 `image`、`tokio-stream`、`tracing-appender`、`walkdir`。构建（`phase4/build.log`） · fmt（`phase4/fmt.log`） · diff（`phase4/diff.log`） · 注释（`phase4/comments.log`） · Clippy（`phase4/clippy.log`） |

工具实参使用从 `C/agent/phase4/facility` 固定提交 `e1d9a7a8a17991d57e5903471c901d41117065f8` 导出的私有字节副本。Python `3969411147d84ad89946a90a1cc1a3e16a94dc95` 为独立导出，使用私有依赖副本与 CPython 3.12.13。19 个真实执行首跑全部通过，含 13 个 Rust 与 6 个 Python 场景。另只读复算五个已存 Python 正向或拒绝样本。工具场景首次装夹遗漏了每例隔离入口所需的 Cargo 配置，原件在各 `first.log`，当时没有 Python、Provider 或网关启动。补齐私有目录和原配置后，每个用例仅启动一次，冻结设施与产品均按原字节执行。装夹原件索引（`phase4/effects.tsv`） · 真实运行（`phase4/effects-runtime.tsv`） · 逐项复算（`phase4/effects-audit.json`） · 锁定 Python（`phase4/effects-deps.log`） · 工具原件摘要（`phase4/tool-evidence.sha256`）

OpenAI SSE 和 Anthropic delta 的本地 Bash 同时带 140 层数组与 `18446744073709551617`，批准后文件确实写出，拒绝及取消均无文件。Grep 实际以该整数调用并命中。两个协议均核对直播、历史、第二个 Provider 入参和冷开 HTTP/WS，取消样本核对中断终态及持久化后的冷开。本地宽值可用，远端 140 层送达或取消均正常。Rust 宽值直发报告编码失败，宿主零调用，精确实参仍在历史与后继。Python 在同形状远端样本将裸整数原值交给宿主，远端编码类型仍是待决。本地 Bash（`phase4/effects/delivery-openai-bash-approve/runtime.log`） · Anthropic（`phase4/effects/delivery-anthropic-bash-approve/runtime.log`） · 远端深值（`phase4/effects/delivery-openai-remote-deep/runtime.log`） · 远端宽值（`phase4/effects/delivery-openai-remote-wide/runtime.log`） · Python 宿主（`phase4/effects/py-openai-remote-wide/runtime.log`）

两版的 OpenAI Write 邻界样本在 251 层真实写出 `exact` 并确认完整工具历史，252 层写出同一文件并广播实际工具结果后才报序列化深度错误及 `done`。后者没有已确认工具对，冷开无该调用，后继成功。这是所测 JSON 包装形状下的持久化边界，业务已发生的副作用保留。Rust 252（`phase4/effects/delivery-openai-first-unwritable/runtime.log`） · Python 252（`phase4/effects/py-openai-first-unwritable/runtime.log`） · Python 后继（`phase4/effects/py-openai-first-unwritable/case/recovered.json`）

普通与 LLVM 依序执行，私有会话及 TMPDIR 均位于 `/dev/nvme0n1p5` Btrfs。隔离入口 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 清除编排身份，启用私有回环及 PID/mount namespace 后清除有效和边界能力。工具进程使用同一入口。测试树及既有设施树干净，命名空间余进程均为零，主机路径扫描无本轮残留。本轮沿任务范围保留旧六项、Todo 与池矩阵证据。普通隔离（`phase4/normal-isolation.log`） · LLVM 隔离（`phase4/coverage-env-isolation.log`） · 回收（`phase4/process-cleanup.log`） · Git（`phase4/git-cleanup.log`）

```text
S=T/C/verify
P="$S/phase4"
R="$S/phase2/facility/final-isolated.sh"
cd "$P/source"
"$R" "$P/normal" cargo build --locked --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$R" "$P/coverage-env" env RUST_TEST_NOCAPTURE=1 "$P/coverage/run"
"$R" "$P/normal" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$R" "$P/normal" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
```

工具例的入口是 `timeout 85 "$R" "$case/env" env TEST_MODE="$mode" PROVIDER_KIND="$protocol" ARGS_CASE="$scenario" PYTHONPATH="$P/py-src/libs/core:$P/py-src/libs/wing-sdk:$P/py-src/libs/wing-probe" "$P/py-env/bin/python" -B "$P/agent-facility/generated-effects.py" "$case/case" "$binary" "$P/agent-facility/config.yaml"`。每例在新目录初始化私有 `env/cargo/config.toml` 和空 registry。`binary` 取锁定 Rust 可执行文件，或者由冻结夹具识别的 `python`。完整首跑命令口径与路径保留在上述日志和各场景生成的 Provider/HTTP/WS 数据中。
