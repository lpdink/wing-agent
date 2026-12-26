> 来源 `T/B/ws/group-fixes.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-ws 整组审查返修

起点 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。审查来源为 `../correctness/review.md` 及 `../architecture/review.md`。本轮只改 `crates/wing-gateway/src/platform/ws/{connection,io,registry,tests}.rs`。`wire.rs`、协议、客户端、依赖、锁文件及 HTTP 关停码断言保留原范围。

## 逐项处置

| 报告编号 | 成因与修复 | 受控验证 |
|---|---|---|
| 正确 S1 调度、排队取消 | `connection.rs` 的活跃 feed 和 WS 请求错误的 JSON 序列化改为可取消的阻塞作业，保持应用与每个 feed 的顺序。同一连接使用局部顺序锁，在编码挂起期间维持原同步 multiplexer 选定的转发顺序。连接取消、feed 重订取消和工具截止都能撤下仍待执行的 WS 作业。待执行闭包与 Registry/upgrade tracker token 共用一次原子所有权交接。异步等待者取消时立即释放尚未移交的输入和 token，Tokio `AbortOnDropHandle` 取消底层尚未启动的任务；已经移交的作业独占 token，照常执行并由关停等待。未增加任何池大小、许可、门槛或进程预算。 | `group-base-queued-cancel.log` 的快进基线在一个人为占用的唯一 blocking worker 前排队两种真实 WS 作业，关停 10 秒超时。最终同门控 `queued_tool_encoding_and_decode_release_the_gateway_before_the_pool_is_unblocked` 在模拟 worker 尚未释放时完成，工具回执 Cancelled，未进 owner 的输入未被派发。`subscription_encoding_leaves_tcp_controls_live_and_running_work_remains_tracked` 卡住真实 feed 编码，验证同 socket Pong、独立 socket 进业务、先选定 feed 完成在先以及实际已开始的工作仍被 tracker 等待。 |
| 正确 S2、架构 S1 写前及部分写取消 | PY `remote_tools.py:174–216` 在发送锁内重新查业务期限，发送前截止只影响本次工具调用。Rust 以 `SplitSink::feed` 的接受为安全边界。取消优先且新帧尚未移交时只结算单次回执。新帧进入 sink 之后，失败必须封闭当前 socket，避免 Close、Pong 或其他写入冲刷残余。真实 socket 错误链仍到回执。 | `group-base-tool-before-write.log` 在最后活跃检查后、首次写 poll 前取消，旧实现的真实实例查找返回 `client not connected`。最终 `tool_cancelled_before_sink_poll_leaves_the_same_connection_usable` 验证 Cancelled 回执、相同实例、后续工具帧与普通事件。已有 `a_ping_during_a_cancelled_tcp_tool_write_cannot_deliver_the_call` 实证部分帧取消后控制写不会补全它。 |
| 正确 S3、架构 S2 Close 回声 | Uvicorn Sans-I/O `websockets_sansio_impl.py:285–291,371–378,516–528` 在 1013 后停止应用派发、解除读暂停、忽略 echo 前的应用/其他控制帧并等实际 Close。Rust 在干净 1013 完全送出后走同样顺序，读端等待实际 Close、EOF/传输失败、原有 10 秒 close deadline 或外层停止。原 5 秒回收 Close 发送期限仍独立。先解绑实例再等待 echo，旧 lease 的退出不撤销替代连接。 | `group-base-echo.log` 的快进基线在收到普通帧时提早终止。最终真实 TCP 测例 `recycling_waits_for_close_echo_after_application_and_control_frames` 持住真实连接的读暂停 guard，在 1013 后先发 Text/Pong，确认旧实例仍等待，再发 echo 结算并确认同名新实例仍能 Pong。锁定 PY 对照在应用读阻塞、排队暂停后恢复读取和真实 echo，见 `group-py-ws.log`。 |
| 架构 S2 保活、真实慢写、关停码 | Uvicorn `websockets_sansio_impl.py:338–369` 的 `transport.write` 立即接受 Ping 给有序传输，即使 `pause_writing` 仍启用，20 秒 Pong 期限随即起算。Rust 在 Ping 交给独占 writer 时起算，writer 仅在完整帧边界推送，已部分写入且被取消时按既有安全路径丢弃底层 socket。保留事件单帧 60 秒的独立阶段；Pong 仍精确匹配 token。PY 进程关停线上为 1012，Rust 1001 可追溯到 `b2797bee` 且 R0 仍用 1001，是旧迁移公开关停行为，与资源控制无关，按本轮要求保留并验证。 | `group-base-keepalive.log` 显示快进基线在真实慢读 TCP 已有部分大帧写入时不会开始保活判定。最终 `keepalive_expires_while_an_earlier_frame_is_backpressured` 在 200/300 ms 私有测试参数下验证慢读期间回收，fence 失败，未出现计作 60 秒事件写超时，也无完整失败帧。正常匹配 Pong、过期 token 和恢复读的同 socket 工具进展有独立测试。`group-py-ws.log` 同形实测 Uvicorn 在 paused transport 接受 Ping 后确实判定超时，健康 peer 先完成。`group-http-resources.log` 的关停用例在准备首批期间读取 1001，原断言未改。 |
| 架构 S6、正确 S4 传输依赖及客户端 | 本地 tungstenite 0.30.0 先按 16 MiB 物理帧限读取 payload，在累计 continuation 检查时才见剩余额度。websockets 17.4 在读取 continuation 正文前按剩余完整消息预算拒绝。锁定 PY 默认协商 `permessage-deflate`，Rust 库缺此扩展。修改协议依赖、锁、客户端重组限额超出本轮。 | 相同真实 TCP 输入为一条 16 MiB 非终结文本，随后只发声明 1 字节的 masked 续帧头。PY 未见正文先 1009；Rust 250 ms 内保持等待，补 1 字节后 1009。单独协商扩展请求为 PY `permessage-deflate`、Rust 无响应扩展头。`group-py-ws.log`、`group-rust-dependency.log`，Rust 原始探针保存在 `group-dependency-probe.rs`，未入提交。现存 64 MiB/1024 chunk 接收策略仍归客户端及总验收。 |

## 命令与证据

- 快进基线 `isolated.sh setpriv --bounding-set=-dac_override,-dac_read_search cargo test --locked -p wing-gateway platform::ws -- --test-threads=1` 通过 46 项。保持两棵树的既有调度和独占，基线反例临时加入同一测试源，复现后恢复本轮实现。工具前取消和排队测试的基线注入仅加入可见信号与取消门，没有修改对应实际生产分支。日志为 `group-base-{ws,keepalive,echo,tool-before-write,queued-cancel}.log`。本轮真实 TCP 反例的源文本在 `group-tcp-counterexamples.rs`。
- 最终 `isolated.sh setpriv --bounding-set=-dac_override,-dac_read_search cargo test --locked -p wing-gateway platform::ws -- --test-threads=1 --nocapture` 通过 52 项，`group-rework-ws.log`。固定同一最终测试工件通过 `isolated.sh setpriv --bounding-set=-dac_override,-dac_read_search <测试工件> session::http::tests::resources --test-threads=1` 18 项和 `session::owner::tests::composed::wire` 5 项，`group-http-resources.log`、`group-owner-wire.log`。整组整包和覆盖归接线执行者。
- `isolated.sh cargo build --locked --bin wing-gateway`、`isolated.sh cargo clippy --locked -p wing-gateway --all-targets -- -D warnings`、`isolated.sh cargo fmt --all --check`、`git diff --check`、`python3 scripts/ci/comment_budget.py` 通过，见 `group-{build,clippy,fmt,diff,comments}.log`。Clippy 有既有 manifest 未用依赖提示。Cargo jobs 2。
- Python 探针 `isolated.sh env PYTHONPATH=<锁定 uv cache 的 uvicorn/websockets/click/h11/httptools/uvloop> PYTHONDONTWRITEBYTECODE=1 〔本地路径〕 group-py-ws.py`。实际版本 Uvicorn 0.55.0 / websockets 17.4，uvloop 与 httptools 由锁定 CPython ABI 自动选择。探针复用真实协议，只对 pause、keepalive、echo 加观察回调，客户端使用命名空间内真实 loopback TCP。所有测试使用本步骤隔离 HOME/WING_HOME/TMPDIR 与新进程、PID/net namespace、随机 TCP 端口，未使用在跑网关或真实数据。

## 风险和移交

- `main.rs` 的 Tokio 共享 blocking pool、HTTP/owner/tool 的混跑以及同步 `Registry::publish` 的同步接线由合流复验。当前 WS socket 任务内的活跃 feed 与应用错误编码已不执行 `block_in_place`。生产 HTTP replay 的 prepare 已在调用侧 offload，`Registry::publish` 仍同步报告成功或失败，当前 D 设置通知是受限结构而非长回放。共同池耗尽时，仍可让等待 live 作业前进的总吞吐取决于实际执行器。此轮已有主动取消的 queued work 不拖 tracker 的证据。
- 真实 socket 已部分写入时，锁定 Rust writer 无法把 Ping 或 Close 放进其帧后而不继续刷出该帧。早于当前帧完成的保活过期会安全终止 socket，客户端可能看到 EOF/reset。PY 已把完整首帧连同排在其后的 Ping/Close 交 transport，恢复读取时可能见已交付的帧及 1011。干净路径的 1011、1013 和 1001 分别已测。传输依赖合流判断能否在保持一条 writer、截止和部分写封闭的情况下实现相同缓冲阶段。
- `tools/host/remote.rs` 的领域错误包装及业务结果语义仍由工具归属核对。重订发布身份、列表和 JSON、原生投影与 Aside 等其他 B/S 保持组交接归属。测试未用临时兼容层替代依赖续帧/压缩行为，也未把客户端接收限额搬到服务端。

交付提交 `f99bb33cbd2b45551e5b29586fbba8bb266c9c6d`，父提交为 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`。工作树干净。提交门禁原始日志 `group-commit.log`，实际改动清单 `group-delivered-paths.txt`。
