> 来源 `T/D/background/verification/README.md`，原件第 1–68 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 验证命令

工作目录是实施树 `rp-D-background`。`R0` 保持基线提交，验证副本通过 `new-worktree.sh` 创建。`T` 是 D/background 材料根。

```text
T=T/D/background
R0=〔本地路径〕
R1=$PWD
V="$T/verification"
CFG="$R1/crates/wing-gateway/src/config/fixtures/minimal.yaml"
export CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
(cd "$R0" && cargo build --locked --bin wing-gateway)
cargo build --locked --bin wing-gateway
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$V/isolate.sh"
cargo test --locked -p wing-gateway services:: -- --test-threads 8
cargo fmt --check
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
git diff --check
python3 scripts/ci/comment_budget.py
```

真实网关脚本使用 TCP 环回监听和私有 PID、网络、HOME、WING_HOME、会话目录。`gate.c` 仅读取该脚本继承的管道并在临时网关进程中截取实际系统调用。文件 SQLite 触发器用于真事务失败断言。WS Provider 只对隔离网关提供固定测试响应。

```text
cc -shared -fPIC -Wall -Wextra -Werror "$V/gate.c" -ldl -o "$T/gate.so"
WS_PY="$R1/.venv/bin/python"
uv pip install --python "$WS_PY" websockets==16.1
for version in r0 r1; do
    case "$version" in
        r0) tree="$R0" ;;
        r1) tree="$R1" ;;
    esac
    binary="$tree/target/debug/wing-gateway"
    "$V/isolate.sh" python3 -B "$V/gateway_http.py" "$binary" "$CFG" "$T/gate.so" "$T/$version-gateway.log" "$version"
    "$V/isolate.sh" python3 -B "$V/gateway_http.py" "$binary" "$CFG" "$T/gate.so" "$T/$version-setup-gateway.log" "$version" --setup
    "$V/isolate.sh" "$WS_PY" -B "$V/gateway_ws.py" "$binary" "$CFG" "$T/gate.so" "$T/$version-gateway-ws.log"
done
```

`r0-replay.sh` 从 R0 Git 归档构造一次性副本，把受审 R1 提交中直接验证四个门槛的测试放到该副本。`coverage.sh` 插桩当前 `wing_gateway` libtest 二进制，在私有环境运行完整库套件，使用与 Rust LLVM 版本一致的 `llvm-profdata` 和 `llvm-cov`。报告排除依赖、测试源和生成的 Unicode 数据表，区域和行覆盖分开列出，本域总计仅聚合 `services/` 中本组业务文件。隔离 runner 去除 DAC 覆盖能力，以保留真实 Unix 权限错误。

```text
"$V/r0-replay.sh"
"$V/coverage.sh" final-coverage
```

返修后的公开后台场景由同一隔离 runner 执行。Usage 从普通历史的无换行尾读到目录创建时间。Memory 通过真实 SQLite 触发器报告后段失败，关闭及移除故障后重启只补回该段。

```text
"$V/isolate.sh" python3 -B "$V/gateway_background.py" "$R1/target/debug/wing-gateway" "$CFG" "$T/gate.so" "$T/return-background-gateway.log"
```

## 组级 Audit 后续返修

产品基线 `b601787adb3258bf5029fb66f7e43a089d69e12d`，本域返修 `0dbfe2295a4d7a148b490cfcd3907addd0afbc69`。命令从 D/background 产品树执行。三项基线反例的失败是命令的预期，设施核对准确失败阶段。边界实验只向一次性归档副本附加测试，不改变产品历史或接线。

```text
T=T/D/background
V="$T/verification"
"$V/isolate.sh" "$PWD/.venv/bin/python" -B "$V/group-python-sqlite.py"
"$V/group-audit-negative.sh"
"$V/group-boundaries.sh" c-read
"$V/group-boundaries.sh" reviewed-gates
"$V/group-boundaries.sh" audited-stock 0dbfe2295a4d7a148b490cfcd3907addd0afbc69
"$V/coverage.sh" group-coverage
```

返修的 `group-audit-tests-first.log` 为 `cargo test --locked -p wing-gateway --lib 'services::ops::' -- --test-threads 4`。全包从同一提交执行 `cargo test --locked -p wing-gateway -- --test-threads 4`。两者经 `isolate.sh` 作为 Cargo runner，编译 `CARGO_BUILD_JOBS=2`，dev/test debug 和 incremental 均关闭。真 HTTP/WS 沿用前文命令，对应 `group-{background-http,http,setup-http,ws}.log`。
