> 来源 `T/D/config/commands.md`，原件第 1–50 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 验证命令

仓库根 `〔本地路径〕` 下执行。常规 Rust 构建统一设置 `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。所有黑盒监听为隔离的 `〔IP 地址〕` 临时端口。探针子进程使用专属 HOME、WING_HOME、会话目录、工作目录和 PATH 中的假 SSH，退出后核对 PID 与 ControlPath。

```text
m=T/D/config
cargo build --locked --jobs 2 --bin wing-gateway
cargo test --locked --jobs 2 -p wing-gateway --lib config:: -- --test-threads=4
cargo fmt --all --check
cargo clippy --locked --jobs 2 -p wing-gateway --all-targets -- -D warnings
git diff --check
python3 scripts/ci/comment_budget.py
```

`r0-build.log` 在 R0 代码下生成，随后复制 `target/debug/wing-gateway` 到材料的 `wing-gateway-r0`。R1 日志以 `r1-` 为前缀。测试隔离时只对子进程设置 HOME 和 WING 目录，取消接收 `WING_SESSION_ID` 和 `WING_MODEL_NAME`，cargo 使用仓库现有 Rust 工具链和共享构建缓存。

```text
mkdir -p "$m/py-baseline"
git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95 | tar -x -C "$m/py-baseline"
(cd "$m/py-baseline" && SETUPTOOLS_SCM_PRETEND_VERSION=0.1.0 uv sync --locked --offline)
"$m/py-baseline/.venv/bin/python" "$m/verify/probe.py" py "$m/py-baseline/.venv/bin/wing-gateway" "$m/py-gateway.log"
"$m/py-baseline/.venv/bin/python" "$m/verify/probe.py" r0 "$m/wing-gateway-r0" "$m/r0-gateway.log"
"$m/py-baseline/.venv/bin/python" "$m/verify/probe.py" r1 "$PWD/target/debug/wing-gateway" "$m/r1-gateway.log"
```

探针标准输出为 `py-probe.log`、`r0-probe.log` 和 `r1-probe.log`。锁定版本为 HTTPX 0.29.0、HTTPcore 1.0.9、h11 0.16.0、Uvicorn 0.55.0、websockets 17.4。HTTP 材料明确用 `Accept-Encoding` 缺省的契约路径。额外压缩及分块口径由生产回归 `proxies_real_http_streams_gzip_and_downstream_disconnect` 验证。

返修后的相同命令见 `final-{build,test,clippy,fmt,diff,comment-budget}.*`。加测以下冻结探针，退出码和标准输出分别在 `final-probe.*`、`review-final.*`、`files-{r0,py,r1}.*`，网关 stderr/stdout 单列保存。

```text
"$m/py-baseline/.venv/bin/python" -B "$m/verify/review_probe.py" py "$m/py-baseline/.venv/bin/wing-gateway" "$m/review-final-py-gateway.log"
"$m/py-baseline/.venv/bin/python" -B "$m/verify/review_probe.py" fixed "$PWD/target/debug/wing-gateway" "$m/review-final-gateway.log"
"$m/py-baseline/.venv/bin/python" -B "$m/verify/files_probe.py" r0 "$m/wing-gateway-r0" "$m/files-r0-gateway.log"
"$m/py-baseline/.venv/bin/python" -B "$m/verify/files_probe.py" py "$m/py-baseline/.venv/bin/wing-gateway" "$m/files-py-gateway.log"
"$m/py-baseline/.venv/bin/python" -B "$m/verify/files_probe.py" r1 "$PWD/target/debug/wing-gateway" "$m/files-r1-gateway.log"
```

## Provider B2 组装基线返修

起点 `c97a381b164b085a689eeb27b7c870d478adb842`。独立验证 Git 库中的 `provider_wide.py` 与 `provider_wide_fixture.py`，后者由只读 D/provider 探针复制后裁剪。`wide/c97-gateway` 为从起点构建的二进制。`wide/` 有 `r0`、`before`、`py`、`final-r1` 原始探针和网关日志。net/PID namespace 内启动全新的回环、HOME、WING_HOME、XDG 和会话目录。

```text
m=T/D/config
PY="$m/py-baseline/.venv/bin/python"
unshare -Urnpf --mount-proc bash -c 'ip link set lo up && exec "$@"' provider-wide \
  "$PY" -B "$m/verify/provider_wide.py" r1 --binary "$PWD/target/debug/wing-gateway" \
  --scratch "$m/wide" --gateway-log "$m/wide/final-r1-gateway.log"
```

同一命令的 `before` 使用 `wide/c97-gateway`，`r0` 使用 `wing-gateway-r0`，`py` 由锁定解释器启动 `wing.gateway.cli`。Rust 门禁沿用上面的 build、fmt、clippy、diff 和注释命令，追加 `cargo test --locked --jobs 2 -p wing-gateway --lib provider:: -- --test-threads=4`，最终日志均以 `wide/final-` 开始。
