> 来源 `T/C/agent/formal-compact/commands.md`，原件第 1–30 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Formal compact · Rust 夹具与正式采集器复现

原独占工作树起点 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，交付 `99e6e796039864ea364efabaca82f5f75926b0c1`。全量 Rust 只运行 `wing-gateway` 域，跳过原 `make test` 的其他 Rust 套件和 Python 分支。A 的正式采集器、输出和红态保持封存。`original/` 仅为命令和失败的独立只读副本。`seed/` 从锁定依赖种子独立复制。没有借用 A 的测试 ELF 或运行目录。

隔离器使用空环境、私有 user/PID/net/mount/IPC 命名空间与私有 procfs，宿主 home 遮盖，只开放本阶段源码与产物，并降至 UID 〔本地编号〕。网络仅有私有回环，`TMPDIR`、HOME、WING_HOME 和会话根每次独立。数据目录均置于 `/dev/nvme0n1p5` 的 Btrfs。Cargo jobs 2，`ulimit -n` 16384，Rustc 1.100.1，strace 7.3，LLVM 23.1.5。源副本只读，测试单独把 profile 输出到当次目录。

```text
P=T/C/agent/formal-compact
F="$P/facility"
for mode in default llvm; do
  "$F/isolate" "$P/evidence/build-base-$mode" "$P/baseline-src" ro "$F/build.sh" "$mode" "$P/evidence/build-base-$mode" "$P/artifacts/base-$mode"
  "$F/isolate" "$P/evidence/build-final-$mode" "$P/delivery-src" ro "$F/build.sh" "$mode" "$P/evidence/build-final-$mode" "$P/artifacts/final-$mode"
done
for run in 'default focus' 'llvm focus' 'default counted' 'llvm counted' 'default stages' 'llvm stages'; do
  read -r mode diagnostic <<< "$run"
  "$F/isolate" "$P/evidence/base-$mode-$diagnostic" "$P/baseline-src" ro "$F/run.sh" "$mode" lib "$diagnostic" "$P/evidence/build-base-$mode"
done
"$F/verify.sh"
/usr/bin/python3 -IB "$F/readout.py" "$P/evidence" > "$P/readout.json"
```

复跑须使用全新的输出目录。只复制这份设施及其锁定种子，并重绑定路径。`verify.sh` 顺序跑默认 bin/lib/doc，随后 LLVM bin/lib/doc，并产出已绑定的 LCOV。默认 lib 采用正式 `--test-threads 2` 与广过滤 strace；LLVM harness 缺省线程、`nproc=16`，使用原 `--seccomp-bpf -e trace=execve,execveat`。LLVM doctest 为本轮补充，未计入 unit 覆盖率。每次所有原测试判据保持。实际命令（`execution-chain.log`）

`focus` 使用该模式的正式 tracer；`plain` 无 tracer；`counted` 无 tracer且 interpose libc 的 `write/writev/pwrite64/pwritev64`，按文件累计调用与真实返回字节，在已成功 fsync 后 hardlink 保全物理原件；`stages` 在无 strace 的独立 GDB 运行中仅采稀疏候选准备、分别编码、fsync、persist、读回、guard 删除和通知点。每次都运行完整两样本、原 10 秒与全部 apply 断言。物理快照是测量独立副本，正式 gates 不加载计数器。GDB 以同一 ELF 的 `nm/objdump` 重新定位，不复用旧地址。`seccomp-child-matrix` 用同隔离器验证 0/32 个子线程 `write` 的停顿差，`seccomp-check` 记录 exec-only BPF 确实装载。

初次基线两个 `cargo test --no-run` 的真实编译已成功，随后设施按注册表 package ID 格式筛选本地 Cargo 路径 ID，误判无 harness。原日志保留。修正后使用同一已构建 ELF，哈希与 `cargo` JSON 绑定。未重跑这两个基线构建求绿。

单域默认整包按正式 wing-gateway harness 的 `--test-threads 2` 独立执行。受本轮只跑 Rust 网关域的范围约束，没有其它 workspace harness 或 Python 测试争用。这里不将单域输出当作原 `make test` 复判。

首份默认全包的目标用例通过，独立 UnixListener 用例因本阶段深路径触发 `SUN_LEN`，首次整包原件为 `evidence/final-default-lib`。已保留并在原实际数据盘用更短目录进行环境修复对照。默认 bin 和 doc 首份结果直接保留为各自门禁。暂停编排 shell 直到正在执行的默认 doc 自行结束，然后结束原编排，后续 `verify-short.sh` 顺序运行同一 ELF 的 `default-l`（105 B socket）、`llvm-b`、`llvm-l`（102 B socket）和 `llvm-d`。该恢复只替换测试根目录名，保持测试、采集器与运行条件，不改变产品调度或判据。
