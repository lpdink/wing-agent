> 来源 `T/B/join/handoff.md`，原件第 1–52 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-join 交接

独占执行树 `〔本地路径〕`。真实三支合流起点 `e212f16510ff7af4463c3bf171876cd430964012`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 仅为对照。Python 唯一依据 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。生产提交 `e599692d71cb07ac0d3253411080893820a68c1d`，测试采样顺序追加 `51290979c109394e38612f1552b75a4523b0645a`，以追加后的 HEAD 送审。逐项裁决见 `decisions.md`。

正常首次订阅仍在前缀进入 writer FIFO 后才 ACK，紧接其后的 live feed 只有最新有效代次可提交。新的阻塞作业只准备内容，取消时停止等待，已开始的纯计算自然结尾。提交点重验 request、canonical order 和每个 WS 实例，复用现有关闭、代次、字节计量与事件排序。首批在仍存活的实例触发 128 MiB 回收时，HTTP 200 确认请求，WS 发送 1013，随后使用失效身份请求得 400。真正的无效前缀、断开、入队错误仍可见。

## 本轮命令与原始证据

`D=T/B/join`。`D/probe/README.md` 给出源码导出、装配、隔离和复跑命令。所有 TCP 实验只在独立 user/PID/net、独立 `/proc`、私有 loopback、独立 HOME/WING_HOME/TMPDIR 和临时端口中运行。Cargo jobs 2，锁定依赖离线。所有会话、配置、历史和 Provider 响应为合成数据，未读取在用网关。Rust 覆盖由生产代码同一套库测试探针生成。

| 轮次 | 命令/证据 | 结果 |
|---|---|---|
| R0 新运行 | `isolated.sh cargo test --offline --locked -p wing-gateway --lib -- --test-threads=1 --nocapture default_capacity_and_feedback_over_real_tcp r0_ws_ session::http`，`logs/r0-tests.log` | 28 项通过。480 普通/8 反馈/528 TCP 容量，首第 257 WS 503。另以导出 R0 的真实 app 装配复现 480 条响应未释放时真实 send 503，Provider 调用为零，`logs/r0-runtime.log`。 |
| 合流起点反例 | `cargo test --offline --locked -p wing-gateway --lib -- --test-threads=1 first_replay_above_pending_limit preparing_initial_frames`，`logs/merged-before-regressions.log` | 真实 >128 MiB 先返回 400。同一连接初始编码暂停时独立连接可继续，但该连接的重订发生 TCP HTTP timeout。测试 gate 是唯一注入的生产代码探针分支。 |
| PY | `isolated.sh env PYTHONPATH=<probe>:<sdk> <python3.12> -B D/probe/python_replay.py`，`logs/python-replay-attempt-3.log` | 锁定 Uvicorn 0.55.0 HttpTools + Sans-I/O 实际 app、EventBus、writer。确认为 200 ACK、首帧即 1013 close、下一请求 400，独立及同名替换客户端均可继续。 |
| R1 TCP/WS | 包测试中的 `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket`、`preparing_initial_frames_allows_rebind_and_rejects_disconnected_instances`、`more_than_256_websockets_bind_sessions_through_the_http_gateway`、`session_http_large_replay_and_refresh_ack_and_keep_wire_order` | 真实 HTTP 经正常平台到真实 WS writer。正常及重订 ACK、失效 409/400、取消排队 refresh、回放配对过滤、65 MiB 双向分帧重组和后继顺序、>128 MiB 首批回收、257 个并存 WS。大型内容通过合成 owner 端口供给，C 的真实限制随后单独验证。 |
| R1 真实 runtime 混载 | `D/probe/runtime_tcp.py D/probe-r1/target/debug/wing-gateway r1`，`logs/delivery-runtime-tcp.log` 和 `logs/r1-gateway.log` | 真生产装配加 529 个受控在途响应，其他路由及写端均真实。普通发送、Ask 正确/错误 waiter、70 KiB 反馈请求及原 request ID、interrupt 和可见事件/持久化在释放前完成。第二客户端在慢写下持续有进度，真实 Aside 2.004 秒 owner fence 504、健康 WS 已得成功终态。慢客户端实际断开，同名替换可用，实例进程退出后同数据根重新启动并冷回放。 |
| R1 C 原生投影 | `D/probe/native_projection.py D/probe-r1/target/debug/wing-gateway`，`logs/delivery-native-projection.log` | 用三次真实运行写出的合法历史结构，在测试独立目录冷置入 65 MiB 内容。无 replay 的订阅成功，真实 replay 和 get 均由 owner 503 `session projection capacity is exhausted`。保留原始日志，C 的 128 MiB 投影预留口径与 B 的每连接 128 MiB 实际线帧是不同生命周期。 |
| R1 构建与静态 | `cargo build --offline --locked --bin wing-gateway`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`cargo fmt --all --check`、`git diff --check e212f165..HEAD`、`python3 scripts/ci/comment_budget.py` | `logs/r1-build.log`、`logs/r1-clippy.log`、`logs/delivery-{fmt,diff,comment-budget}.log` 均通过。Manifest 既有 image、tracing-appender、walkdir unused-dependency 警告，范围外。 |
| R1 包测试与覆盖 | `isolated.sh cargo test --offline --locked -p wing-gateway -- --test-threads=2`，`probe/coverage.sh r1` | `logs/r1-full-tests.log` 983 库 + 4 二进制通过，doc tests 退出 0。`logs/r1-coverage-tests.log` 983 通过，`logs/r1-coverage.log` B 生产行 6271/6909 即 90.77%。当前提交复跑见 `logs/delivery-full-tests.log`。 |

