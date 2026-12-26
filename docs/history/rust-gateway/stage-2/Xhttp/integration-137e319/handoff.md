> 来源 `T/Xhttp/integration-137e319/handoff.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp 与 D 真实合并交付

可接线合并 SHA `907b1ba9d057f17a6affe867d8a304af729bbb7d`。第一父提交 `14ebaec0f1e65fd260a773cb4493f4b67b59de97`，第二父提交 `137e319be999f329ca937ac1add695c2512c9726`。唯一冲突为 `provider/transport.rs`，手动接线只涉及该文件、物理池构造与相应单测。保留 D 的配置数字和 RetryPolicy，以及 Xhttp 的 HTTP 流和物理连接池。[机制](decisions.md) · [台账](ledger.md)

- Locked `wing-gateway` 构建、域测试 93/93、fmt、Clippy、两个父提交的 diff 检查及注释检查通过。覆盖运行 96/96，Provider 生产行覆盖 4446/4875（91.20%）。Clippy 仍显示四项既有 Cargo manifest 提示。域日志（`logs/domain-tests.log`） · 覆盖率（`logs/coverage.log`）
- 真实 TCP／网关复验 101 个额外响应头、写读和流终止、显式 1、null 100、显式 23 的物理淘汰、12 秒无调用惰性过期、配置代热重载和重试。Python 与 Rust 的 `max_connections=2^64` 公开 reload 均成功，新请求到达新路由。宽值探针（`logs/r1-wide-connection-limit.log`）
- C 未合前，公开默认 2000 并发探针在会话创建处仍报历史容量 503。Provider 真 TCP 单测确认 2000 个连接已到达上游、第 2001 个等待。最终静态检查与实测均使用 jobs 2，执行环境隔离。Xhttp 既有平台 TLS 根库差异仍见上一轮交接。公开阻塞（`logs/r1-pool-default.log`）

域命令 `cargo test --locked -p wing-gateway --lib -- provider:: config::settings::tests::provider_wide_integers_round_trip_through_settings_and_runtime_reload`。使用本目录 `verification/run-isolated` 作为 Cargo runner。公开探针命令形如 `verification/run-probe r1 pool23 --binary "$PWD/target/debug/wing-gateway"`。词法差异和待决权限沿用原 Xhttp 报告。
