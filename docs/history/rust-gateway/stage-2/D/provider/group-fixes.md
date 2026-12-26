> 来源 `T/D/provider/group-fixes.md`，原件第 1–53 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/provider 整组双审返修

产品 `82ad0a9657fde80ded139126bf050be115507722`，直接父提交 `b601787adb3258bf5029fb66f7e43a089d69e12d`，提交仅含 `crates/wing-gateway/src/provider/`。锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。验证设施 `c636c6e363d06d77840a2c8c15b2785355f6f262`。证据在 `logs/group/`。

## 正 B5、架 B3 的 image_max_bytes

PY `config/models.py::_image_max_bytes_positive` 要求 null 或正整数。`media/policy.py::plan_request_media` 在视觉判断后逐图按 `ref.bytes > cap` 产生占位。Provider 在 `Transport::new` 将规范配置中的缺省和 null 解为 None，正整数保存为 `u64`，拒绝零、负值和非整数。媒体规划对非负 `MediaRef.bytes` 和 `u64` cap 做无损比较，负元数据继续在真实读路径降级为不可用。跨多个媒体的 base64 预算用 `u128` 求总量和驱逐量，保持 Python 的真实已配预算，避免溢出把总量抹到上限。引用校验按可表达的文件字长比较。

`image_max_bytes_preserves_wide_values_and_controls_real_request_media` 走真实上游，核对缺省/null/2/3/`2^63`/`u64::MAX`，恰等阈值的媒体字号、base64 和占位，拒绝零、负值及无效内部配置。`signed_sizes_and_wide_caps_keep_the_exact_image_and_budget_comparisons` 覆盖 `i64::MAX-1`/`i64::MAX`/`2^63`/`u64::MAX` 与负引用，也验证两个大元数据引用的真实合计会驱逐最旧一个。公开 YAML/settings 到 Provider 的正 `u64` 规范化由 config 变更和组内联合验收覆盖。`2^64` 以上需共享数值表示。`max_retries` 与指数退避、`max_retry_delay` 的现有表示限制需要 B `boundary::provider::RetryPolicy` 和 config/Cargo 接线，保留 retry notice 字段和真实首个退避。

## 正 B6、架 B2 的 HTTP/1 依赖阻塞

**当前 Transport 保留既有 TLS、代理、身份、响应回收和回执实现。** 现有依赖的可换边界未开放。Reqwest 0.13.5 `async_impl/client.rs:979–1017,1462,1560,2475–2484,2678–2695,3093–3109` 只暴露固定头项数、池闲置数量/期限和 response read clock。`connector_layer` 要求仍返回 sealed `Conn`，`connect.rs:1338–1370` 的内部字节流私有，外层 `tower::Layer` 能给建立连接的 future 切时钟，实现不了 TLS 隧道后的逐次写/读和原始头读取。Hyper 1.13.0 `proto/h1/role.rs:31,1045–1056` 默认 100 条，HTTP 头容器另有表示边界。Hyper-util 0.1.21 `client/legacy/pool.rs:425–459` 由 Reqwest 无条件挂定期 timer 并以 idle-per-host 计项，未暴露物理 active+idle/巡检及 reassign 事件。Provider 仅用 `Response` 的 body 生命周期和应用层连接占位，无法从该对象控制物理 socket，外加一个逻辑池不能恢复这几项语义。

| 最小复现 | PY 实际 | Rust 实际 | 原件 |
| --- | --- | --- | --- |
| 真实 HTTP/WS，101 个额外短头，另核正常头控制组 | HTTPX 0.29.0/HTTPcore 1.0.9/h11 0.16.0 一次通过 | Reqwest/Hyper 两次上游后 `error_during_execution` | `{py,r1}-response-headers.log` |
| 隔离 TCP 收到请求头后停止读 24 MiB body，先写非空 401。fixture 分阶段钟 300ms write / 600ms read | 先写后读，`WriteTimeout`。真正收到完整短请求再卡响应时为 `ReadTimeout`。未完成头发送 105 KiB 则 `Receive buffer too long` | 同锁定 Reqwest 的 600ms read 配置下，早响应于放开写侧前完成 401 和 `nope`，无响应时 read clock 在写受阻时就过期。初始内核/夹具缓冲约 3992 字节，真实生产配置 PY read/write/pool 都是 1200s | `py-http-phases.log`、`rust-http-phases.log` |
| 显式 23，前 22 条 Anthropic 响应在原 socket 挂住，完成第 23 条并发下一条 | 真实 EOF 在 socket 23，第 24 次取了 socket 24。实际 HTTPcore `connection_pool.py:270–299` 对布尔列表的长度计全池物理连接 | socket 23 保留且下一请求复用，22 个前置连接仍活动 | `{py,r1}-pool23.log` |
| 同一 socket 即时复用两次，然后无请求 12 秒，再发新请求 | 无调用进退时未关闭，下一请求先清除已过期旧 socket 后用新 socket。`http11.py:245–279` 与 `connection_pool.py:405–423` | 约 9.7 秒已主动 EOF，后续也用新 socket | `{py,r1}-idle.log` |

