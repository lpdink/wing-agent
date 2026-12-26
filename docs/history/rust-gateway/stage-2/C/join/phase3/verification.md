> 来源 `T/C/join/phase3/verification.md`，原件第 1–52 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C/join phase3 · 复验方法与原件

产品 `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce`，直接父 `d614cd81f22a50078d127a76540f1d6036296096`。从干净 `840140574216e26b46dc32e29fe268c81ef29fe4` 精确快进到该父提交，确认 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` 入口祖先及 steer 夹具 SHA-256 `fcda163161b0ec88575b5340226736d39fdfc8f02ca71c989e03a6973a3e1852`。全程使用 `〔本地路径〕` 和本目录，不使用 `420466cd`。运行的是同一测试的 1024/1025 两批一次总限 90 秒，HTTP/WS ACK、严格顺序、原文、重复 RID、持久化、进 Provider 和后继断言都在原夹具内。提交（`product-commit.log`） · 祖先与夹具（`ancestry.log`） · [交易与对照](mechanism.md)

执行 UID `〔本地编号〕`（`〔执行身份〕`），SID `〔会话标识〕`，直接父 `〔会话标识〕`，模型 `codex/〔执行身份〕`。工具为 Bash、Edit、Git、Cargo、rustc、Clippy、Rustfmt、Python、Bwrap、CC、LLVM。系统默认 `done,ask` 投递，本轮无派发、复审或额外通知。身份与版本（`identity.log`）

测试设施先在本目录 `facility/` 独立提交。首次用于基线构建的提交是 `782bc37`，加入 fsync 复算与交付运行入口的头为 `89e4b06cebb7f87d93cdc1bb484b414e6c43f989`。发布后仅追加复算三个目录同步的脚本，独立设施头为 `681f2cb205b2eb400d5172f2285aad80120ef230`。Bwrap 私有 PID/net 回环，宿主根只读，隐藏实际 `~/.wing`。每个 run 使用私有 HOME/WING_HOME/TMPDIR/会话目录，测试服务随机端口及合成数据，删编排身份和运行网关环境。`TMPDIR` 指向 `/dev/nvme0n1p5` 上的 Btrfs，未用 tmpfs 模拟实际持久化。Cargo jobs 2，开发与测试 debug 0，incremental 0，锁定离线构建。普通/LLVM ELF 依据 Cargo JSON 的 `compiler-artifact.executable` 取实际路径并另存指纹。隔离（`isolation.log`） · 设施 SHA（`facility.sha`） · 基线 ELF（`logs/base-elf.sha256`） · 产品 ELF（`logs/product-elf.sha256`）

在高水位无探针门禁中，不设置 LD_PRELOAD 或抓包。LLVM 仅 `-C instrument-coverage` 与每进程 raw profile 输出。计时用 `time.monotonic` 和 `getrusage(RUSAGE_CHILDREN)` 记录 libtest 与子进程合计。同步采样额外单跑原夹具，预先冻结的 preload 仅追踪实际 `fsync`/`fdatasync` 的路径、进入、耗时及结果，恢复 `errno`，无调度门和行为变更。两份采样与四份原盘门禁各一次，失败保留原件。外层曾尝试用 Python pidfd 等基线采样结束，安装的 Python 缺少 `os.pidfd_open`。在交付 driver 读到采样退出文件后才开始构建，原采样和门禁未重新运行。采样原始退出（`logs/baseline-sync-sample.exit`） · 启动记录（`logs/product-driver.log`）

```text
S=T/C/join/phase3
run="$S/facility/run"
cargo=〔本地路径〕
harness="$S/facility/run-harness.py"
name=session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window
# On the exact integrated baseline before changes
"$run" "$cargo" test --locked -p wing-gateway --lib --no-run --message-format=json-render-diagnostics
JOIN_PHASE3_TARGET=target-llvm RUSTFLAGS='-C instrument-coverage' \
  "$run" "$cargo" test --locked -p wing-gateway --lib --no-run --message-format=json-render-diagnostics
