> 来源 `T/Xvalues/handoff.md`，原件第 1–29 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xvalues 交付

`refactor/rp-Xvalues` 的交付提交是 `df8219e3397586fa6dfcd81918cce5a7042c2c3e`，直接上游为 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。首个冻结提交 `01f6d0944a30fe27ef9fd09c161a9d4f35f6cea4`，追加行为修复 `e0011b93c2e161ca066ce365c6d7fe4bd3159dc1`，末端提交去除一个多余 unit。 [台账](ledger.md) · [机制与判据](decisions.md) · [审查处置](review-disposition.md)

- 真 HTTP/WS 和上游原始请求证实，候选与冻结 Python 均传递 135 层 JSON 设置及 YAML 重载的 sentinel、10,000 个共享 alias 叶、原生整数 `18446744073709551617`。R0 和直接上游拒绝前三条业务形状，且最终整数成浮点数。候选保存时保留跨未知键和消费路径的 alias 身份、逐字备份、通知和旧代恢复。 上游取证（`logs/wire-capture-summary.json`） · 原始候选请求（`logs/wire-capture-candidate/upstream.jsonl`） · 原始 PY 请求（`logs/wire-capture-py/upstream.jsonl`） · R0（`logs/wire-capture-r0/run.log`） · 直接上游（`logs/base-tcp.log`） · 共享保存（`logs/delivery-alias/run.log`）
- 真 429 的 `max_attempts=18446744073709551616` 逐字到 WS，取消后只有一次原上游请求，后续同 SID 和跨 SID 请求可执行。11 案非有限延时的 YAML、HTTP 裸量/指数/字符串、GET、备份及真实 Retry 值相同。旧生产接收器在两边都丢宽/负无穷 Notice，文本、结果、done 与旧 CLI 仍成功。管理员设置保存回读、工具角色和空/错凭据拒绝及 Anthropic/OpenAI 合成密钥通过。 Retry（`logs/delivery-matrix/run.log`） · 取消（`logs/delivery-cancel/run.log`） · 非有限（`logs/delivery-nonfinite/run.log`） · 旧客户端（`logs/delivery-client/run.log`） · 授权（`logs/delivery-auth/run.log`） · 标记与凭据（`logs/delivery-marker/run.log`）
- 冷栈 SIGSEGV 定位为首次标量正则编译，追加提交在原 128 KiB 冷线程、4096 层和共享图精确等值检查通过。普通未知 YAML 自引用照常保存，非法显式整数与不可哈希键拒绝并维持原运行代。 `max_retry_delay=2^64` 的 YAML 原数值与设置 GET 一致。 故障栈（`logs/deep-backtrace.log`） · 冷复跑（`logs/deep-cold-repair.log`） · 原始边界（`logs/checked-edges-py/run.log`） · 候选（`logs/delivery-edges/run.log`）

## Xdeep 接缝

| 文件 | 合入要求 |
|---|---|
| `boundary/json.rs` | 合并 Xdeep 的 `tree` 模块与导出，保留 Xvalues 的 `settings_text`、`NonFinite` 导出和 `AsciiJson::RetryNotice` 对定域裸浮点的格式化。`boundary/json/decode.rs` 中设置 token 来源与现有 HTTP/WS CLI decoder 独立。 |
| `platform/ws/wire.rs` | 在 Xdeep 历史结构检查、`JsonValue` 和 `Reports(.., AsciiJson::Spaced)` 之上合入 Xvalues 两条 Notice 字段投影。`max_attempts` 可走 Xdeep 新的 `serialize_field_with`。`retry_in_s` 仍须经最外层 RetryNotice formatter 输出裸数，其他事件原格式照常。 |
| `config/provider_values.rs`、`provider/wire.rs` | 保留 Xdeep 对普通请求字段的 `JsonValue` 迭代写口及历史 prompt 安全复制。保留 Xvalues 在配置来源 `extra_body` 已选择键与 `thinking` 上的专用图投影、具名精确整数和非有限设置 GET。扩展落选键不能重新插入。 |
| `provider/token_count.rs`、测试构造器 | 保留 Xdeep 的历史报告签名与 `storage_bytes` 清理，及 Xvalues 的 `integer`、`is_negative` 供 Retry 使用。`agent/tests.rs`、`agent/compact/tests.rs`、`session/owner/tests.rs` 合并 `ProviderConfig::extensions_from_catalog` 和预算断言形状。 |

## 待决

- 唯一 Reviewer 首轮有独立复现，错误收口且独立报告尚未交付。同 SID 两次恢复均因 `error_during_execution` 结束且零条消息，自动 done 已收齐。追加修复用独立冷栈测试、锁定 Python 和真实 HTTP/WS 复验。 [审查处置](review-disposition.md)
- 循环别名按 YAML 名字保存，写盘重排导致前向参照时可被回读保护拒绝。已验简单未知自引用和跨字段的非循环 alias。自由扩展非有限值保留原配置拒绝断言，PY 在 httpx 出站构造时拒绝，普通值与独立的非有限重试延时链路均通过。 出站和保存反例（`logs/cycle-boundary-candidate/run.log`） · PY 对照（`logs/cycle-boundary-py/run.log`） · 实测边界（`logs/outgoing-edges/run.log`）

## 门禁

锁定 build、fmt、Clippy、注释预算和 git diff --check 通过。Clippy 仍列出上游 `storage_bytes`、`session/http/budget` 与既有 manifest 提示。配置核心 47、设置 27、冷深栈 1、Provider 92、Retry 33、Platform 123、入口 4、Rust wire 15、锁定 Python wire 35 和 SDK 123 项通过，SDK 跳过 3 项。全包 1151 过、7 失败、5 忽略，Aside、Compaction、元数据权限在完整上游独立复现，Fleet 的失败单例隔离后通过，另有订阅超时、Steer 集成与归档并发失败原件。分域单测与实际网关插桩合并，Xvalues 覆盖 91.10%，去掉所有内联测试物理行的保守生产覆盖见单独记录。 锁定构建（`logs/build-final.log`） · 最终 Clippy（`logs/clippy-final.log`） · 配置及 Fleet 单跑（`logs/domain-exact/`） · 全包（`logs/gate-delivery/full.log`） · 联合覆盖（`logs/coverage-combined/summary.log`） · 生产下界（`logs/coverage-combined/production-lower-bound.log`）

### 独立审查恢复

原 Reviewer 的上下文压缩被模型端 HTTP 400 `cyber_policy` 拒绝。原冻结审查续派被接纳，随后以零消息 `error_during_execution` 静息，自动 done 已收到。报告仍缺失，产品交付 SHA 及既有验证记录继续适用。 压缩与续派结论（`reviewer-recovery/outcome.json`）
