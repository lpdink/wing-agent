> 来源 `T/A/accept/facility/README.md`，原件第 1–71 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 独立验收设施

本仓库的验收对象是 R1 明确集成 SHA。行为依据固定为 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。仅 Hook 原件固定为 `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 用于预核对入口。Go 性能参照不进入本门禁。

## 运行方式

所有正式阶段在收到 R1 SHA 后由原会话执行。目录名与证据运行名每次新建。以下命令在 `rp-A-accept` 中运行，`R1` 由正式交接提供。脚本要求已核定 R1 的完整 SHA，核对源树干净，完成后复核源 SHA、tree 和锁文件。

```text
A=T/A/accept
W=〔本地路径〕
F=$A/facility
B=3969411147d84ad89946a90a1cc1a3e16a94dc95
H=345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac
ID=r1-01
: "${R1:?set R1 to the approved full commit SHA}"
git -C "$F" rev-parse HEAD 'HEAD^{tree}'
git -C "$F" status --porcelain
(cd "$A/seed" && sha256sum --strict -c "$A/evidence/tool-seed.sha256")
for stage in release default coverage; do
  WING_WORKTREE_ROOT="$W" scripts/dev/new-worktree.sh "rp-A-accept-$ID-$stage" "$R1"
done
WING_WORKTREE_ROOT="$W" scripts/dev/new-worktree.sh "rp-A-accept-$ID-base" "$B"
WING_WORKTREE_ROOT="$W" scripts/dev/new-worktree.sh "rp-A-accept-$ID-hook" "$H"
E=$A/evidence
M=$E/$ID.json
/usr/bin/python3 -IB "$F/batch.py" plan "$ID" "$R1"
for stage in release default base hook coverage; do
  rc=0
  /usr/bin/python3 -IB "$F/batch.py" run "$M" "$stage" || rc=$?
  printf '%s exit=%s\n' "$stage" "$rc"