## 交接与待决

- C 接线 SID `〔会话标识〕`，history 原 SID `〔会话标识〕`。本步骤基于 B-only 合流，`session/owner/{mod.rs,live.rs,projection.rs,stream.rs,operations.rs}` 与 `session/http/budget.rs` 的上游调用关系原样存在。C 去除最后调用后，由总合流清理已经失去归属的 `budget` 常量及模块。重新跑 `delivery-native-projection.log` 的输入，原 C 503 应消失，完整 replay 与 refresh 再接 65 MiB 的生产 WS 验收。
- C owner 的 2 秒 writer fence 造成已完成 Aside 答案的 HTTP 504。`owner/stream.rs::publish_aside` 定义 deadline，`owner/operations.rs::aside` 用等待结果覆盖成功权威答案，`platform/ws/delivery.rs` 只是按调用方 deadline 等真实 writer 回执。PY `agent/aside.py:333–360` 返回模型答案，发送另行处理。C 应用同一真实慢端夹具复验 ACK、健康/慢端事件、取消、真错、持久化和连接身份。正式逐帧 60 秒与逐连接 128 MiB 的 PY 有据边界仍在 B。
- 原 WS `〔会话标识〕`、session `〔会话标识〕`、HTTP `〔会话标识〕` 的本域待合流项按上表复验。依赖层仍有 Hyper 头/URI/trailer/extension，以及 tungstenite 压缩协商和分片剩余额度判定差异。保留此前两份对应依赖实证，统一依赖归属处置。Rust 客户端自己的 64 MiB 重组窗口仍独立存在，本步骤 raw WS 对端重组完整 65 MiB，客户端差异留合流验收。

送审 HEAD 的八项并网定向测试全过，`logs/review-head-targeted.log`。一次重编并行的整包复跑为 982/983，通过项之外仅 terminal 子进程从 `current_exe()` 重新启动时出现真实 ENOENT，`logs/delivery-full-tests.log`。路径来自普通 Cargo 动态构建目录，正在重编时会被替换。原库全量和整包覆盖已通过，送审 HEAD 单项对照 `logs/final-terminal-control.log` 通过。`probe/stable-tests.sh` 在新的全包复验中先复制已经编好的 lib/bin 测试工件到本步骤 D 再执行，保留上述失败原始证据。

## 唯一独立审查和退修收口

Reviewer `〔会话标识〕`，`〔执行身份〕`，审查树 `〔本地路径〕`，读送审 SHA `51290979c109394e38612f1552b75a4523b0645a`。派发 05:15:00，默认 `done,ask` 438。唯一 wait `review-wait-01.json` 成功，`review-info-done.json` 的 idle/`last_turn_end=2026-12-25T05:21:38.951162` 与自动整支静息 done 同 SID、同轮、同 SHA。初审报告 `review.md` 为退修，4 B、4 S、1 N。依要求自行退修和复验一轮。

