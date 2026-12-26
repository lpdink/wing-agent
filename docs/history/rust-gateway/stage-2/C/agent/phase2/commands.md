> 来源 `T/C/agent/phase2/commands.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 第二轮隔离命令

使用本步骤 `isolated.sh`。每次执行有独立 PID、网络、挂载、procfs、回环地址、临时目录、HOME 和 WING_HOME。脚本清除编排身份和网关覆盖，丢弃额外 capabilities。Cargo 使用步骤专用 `cargo-home`，jobs 2、锁定、离线。归档和构建位置都在 `phase2`。Python 从锁定提交导出源，解释器及依赖来自步骤复制的 venv，去掉指向外部源的 editable 路径。

```text
T=T/C/agent
P="$T/phase2"
export AGENT_TEST_CARGO_HOME="$T/cargo-home"
bash "$P/build.sh" delivery "$P/delivery-src"
bash "$P/build.sh" gate-delivery "$P/gate-delivery-src"
"$P/facility/run.sh" base "$P/base-gateway" same_target_todos
"$P/facility/run.sh" py "$P/facility/python-gateway" same_target_todos
"$P/facility/run.sh" r0 "$P/r0-gateway" same_target_todos
"$P/facility/run.sh" base-gate "$P/gate-peer-base-gateway" prep_order
"$P/facility/run.sh" order-final "$P/delivery-gateway" same_target_todos same_target_mixed same_target_order independent_mutations mutation_failure_release remote_disconnect
"$P/facility/run.sh" final-gate "$P/gate-delivery-gateway" prep_order
"$P/facility/run.sh" delivery-selection "$P/delivery-gateway" mutation_selection
bash "$T/isolated.sh" "$P/delivery-unit-env" cargo test --locked --offline -p wing-gateway --lib -- agent:: tools:: --test-threads=2
bash "$T/isolated.sh" "$P/fmt-delivery-env" cargo fmt --all -- --check
git diff 561420da --check
python3 scripts/ci/comment_budget.py
(cd "$P/base-src" && bash "$T/isolated.sh" "$P/base-clippy-env" cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings)
(cd "$P/delivery-src" && bash "$T/isolated.sh" "$P/delivery-clippy-env" cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings)
```

D 源设施与本地冻结记录见 `original-d`、`facility/.git` 和 `provenance.log`。门控版只在归档拷贝上注入，发布 ELF 由未注入的产品提交归档构建。各运行的 `artifacts=` 记录指向物理输入、会话 JSONL、私有网关日志和配置。执行身份及通知、精确时刻、模型和工具见 `provenance.log`、`result-index.log` 和对应日志。

同选区单测基线对照从干净的 `base-src` 运行完全相同过滤和并发参数，隔离目录改为 `base-unit-env`，输出 `base-unit.log`。对照保留失败输出，供 Aside 和 Compact 所属步骤接线。
