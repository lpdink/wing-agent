> 来源 `T/C/agent/phase5/commands.md`，原件第 1–20 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Phase5 复现

隔离启动器 `../isolated.sh` 建立独立 PID、网络、procfs、回环端口、HOME、WING_HOME 和临时根，清除 Wing 编排身份和当前网关相关变量。本阶段的每个网关先后有独立会话目录和进程。PY 使用 `3969411147d84ad89946a90a1cc1a3e16a94dc95` 源归档、原 `uv.lock` 和复制的锁定解释器环境。Rust 的 R0、phase4、双亲基线与交付均从本阶段的干净归档独立锁定构建。编译 jobs 2。

```text
T=T/C/agent
P="$T/phase5"
export AGENT_TEST_CARGO_HOME="$T/cargo-home"
(cd "$P/delivery-src" && bash "$T/isolated.sh" "$P/build-delivery-env" cargo build --locked --offline --bin wing-gateway)
(cd "$P/delivery-src" && bash "$T/isolated.sh" "$P/test-env" cargo test --locked --offline -p wing-gateway --lib -- platform::ws:: tools::host:: boundary::tools:: --test-threads=2)
(cd "$P/delivery-src" && bash "$T/isolated.sh" "$P/clippy-env" cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings)
bash "$T/isolated.sh" "$P/fmt-env" cargo fmt --all -- --check
git diff 82fa09652293462f863481d47a061d3bdfd36520 HEAD --check
python3 scripts/ci/comment_budget.py
cc -Wall -shared -fPIC "$P/facility/listen-ready.c" -o "$P/facility/listen-ready.so" -ldl
```

`facility/run.sh MODE GATEWAY PROTOCOL CASE` 为公开驱动。`MODE` 为 `r0`、`phase4`、`base`、`py` 或 `final`。PY 时 `GATEWAY` 为 `python`。其余用对应 `gateway-*`，`final` 用 `gateway-delivery`。两个协议为 `openai` 和 `anthropic`，共同输入为 `plain`、`wide`、`mixed`。PY 与最终版另做 `cancel`、`disconnect`、`timeout`、`forbidden` 和 `bash-deny`，OpenAI 加 `nonfinite`。`timeout` 是额外的隔离宿主场景，采用 1 秒远端业务截止让真实 host 保持等待，终态后 host 再回送迟到的结果。原生产时限、原测试配置和压力用例保持原值。

每个日志首行的 `artifacts=` 给出独立运行目录。`case/host-raw.jsonl` 保留实际工具宿主原始帧，`case/provider-{request,response}-*` 为假 Provider 实际收发，`case/live-raw.jsonl`、`http-cold.json`、`ws-cold.json` 和 `sessions/*/history.jsonl` 可并读。`facility/compare.py` 按宿主实际帧去除动态 `call_id` 后逐字节对照 PY 与最终版。所有新设施先在步骤外部的 `facility/.git` 冻结。
