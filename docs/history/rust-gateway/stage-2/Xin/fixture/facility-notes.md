> 来源 `T/Xin/fixture/README.md`，原件第 1–50 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xin 入站 HTTP 独立取证

产品工作树 `〔本地路径〕`，立足 `14ebaec0f1e65fd260a773cb4493f4b67b59de97`。本库只含隔离验证夹具和日志索引。复用 B 组 `phase2/http/fixture` Git `313b89f84115dece9658fa72b29aaa737cb7d993` 的 `tcp.py`、`python_gateway.py` 和基线载入方法。三个基线均在本组新隔离进程运行。Rust 工件为本组重新 locked build，Python 源码由本组 `git archive` 提取。

`run` 为每次调用新建用户、PID、网络与 proc 挂载 namespace，仅启 loopback，清理继承环境和额外能力，使用本组 HOME、WING_HOME、会话根和临时目录。每个网关进程用临时合成配置、独立会话根及内核分配的端口。仅使用本机已缓存的锁定依赖。Cargo jobs 和域测试线程数均为 2。

从冻结产品工作树执行。复验时为新的探针运行使用新标签，保存网关 stderr/stdout 及探针 stdout。

```text
X=T/Xin
P=〔本地路径〕
mkdir -p "$X"/{logs,isolation/{home,wing,sessions,tmp,python,r0,coverage/raw}}
git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95 libs/core uv.lock | tar -x -C "$X/isolation/python"
cp "$X/fixture/python_paths.py" "$X/isolation/python/paths.py"
git archive a97bd697550c1f79ef5fb9ee933c834252755772 | tar -x -C "$X/isolation/r0"
( cd "$X/isolation/r0" && "$X/fixture/run" cargo build --offline --locked --bin wing-gateway )
"$X/fixture/run" cargo build --offline --locked --bin wing-gateway
for name in tcp boundary; do
  "$X/fixture/run" "$P" -B "$X/fixture/$name.py" py - "recheck-py-$name"
  "$X/fixture/run" "$P" -B "$X/fixture/$name.py" rust "$X/isolation/r0/target/debug/wing-gateway" "recheck-r0-$name"
  "$X/fixture/run" "$P" -B "$X/fixture/$name.py" rust "$PWD/target/debug/wing-gateway" "recheck-frozen-$name"
done
( cd "$X/fixture/representation" && "$X/fixture/run" cargo test --offline --locked --test representation -- --test-threads=2 --nocapture )
"$X/fixture/run" "$X/fixture/check-identity"
"$X/fixture/run" cargo tree --offline --locked -i hyper@1.13.0
"$X/fixture/run" cargo tree --offline --locked -i http@1.5.0
"$X/fixture/run" cargo test --offline --locked -p wing-gateway --lib platform:: -- --test-threads=2 --nocapture
"$X/fixture/run" cargo test --offline --locked -p wing-gateway --bin wing-gateway -- --test-threads=2
"$X/fixture/run" cargo fmt --all --check
"$X/fixture/run" cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings
"$X/fixture/run" git diff --check 14ebaec0f1e65fd260a773cb4493f4b67b59de97
"$X/fixture/run" python scripts/ci/comment_budget.py
```

`tcp.py` 对照 16 KiB 元数据和 Settings 业务结果，同为 422 时区分正文读取错误与真实业务校验。`boundary.py` 以 270–286 KB 内的短异名头隔离槽数，用尾随真实 Bearer 验证请求抵达保护路由，同时对照单字段名和 trailer 个数。`representation` 用锁定 `httparse` 与 `http` 在同一输入上分辨语法与表示边界。`check-identity` 对同一锁定 crates 使用两份编译元数据，先以同身份别名做正控，再验证异身份的 `Uri` 和 `OnUpgrade` 产生两个 E0308。依赖图中影响客户端的证据来自产品锁定图的 `cargo tree`。

真实系统错误复核使用 `"$X/fixture/run" "$P" -B "$X/fixture/os_errors.py" "$PWD/target/debug/wing-gateway"`。该夹具也来自 B 的上述 Git 提交。它使用本 namespace 已被真实 socket 占用的端口和子进程实际 FD 软硬上限。

生产入站行覆盖率从插桩的 `--lib platform::` 结果计算。传给 `run` 的环境参数为 `env RUSTFLAGS='-C instrument-coverage' LLVM_PROFILE_FILE="$X/isolation/coverage/raw/%p-%m.profraw"`，其后运行同一 `cargo test --offline --locked -p wing-gateway --lib platform:: -- --test-threads=2`。用 LLVM 23.1.5 的 `llvm-profdata merge -sparse` 汇总 raw profile，`llvm-cov export <日志记录的 test binary> --instr-profile=<合并文件> --format=lcov --skip-functions --skip-branches` 导出，选取 `platform/http.rs` 的 `DA`，保留第一处 `#[cfg(test)]` 前的生产行。

在本组目录执行 `sha256sum -c fixture/evidence.sha256` 可核对冻结时的原始结果、机制表和构建工件。

审查后补充断言在同一隔离环境运行。`metadata.py` 仅在 PY 启用透传 ASGI scope 观察器，核对真实鉴权和 Settings 请求在业务处理前后持有的完整元数据，保留生产读取与处理。`upgrade_prefix.py` 让真实网关在 TCP 同批数据就绪后接收握手与首个 masked Ping，验证 `connected`、首帧及正常的 101 后 Ping。协议解析使用锁定的 `websockets` Sans-I/O 客户端。

```text
"$X/fixture/run" "$P" -B "$X/fixture/metadata.py" recheck-py-metadata
"$X/fixture/run" "$P" -B "$X/fixture/upgrade_prefix.py" py - recheck-py-prefix
"$X/fixture/run" "$P" -B "$X/fixture/upgrade_prefix.py" rust "$X/isolation/r0/target/debug/wing-gateway" recheck-r0-prefix
"$X/fixture/run" "$P" -B "$X/fixture/upgrade_prefix.py" rust "$PWD/target/debug/wing-gateway" recheck-frozen-prefix
```
