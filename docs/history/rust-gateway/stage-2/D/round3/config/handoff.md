> 来源 `T/D/round3/config/handoff.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 第三批 Fleet 交接

产品 `59a1a511462f679e89c48f15311bb44b223c8b9b`，直接父 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。六个文件均在 `crates/wing-gateway/src/config/fleet/`。现场验证仓 `c1ee091148b2aa7d3358619931d8f80941cc00b4` 冻结，具体每次目录保留对应设施 SHA、命令、网关摘要和退出码。[原编号、对照与处置](decisions.md) · [台账](ledger.md)

## 修复与实测

- 普通 HTTP 的合法 chunk 扩展与 trailers 在 Fleet 上游读端按 h11 规则校验后消费。保持 Hyper 请求编码、Response 头模型、真实 pool 租约和早响应门。五个各 4 KiB 扩展的块，合流原始正文只到 `xx`，PY 与返修都完整 `xxxxx`。32,769 个 LF 终止短 trailer 的完整事件在 100 KiB 内，合流原始在 `data` 后断流，PY 与返修都正常结束。大于 100 KiB 的未完成 trailer 仍使 target 失效。故意冲突的长度 trailer、错误 chunk footer、真实固定长度 EOF 均有可见错误，保持该 target 的 WS 1011。Python 公共 HTTP 可报告完整 chunked EOF，但实测 HTTPX 有协议错误并关闭同 target。`fixed-chunk-http/`、`fixed-final-trailers-lf/`、`*-causal-trailers-incomplete/`、`*-final-*-malformed/`。
- Fleet 上游现在按真实数据帧复制 Python 接收水位，使用已公开的 Tungstenite 帧头解析，应用内容仍由原协议 codec 校验并按序转发。12 MiB 慢写时跨读批匹配 Pong，合流原始实际 1011，PY 与返修收到后续 Ping。17 个碎片同时带 Ping 的夹具，在已有两条应用消息、本次写被背压时，两个版本都先回同批 Pong、暂停下一读批、释放后继续并完整交付碎片。保留错/缺 Pong、1012、独立 Close、16 MiB 下游、上游长帧及偏移后尾帧。`{py,baseline,fixed}-batch-split/`、`{py,fixed}-causal-batch-watermark/`、`fixed-ws/`、`logs/review-fixed.log`。
- 原池 fixture 验证同一 target 激活 100、额外一条等待、取消释放、另一 target 在放闸前先完成；同 target 33 个 WS、六目标 129 个 WS、24 次刷新全 200。本轮亦复跑空早响应仍占满池、真实非空早响应、合法 CONNECT 及连接复用与淘汰、设置备份和旧指纹 409。R0 原整套运行在第一轮关闭后首条新 WS 503，原件保留；独立新网关一次证实六目标第 129 条 503，未更动原容量断言。`old-*`、`r0-global/`、`fixed-http/`、`logs/review-fixed.log`。

## 需接线及边界

1. **普通 HTTP 端到端头表示。** 最小分层样本为 LF 终止的 32,768 个 `x:` 和 `Content-Length: 1`，完成事件约 96 KiB，排除未完成字节阈值；真实 PY 200 保留重复项与 `x`，合流及返修仍 502。直接发向 B 的 Host 加 100 短头测试独立为 431，假上游未收到该请求。Xhttp `provider/transport/http1.rs` 的 `Input`、`Head`、`Body` 目前是 Provider transport 私有，`Head` 投影只保留状态、协议 framing、编码和特定 request ID，无可供 Fleet 完整转发的原始字段集合。其 `upload` 接收已备妥 `&[u8]` 和 Provider 的时钟；Fleet 则代理异步上传和既定的无独立 body 超时。复用候选是将语法 parser 和原始重复字段从 Provider 层拆出，业务时钟与所有权仍各自负责，同时给 B 响应编码提供不会在第 32,769 项格式有效的字段上失败的有序表示。当前下游 `HeaderMap` 实体参与限制，变更解析器本身无法完成公开传输。`*-final-parser-min-lf/`、`*-ingress/` 有分层证据。原严格 CRLF 计数样本的 PY 502 首败保留；超过 100 KiB 时，是否同次收到结束符会改变 h11 的正确结果。
2. **上游真实写错。** 故障夹具在上游已发出合法 409/`kept` 后注入合成回环 EPIPE，PY 和 Rust 实际网关均 502。让 HTTPcore 的 socket 读端保持可用时确有 409。Xhttp 以写入结果标记连接不可回池后尝试读，Hyper 驱动作整体失败。需在公共、可流式的 HTTP 传输接口保留真实半连接、正向已发送字节、取消和读出错误，不能在 Fleet 吞错误或重试请求。`*-write-error/`、`logs/httpcore-write.log`。
3. **WS 边界。** 保留 Tungstenite 的消息组装和原控制帧校验。新增观察只记录真实原始帧，16/4 是 Python 上游暂停和恢复水位，同一读批处理完整，既不是应用消息数上限也不是关闭资源策略。Python 传输缓冲及 ASGI 可写信号与 Rust flush 时机依赖实际 socket；首轮只有一个大帧时，Python 已可进入下一次 `recv`，该早期观察原件保留。最终的水位验证用第二条输出来证两边确实阻写。环境负数的 B 入口及非法值的启动差异依旧归前轮 B 交接。

命令与夹具运行步骤位于 `verification/README.md`。产品试验均使用私有 PID/网络/HOME/WING_HOME 与临时会话，Cargo 用 `--locked --jobs 2`。锁定测试和严格告警结果随 [台账](ledger.md) 更新，既有域外报错与首败保留。

## 最终门禁

103 项配置域、4 项入口、锁定构建、fmt、diff、注释预算通过，全部 Cargo 使用 jobs 2。正式严格 Clippy 仍退出 101，和基线同样的 Provider `TokenCount::storage_bytes` 与 B `session/http/budget` 的 10 项 dead code。仅在诊断命令放行既有 dead code 后通过，未修改归属域。最终无 DAC 越权能力的隔离全包为 1157 过、3 败、5 跳过。剩余 Aside 旧错误预期、Compaction loopback 子进程和 B 初始 replay HTTP 超时均可在未改动的完整起点复现。起点全包 1151 过、5 败、5 跳过。初次返修全包保留权限首败，精确权限探针与最终全包中的该测试已通过。见 `logs/{final-build,final-config,test-bin,final-clippy,baseline-clippy,baseline-full,test-full,final-full}.log`。
