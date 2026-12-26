> 来源 `T/Xhttp/integration-137e319/decisions.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 合并接线机制

| 机制 | 归属与依据 | 处置及验证 |
|---|---|---|
| 活动、保留和闲置 socket | `provider/transport/http_client.rs::Pool`。同一配置代在短临界区指派单一所有者，保持 D 上游 HTTPcore 对应规则。 | 保留 Xhttp 物理池，移除冲突中的旧逻辑 permit。`logs/r1-pool23.log` 记录 22 个连接活动时 socket 23 被回收，下一次用 socket 24。真实闲置探针仍在进退时清理。 |
| `max_connections` | `provider/transport.rs::Transport::new` 接 D `provider_values::wide_positive`，再将 `Option<u64>` 交物理池。 | 缺省 2000、显式 null 100、正 u64 精确保留。超过 u64 的正数无法达到，以无可达连接上限执行，继续以 20 裁剪闲置项。设置回读、公开真网关 `2^64` 热重载、null、显式 1 和 2000/2001 的隔离 TCP 均验证。 |
| 重试和错误事实 | `provider/transport.rs::run` 接 D `RetryPolicy`、`wait_retry`、宽通知与 ACK；`attempt` 继续经 Xhttp 请求、状态体与流。 | 保留精确预算、首个退避、取消和错误体运输失败的分类。`logs/domain-tests.log` 包括宽重试、断体、排队和双代测试。 |
| 公开 2000 探针 | C 尚未合入。公开建会话入口的历史资源门先于 Provider。 | 同一探针记下 503 `agent history live window capacity exhausted`，待 C 合入后用同一脚本重验。 |