"$run" python3 "$harness" baseline-normal "$S/build/base-normal-elf" --exact "$name" --nocapture --test-threads=1
JOIN_PHASE3_PROFILE=1 "$run" python3 "$harness" baseline-llvm "$S/build/base-llvm-elf" --exact "$name" --nocapture --test-threads=1
JOIN_PHASE3_TRACE=1 "$run" python3 "$harness" baseline-sync-sample "$S/build/base-normal-elf" --exact "$name" --nocapture --test-threads=1
# From the committed source. Run IDs are single-use in this evidence directory.
"$S/facility/verify-product"
python3 "$S/facility/sync-summary.py" "$S/runs/baseline-sync-sample/sync.log" "$S/runs/product-sync-sample/sync.log"
```

| 实际 ELF／口径 | 结果 | 墙时／CPU（秒） | 原件 |
|---|---|---:|---|
| `d614cd81` 普通无采样 | 通过，两批完整 | 74.658 / 4.782 | 输出（`runs/baseline-normal/stdout.log`） · 环境与计时（`runs/baseline-normal/summary.json`） |
| `d614cd81` LLVM 无采样 | 通过，两批完整 | 85.911 / 5.212 | 输出（`runs/baseline-llvm/stdout.log`） · 环境与计时（`runs/baseline-llvm/summary.json`） |
| `d614cd81` 普通同步采样 | 通过，两批完整 | 82.568 / 4.506 | 输出（`runs/baseline-sync-sample/stdout.log`） · 原始 fsync（`runs/baseline-sync-sample/sync.log`） · 计时（`runs/baseline-sync-sample/summary.json`） |
| `cf9d724a` 普通无采样 | 通过，两批完整 | 53.436 / 4.383 | 输出（`runs/product-normal/stdout.log`） · 环境与计时（`runs/product-normal/summary.json`） |
| `cf9d724a` LLVM 无采样 | 通过，两批完整 | 56.284 / 5.315 | 输出（`runs/product-llvm/stdout.log`） · 环境与计时（`runs/product-llvm/summary.json`） |
| `cf9d724a` 普通同步采样 | 通过，两批完整 | 51.648 / 4.528 | 输出（`runs/product-sync-sample/stdout.log`） · 原始 fsync（`runs/product-sync-sample/sync.log`） · 计时（`runs/product-sync-sample/summary.json`） |

两个版本均捕获 10,415 次成功 `fsync`，含 4,148 个临时文件、6,243 次目录、24 次历史文件同步，按 SID 次数也完全相同。基线 2,059 对相邻暂存同步均串行，交付 2,059 对全部发生实际 syscall 区间重叠。1024 档的 1,029 对重叠 5.708 秒，1025 档的 1,030 对重叠 5.047 秒，合计 10.755 秒。两个版本的每一对均已返回才开始随后的三个目录 fsync，这三个目录调用仍按次序分别完成。表中的墙时还随 NVMe/Btrfs 当时耗时变化，收益归因采用物理重叠及同步次数实测。原 entry LLVM 90 秒失败仍是原件，本轮无探针同基线实测 85.911 秒通过。基线复算（`baseline-sync-verified.json`） · 交付复算（`product-sync-verified.json`） · 顺序交叉核对（`sync-chain-check.json`）

## 相关回归与门禁

| 交付 ELF 或源码门禁 | 实际结果 | 原件 |
|---|---|---|
| 普通 `storage::` | 137 过、0 败，原盘 44.41 秒。包括 metadata 5 项、cutback、回迁、真实 OS 失败、取消、关闭、旧／新 proof 与大历史原样回归。 | 输出（`runs/storage-regression/stdout.log`） · 计时（`runs/storage-regression/summary.json`） |
| LLVM `storage::session::metadata::tests::` | 5 过、0 败。受验 profile 合并自交付原盘 LLVM 高水位和本定向套件，保留二进制指纹与 raw profile。 | 输出（`runs/metadata-llvm/stdout.log`） · 计时（`runs/metadata-llvm/summary.json`） · 定向 profile（`profiles/product-targeted.profdata`） · 两文件定向行覆盖（`logs/profile-two-files.log`） |
| `cargo build --locked --bin wing-gateway` | 退出 0。 | 构建（`logs/locked-build.log`） · 生产 ELF 指纹（`logs/locked-build.sha256`） |
| `cargo fmt --all -- --check`、`git diff HEAD^ HEAD --check`、注释检查 | 全部退出 0。全仓注释扫描 1,388 文件，0 违规。 | fmt（`logs/fmt.exit`） · diff（`logs/diff.exit`） · 注释（`logs/comments.log`） |
| `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | 退出 101，B 的同一 `session/http/budget.rs`。生产 9 条，测试重报其中 3 条，本域无新增诊断。 | 严格日志（`logs/clippy-strict.log`） |

B 域声明为 `:8 MAX_SNAPSHOT_BYTES`、`:9 MAX_HTTP_HISTORY_BYTES`、`:10 MAX_WS_EVENT_BYTES`、`:11 MAX_PROJECTION_SOURCE_BYTES`、`:12 MAX_RESIDENT_EVENT_BYTES`、`:21 charge`／`:25 charge_event`、`:53 check_replay_event`、`:66 WsEvent`、`:109 event_resident_bytes`。接线需一并处理该域旧容量断言及其孤立计量，保留实际用于 owner/stream 内联与卸载判断的 `event_resident_bytes_bounded`。无 lint 豁免。定向 LLVM 样本没有分给整包生产覆盖率。整包、五项大型用例与最终覆盖率依约由汇合后验证负责。

原盘时长与实际磁盘负载相关。每个已接收的现有 metadata 写最多新起一个 scoped OS worker，与原存储 job 合流后才继续。线程创建错误和盘错误均是原存储错误路径的一部分。工作树和验证设施树已核对干净，所有隔离测试进程退出。时刻（`timestamps.log`） · 产品状态（`product-status.log`） · 设施状态（`facility-status.log`） · 进程（`process-cleanup.log`）
