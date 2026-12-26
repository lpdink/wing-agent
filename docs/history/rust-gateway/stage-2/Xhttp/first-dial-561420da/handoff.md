> 来源 `T/Xhttp/first-dial-561420da/handoff.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp 首地址续修交付

SHA `95638202093220bcdbce6aec80d53400c35e70cc`，父提交 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。修改仅 `provider/transport/connector.rs`。首地址直接加入拨号任务，保留后续 250 ms 错峰、最新拨号失败时立即补位、首成功胜出以及原连接期限、连接池和业务重试。

拨号微测（`logs/dial-micro.log`） 使用两个提交冻结函数和同一 release 依赖。真实 loopback 轮询一次后停住 future，修前未建立连接，修后可 accept。64 组交替测试 p50 1.075652→0.007310 ms，p99 1.480732→0.033312 ms。产品单测还验证丢弃拨号后 EOF 和真实第二地址最少 250 ms 的错峰。

真实上游对照（`logs`） 在独立 PID、网络、HOME、WING_HOME 和会话根运行，锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 和 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。四栈各证实 10 个 POST 的 SYN、SYN-ACK 与 POST，确认响应头前取消使上游见 EOF、下一请求成功、真实拒绝产生 SYN/RST 及公开错误。SYN-ACK 后的 POST 阶段中位数 PY/R0/修前/修后分别 318/279.5/92/124 µs。该阶段始于 TCP 握手，首拨定时器的变化由上面独立测量。小样本不作为吞吐和 P99 验收。

真实代理/TLS 共用七项四栈均通过，PY、修前、修后各 13 项通过，含 CONNECT、代理认证边界、可用证书与错误证书、TLS 握手失败、`NO_PROXY`、SOCKS 默认端口和截断。R0 的扩展策略不属于共用对照。网关入口和 PCAP 都保留在 `logs/`。

锁定 `wing-gateway` 构建、Provider 93/93、fmt、Clippy、Git diff 及注释检查通过。覆盖跑 97/97、生产行 4470/4901（91.21%）。Clippy 仍报告上游平台和 Cargo manifest 既有告警，作用域外。构建工具仍使用环境自带的 Cargo 中间目录重定向。单测（`logs/provider-tests.log`） · Clippy（`logs/clippy.log`） · 覆盖（`logs/coverage.log`）

待决边界为 500 档首尝试 RST 是否随首次 SYN 分布变化。该轮小复验确认首拨行为，没有重新执行大型压测。正式复测仍须记录 listen 队列、`TcpExt` 和首错，沿用原 PCAP 判读的监听溢出证据。[上一轮归因](../pcap-561420da/handoff.md)
