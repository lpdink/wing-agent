> 来源 `T/B/ws/handoff.md`，原件第 1–49 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-ws 交接

## 范围与结论

R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。工作树 `〔本地路径〕`。资源与同步裁决见本目录 `decisions.md`。

WS 入口保留连接身份原子预留、同连接入站串行处理、feed 绑定/重订代际、首批 ACK、单写者排序、回执、取消/回收。移除 WS 自创容量拒绝，保持 Python 入站 16 MiB 消息上限、flow pause/resume、出站 8 MiB 应用分片及 16 MiB 单帧兜底，以及逐连接 128 MiB 实际待发事件帧字节。60 s 事件写限按帧，回收 5 s；20 s Ping/Pong 超时来自锁定的 Uvicorn 依赖。工具直写独立于事件计费，保留其总业务截止时间和实际写入回执。

## 命令与原始日志

所有 Rust TCP 测试通过 `D/isolated.sh` 在独立用户、PID、net namespace 与独立 `/proc` 内跑，启用私有 loopback，清除编排身份并给测试专用 HOME/WING_HOME/TMPDIR，Cargo jobs 2。命令示例中的 `D` 是本目录绝对路径。Cargo 补丁版本具有自身共享增量缓存路径，测试 socket 与数据目录均在隔离环境。