| 项 | 处置与证据 |
|---|---|
| B01 | 实际复现并交 C/B 合流。`owner/mod.rs:1369–1408` 新成员在 prepared encoding 前已注册，`owner/stream.rs:308–358` 对同 SID 两成员发送相同一次发布，`registry.rs::commit_session_binding` 仅切换 FIFO 的 feed，缺少发布身份供 B 判断重叠。`logs/rework-owner-overlap-final.log` 把初始编码停在门上，先由旧流送 E，再提交重订并看到同一个 E。旧 `kinds:["done"]` 的第二次独立实验里 E 只由新流送达，证明不能丢弃待提交队列。冻结 `probe/overlap.py <binary> --expect-once` 为 C/B 修后的直接正向验收，当前预期失败日志 `logs/rework-owner-overlap-expected-once.log`。C 接线 SID `〔会话标识〕`，C owner/history 原 SID `〔会话标识〕`。 |
| B02、B03 | C 生产投影 503 和 Aside 2s HTTP 504 均保留为实证交接。C 合入后复拉真实 65 MiB replay / refresh，重跑 529 真实响应混载和 `probe/overlap.py --expect-once`。围绕 `activate_socket` 与 `publish_aside` 的交错一起核对。 |
| B04、S04 | 依赖与执行器交接依审查报告准确位置。Hyper/http 解析、WS 压缩和剩余量、客户端重组窗及 Tokio 共享 blocking 调度仍需要对应范围的验收。 |
| S01 | 用每个 router 的精确 gate 暂停已运行的旧 refresh，保持门关闭直至真实新订阅 ACK 及完整新前缀，旧 stream token 此时已取消。另测纯 HTTP TCP 断开，等旧准备请求 token 取消、同 WS 实例仍 live 且旧 active feed 继续。还测 graceful stop 先于提交，HTTP 400、WS 1001、未送旧前缀。`logs/rework-session-final.log` 八项绿。 |
| S02 | 新增测试读既有物理 `terminated` token，在 `Lease::detach` 已注销旧实例后才做同名替换，继续校验 UUID 变化。外部探针改用精确旧实例 token，并在 abort 后等待同样的信号。 |
| S03 | 验收探针用真实缓冲背压确认目标 socket 上的大帧 writer poll 已 pending，在初始 HTTP ACK 后读取该实例实际待写 12,587,241 B。健康 Aside HTTP/WS 内容一致，慢 Aside HTTP 504 `WebSocket delivery fence elapsed` 2.003 s，同 SID 健康 WS 已收到终态。`logs/rework-runtime-tcp.log` 同时核 529 全部释放、主动真实断开、旧身份失效、新实例重播及进程实例锁重取。平台 60 s 写时限和部分帧真错由原生产 TCP 回归独立验证。 |
| N01 | 文档收窄 prepared 默认实现到插入已有事件的替身。生产含实际编码的 Registry 显式覆写。 |

审后交付 SHA `eabee25435bb34c9b5a918cda8594ac70707ecfa`，独立设施冻结为 `e0b19d4a8585ffafc8b5c04f86de8d631b5853b8`。送审 HEAD 的稳定工件全包 983/983、4/4、doc 通过，`logs/final-stable-tests.exit` 为 `0 0 0`。交付 HEAD 的完整复验日志使用 `logs/rework-stable-*`、`logs/rework-coverage-*`、`logs/rework-{build,clippy,fmt,diff,comment-budget}.log`。B 的退修已交付，B01 需由 C/B owner 切点协同，B02、B03 与依赖项也在合流范围内待收口。

B01 的 B 侧交界为原 WS 执行 SID `〔会话标识〕` 所属的 `platform/ws/registry.rs::{commit_session_binding,forward}`，本 B-join 对应 `session/http/{routes,binding}.rs`。用精确连接实例和 owner 出版身份建立交接，只有曾成功入同一实例 FIFO 的出版可跳过。保留被旧白名单排除的出版。用冻结脚本的 `--expect-once` 取代 B-only 当前的复现模式作为合流验收条件。

## 交付 SHA 最终复验

`probe/stable-tests.sh rework-stable` 在 `eabee25435bb34c9b5a918cda8594ac70707ecfa` 构建并固定工件，库 985/985，二进制 4/4，doc 测试退出 0。原始 `logs/rework-stable-{lib,bin,doc}.log` 与 `logs/rework-stable-tests.exit`（`0 0 0`）。`probe/coverage.sh rework` 全量插桩库 985/985，`logs/rework-coverage-tests.log`。按冻结 `coverage.py` 重新剔除独立测试文件、内联 `cfg(test)` 工件及平台专用测试模块后，B 库生产可执行行 6217/6855（90.69%），`logs/rework-coverage-production-only.log`，原始 `logs/rework-coverage.lcov`。初审所报 90.77% 的较早口径同样重新核算为 6201/6839（90.67%），见 `logs/r1-coverage-production-only.log`。

交付 SHA 的构建、Clippy `-D warnings`、fmt、diff 和注释预算已通过。Clippy 日志保留三条既有 Manifest unused-dependency 诊断。最终执行树和审查树 `git status --porcelain` 均无输出。冻结设施 `e0b19d4a8585ffafc8b5c04f86de8d631b5853b8` 的跟踪路径无未提交差异。