done
/usr/bin/python3 -IB "$F/batch.py" audit "$M"
```

按顺序执行各命令并保留退出码。第一条 release 失败即无双树产物绑定。后续独立门禁即使有失败也需继续取证，各次正式失败与后续定向复跑分别留档。使用同机无重叠的正式门禁运行，记录宿主负载、磁盘和工具链版本。预检时的缓存复本已在 `seed`，不可用时补齐独立依赖缓存并记录来源、版本和摘要。`uv sync --locked` 和 Cargo locked/offline 在隔离内验证依赖。测量遇到缓存、进程证据、路径或工具不兼容时须先定位设施问题并保存原始失败。

## 原双树与默认门禁

- `Makefile` 的 `build-probe-wing` 在各自本树 target 中重新构建 `wing`，`test-probe` 通过 `uv run pytest libs/wing-probe/ --timeout=120` 运行。原 `getconf` 公式、loadfile、默认并行和场景时限按源保留。采集记录 pytest 阶段、JUnit、原有按失败转储和 syscall 原件。实际 `execve` 关联启动方 TID、子 PID 和用例窗口，监听证据关联线程组、端口和 socket inode。保留每一尝试的终态。原实例锁拒绝按同根第二进程退出 75 和该原场景通过入账。实际端口冲突须保留同端口 EADDRINUSE 与原用例后续监听。其他无监听、缺归属或收尾异常都在审计列出。Hook 路径保留 raw 空值并按 PY 解析有效会话根。
- `libs/wing-probe/wing_probe/env.py` 选择 `WING_GATEWAY_BIN`，双树同一绝对 release ELF。`test_fleet_gateway.py` 两项和 `test_http_gzip.py::test_fleet_proxy_gzip` 显式用脚本启动自身 venv 的 Python 和同树 `libs/core/tests/_fleet_gateway.py`。两组 `tests/test_env_{readiness,teardown}.py` 有显式替身。普通启动证据必须归属于相应候选或默认本树 Python。固定 Python 和替身通过只证明各自路径。禁止把固定 Python 的 Fleet 成绩归给 R1。
- `Makefile` 的 `make check`/`make test` 通过 `scripts/collect_output.sh` 落独占分组日志。`make test` 的真实 Probe 使用本树 venv Python launcher。默认门禁另外记录普通锁定 gateway build、包测试、fmt 和包 clippy。文件、工具实际路径和版本均在各证据目录下。默认门禁另存 R1 同 SHA 的收集清单，允许新增节点，报告冻结原节点缺失。R1 新增、修改和删除的测试需结合源码核对。
- `contract/probe-nodes.txt` 来自本轮两树实际 `--collect-only` 同序集合。Linux 大小写敏感文件系统上的原 skip 由 `test_no_deferred_materialization.py::test_file_claim_alias_adopts_the_existing_memory_session` 自身判断。其他 skip、xfail、缺阶段、收集不同和 worker 异常都保留为异常。原 pytest 退出、Make 退出、源码复核退出、进程证据缺口、设施归档失败和最终准入分别记录。
- `contract/hook-diff.sha256` 由固定 Git 对象的 `git diff --full-index` 生成。`contract/hook-candidates.tsv` 仅索引上一轮需要核读的 30 项及其触发机制。本轮重核首失败、Hook 对应代码变化、对树通过和仍受保护的业务判据，有歧义时以相同 selector 定向重跑并保存两侧原栈。原用例的非 Hook 失败继续计失败。共有的三条日志路径断言和一条 Python coverage 断言历史上是原红，本轮需重新观测，不设置豁免。仅 Hook 一侧的失败和 setup/teardown 异常同样保持原义。
- 四条共失败观察点见 `test_log_context.py` 的 `test_turn_logs_carry_correlation_and_relative_path`、`test_compact_and_release_logs_carry_session`、`test_parallel_turns_keep_their_own_log_context`，以及 `tests/test_env_coverage.py::test_stop_flushes_coverage_before_killing`。`.py` 路径匹配发生在 `_log_helpers.py`。coverage 探针使用本树 bootstrap、SIGUSR1、−9 和 Python shard 断言。独立 `.rs` 日志或 SIGTERM 结果可作为补证，主表仍保留原始判据。

定向复跑使用同一批 ELF、同两固定树和已核定的原 selector。保持原 Make 入口、timeout 和 worker 旗标，仅用同一源文件/原 selector 缩小选择。读取 focused strace 中 `_steer_prepare_gate.py` 实际使用的 `steer-prepare-ready`、`steer-prepare-release` 和 `steer-prepare-ack` FIFO，关联同一进程与阶段，核对 `LD_PRELOAD` 和候选 `prepare_input` 符号范围。定向跟踪比正式运行采更多 I/O。保留正式结果，定向运行只用于解释。

```text
NODE=libs/wing-probe/scenarios/test_probe_config_boot.py::test_assembly_failure_degrades_with_a_named_problem
"$F/gate" "$E/$ID-focus-01-base" "$W/rp-A-accept-$ID-base" "$B" focus "$E/$ID-release" "$R1" "$NODE"
"$F/gate" "$E/$ID-focus-01-hook" "$W/rp-A-accept-$ID-hook" "$H" focus "$E/$ID-release" "$R1" "$NODE"
```

逐项归因以 `contract/hook-disposition.tsv` 字段写入新材料目录。批次 `summary.json` 保留原门禁退出与证据绑定异常，`pair.json` 保留逐项原结果，`hook_review_candidates` 只索引原版 call 失败且 Hook 完整通过的候选。脚本不给候选自动豁免。人工判定以 R1 原始证据重新核对每一项。区分业务 teardown 报错和设施附加归档失败。附加写入失败可在 `artifact_issues` 追溯。正式 trace 的观察开销依据本轮日志评估，原时限保持。

## 生产后端单测覆盖率

`cargo llvm-cov show-env --sh` 获取插桩环境，保持默认生产 cfg。`cargo test --no-run --locked -p wing-gateway --lib --bin wing-gateway` 只取 Cargo metadata 识别出的本包 lib/bin 单测可执行文件。分别直接执行两个完整 harness，依各自 PID、LLVM 签名和 exec trace 取 `.profraw`，合并后从两对象导出 LCOV。Build-only profile、运行期其他程序的 profile、旧 profile、默认套件、Probe、doctest、集测、依赖和其他 workspace 包均不参与计分。测试不通过时，即使达到 90% 也判失败。

空 profile 使用同 SHA 独立非测试 `cargo build --locked -p wing-gateway --lib --bin wing-gateway` 插桩编译的主 ELF 和 rlib 全部有覆盖段的成员。复核合并 map 等于两者行并集。分母按当前 Git 路径和行号去重，取单测与生产映射的并集，减去经 Rust 模块归属和 `cfg(test)` 证明的测试专属文件或区间。生产映射中已知测试初始化字段的跨行区域只在对应当前 `cfg(test)` 字段、源码和生产区域输出能够证明时排除，其他重合拒绝自动判分。生产对象映射中的仅生产可达或零命中行计漏。进程 `main` 必须确实出现在生产 bin 映射。不能只用普通 `cargo llvm-cov --summary`。

分子是上述源行中单测正命中的行数。整数比较 `10 × 命中 ≥ 9 × 分母`。`score/result.json` 列出每文件分子分母、漏行、单测独有与生产独有的映射。`score/inventory.json` 与 `score/source-audit.json` 单列未映射行、失活平台代码和测试区间。SQL 迁移另列。把未映射生产 Rust 源行加入的保守比率独立报告，90% 使用上一轮真实 LLVM 映射分母。当前 Rust AST、cfg 或文件树变化若超出现有分类能力，须拿 R1 新原件复核并在验证仓库重新冻结依据。

## 隔离和原始证据

`isolate` 清空测试子环境并独立隔离 PID、IPC、挂载和网络，只启 loopback。实际编排环境仍由外层 `wing` 持有。sandbox 隐藏宿主家目录，绑定专属材料、当前 checkout 和只读 common Git 元数据。使用专用 HOME、WING_HOME、会话、临时目录和缓存，测试执行降回普通用户。构建 jobs 固定 2，checkout `target` 覆盖为每次独立空目录。覆盖采集 checkout 只读，单测和生产插桩使用不同空 target。命名空间退出回收其进程，留存端口和 PID 的命名空间身份。raw trace、日志和打分复算输入分别保存，正式结果只能消费本轮对应候选与源树的原件。

## 准备期复跑

在新的证据运行目录按需要选择 `gate collect`、`gate smoke`、`gate xdist-smoke` 或 `gate hook-smoke`，输入与对应固定 SHA 一致的独占树。`collect` 只跑 `make -n test-probe` 和 pytest 收集。两个真实 Hook 烟测用 Python 校准存储故障和同根实例锁。`probe-audit.py` 取同名 smoke 模式和对应新证据目录。迷你 LLVM 工具与测试源码见 `fixtures/llvm` 及 `fixtures/llvm-failed`。将对应夹具复制到材料目录，独立 `git init` 并提交，然后执行 `llvm-smoke <新证据目录> <独占原版树> <已提交夹具目录> [low|failed-unit]`。可对本次指定原件执行 `/usr/bin/python3 -IB selfcheck.py "$A/evidence"`。这些程序不产生正式 R1 结论。
