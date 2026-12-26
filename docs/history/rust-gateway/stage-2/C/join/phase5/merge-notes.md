> 来源 `T/C/join/phase5/merge-notes.md`，原件第 1–18 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C/join phase5 · 双亲合流和边界核对

交付 `82fa09652293462f863481d47a061d3bdfd36520`。第一亲 C `c512e28c61e93eee1083fa05e5ebefea12fb2e57`，第二亲 B `d0941683c53ecc11a9d3904b7496767dca10c9d3`，共同祖先 `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`。在干净新独占树 `rp-C-merge` 执行 `git merge --no-ff --no-commit d0941683c53ecc11a9d3904b7496767dca10c9d3`，Git 在 `session/owner/tests/composed/wire.rs` 留下唯一未合文件。保存 base、C、B 三份 index blob 及带标记原件。两父、原业务用例及生产代码均可从合并对象回溯。合并命令结果（`merge/merge.log`） · 三方索引（`merge/unmerged-index.log`） · 重合并差异（`merge/remerge.diff`） · 真实父链（`merge/parents.sha`）

冲突的两个区块均使用 C 的泛型 `frame<S>` 和从同一八秒 `timeout` 读完一个业务帧的实现。Ping 立即 flush 协议层排队的同载荷 Pong，Pong 后续读，close、binary、损坏帧、非法 JSON、错误业务类型及 EOF 仍属失败。C 的 duplex 双端校验和 B 对真实连接订阅的 `Some((departing.key, None)), false` 自动合流，双方业务断言保留。与 C 父比，该文件唯一改动为 B 的订阅传参。合入后与 C（`merge/wire-vs-c.diff`） · 合入后与 B（`merge/wire-vs-b.diff`）

第一版合并对象 `32f3f4629f32293c7347f2065ded83587c5c9481` 的锁定生产构建成功，库测试编译失败。C 父中 `storage/session/metadata/tests.rs:521` 调用了 Xdeep 已删除的 `disk::json_object`，B 父没有该 C 后续测试。最终合并对象保持父序，只将此测试调用接到当前生产 `disk::read_metadata`，保留闸门内读取旧文件的原断言及不提前发布 proof 的检查。首次错误（`logs/initial-merge/test.log`） · 第一亲原引用（`merge/inherited-test-reference.log`） · 最小接线（`merge/minimal-wiring.diff`）

## 自动合流接缝

| 原项 | 逐路径核对 |
|---|---|
| B-join-G04、C B3/S2，工具持久事实 | `Invocation::emit` 验证允许的事件，再由 `Journal::publish_fact` 验证行、持 tip 落盘并选有资格的物理收件人。`diff_content` 的 `EventAdmission` 在 `drop(tip)` 之后 await。Ask 等其它持久事实使用原同步路径，业务写失败与已落盘后投递失败分别返回。`Bus::prepare_tool_fact` 保留选取时的排序保留位以及原生编码任务的错误；FIFO 前的 `reserve_event` 对各个真实连接持有实际 `Frames.bytes`。连接锁保护接入与关闭，预算为 134,217,728 字节，帧完成或放弃后归还。待资格的候选仍由实际 replay cut 确定，保留 B 的先后与去重。 |
| C r5 与 Xdeep B5，生成实参与快照 | `ToolCall` 的 `tool_block` 用栈安全拷贝，`execute_tool` 的 `tool_call`、`result_event` 保留 `arguments_encodable`、字面内容、逻辑字段名和非有限值处理。不可编码的业务事件和已执行效果/已确认 pair 继续按各原路径判定。`history_wire::snapshot_depth` 的 HTTP/WS 原 Pydantic 边界继续决定初始及刷新快照资格。`routes::subscribe` 只用已通过校验的快照更新 pairing cut，`SocketEvent` 继续携带 `PublicationTurn` 和可能已收费的帧。未通过校验的快照不会吞掉按原切点应发送的后续事实。 |
| C 正 B1/C-S09，ACK、存储、深历史 | owner 先等 `Live::save` 真实持久化，再经 `send_admitted` 对 `delivered`、`user_message_queued` 做单组依序选择。下层 `Hub::publish_group` 在同一成员锁内依据每个事件的过滤规则和连接顺序保留位。C 的元数据、proof、目录屏障、归档与深历史生产文件逐字节等于 C 父。首次超限及完整刷新用例源码逐字节等于两父，1024/1025 源码逐字节等于 C 父及阶段三原夹具，合并未改变规模、期限或配置。 |
| C r6 远端工具宽值 | `tools/host/remote.rs` 仍由 C 父提供，B 的发送端仍走 `RemoteWrite` 的普通 `Document` 和 `direct_frame`。C 父记录 140 层参数可达、精确宽整数被送达前拒绝，专职 Agent 另行接线。本次未把 B 已有 33×4 MiB 动态压力证据当作此合并对象的验证。 |

行为对照仍为 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 与 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。PY 的按物理连接待发字节与真实确认依据沿 B 原交接及源码记录。两父的原运行结论按各自 SHA 列账。代码路径索引（`source-chains.log`） · 夹具摘要（`merge/ancestry-fixtures.log`） · [B 实证](../../../B/phase4/join/handoff.md) · [C 实证](../phase3/verification.md)
