> 来源 `T/B/phase2/handoff.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 平台和会话入口交接

本地可合入 `26ead0c9c9b80b81e96042e8516948ade7391076`，`refactor/rp-B`，`〔本地路径〕`。起点 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。只改 B 独占范围。工作树干净，未推送。组内验收通过，**全局放行仍有跨组阻塞**。证据均位于 `T/B`。涉及 C、D 的实证使用 B 分支上 R0 对应实现，不能据此推断其他组新版本的结果。

## 实施和验收

- HTTP 连接、预留、回收、反馈、响应持有、会话各类编码工位及按 SID 限制已移除。初始前缀在提交锁外准备，提交时核对身份和取消。WS 删除连接/订阅条数、跨连接预算、机械槽位和编解码工位。保留单 writer、代际、回执、真实 OS 错误、8/16 MiB 帧语义和逐连接 128 MiB 真实待发字节。PY 支持的 gzip、日志、JSON 解析、实例锁和必要时序见 逐项表（`decisions.md`）。
- 最终复验及准确命令（`join/pool-fixes.md`）。`join/probe` 独立设施 `4b814e05880833bcf52ed654e3a283ec4ec34c22`，不合产品。`cargo build --offline --locked --bin wing-gateway`、全包库 1001/1001（`join/logs/wire-pool-delivered-lib.log`）、二进制 4/4、doc、Clippy `-D warnings`、fmt、注释预算、R0..HEAD diff 检查通过。既有 manifest 未用依赖诊断三条。B 库生产行 6471/7134（`join/logs/wire-pool-delivered-coverage.log`），入口 54/55（`join/wire-pool/delivered-main-coverage.log`）。早轮环境权限、并行重链接、usage 和归档超时记录保留在各步报告，最终固定工件整包和插桩均通过。
- 529 在途（`join/wire-pool/delivered-529.log`） 时真实会话普通 ACK、70 KiB Ask、错误 waiter、interrupt、18 行持久化、529/529 尾部、原根重启回放通过。大帧回归覆盖 65 MiB 初始和 refresh 经受控 owner、真实 HTTP/WS writer 及重组和后继。257 条 WS、精确逐连接字节/+1、慢读独立、取消、重订和部分写均有实际测试。R0 和各控制门证据见 [http](http/handoff.md)、[ws](ws/handoff.md)、session（`session/handoff.md`）、[接线](join/handoff.md)。
- 组审后先修取消，再据实测移除 B 热路径默认阻塞池等待。门控 256 HTTP + 256 WS（`join/wire-pool/delivered-native.log`） 及 另占满 Tokio 512（`join/wire-pool/delivered-shared.log`） 时独立 HTTP、WS 输入、feed、工具回执在释放前均完成。按作业原生线程派发带来启动成本和 OS 线程耗尽风险，256 个热连接小请求抽样仅覆盖局部。实测 pthread EAGAIN（`join/wire-pool/delivered-fault.log`） 保留 errno，HTTP 500、WS 1011，健康端继续。取消与关停等待运行作业及结果析构，活动请求可能延长排空。

## 总合流必须核收

| 项 | 复现和下一步 |
|---|---|
| C/B 同实例重订 | 一次发布两次送达（`join/wire-pool/delivered-overlap.log`），旧白名单独有事件进入编码后丢失（`join/group/old-only.log`）。C `Hub::publish` 和 B `Registry::commit_session_binding`、`Client::forward` 需以单次发布身份或等效顺序切点交接，按同一实例 FIFO 处理交集、旧独有和新独有。文本、请求 ID 和可空 UUID 均不能替代发布身份。按 复验说明（`join/group-fixes.md`） 跑 `probe/overlap.py --expect-once` 和 `probe/group_old_only.py`，补取消、替换和旧独有先于新前缀 |
| C 原生 owner | 68,162,806 B 冷历史 get/replay 503（`join/group/native_projection-final.log`），慢 WS 健康端已收到 Aside 结果而 HTTP 2.004s 后 504（`join/wire-pool/delivered-529.log`）。C 清投影、stream 及 2s fence 对答案的覆盖，保留真实传输结算。查最后引用再清 `session/http/budget.rs`、相应 tests、mod。运行 `probe/native_projection.py`、`probe/runtime_tcp.py`，将旧拒绝断言换成真实完整读取、刷新及权威答案 |
| 传输依赖 | PY（`join/group/transport-py-stock.log`） 和 Rust（`join/group/transport-rust-stock.log`） 的 150 头、425984 B 字段、65535 目标、17000 B trailer/extension、permessage-deflate 和续帧声明超剩余额度时点有差异。Hyper/http 与 tungstenite 需由依赖归属接线。保持背压、合法性与升级，不以更大固定值规避。客户端 64 MiB/1024 片窗口按范围未改。进程关停码沿用 R0 1001，PY 1012。已部分写时保活过期可能 EOF/reset，见 WS 返修（`ws/group-fixes.md`） |
| D 和跨域 | 第 129 个具名 host 在 D attach 1011。`boundary/provider.rs::RetryPolicy` 与 D pool/transport、C agent notice 需一起处置 显式重试数值（`join/group/retry-stock-final.log`）。D 另核原生 NSS、显式 body、audit 和工具错误链。`settings_changed` 是同步准入收据接缝，实测（`join/wire-pool/sync-settings.log`） 已确认 HTTP 依赖真实结果。若变更为异步须和 D 一起迁移，不能提前报成功。C/D 自有共享池调用由对应领域验收 |

## 审查记录

[台账](ledger.md) 含六位直接 SID、续派时刻、模型、通知、工作树和各 SHA。四个 Executor 各自一次独立单审，原件为 HTTP（`http/review.md`）、WS（`ws/review.md`）、会话（`session/review.md`）、接线（`join/review.md`）。唯一组双审针对 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，见 正确性（`correctness/review.md`） 和 架构（`architecture/review.md`）。均要求返修。原 SID 逐项处置见 HTTP（`http/group-fixes.md`）、WS（`ws/group-fixes.md`）、会话（`session/group-fixes.md`）、合流（`join/group-fixes.md`） 及 调度最终处置（`join/pool-fixes.md`）。未复审。确认所有直接下属整支静息，无待答 Ask。
