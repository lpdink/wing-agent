> 来源 `T/A/formal/fix-accept/handoff.md`，原件第 1–82 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 退修交接

**R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 仍未通过正式准入。** 正式阶段原退出为 release `0`、default `1`、base `2`、hook `2`、coverage `1`、audit `1`。严格入口用原件判红并实退 `1`。双树仍为 1032/34/1 和 1062/4/1，范围只含原 30 个 Hook 差异和四条原共有红。覆盖映射仍为 61,719/67,061（92.0341%），lib `101`。 [原交接](../accept/handoff.md) · 严格回执（`evidence/strict-original.json`）

## Correctness B1、Arch B1 · 大压缩定位

- **两个正式失败都是第二个样本。** 默认 panic TID `〔本地编号〕` 的两个临时根可用同一子任务 `〔本地编号〕` 核对。第一根有候选和 apply guard 的 FD close。第二根有 `pending_compact_write.json` 的 FD close（`trace.〔本地编号〕:13`），没有候选文件 FD close，随后目录 FD 关闭，最后才见该根被删的临时文件 FD 关闭（`trace.〔本地编号〕:20`、`trace.〔本地编号〕:40`）。原 strace 没采序列化写入、fsync 或 rename，证据将第二次等待红收窄到 guard 已写、候选成功发布和回读均未见证的范围。约 9.944 秒是第二根 guard FD 关闭到测试临时根 FD 关闭的间隔，不能当成实际 `timeout()` 的起止时钟。原 LLVM profile 的独有测试 coroutine 行 4434/4435 为 2 次，4436 起后继断言为 1 次，独立确认同一第二样本，但无法区分该次的后台子阶段。 默认原迹摘录（`evidence/compact-original-default.json`） · LLVM 函数区间（`evidence/compact-original-llvm.json`）
- **真实调用者是测试夹具 `Disk`。** `agent/tests.rs:225–270,789–801` 使用 `serde_json::to_writer` 对临时文件编码、`sync_all` 后 `persist`；夹具读回用 `tokio::fs::read` 和 `serde_json::from_slice`。`ObservedDisk::write_aux_owned` 会额外回读并判断 `discarded`。guard 删除成功后才执行 `notify_one`，随后测试自己的 `pending()` 再读一次。候选生成与对象编码经过真实 `prepare_pending`。PY 背景结果核相同任务所有权后先持久化、再发布，失败会单列，因此该正确性顺序不能因为超时而弱化。 R1 与 PY 源码摘录（`evidence/compact-source-proofs.txt`）
- **一次诊断对应一件原二进制。** 同一正式 checkout、原两个样本和原 10 秒断言。只选该原测试。两件 ELF 分别与工作区原 `exec` 路径和 `capture.json` 绑定。监听网络为回环、PID 和挂载独立、 HOME/数据/TMP 全新、源码只读。GDB 用机器符号地址、调用点和 libc 返回证据，跨线程按单调时钟比对。LLVM 的诊断 profile 只写诊断目录。未改变测试软件或判据。原默认 harness 的 `--test-threads 2` 保留，LLVM 保留原线程参数缺省。选单项移除了同套并行，软件断点会短暂停住进程，两种开销无法与正式批等同。 二进制证据（`evidence/retained-bindings.json`） · 默认命令及隔离（`evidence/diagnostic-default-01/`） · 插桩命令及隔离（`evidence/diagnostic-llvm-01/`）

| 诊断 ELF | 原样本对应候选落盘字节 | 等待登记到确认通知 | 关键实测 |
|---|---:|---:|---|
| 默认原 ELF | 16,777,634 | 370.866 ms | 候选序列化 179.693 ms，fsync 后 persist 返回，夹具回读、guard unlink 0、通知、测试回读按序 |
| 默认原 ELF | 37,749,153 | 3459.122 ms | 候选序列化 3205.679 ms，fsync 18.488 ms，通知前回读解码 167.395 ms，guard unlink 0，匹配 `Notify` 地址的等待随后读回 |
| 插桩原 ELF | 16,777,634 | 579.970 ms | 候选生成和对象编码、实际 fsync、guard unlink 0、通知和 waiter 后继均见 |
| 插桩原 ELF | 37,749,153 | 3574.928 ms | 同上，guard fsync 返回到候选 fsync 进入约 3211.268 ms，首个诊断未直接采到夹具专用 JSON 函数调用 |

