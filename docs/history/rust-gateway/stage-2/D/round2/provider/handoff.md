> 来源 `T/D/round2/provider/handoff.md`，原件第 1–37 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第二轮退修交接

最终产品 `b0927d2750b233eeaa9a966e5e0315542f2d7238`，直接父提交 `e51cb7092152aee2b85fdaea16393965c24511ed` 修复配置启动 NSS。两提交直接接在 D+B `9e39af82ff9666dd13209277ace1d085657c6ef0`。独立验证仓冻结在 `0b65582b009ca4a9c83d7f43523de6a500840626`。对照 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。 二进制哈希（`logs/product-binaries.sha256`） · 冻结设施（`verification/README.md`）

## 结果

- **RetryPolicy** 从设置激活到真实 Provider 429、Agent notice、ACK、等待和取消贯通。4294967295 次预算与 2147483648.0 秒退避上界可激活。缺省首退避 3 秒和显式 0.125 秒均真实发生后重试，负延时原值通知，负次数无模型请求。`u64::MAX` 实际回执精确，取消时只有第一次调用，另一个 SID 按原路由成功。指数 41、1023 与 1024 对照锁定 Python。 候选公开结果（`logs/frozen-provider-candidate/run.log`） · 数值对照（`logs/frozen-python-numeric-semantics.log`）
- **宽数配置** `2^64` 和 `2^128+123` 的连接数及 Anthropic `max_tokens` 经设置保存、指纹、备份、回读、重载和真实请求验证。`image_max_bytes=2^64` 的真实上传 PNG 出现在 OpenAI 请求，显式 1 字节限制产生占位。配置校验失败保持主文件、备份和有效代；非法磁盘重载后同 SID 与另 SID 都继续从旧路由获得回复。 候选公开结果（`logs/frozen-provider-candidate/run.log`）
- **设置回执与取消** 四端两轮设置的 HTTP 指纹、备份与两具名 WS 的各一次顺序通知吻合，校验拒绝、409 stale 与实际 EACCES 500 保留原文件和备份。第二代系统提示真实出现在上游。原 TCP 断连、跨线程发布、断连后有序结算和 shutdown 用例通过。 候选原件（`logs/frozen-settings-candidate/summary.json`） · Rust 断言（`logs/gate-config.log`）
- **NSS** 当前 UID 有效 GECOS 65,536 字节，HOME 缺失，默认缓冲触发实际 ERANGE。R0 和 D+B 默认路径、绝对 WING_HOME 两案均退出 1。锁定 PY 和候选均通过两案，读取有效设置和模型；当前 UID 无记录时启动按错误退出，真实进程已回收。 R0（`logs/frozen-nss-r0/summary.json`） · D+B（`logs/frozen-nss-db/summary.json`） · PY（`logs/frozen-nss-py/summary.json`） · 候选（`logs/frozen-nss-candidate/summary.json`）

## 门禁

`build --locked`、`config::` 96 项、`provider::` 79 项、`retry` 33 项、Clippy、fmt、diff、注释扫描及注释自检均通过。过滤组有重叠。独立 D+B 与候选广范围 Agent 测试分别 82 过、2 败，均为已有的 Aside 和 Compaction loopback。早期设置测试的挂起、夹具纠正及已修复的 lint 提示保留原输出，最终门禁未减少业务夹具负载。D+B 与候选分别从固定 SHA 的独占源码归档重建。候选归档的 build、三个测试过滤组与 Clippy 全部通过，重建二进制与冻结网测二进制逐字节相同。 门禁日志（`logs`） · 独占归档二进制（`logs/archive-binaries.sha256`） · 注释及格式（`logs/style.log`） · 基线 Agent（`logs/baseline-agent.log`） · 候选 Agent（`logs/test-agenttests.log`）

```text
M=T/D/round2/provider
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
cargo build --locked --bin wing-gateway
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$M/verification/run-isolated"
cargo test --locked -p wing-gateway --lib config:: -- --test-threads=2
cargo test --locked -p wing-gateway --lib provider:: -- --test-threads=2
cargo test --locked -p wing-gateway --lib retry -- --test-threads=2
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
cargo fmt --all --check
git diff --check 9e39af82ff9666dd13209277ace1d085657c6ef0..HEAD
python3 -B scripts/ci/comment_budget.py
python3 -B scripts/ci/comment_budget.py --selftest
cargo tree --locked -e features -i serde_json -p wing
cargo tree --locked -e features -i serde_json -p wing-gateway
```

## 待决

- `extra_body` 的 135 层 JSON/YAML、共享 alias 和任意整数仍存在真实业务差异。候选面对深值及 alias 失败时保留上一代，合法 freeform 整数 `18446744073709551617` 仍因通用 `Value` 在真实上游变成浮点数。需共享栈安全值与 YAML 图以及精确数字序列化。 [最小输入与位置](decisions.md) · 锁定 PY（`logs/frozen-provider-py/run.log`） · 候选（`logs/frozen-provider-candidate/run.log`）
- 正重试预算超过 `u64`、旧客户端 `i64` notice 以及非有限延时属于表示边界。候选的原生 WS `u64` 真回执与旧客户端能力有明确差别。 [细项](decisions.md)
- B 的独立平台路径解析、tools 的 workspace roots 和 C 的消费夹具仍在各自归属。当前分段提交中，`provider/transport.rs` 的并行集成点为 Provider 字段消费、连接配置闸与重试分支。 变更文件（`logs/product-paths.txt`） · [原编号台账](ledger.md)