**所需最小接线。** 优先沿用锁定 Reqwest 的 DNS、TLS/root verifier、Proxy/NO_PROXY、HTTP proxy absolute-form 和 CONNECT/SOCKS 能力。由 Cargo/HTTP 专职 〔执行身份〕 给该依赖增加**建连完成后的 HTTP/1 双向字节流端口**，接在 DNS、代理协商、TLS 之后，返回连接身份与目标应使用的 request-target 形式。此选项只需 Reqwest 的连接端口变更，现有 Tokio、bytes、URL、flate2 足以承载 Provider 编解码和池；如果在现有高层路径实现，需要一起改 Reqwest、Hyper-util 的 pool/Io 策略和 Hyper 的 head/headers 表示，不能只调 `http1_max_headers`。用实际 socket 的 owner 做惰性过期巡视、按全池物理连接数裁剪 idle、按连接归属和响应 EOF/异常/取消确定回收；独立配置池时钟、TCP/TLS connect、逐次上游写/读。head 用可增长表示，以 64 KiB 读批次后 h11 的 **尚未完整** 100 KiB 规则判定，覆盖 1xx、Content-Length、chunk framing/trailers、合法 101 个附加头、真正错误及透明 gzip。若改走自装连接器，最少直接依赖为现锁 `rustls`、`tokio-rustls`、`rustls-platform-verifier`，另须提供现用代理选择与 CONNECT 实现及 SOCKS（如选择支持 Python `httpx[socks]` 原路径），会扩大 TLS/代理接线面。本轮需要 Cargo 或库接口授权，保持该项阻塞和真实复现。

## 正 B7 的 Provider JSON／架 B7 的消费门禁

- **Provider 可独立修复的范围**。`parse_response` 原本 `Value` 完整构造失败后仍强制对未知 metadata 逐项建树，合法的 512 层未知字段会导致有效正文/用量被抛弃。窄 fallback 用 serde_json 1.0.154 已启用的 `RawValue` 完整语法校验，只为 Provider 使用的 envelope 字段建值，Anthropic `message_start` 只读 `usage`/`content`。保留 CPython 十进制整数转换限制，测试两协议流式及同步的合法未知 512 层、未用的合法 4300 位整数、4301 位和实际非法 JSON。测试 `deep_unknown_response_metadata_does_not_hide_consumed_fields_or_accept_bad_json` 经真实上游。
- **共享业务值仍阻塞**。实际工具参数、配置使用字段、compact pending/receipt 和历史回放必须传递原值。当前 `serde_json` 的 `Value` 默认递归 128，`Number` 缺 `arbitrary_precision`。Rust 工具参数 >u64 的显式失败避免舍入后执行，不能把 scope 拿来掩盖该差异。现锁 `serde_json` 只需在共享声明增加 `arbitrary_precision`、`unbounded_depth` 并在受控入口启用，配合共享栈安全构造/访问/释放以处理解析、工具、持久化和回放，选用 `serde_stacker` 或共享显式栈须同一组审定。Python 的 `json.loads` 深度还随 CPython 栈和调用点，盲设固定更高值无依据。YAML 同理由 config/Cargo 接线。
- **复核消费确认和 compaction**。Provider SSE 同一事件可发送多个有序帧，消费者续拉过尾帧才允许更新下一 SSE 事件的快照。`RetryDelivery` 另等消费者确认，agent 先撤销旧草稿、发布 notice，再 ACK and retry。这两个切点分别保护中断快照及重试后的历史，保留取消和独立池进展。`ordered_retry_waits_for_ack_and_cancellation_settles_without_retrying` 加强首文本仅可见其自身、`discarded_attempt=None`，真实错误和已拉到 `Retry` 才见 `Some(1)`，继续验证 24 条顺序、暂停确认时独立请求成功以及取消没有第二次上游尝试。
- **C 修法和实证**。原 `agent::tests::compaction::real_config_provider_compaction_loopback` 在 `agent/compact/tests.rs:3734` 真实超时，见 `c-compaction.log`。`PauseRetryFrames` 第一个正文后不再 `next()`，却等 `discarded_attempt`，屏障互相等待。C 夹具应一直拉到取得真实 `ProviderFrame::Retry(delivery)`，核实 `discarded_attempt == Some(1)`，在把它交给 agent 或确认前挂 gate。控制侧等达到 gate 后取消，允许 drain 后仍应看到唯一 `ProviderRetry` 草稿 reset、未提交 assistant、无重复上游。保持原 9 条 payload 与真截断。生产 `compact/generation.rs::request` 的非流式路径实际持续拉取并在 journal 确认 notice 后 ACK，局部 Provider 无需添加预读。C 的 summary/node 大小门及任何全量验证阻塞在自身范围验收。

## 门禁与清理

`cargo build --locked --bin wing-gateway`、隔离的 `cargo test --locked -p wing-gateway --lib provider::`（77/77）、`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings`、fmt、diff、注释检查均退出 0。Cargo 的四条既有 manifest 未用依赖信息仍在原日志。生产 Provider 行 94.30%、函数 91.52%、区域 91.46%，覆盖运行含四条已有真实装配测试，共 81 项通过。公开生命周期、Anthropic HTTP EOF/尾部截断及 `null` 100/101 真 HTTP/WS 均通过。独立 C compaction 旧测试退出 101，按消费夹具待接。组审差异探针退出 0 表示精确复现差异。

```text
T=T/D/provider
export CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo build --locked --bin wing-gateway
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$T/verification/run-isolated" cargo test --locked -p wing-gateway --lib provider::
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
cargo fmt --all --check
git diff b601787adb3258bf5029fb66f7e43a089d69e12d..HEAD --check
python3 -B scripts/ci/comment_budget.py
PROVIDER_VERIFICATION_LOG_DIR="$T/logs/group" "$T/verification/run-coverage"
"$T/verification/run-transport-probe" py pool23
"$T/verification/run-transport-probe" r1 pool23 --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-transport-probe" py idle
"$T/verification/run-transport-probe" r1 idle --binary "$PWD/target/debug/wing-gateway"
PYTHONPATH="$T/py-baseline/libs/core" "$T/verification/run-isolated" "$T/py-baseline/.venv/bin/python" "$T/verification/phase_probe.py"
"$T/verification/run-rust-transport-phase"
```

产品与设施 Git 状态干净。组审返修无新派工。验证进程完成，独占网络、PID、home、会话和临时目录已回收。
