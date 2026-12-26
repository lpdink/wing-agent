> 来源 `T/Xhttp/first-dial-561420da/decisions.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 首拨机制核对

| 机制 | 计量与原语义 | 处置与证据 |
|---|---|---|
| `connector.rs::race_addresses` 首候选 | 每次新拨号的第一地址。原候选先等 `sleep_until(now)`，会对齐到下一次 Tokio timer。PY AnyIO 直接启动第一地址。R0 由 Reqwest 建连。 | 首候选立即进入 `FuturesUnordered`。提取冻结候选和交付实现，原实现仅轮询一次时上游未 accept，交付实现上游实际 accept。64 组交替环回的 p50 从 1.075652 ms 降至 0.007310 ms。 |
| 后续地址与并发同步 | 保留 250 ms 错峰，最新候选失败时立即推进，首成功返回并释放其他候选。 | Linux 实 socket 用例堵住首地址后，第二地址仍在满 250 ms 后成功。首 poll 后丢弃 future 时，服务端收到 EOF。外层 5 秒 connect 钟、连接池归属和退池同步沿用。 |
| 真实上游通信 | 保留 HTTP 请求发送、TLS 及代理路由既有行为。 | PY、R0、修前和修后各 10 个真实 POST，抓包验证新 TCP 的包序、取消、后继请求和内核拒绝。代理/TLS 交集七项全过。PY/修前/修后扩展 13 项全过。 |
