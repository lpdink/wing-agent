> 来源 `T/D/provider/review-disposition.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 审查处置

审查 `〔会话标识〕`，锁定审查 SHA `6d828b1da7cddc78ddbdb0913c52d2508d9142a7`。`reviewer-wait-1.json` 实际收口为成功，完成信封为同一 SID，19 turns，833.9s。报告结论阻塞合入。产品修复 `a5d8ea6a54e0cc773b5c3c4aaee5c34e07b02ada`。审查结果按一次性处置。

| 项 | 处置和验证 |
| --- | --- |
| B1 公开 reload 与配置查询工位 | 交 config。Provider 的独立准备和预期代际切换已有两条路径回归。公开 `config/reload/mod.rs::serial` 与 `settings_slots`、config I/O 上游拒绝从未进入本分工可写目录，需按 Python 无挂起提交段保留代际/指纹切点再撤队列拒绝。公开高并发 503 原始证据随交接。 |
| B2 `max_connections=2**63` | 交 config，另抄给 B 边界归属。Provider 正 `u64` 未缩窄，审查的 `2**63` 在 `config/catalog.rs::Kind::Int` 转 `i64` 即拒。>u64 的无损配置表示及 `max_retries`、`max_retry_delay` 同类入口一并接线。 |
| B3 HTTP headers 与底层阶段 | 交专职 〔执行身份〕 处理依赖、HTTP/1 parser 与写/读独立时钟。重跑 `response-headers`，PY 101 附加头成功一次，R0/R1 真实请求两次后失败。Reqwest 0.13.5 调高字段数仅移动阈值，按用户决策排除。底层 1200s 写与头计时差异见审查源码证据。既有 5s TCP connect、应用 header/total、SSE idle 与读池阶段已有配套证据。 |
| B4 Anthropic 尾部与归还 | 已修。`message_stop` 固定权威完成时刻，继续读 HTTP EOF、协议结束标记或取消，真实尾部读错误返回原有分类，消息终结发生后同池队首仍须等响应体归还。`*-anthropic-eof.log` 含 R0 提前结算、PY/R1 屏障后再归还，PY/R1 尾段中断各尝试两次并最终失败。Provider 测试另验证同池等候与下一次独立成功。 |
| B5 公开 17 MiB 流和历史/存储准入 | 交 C/B/config。报告的 17 MiB 真实 WS 失败位于 C `agent/stream.rs` 预算，外部没有可改变该路径的 Provider 接口。新增 2000/2001 真上游端口测试，4096 媒体屏障与 4097 独立调用已过。公开完整集成复验沿原阈值。 |
| B6 工具 JSON 深度与整数精度 | 交专职 〔执行身份〕 处理 Cargo `serde_json`、跨 B/C `Document` 和工具参数与历史格式。Provider 的手写 96/65536/1 MiB 已删。Rust `Value` 数字表示不能精确承载的大整数仍报显式参数错误，以免四舍五入后的参数进入实际工具。Python 接受 512 层及超过 `u64` 的整数已实测。 |
| B7 128 MiB 断言及覆盖率 | 大体积用例现在在真实请求的 user `content[0].text` 核对 128 MiB+1 全字节、首调用活跃、第二完成和最终取消。`fix-test.log` 已通过此项。终验 `delivery-test.log` 74 项全过，`delivery-coverage.log` 生产行 94.04%、函数 90.95%、区域 91.14%。 |
| S1 SSE 工具终结原子性 | 已修。两个协议先取需终结的 Pending（共享参数和身份字符串），解码和终结帧构造移到现有 blocking worker，事件其余字段与结果一起写入进度。测试 `finishing_event_publishes_text_and_paired_tool_at_one_snapshot_cut` 静态停在解码之前与之后，确认同事件文本、配对和未完成数。会话到 provider 消费顺序不变。同步的进度快照仍有拷贝，需要同调用状态一致性，C 可核对生产快照 caller 的 offload。 |
| S2 reload 发布与晚绑定 | 自动 `follow_source` 成功准备后若旧 target 已被换，当前调用跟最新代再解析，屏障测试 B 构建被 C 超越，ModelCall 实际从 C 上游取内容。显式已发布代的 lease 与 `prepare_leased_window` 存在跨 C 挂起，按交接保留模型/窗/Transport 的同代不变量，待协调晚解析。已登记工作与旧池在途重试仍可完成，外部仍持旧 lease 时 idle client 跟随它的引用生命周期。 |
| S3 生产缓存 owner 队列 | Provider 屏障补强。四笔 record 已持各自的 SID 写序，挂住同 SID clear 的首次轮询，第五笔独立 SID 先提交，释放后同 SID clear 之后空账，其他记录仍在。写路径仍是真 SQLite owner。C 的 64 槽、1s 排队限制无法由 provider 独占区消除，保持 250ms 真实 SQLite 锁等待策略。 |
| S4 超宽 token 求和与边界 | 已修 provider 的提前拒绝，精确 BigInt 结果在内部可累加，Python Anthropic 流尾十进制转换发生处才校验，写协议精确字面量时同样执行 Python 转换约束。数值夹具覆盖 4300+1 的精确透传、输出拒绝、合法超长浮点及原生合法整数。C 的跨轮 Usage shadow 汇总和 SQLite 表列仍受各自表示管理。 |
| S5 物理复用、2000、4096 | 同一 TCP 连接两次同步请求、到期和 shutdown 的 EOF 有本地生产端口夹具；R1 默认 2000/2001 实际 HTTP，取消一个持续持槽的调用后第 2001 个完成，其他请求仍在途。R0 外部隔离源树挂 4096 个逻辑请求并预期第 4097 个被旧准入拒绝，独立验证脚本和退出记录见 `r0-provider-admission*`。公开两档容量仍需先合入 C/config。 |
| N1 文档证据修订 | 128 MiB 结论已更新至修复后的真实结果。大图预算测试明确证明媒体选择和不符字长降级，另有小图真实发送回归。 |
