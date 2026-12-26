> 来源 `T/Xdeep/handoff.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xdeep 交接

分支 `refactor/rp-Xdeep`。完整上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，唯一受审冻结 `56c4a4e999488f9af5433300e0e222eea59b44fc`，首个追加返修 `c7ee905ed3047eba480dc12b31a267644c253f4f`，最终交付 `8880f9c682ba65da4f6e0054498d9d2b2be0a92d`。工作树干净。本地提交，未推送。Reviewer `〔会话标识〕` 原 SID 恢复后，wait 和自动 done 同轮收口。返修无复审。[台账](ledger.md) · [审查](review.md) · [处置](decisions.md)

## 真实验证

- 原样本的 Python 1100、1500、9986 层与 Rust 同字节完成目录首扫、冷开、定点及 current fork、释放、子会话冷开。四万层普通文件读跳过并继续，指定其 UUID fork 返回 404。普通/tracked/CAS 文件写整批零追加，内存同深完整保留。原 32 MiB trace 单行、实际历史偏移与前缀仍验。实际 9986 目录 `--check-cutback` 通过。Python（`verify/python-comparison.log`） · 上游（`verify/upstream-comparison.log`） · Rust（`verify/r3-final-comparison.log`） · 离线检查（`verify/delivery-cutback-real.log`）
- 251 层业务回切成功且盘上实际新节点可冷开。252 同文件输入返回 400，来源逐字节不动。253～1500 的正确 HTTP GET、WS 初始帧、刷新、连接重用一致，坏快照的未送内容不参与去重。真实 archive/restore 后的 ACK、WS 时序和唯一落盘，以及单次 fsync EIO、原错误和健康后继均通过。回切成功（`verify/delivery-rewind-251.log`） · 回切拒绝（`verify/delivery-rewind-252.log`） · 同连接（`verify/final-repaired-ws.log`） · 归档恢复（`verify/delivery-normal.log`） · EIO（`verify/delivery-repair-eio.log`）
- 宽整数 `18446744073709551617`、非有限、4301 位坏行、四万层覆盖前重复键、孤立代理写错误用同字节验证。OpenAI 和 Anthropic 真实 HTTP 接收的 1100 层历史参数及宽整数与各自 Python 请求体逐字节相同。依赖使用锁定树。标量（`verify/final-history-scalars.log`） · OpenAI（`verify/r3-rust-provider-openai.log`） · Anthropic（`verify/r3-rust-provider-anthropic.log`）

## 与 Xvalues 接线

只读三方核对 `df8219e3397586fa6dfcd81918cce5a7042c2c3e` 有三个文本冲突。`boundary/json.rs` 合并 history/tree、`NonFinite`、`settings_text` 导出和 `RetryNotice` formatter。`boundary/json/decode.rs` 保持共有 JSON 扫描，HTTP/WS 的 normalize、Xvalues 设置专用 offset token、Xdeep 文件历史的原字面量分别按入口保留。`platform/ws/wire.rs` 保留 Xvalues RetryNotice 的两个字段和格式、Xdeep 受管历史输出、专用 Pydantic 快照处理与实际连接顺序。另核对自动合并处 `provider/wire.rs`、`config/provider_values.rs` 的历史精确数据与扩展图选择键，`provider/token_count.rs` 的历史回执恢复与 Retry 大数。两组其他共有文件主要是测试装配。各组分支均未在本树合流。三方结果（`verify/xvalues-merge-tree.log`）

## 剩余阻塞

- 9988 层带空对象的同字节样本，Python 第一次目录取浅锚点，暖扫取深标题。Rust 取深标题。这一临界型未作无依据的冷状态或新阈值近似，仍是 B4 待决。Python 冷暖（`verify/python-warm-title.log`） · Rust 同字节（`verify/r3-final-comparison.log`）
- 通用 aux/元数据原 1000 闸仍在，独立放开需先贯通 aux 的 JSON 安全所有权。新 Provider 工具参数入站的原有 Rust 限制是独立路径。此交付覆盖已持久化参数的两种真实重发。[处置边界](decisions.md)
- 冻结上游与返修候选独立复现三项全包红。Aside 旧 256 KiB＋1 规则断言期待已有配置上游删除的拒绝，另两项为 Compaction loopback 等待和 Steer 读帧遇 Ping。用例超时和负载未调整，严格 Clippy -D warnings 已过，Cargo 有原 manifest 提示。上游同条件（`verify/upstream-failure-controls.log`） · 全包（`verify/r3-full-two.log`） · Clippy（`verify/delivery-strict-clippy.log`）

同字节的 9987 层文件行实测，两种 fork 对浅工具记录的去留和 Python 一致，原盘不动。最终默认配置同条件三次 16,384 行冷开、查询、释放。冻结上游到交付的中位数依次为 309→321、161→171、18→30 ms。内容核首尾、条数，绝对释放时间增加约 12 ms，样本量为三。Python fork（`verify/delivery-py-fork-entry-depth.log`） · Rust fork（`verify/delivery-rust-fork-entry-depth.log`） · 上游性能（`verify/delivery-upstream-perf.log`） · 交付性能（`verify/delivery-candidate-perf.log`）

终版独立域单测共 223 项通过，包含存储 138、会话 HTTP 51、trace 29、catalog 2、边界 JSON 1、计数 2。终版 fmt、diff、注释预算和严格 Clippy 通过。域测试（`verify/delivery-domain.log`） · 关键返修（`verify/repair-four-regressions.log`）

Catalog 首次回填用实际首条记录的原生入口余量。9984–9997 的 14 个同字节文件，Python 与交付取相同的 `created_ts`，在 9991/9992 层间切换到下一条。Title 临界差异另做锁定 CPython 诊断，同一线程同一调用链可用量从首扫 9989 变为暖扫 9993，确认不能用一条固定标题阈值重现双边语义。同字节 catalog（`verify/catalog-depth-equality.log`） · 原生诊断（`verify/delivery-native-diagnostic/first.log`） · 最终严格 Clippy（`verify/catalog-final-clippy.log`）

最终 SHA 的插桩单测与四项真实路由合并后增量覆盖 93.0%（1493/1606），覆盖工具提示 1 个函数映射数据不一致。全包 1159 通过、4 失败、5 忽略。相同隔离条件的冻结上游已复现前述三项。第四项只有开启插桩时的实际首次大回放订阅超时，终版未插桩单跑通过。最终全包（`verify/final-coverage-suite.log`） · 覆盖门禁（`coverage-catalog/export-delivery.log`） · 插桩目标单跑（`verify/final-pending-replay-instrumented.log`） · 普通单跑（`verify/final-pending-replay-standalone.log`）

最终覆盖映射统计 127462/134499（94.77%），排除测试文件后 62966/68282（92.21%）。精确分域总数及四项真实覆盖入口均有原件。覆盖口径（`coverage-catalog/delivery-lines.log`） · 真实插桩（`coverage-catalog/tcp-status.log`） · 二进制散列（`verify/delivery-binaries.sha256`）

最后一项大回放的全包失败已归因。冻结上游同隔离、同插桩、同一用例也于现有 5 秒超时在 `/api/session/subscribe` 返回 `TimedOut`，未插桩两边均过。终版全包四项红均有冻结上游相同失败证据，未调整业务及测试负载或超时。冻结上游插桩单跑（`verify/upstream-pending-replay-instrumented.log`）
