> 来源 `T/C/join/phase2/verification.md`，原件第 1–55 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C/join 阶段二定向验证

本轮直接基线 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，交付 `840140574216e26b46dc32e29fe268c81ef29fe4`。行为对照为 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，Rust 历史对照为 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。PY 和 R0 本轮取 Git 原件作执行链对照。动态负对照运行原装 `561420da`。前一轮 `799ac026` 的全包、覆盖率和五项大样本记录仍属于前一轮。

## 同输入负对照

| 用例 | `561420da` 原装结果 | 交付 SHA |
|---|---|---|
| `agent::tests::aside_tests::real_config_and_provider_loopback` | 262,145 字节规则已经成功安装，旧 `unwrap_err()` 退出 101。日志（`base-real_config_and_provider_loopback.log`） | 原输入进入真实配置装配，逐内容核对 `ModelContent::System`，缓存来源记录字节数吻合。旧冷／热代际、冻结前缀、使用量、失败、取消和历史检查保留。测试（`product-agent.log`） · 回环样本（`committed-loopback/aside-wire.json`） |
| `agent::tests::compaction::real_config_provider_compaction_loopback` | 原九条 SSE 文本和截断仍在，夹具只让 Agent 取第一个文本，等不可达的 `discarded_attempt == Some(1)`。当前 Provider 等 Agent 续拉才读余下 SSE 及截断，双方闸互等，退出 101。日志（`base-real_config_provider_compaction_loopback.log`） | 九条都完整、有序进入原 Agent。修复例完成后两次请求正文相等，只持久化 replacement。取消例闸内先确认 Provider 结算且 in-flight 为零，放闸后原 turn 中断，只发送一次请求，无 retry notice、无 assistant 行。原配置、压缩、真实错误、故障时取消等场景继续执行。测试（`product-agent.log`） · 请求（`committed-loopback/real-requests.json`） |
| `tools::builtin::tests::read_image_uses_generation_bound_s2_file_store` | D 未合 C 的历史包失败为 `storage queue is full`。在完整集成基线上运行原测试，16 张同代图片成功。日志（`base-read-image.log`） | 交付提交再次验证单项成功。日志（`product-test-read_image_uses_generation_bound_s2_file_store.log`） |

## Retry ACK 顺序和 token 路径

`provider/mod.rs:372–379` 的流在每个 SSE event 的最后一帧后等待续拉，`provider/transport.rs:450–467` 用 `resume/demand` 划定边界。截断后 `Transport::run` 标记旧 attempt 已丢弃、交付带真实 oneshot 的 Retry，`transport.rs:253–260` 先等 ACK，才记 Retry、退避，然后开始第二次尝试。即使退避配置为零也须遵守。如果初始化已发布草稿，`agent/stream.rs:359–377` 等 `Runtime::reset_provider_draft` 经 `agent/compact/mod.rs:1126` 与 `HistoryOwner::refresh` 保证当前切面确认，然后检查取消、发布 notice、实际 `delivery.acknowledge()`。测试锁在真实 Agent 调用的 `RefreshOwner::refresh` 内。该处已经看到九条原始 delta 和唯一 reset cut，首请求在途、Agent turn 未结束、notice 和 post-ACK provider 观察项均为空，排队输入未被确认取走。成功释放后 Provider 的 `CallObservation::Retry` 回调当场检查同请求的 notice 已发布，最终收到 `Completed`。取消时关着同一闸，先等待真实 `CallObservation::Cancelled`，再看 in-flight 归零和 Agent 仍卡在闸内，最后放闸验证业务结算。闸限时只用于挂死诊断，两个分支均不靠睡眠、反复轮询或重跑避开竞态。请求摘要（`product-loopback-index.log`） · Provider ACK（`product-test-ordered_retry_waits_for_ack.log`） · 断流取消（`product-test-truncated_http_body_is_a_transport_retry.log`）

R0 `agent/compact/mod.rs:194` 为 `storage_bytes` 的唯一调用者，原调用仅折算 pending candidate 的容量，按候选保存到释放期持有。`561420da` 源码只剩声明。修订删该声明和已失用的旧 Agent 测试 adapter。真实 Provider 的 `decode.rs` 仍读 usage 原始整数，`TokenCount::into_value/from_value` 保留内外表示互转。`storage/disk.rs:255,352,444` 使用 `decode_pending`、`Pending` 和 `Report`，`storage/scan.rs:186` 使用 `decode_report`。生产 codec 测试用 310 位精确 JSON 十进制 literal、一般字段内同名对象、非法 token 形状、负数、边界和 4300 位转换规则。真实 HTTP 假上游覆盖 OpenAI 和 Anthropic 的同步及流式 usage，310 位十进制精确保留。Agent 回环覆盖真实配置、Provider 和历史接口的 pending 冷重开、应用、usage 边界及清理。codec（`product-test-provider__token_count__tests__.log`） · 真实 Provider usage（`product-test-token_counts_preserve_both_protocols.log`） · pending 样本（`committed-loopback/real-pending.json`）

