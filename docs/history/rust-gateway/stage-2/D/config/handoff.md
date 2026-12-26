> 来源 `T/D/config/handoff.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/config 交接

产品写区为 `crates/wing-gateway/src/config/`，基线 `a97bd697550c1f79ef5fb9ee933c834252755772`。所有权与配置、磁盘、公开路由和 wire 形状保持在现有接口内。产品 HEAD 和审查状态见 `ledger.md`。资源决定及 Python 路径、保留原因和风险见 `decisions.md`，命令和原始日志见 `commands.md`。

- **B / 平台**。Fleet HTTP 现在由每个 `Target` 承担 Python 的 100 活动连接、20 idle、5 秒 idle 回收及满池等待。`platform/http.rs` 的 512 总连接、480 data slots 仍在独立实现树上，整体合并后以生产 ingress 验证 516 条已进入 Fleet 上游且仍挂在业务屏障时，独立请求继续进入。现独立路由单测使用真实 TCP、代理与六条 SSH 桩隧道独立证明 Fleet 部分。其余 B 接口无代码接线。Fleet 上游头解析与 Python h11/websockets 的隐式边界差异见 D-config-17。
- **B / 日志与后台 logging 归属**。config 自己的 32 项警告局部丢弃点已移除。Python `common/logger.py` 是共享 4096 项、WARN 预留、回落后汇报掉量。`platform/logging.rs` 的 Daily/Console 多级 1024/32 和 64 KiB 行上限统一由平台归属核对。`services/ops/logging.rs::LogSink::ConfigWarnings` 的旧 metric 仍可记录启动线程失败。
- **C / agent 与 session**。config 的 preview、规则/技能文件与命令展开没有 Rust 独有的 4 MiB 上限。`agent/prompt.rs::{MAX_PROMPT_BYTES,MAX_RESOURCES}` 以及 `build_system_prompt`/规则技能 fallback 的文件、目录、数量上限仍在 C 写区，实际上游请求需要通过 C 的路径接续验证。`session/owner/mod.rs` 正常 runtime 使用 `RuntimeConfigSource::expand_prompt` 现读命令正文，`ConfigSnapshot::expand_prompt` 仍供无运行时的 trait 调用和已有测试使用。接口无需改动。
- **D / provider**。基于已组装 `c97a381b164b085a689eeb27b7c870d478adb842`，config 的 `max_connections` 直接使用现有 Provider 正 `u64` 路径，缺省 2000、null 和显式正整数经验证。Anthropic `max_tokens` 的现有 JSON 透传同样保留 u64。原生 `2**64` 和 `max_tokens` 低于 `i64::MIN` 仍无法由 serde_json 的 Value 与现有消费者精确表示，拒绝写入。需要 Cargo/边界无损整数、设置缩略与 YAML 回写、Provider 连接数表示一起接线。`max_retries=4294967295`、`max_retry_delay=2147483648.0` 的 Rust 拒绝位在 B `RetryPolicy`，`image_max_bytes=2**63` 还需 Provider 侧 `Option<i64>` 媒体比较对齐。PY 三个值均已过真实网关重载与上游生成。`config/reload/mod.rs` 仍按原有机制发布被接受的 Provider、Auth 和 Snapshot，provider 预备失败保留上一个 Transport generation。
- **专职 〔执行身份〕 / Cargo 与依赖解析**。返修使用原有低层 Hyper 接口和显式连接所有权，取消了初版临时使用的 `hyper-util/client-legacy`，无需新增依赖。`serde_yaml_ng` 的深度和共享 alias 阈值及 `serde_json` 的嵌套阈值仍是阻塞，详见 D-config-6 及独立审查 B6。完整解决需要栈安全的深层 JSON 往返、保留共享引用的 YAML 解析与写回，并沿用原有 scalar/tag/merge 和秘密校验。完整等价的上游 `HeaderMap` 表示和 trailer 边界见 D-config-17。

最终验证和审查后处置见 `review-disposition.md`。构建、配置域 93 项测试、clippy、fmt、差异及注释预算均通过。两套隔离真实 HTTP/WS 验证均通过。新增尾帧回归明确等到已接收完整大消息的代理写出帧头，再切断上游并从客户端发送，确保试验验证已到达数据。初次直接关闭假上游 socket 时导致中转收不到完整帧，失败日志保留在 `review-final-repro.log`、`review-final-raw.log`。最终使用帧头屏障的脚本已冻结。

产品终态 `146cf697e841b7a4e08d89b1b8eb94b310d5b342`。冻结验证设施 `79019ebbb981960a88500ea6b36b407ef05d0a25`。

## 已组装基线上的 Provider B2 返修

从 `c97a381b164b085a689eeb27b7c870d478adb842` 精确提交 `b601787adb3258bf5029fb66f7e43a089d69e12d`，产品写区只有 config。验证设施 `3d2e3b42116214c285c50a1468ecbb69b7aef3b1`。config 94 项、provider 74 项及标准检查通过。四档隔离真网关日志为 `wide/r0.log`、`wide/before.log`、`wide/py.log`、`wide/final-r1.log`，R0 和 c97 的失败复现可见，PY 与返修版均能保存 `2**63` 和 `u64::MAX` 并重载到实际新上游。Anthropic 请求精确携带 `u64::MAX`。Provider B2 余下的 >u64、重试和单图表示需求见决策表，原轮 B6 的通用深树解析独立待接线。

## 整组双审返修交付

`88df13132b8a890026c890892752fb36492ff354` 直接接在已审 `b601787adb3258bf5029fb66f7e43a089d69e12d`，只含 config。冻结设施 `214c0575d428632dd3a0884658e888df2d2dbef8`。96 项 config 测试及标准门禁全过。双端 WS 保活、1011/1012、关闭时间、非空早响应、取消、保存热重载和备份可见性已用隔离网关验证。组装配置提交和 `82ad0a9657fde80ded139126bf050be115507722` 的 Provider 目录，在本材料临时非 Git 归档内构建，真实模型请求确认单图限制直通。组装结果不进入产品祖先。

原交接中单图有符号表示差已在这两个补丁解决。待整树验收的是 B/C/Cargo 公共入口、共享无损整数、深 JSON/YAML、共享 alias、HTTP 头容器和低层读写错误、WS 拒绝体 chunk/trailer 行与极端背压下协议批次。正 B5/B7/S1/S2、架 B1/B3/S2 的复现、命令及精确归属见 `group-fixes.md`。整组最终合并门禁由合并者绑定其实际提交。