两次定向诊断原测试退出均 `0`，正式两份红保持。大转义样本的夹具序列化与 I/O 写出区间是目前最可操作的排查点。默认原红没有该区间的 syscall 或精确时间，LLVM 原红没有每轮分段时钟，无法确认是编码写出、fsync、提前失败还是其它调度时序造成正式超时。现有资料不支持断言生产存储必现或通知丢失。若继续定位，应在原失败条件下区分夹具 `serde_json::to_writer` 的写入节奏、首次 fsync 和持久 rename，并记录 `prepare_pending` 的失败回传及无通知分支。 阶段账（`evidence/compact-diagnostic-summary.json`） · 默认原栈（`../accept/evidence/default-rust-readout/rust.log`） · LLVM 原栈（`../accept/evidence/r1-formal-coverage/unit-lib/stdout.log`）

## Correctness B2 · 默认 Python Wake

默认 Python 监听两次，重启实例端口 `57143`。周期 #2 创建于 `08:16:42.985`，标称到期 `08:16:47.985`，重启进程在 `08:16:45.509282` 发起。恢复日志行 50 明确补发的是一次性 #1。日志行 62 之后为正常周期 #2 提示，首次 `GET /api/wake/list` 已读到 `last_fire_at=08:16:48.033`，晚于既定周期 48 ms。该投递日志早于 readiness 行 69 和连接行 70。PY `wake/service.py:416–447` 只在扫描中重排已错过的周期，而 `scheduler.py:121–137` 恢复后进入普通到期循环。没把缺失的扫描集合时间重建成观测值。首次查询已跨过正常到期边界这一原因充分，原 `:125` 失败和 `make test` 退出 2 保留。 时序与 PID（`evidence/wake-chronology.json`） · 原源码（`evidence/wake-source-proofs.txt`） · 原测试日志（`../accept/evidence/r1-formal-default/test.log`）

## Arch S1 · 唯一严格入口

原 `accept/series.sh` 是排程原件，尾部 `printf` 的 shell 状态不作为准入。新的 `strict-gate.py` 是唯一准入入口。`--run` 保留 release → default → base → hook → coverage → audit，写各阶段 argv、日志与退出。中间红继续取证，最终进程退出体现严格结论。`--offline` 直接读取现有排程回执，核 manifest、原候选与 Hook/PY SHA、同批命令、所有阶段源码和外层回执、中间命令、严格审计及绑定错误。离线反例包含完整成功、缺项、中段失败、子命令隐藏失败、审计分析失败、损坏和不一致审计、错误候选及缺少覆盖分析。旧原件均保持。 离线原批退出（`evidence/strict-original.exit`） · 离线反例（`evidence/strict-selftest-final.log`）

```text
F=T/A/formal/fix-accept
A=${F%/*}/accept
R=5695c0fa38f0b96e74ddc9826c23ef4f5614b12a
/usr/bin/python3 -IB "$F/tools/strict-gate.py" --offline "$A/evidence" "$A/evidence/r1-formal.json" "$R"
/usr/bin/python3 -IB "$F/tools/strict-gate-test.py"
```

## Arch S6 · 新批复现及只读审计

`prepare-replay` 从正式设施 `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15` 建新独立 Git 副本，只重绑定 `batch.py`/`gate` 的树名。按 mission 显式 `WING_WORKTREE_ROOT`，用仓库 helper 建七个独占树。已实际完成一个新批次的建树、工具 seed 摘要校验和 manifest 绑定，未开始其测试。新副本 `7345a5ec6637d0072230d1a634af0ad3f85d64b6` 的差异只限路径。在未来明确授权的新正式时段，针对一个全新 ID 使用以下入口。 新绑定 manifest（`r1-fix-accept-bindcheck/evidence/r1-fix-accept-bindcheck.json`） · 路径差异（`r1-fix-accept-bindcheck/evidence/facility-binding.diff`）

