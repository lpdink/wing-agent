> 来源 `T/D/drain/tools/ledger.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 证据台账

| 材料 | 身份与结果 |
|---|---|
| `evidence/original/` | C 原批 `evidence/llvm-l/stdout.log:1286–1295` 原样摘录和原件 SHA。该批 1221 过、目标唯一失败、5 ignored。`comparison.log` 单列同 SHA 常规轮目标通过及较早 LLVM 轮目标通过。 |
| `evidence/diagnostic-build/`、`evidence/diagnostic/` | 精确 `99e6e796039864ea364efabaca82f5f75926b0c1` 加设施内诊断补丁，原 LLVM wrapper/exec-only seccomp tracer。PID `[〔本地编号〕,〔本地编号〕,〔本地编号〕]`，预期反例 101。`frozen-elf.sha256` 绑定诊断 ELF 独立副本。 |
| `evidence/source/`、`evidence/python-group/` | 锁定 PY helper 和调用源码、真实组 shell，退出 0。R0 `Process::start/settle`、旧用例及与起点相同的 `Cleanup` 文件。 |
| `evidence/default-build/`、`evidence/default-tests/` | 交付源码，常规锁定编译与九个定向用例。 |
| `evidence/llvm-build/`、`evidence/llvm-tests/` | 同源码，原 `cargo llvm-cov show-env --no-cfg-coverage --no-cfg-coverage-nightly`、实际 `instrument-coverage` 和 `strace --seccomp-bpf` exec-only，九个定向用例。 |
| `evidence/locked-build/`、`evidence/clippy/` | 锁定离线网关 bin 构建，网关 `--all-targets -- -D warnings`。 |
| `evidence/{fmt,diff-check,comments,comments-selftest}.log` | fmt 检查、diff 检查、注释预算和自检。`product-commit.log` 另含正常 pre-commit 格式门禁。 |
| `evidence/acceptance.json` | 二进制 SHA、诊断先后、两组用例和隔离 PID namespace 残余复算。 |

两次原件以外的设施装夹问题均保留。`evidence/diagnostic-splice-first.log` 记录初版按 R0 缩进拼接未命中，已在首次网关编译前修正。冻结设施时发现 diff 嵌套空白上下文，移除空行前缀后在独立临时索引对起点执行 `git apply --check --cached`。未修改测试时限或重复运行争取通过。诊断的 101 是刻意保留的原断言反例，且在断言前已证实物理回收。

常规 9/9、原 LLVM 插桩 9/9。locked build、严格 Clippy、fmt、diff、注释与自检均退出 0。Clippy 仍打印 Cargo manifest 既有 `tracing-appender`、`walkdir` 未使用依赖警告。两个工作树交付时均干净，`acceptance.json` 的 `residual` 为空。
