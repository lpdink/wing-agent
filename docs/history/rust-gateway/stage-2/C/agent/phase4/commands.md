> 来源 `T/C/agent/phase4/commands.md`，原件第 1–24 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Phase4 隔离复现

基线 `1635e1ab62ebc44050dd69021dcf9437c56deee5`、R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 和交付分别从干净 Git archive 构建。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 以独占 archive 和复制的锁定依赖运行，去掉 editable 源引用。每例拥有独立的 PID、网络、procfs、回环端口、临时目录、HOME、WING_HOME 和会话。隔离启动器清除现行 Wing 身份及网关变量。Cargo jobs 2，锁定且离线。未接触当前网关和真实数据。测试 Provider 仅在回环运行，配置 `max_retries: 0`。

```text
T=T/C/agent
P="$T/phase4"
export AGENT_TEST_CARGO_HOME="$T/cargo-home"
(cd "$P/release-src" && bash "$T/isolated.sh" "$P/build-release-env" cargo build --locked --offline --bin wing-gateway)
(cd "$P/release-src" && bash "$T/isolated.sh" "$P/clippy-release-env" cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings)
bash "$T/isolated.sh" "$P/test-release-env" cargo test --locked --offline -p wing-gateway --lib -- provider:: agent:: tools:: services::memory:: session::http:: --test-threads=2
bash "$T/isolated.sh" "$P/fmt-release-env" cargo fmt --all -- --check
git diff 1635e1ab62ebc44050dd69021dcf9437c56deee5 HEAD --check
python3 scripts/ci/comment_budget.py
# Read the delivered matrix and the exact uninstrumented evidence directory for each run.
cat "$P/original-release.tsv" "$P/effects-release.tsv" "$P/effects-anthropic-release.tsv" "$P/todo-release.log"
"$P/py-env/bin/python" -B "$P/facility/compare.py" "$P" release
```

原始矩阵在 `run-original.sh` 中自动分配隔离环境。对 R0、合流基线、PY 和交付分别运行 OpenAI SSE、Anthropic delta 与 Anthropic 初始块的宽整数、140 层和 1100 层组合。补充 `run-effects.sh` 覆盖真实审批、远端、I/O 副作用、冷开读取与恢复。逐次的请求原文、生成 SSE、WS 帧、网关日志、独立 GET 原文及磁盘历史均在 `runs/`。单个日志的 `artifacts=` 指向该例独享目录。初始 Xdeep 原件在 `original-xdeep/`，验证改动在独立 `facility/.git` 冻结。初版夹具把取消绑到错误的 RID，并误将 Python `done` 当作带结果载荷的事件，早期日志保留。最终按 SID 对取消，按对应 `turn_result` 对恢复，并保留 Done 到达断言。

非流式 Python 使用 `sync-native.py` 经独立 TCP Provider HTTP，Rust 对照为 `sync_providers_keep_deep_arguments_and_exact_numbers_from_http`。锁定 Pydantic 的本地解析、各导出深度与非有限分别见 `native-generated.log` 和 `native-event.log`。原 64 Todo 设施复制到本轮并固定在相同独立 Git。

`listen-ready.so` 由冻结的 `facility/listen-ready.c` 以 `cc -Wall -shared -fPIC facility/listen-ready.c -o facility/listen-ready.so -ldl` 本地构建。此本地二进制已列入设施 `.gitignore`。