PY `context/resources.py:49,187` 读取完整 UTF-8 规则并组装资源，R0 `config/resources.rs:16,655–665` 则把合法规则的 256 KiB 超量映射为 `Overloaded`。PY `common/with_retry.py:118–143` 在等待退避前执行失败处理，`agent/react_loop.py:432` 使用 `with_retry` 保留业务重试和取消处理。Rust 的真实 ACK 负责在分离的任务间维持该因果。PY `context/manager.py:972–1012` 用 JSON 存取 pending usage，运行中的计数参与业务判断；没有同源的待选快照内存折算。完整源码摘录与索引在 PY/R0 对照（`comparison-excerpts.log`） · 执行链索引（`source-chains.log`）。

## 原始命令和门禁

隔离设施 `f92dd001d4ed270629048c3901c800efe1598e6f` 先在独立 Git 冻结。私有 user/PID/mount/network，只激活 loopback，降至空有效 capability，外层 `HOME/WING_HOME/TMPDIR/CARGO_HOME` 设为本阶段独用，去除编排身份和在用网关入口变量。回环测试子进程各用临时配置、随机端口和合成历史。Cargo 离线，jobs 2。安装的 Cargo fork 实际产物取 JSON `compiler-artifact.executable`。工具及 SID 在 身份（`identity.log`），命名空间在 隔离实证（`isolation.log`），宿主时刻均为 +08 时间戳（`timestamps.log`）。

```text
S=T/C/join/phase2
run="$S/facility/isolated.sh"
# 负对照在干净的 561420da 上运行
"$run" cargo test --locked --lib -p wing-gateway real_config_and_provider_loopback -- --test-threads=1 --nocapture
"$run" cargo test --locked --lib -p wing-gateway real_config_provider_compaction_loopback -- --test-threads=1 --nocapture
"$run" "$(cat "$S/base-test-binary.path")" --exact tools::builtin::tests::read_image_uses_generation_bound_s2_file_store --test-threads=1 --nocapture
# 基线和候选均执行严格模式
"$run" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
# 交付 SHA 上重新取存档产物
"$run" cargo build --locked --bin wing-gateway --message-format=json-render-diagnostics
"$run" cargo test --locked --lib -p wing-gateway --no-run --message-format=json-render-diagnostics
bin=$(cat "$S/product-test-binary.path")
WING_S4_EVIDENCE="$S/committed-loopback" WING_ASIDE_WIRE_SAMPLE="$S/committed-loopback/aside-wire.json" \
  "$run" "$bin" agent:: --test-threads=1 --nocapture
for filter in 'provider::token_count::tests::' token_counts_preserve_both_protocols \
    ordered_retry_waits_for_ack truncated_http_body_is_a_transport_retry read_image_uses_generation_bound_s2_file_store; do
  "$run" "$bin" "$filter" --test-threads=1 --nocapture
done
"$run" cargo fmt --all -- --check
"$run" python3 scripts/ci/comment_budget.py
"$run" git diff HEAD^ HEAD --check
```

交付 SHA 锁定构建通过，Agent 筛选 121 过、5 个原有 ignored，另外 codec 两项、真实双协议 usage 一项、Provider ACK/截断取消两项、ReadImage 一项均过。常规 Agent 测试已过原规模 16 MiB+ node、32 MiB+ aux、17 路重写及九 SID 后台压缩。fmt、全仓注释扫描（1386 文件、0 违规）、diff 通过。构建（`product-build.log`） · ELF 指纹（`product-build.sha256`） · 测试 ELF 指纹（`product-test-binary.sha256`） · 格式（`product-fmt.exit`） · 注释（`product-comments.log`） · 差异（`product-diff.exit`）

## 待决和归属

严格 Clippy 从基线 lib 10 条／lib test 4 条减为交付 lib 9 条／lib test 3 条，均为同一未动的 B 域文件 `crates/wing-gateway/src/session/http/budget.rs`。逐项为 `:8 MAX_SNAPSHOT_BYTES`、`:9 MAX_HTTP_HISTORY_BYTES`、`:10 MAX_WS_EVENT_BYTES`、`:11 MAX_PROJECTION_SOURCE_BYTES`、`:12 MAX_RESIDENT_EVENT_BYTES`、`:21 charge`／`:25 charge_event`（同一诊断）、`:53 check_replay_event`、`:66 WsEvent`、`:109 event_resident_bytes`。B 最小接线是处理只覆盖已撤配额的断言及其计量代码，保留 `session/owner/stream.rs:17,29` 仍调用的 `event_resident_bytes_bounded` 内联／卸载判别。未采用 lint 豁免。基线（`base-clippy.log`） · 交付（`product-clippy.log`） · 引用（`transport-budget-users.log`） · 原对象（`transport-budget-blobs.log`）

此前 D 报告的 ReadImage 故障已在完整基线及交付上分别定向通过。全包其他潜在失败、五项 ignored 大样本及新版生产覆盖率留汇合后验收。D 的 64 项 Todo 顺序、B 的 transport/owner/stream、D 的 DB 读和 Audit、Xdeep 深历史仍按原归属。之前的 B6 候选不在交付祖先中。工作树和设施树均干净，测试相关进程与临时目录均静息。祖先（`ancestry-final.log`） · 进程（`process-cleanup.log`） · 交付状态（`product-status.log`）
