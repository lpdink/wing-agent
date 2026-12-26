> 来源 `T/Xin/final-c512/handoff.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xin 最终兼容性核定

产品锚点 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`，工作树干净。本次只核定依赖和 API，沿用已冻结、已审查的证据 `3666740035d6c661b3031b91c6649be5ca21445a` 及 `final-c512` 已收记录。

**裁决**：已查发布版 Hyper `1.13.1`、http `1.6.0`、hyper-util `0.1.22` 无法通过网关独占的依赖调整完成要求。直接更新共享解析会进入 `wing-api-client` 的 Reqwest 闭包。换为独立来源时，现有 Axum 路由和升级取句柄所用的 `Uri`、`OnUpgrade` 不兼容。现有公开参数只提供有限阈值，服务器累计 extension 没有公开入口。没有产品提交或 Cargo.lock 改动。 [逐项裁决](decisions.md) · 发布源码（`logs/candidate-source-boundaries.log`） · 依赖闭包（`logs/client-dependency-closure.log`）

**Fleet 归因精化**：32,769 是原例的总字段行数。`HeaderMap` 能持有 32,768 个同名值加一个 `Content-Length`，现有下游 encoder 也能保留重复值顺序。上游实际叠加 Exact 64 KiB 未完成头门、32,768 解析槽和按字段行数 `reserve`。D 的原始 502 没有指明最先触发哪一门。Exact 与读批耦合是独立的 Fleet 接点，锁定 API 能单独移除该设置，交实际改动时仍需验收。现有 64 KiB TCP 读批和 PY 100 KiB 未完成事件规则有独立归属。动态解析槽和预留行为仍要处理，24,577 个不同名称及长字段/目标才真正需要共用表示变更。 两项分层验证（`logs/repeated-response.log`） · D 的公开反例（`../../D/round3/config/fixed-final-parser-min-lf/run.log`）

**验证状态**：已有 c512 locked 构建、fmt、diff check、注释预算及两项独立表示验证通过。先前在 c512 启动的域单测及严格 `--all-targets` Clippy 被 `storage/session/metadata/tests.rs:521` 调用已缺失的 `disk::json_object` 阻断，两个域均未开始执行测试。真实网关矩阵沿用前轮 Xin 和 D 的原件，前轮入站生产行覆盖 91.30%，不充作 c512 重新取证。本次按续修范围只复核源码、依赖图、版本制品、原始记录和产品树状态。 门禁（`logs/gates.log`） · 上游测试编译阻塞（`logs/ingress.log`） · [前轮交接](../handoff.md)