```text
ID=r1-unique-replay
M=$("$F/tools/prepare-replay" "$ID")
E=${M%/*}
B=${E%/*}
/usr/bin/python3 -IB "$F/tools/strict-gate.py" --run "$B/strict-receipts" "$M" "$R" > "$B/strict-verdict.json"
```

另行核验时沿用 `$B/facility/isolate` 与新物理输出目录。以下是新批取证入口的完整路径绑定。先核候选 ELF、`capture.json`、配置和同批源。已有复算工具固定为 `730ef0bbede05e26fbd687ee2e0f8b6c50b5de33`，只复制到 `$B/supplement` 让 `probe-audit-formal.py` 找到本批 `facility`、LLVM 复算找到本批 parser seed。新输出必须保留初次原审计及其退出。按原 argv 复算以下三类，遇非零继续保留其余独立结果。

```text
git clone -q --no-hardlinks "$A/supplement" "$B/supplement"
git -C "$B/supplement" checkout -q --detach 730ef0bbede05e26fbd687ee2e0f8b6c50b5de33
S=$B/supplement
V=$E/$ID-coverage
/usr/bin/python3 -IB "$S/probe-audit-formal.py" pair "$E/$ID-base" "$E/$ID-hook" > "$B/pair-reconciled.json"
/usr/bin/python3 -IB "$S/probe-audit-formal.py" default "$E/$ID-default" > "$B/default-reconciled.json"
/usr/bin/python3 -IB "$S/coverage-replay/prove-overlap.py" "$V" "$E/coverage-overlap-proof"
/usr/bin/python3 -IB "$S/coverage-replay/score.py" "$V" "$B/coverage-reconciled"
```

独立补证仍按 native、ignored、Hook focus 串行。以下以新空目录复用原命令、时限和 selector。Native 的后续已核验版本收尾走隔离 HTTP 优雅停机。五个 ignored 不进入覆盖。每个命令保留自己的退出，后续阶段独立执行。

```text
W=〔本地路径〕
P=3969411147d84ad89946a90a1cc1a3e16a94dc95
H=345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac
REL=$E/$ID-release
NATIVE=$E/$ID-native
IGNORED=$E/$ID-ignored
FOCUS=$E/$ID-hook-focus
"$B/facility/isolate" "$NATIVE" "$W-native" rw "$S/run-native" "$NATIVE" "$S/test_native.py" "$B/seed" "$REL" "$P"
"$B/facility/isolate" "$IGNORED" "$W-ignored" ro "$S/run-ignored" "$IGNORED" "$R"
mapfile -t selectors < "$A/evidence/r1-formal-hook-focus-01/selectors"
"$B/facility/gate" "$FOCUS" "$W-hook" "$H" focus "$REL" "$R" "${selectors[@]}"
/usr/bin/python3 -IB "$S/hook-proof.py" "$FOCUS" "$REL/wing-gateway" "$B/hook-tid-proof.json"
```

只读复验已经在退修独立输出中重新生成正式双树、默认及 LLVM 最终结果，三份 JSON 与封存原件逐字节一致，严格非零各保留。 复算目录（`evidence/revalidated-audits/`）

## Arch N2 · 进程证据口径

A3 原版/仅 Hook 分别 654/657 个候选监听。按 `exec`、worker 父 TID、网关 PID、bind/listen socket inode 与退出逐条对账，同数据根拒绝、邻居拒绝、固定 Python Fleet、替身、`ps`、本树 CLI 单列。默认 Python `gw2` 的 `test_persist_outage_does_not_zombie_the_session` 第一次进程 PID `〔本地编号〕`、端口 `46623`、退出 `1`，原 trace 无监听，原 Probe 内选择新端口后在 `trace.〔本地编号〕` 成功。第一次的具体原因仍未知，不能按真实端口冲突或 Rust 行为归因。也不能用 A3 或其他补采回填 A1 四个短命冷启和 A2 一次快速 Wake 重启的活体映像缺口。 A3 进程原件复算（`evidence/revalidated-audits/`） · 退修回收凭据（`evidence/process-cleanup.log`）