- R0 `"$D/isolated.sh" cargo test --locked -p wing-gateway platform::ws -- --test-threads=1`，`r0-ws.log`，30 项通过，含旧连接槽、bulk budget、fence、事件上限、工具失败、分片及 ACK。
- R0 `"$D/isolated.sh" cargo test --locked -p wing-gateway r0_ws_ -- --test-threads=1 --nocapture`，`r0-thresholds.log`。附 `r0-threshold-tests.rs`，曾临时追加到原 WS 测试，跑后恢复。第 257 次 TCP 升级 503。第一个应用操作仍阻塞时送 32 份额外输入，收到 1013 及 `WebSocket input queue full`。独立连接仍进入业务。
- PY `"$D/isolated.sh" env PYTHONPATH=<本机 uv cache 的锁定依赖路径> PYTHONDONTWRITEBYTECODE=1 〔本地路径〕 "$D/py-check.py"`，`py-check.log`。固定 `server.py`、`frames.py`、`uv.lock` 来源保存在本目录。WS sender 检查使用从版本源码提取的实际队列方法及确定性写端替身。依赖 TCP 检查使用真实 Uvicorn/HttpTools/Sans-I/O/WebSockets，简易 ASGI 应用只提供业务屏障。257 活跃连接、首业务阻塞时独立 TCP 请求到达、16 MiB 分片消息成功、+1 收到 1009。真实 queue 方法确认在途后保持 134217728 字节、+1 slow recycle，独立 1025 条；>64 MiB 的 9 帧可完整重组。
- R1 `"$D/isolated.sh" cargo test --locked -p wing-gateway platform::ws -- --test-threads=1 --nocapture`，`r1-ws.log`。第一轮 35 项通过，含 566240562 字节持有时健康普通/工具/HTTP 首批前进。最终测试另外覆盖 >16 MiB 工具直接写和 >16 MiB 异常事件帧跳过，见全量日志内的 WS 用例。
- R1 `cargo build --locked --bin wing-gateway` 通过，`r1-build.log`。`cargo fmt --all --check`、`git diff --check`、`python3 scripts/ci/comment_budget.py` 通过，`r1-fmt.log`、`r1-comments.log`。`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 通过，`r1-clippy.log`。Cargo manifest 有既有未使用依赖声明警告 image/tracing-appender/walkdir。
- R1 网关全量 `cargo test --locked -p wing-gateway -- --test-threads=4`，`r1-full-test.log`，947 通过、2 失败，WS 37 通过。权限故障用例在 namespace root 的默认 DAC 特权下未触发，使用 `setpriv --bounding-set=-dac_override,-dac_read_search` 单测通过，`r1-permissions-probe.log`。归档移动 30 s 用例独立仍超时，`r1-storage-probe.log`，域外；R0 对照见 `r0-storage-probe.log`。
- Rust LLVM 23.1.5 插桩 `CARGO_INCREMENTAL=0 RUSTFLAGS=-Cinstrument-coverage LLVM_PROFILE_FILE="$D/coverage/ws-%p-%m.profraw" cargo test --locked -p wing-gateway platform::ws -- --test-threads=1`，`r1-coverage.log`。`llvm-profdata merge -sparse ...`；`llvm-cov export <libtest> -instr-profile=... --format=lcov`，生产 WS 行覆盖见 `coverage/production-lines.txt`。最终审查后重算时，以最新报告为准。

## 合流与待决

- 外层 `platform/http.rs` 仍保留 socket 及 HTTP data/feedback admission、策略拒绝和读取超时。由 HTTP 归属步骤交付，合流必须通过生产路由复跑 >256 WS、跨 HTTP/WS ACK 和 health/interrupt/tool feedback，核对所有 owner shutdown 与升级任务 tracker。
- `session/http/budget.rs::MAX_WS_EVENT_BYTES`、`session/owner/{live,stream,projection}` 的上游容量在相应责任组范围。合流验证真实播放器收到大型 `sync_session`，检查裁剪没有从 WS server 转移到 replay 构建。BASE 客户端由迁移约束保留其单端 64 MiB 重组窗口；本步骤 >64 MiB 用真实 TCP 客户端自行重组，兼容风险须显式保留。同理 PY SDK 16 MiB 工具接收限在 SDK，服务端不将其扩为事件全局策略。
- PY `permessage-deflate=True` 是协商能力。锁定 tungstenite 0.30 的生产连接协议未实现该扩展，R0/R1 均走未压缩文本和二进制。保持帧字节单位，SOFT/HARD 和解压上限不能互换。补齐需独立 Cargo/传输审查及双方协议回归，当前步骤记录待决。
- Rust 每帧 TCP flush 与 Uvicorn transport.write 的内核及用户态缓冲时点存在差别。计费分别保持到各自 send 完成，未对压缩流量或端到端 P99 作承诺。同步发布和 bind ACK 用生产 Tokio `block_in_place` 交接 worker，避免容量门控并同步报告本次精确结果。通用 Tokio blocking 默认自身仍调度 CPU 任务，WS 无单独限制。

初始实现交付 `30259789ca5f43345b76987ad9772e44ac9bb9b4`，生产 WS 覆盖 93.56%（1772/1894），审查前 WS 37/37。

## 独立审查与返修

直接 Reviewer `〔会话标识〕`，〔执行身份〕，在 `〔本地路径〕` 读 `30259789ca5f43345b76987ad9772e44ac9bb9b4`。默认 `done,ask` 已核对，实际成功整支静息，`review-wait-01.json`、`review-info-done.json` 与自动 done 同一 SID、SHA，报告 `review.md`。报告给出 5 B、4 S、1 N。没有发第二轮。

| 项 | 处置和验证 |
|---|---|
| B1 保活 | Ping 在安全帧边界送入 transport 后才启动 Pong 期限；同 socket 慢帧停顿跨原时间窗口、真实 Pong 和工具调用仍在首尾分片之间完成。`keepalive_and_tool_dispatch_run_between_frames_after_a_slow_write`，`keepalive_tracks_matching_pongs_and_recycles_an_unresponsive_peer`。 |
| B2 部分帧 | 顺序 writer 已 poll 的失败/取消写封闭底层，任何后续 control 或 Close 不刷出失败帧。精确计费持到完成或者封闭并放弃。干净的回收路径发送 1013 并先注销身份。`a_timed_out_partial_event_is_abandoned_and_its_identity_can_reconnect` 检查真实 TCP 无完整帧、fence TimedOut、新同名连接可用；独立驱动 backlog 与 1013 echo。 |
| B3 列表字节 | 列表增量按照 Python 紧凑 ASCII 规则生成实际 UTF-8 帧与计费；标准事件采用 PY JSON 空格和 ASCII 表示，hello/tool 仍直写。`list_subscription_sends_and_counts_compact_ascii_frames` 检查 BMP、非 BMP、DEL 和紧凑信封；`real_tcp_accepts_exact_event_bytes_and_recycles_one_byte_over` 用生产默认精确等于及 +1。 |
| B4 原子性 | 连接状态锁同时线性化事件准入、首次终止原因及绑定/替换，越限先立 1013，再释放锁。`terminal_reason_and_subscription_commit_use_the_same_connection_order` 用屏障固定溢出先赢、关停先赢和重订先赢三个次序；真实 TCP HTTP ACK 与慢端回收回归通过。 |
| B5 关停 | 删除 500 ms WS drain 与 250 ms 普通 Close 写期限。仅为已准入的显式 fence 保留其 FIFO 前缀，其余尾部遵循 PY 关闭；每帧按原 60 s。已 clean 的应用回收仍有独立 5 s 写 Close 与 10 s transport echo 阶段。全量曾揭露盲等未读普通回放，`rework-composed-probe.log` 实测后按已准入 fence 修复，`rework-composed-fixed.log` 和 `final-full-test.log` 通过；`shutdown_fence_waits_past_the_old_deadline_for_an_admitted_tcp_event` 在原 500 ms 后读到全事件并成功结算；普通未读路径另有测试。 |
| S1 入站失败时点 | 总消息与单帧 16 MiB 保持、超限 1009。当前 tungstenite 读完续帧后才知超过消息剩余额度，PY 则先检查帧声明。该差异涉及 tungstenite framing/Cargo，依任务边界交合流，未移植第二套 WebSocket 读取器。 |
| S2 工具和错误 | 直写工具 FIFO 与事件 FIFO 在一个 socket writer 的完整帧边界交错，未加入工具容量。保留 socket error `source` 到 receipt 和本域可控的具体 detach 原因；业务 `Unavailable/Overloaded` 对照 PY 500。`tools/host/remote.rs` 在业务层重组 GatewayError 丢掉 `source`，归工具域合流，保留安全的公开文案。 |
| S3 Fence 和 ACK | 显式 fence 由 writer 回执或实际 socket 生命周期结算，逻辑关停 token 只停止准入，关停中先 poll fence 再读取终态实测通过。原有 HTTP 首批同步 ACK 仍只确认首批实际入队，首批已超逐连接 128 MiB 即回收与错误返回。PY HTTP 在已排定慢端回收时可能先成功回复，任务明确要求保留原子 ACK，故保持迁移既有约定并交合流用生产 `/api/session/subscribe` 核对。 |
| S4 JSON | 锁定 CPython 3.12.13 `json.loads` 的 4300 位默认十进制整数转换上限保留，包含未知嵌套字段；非法整数连接清理。已证实可达的 200 层未知字段仍可派发。`the_python_integer_limit_applies_even_to_ignored_request_fields`、`deeply_nested_unknown_input_fields_do_not_prevent_dispatch`、`py-check-rework.log`。 |
| N 分片信封 | 顺序十进制分片 ID 与真实 count/index 位宽，UTF-8 边界和转义字节校验通过。Rust/Python 实际发出帧计费，公开信封形状保持。 |

最终 R1 全量在 `isolated.sh setpriv --bounding-set=-dac_override,-dac_read_search cargo test --locked -p wing-gateway -- --test-threads=4` 通过，库 958 项、二进制 4 项。归档移动也在此轮全量通过，先前 R0/R1 单独跑时的 30 秒超时原日志保留。最终 `final-coverage.log` WS 46/46，`coverage/final-rework/production-lines.txt` 生产 WS 行覆盖 93.67%（1939/2070）。`final-build.log`、`final-clippy.log`、`final-fmt.log`、`final-diff-check.log`、`final-comments.log` 保存最终构建与静态结果。`py-check-rework.log` 补齐等形状 34 入站输入及累计 36 MiB、独立 peer 仍到达业务，以及 CPython 4300/+1。最终没有修改 HTTP 外层、工具业务、Cargo 及客户端实现。

最终交付 `a34a1d5a772be63d48cafa63de558bad7a4f096e`，追加至审查过的 `30259789ca5f43345b76987ad9772e44ac9bb9b4`。工作树干净，R0..HEAD 仅独占路径。
