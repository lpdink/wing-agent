> 来源 `T/B/global/join/global-disposition.md`，原件第 1–32 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 全局审查四项处置

PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，审查冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，本轮最终 SHA `b04fb8719343f0890d6e40ef35671aca4bb70016`。证据网关从各 SHA 源码导出，只加观测门，产品树没有测试 HTTP 路由。 [正确性原文](../../../global/correctness-report.md) · [架构原文](../../../global/architecture-report.md)

## 正 B1 · 同物理重订快照与终态

- `4a87f8226712ebde16308511467d59956d31907b` 在同 SID 的 owner 快照切点设临时交接。候选未提交时，该物理实例的旧订阅保存切点后的普通发布。成功时，旧独有事件在前缀前投旧流，双方都接受和新独有事件按原发布顺序投新流。真实快照重放的 UUID 和工具 pair cut 仍参与去重。请求取消回滚该交接，原流继续，其他物理连接或同连接不同 SID 不等该切点。用于 Aside 的业务交付票据沿原活动订阅规则。候选未决保存原稿，成功或取消确定接收资格后走真实帧计费。
- `ed5e19ec57fe8b8c4bddd1c243a759e9cbe531f6` 和 `b04fb8719343f0890d6e40ef35671aca4bb70016` 将 HTTP 变更序号与取消带到 owner 选取和物理安装。同 SID 同物理实例竞争时，较晚请求获切点，已被替代准备可立即返回既有 409，即使其真实编码尚未返回。安装时已撤销的候选释放已预备字节和 feed，不送旧前缀。
- 锁定 PY `gateway/routes/session.py::subscribe` → `gateway/runtime.py::subscribe` 在同一无挂起区间将快照排入真实 FIFO，无法在捕获后暂停同时完成 Provider；同输入以 Provider 真实首正文门见证快照在终态前，单份完整增量。R0 旧流及新快照后各一套终态。冻结版在旧流先收到 `text`、`assistant_turn`、`turn_result`、`done`，新快照不含已完成回复，且之后没有补回。 PY（`logs/py-replay.log`） · R0（`logs/r0-cut-replay-replay.log`） · 冻结（`logs/frozen-replay-replay.log`）
- 修后门内，独立连接见真实完整结果，同物理另一 SID 也完成。放门后新前缀先到，共同正文及终态各一次，物理 UUID 与历史一致。过滤器专测含旧独有 `turn_result`、新独有 `assistant_turn`、交集 `text/done`。候选取消恢复旧原序，之后同内容独立轮次仍提交。连续 replay 确认两份同内容独立写入。两个实际编解码同时停住的用例确认旧 HTTP 409，赢家 200，仅一个重订前缀与一个终态。 成功（`logs/final2-audit-replay-replay.log`） · 过滤（`logs/final2-audit-replay-filters.log`） · 取消（`logs/final2-audit-replay-cancel.log`） · 两候选（`logs/final2-audit-race.log`）

## 正 S5 · Codec 结果被通知但尚未认领

- `c7ca6a2c0d8cd0d540d0c3affb587b33ade8ad71` 保留原生 worker 和 tracker 直到接收方认领，或原生析构完成。通知只传真正的后续移交句柄，未认领结果原地由原生工作者清理。正常认领后仍可复用，该关联与正在运行以及未开始时取消相独立。启动真实 OS 失败沿原通道返回。
- 锁定 PY 及 R0 用同字节 history 实际收到 HTTP 200 和正文 4096 字节后终止 TCP，独立 GET/Pong 继续。PY 同步序列化，无原生结果槽。R0 的 HTTP 编码使用原共享 worker 路径，无候选 `blocking::start` 新移交。两端原生盘输入 SHA-256 `82fd893871279ae432a13e49812ef259e1a510f6a83f70dce8cd04ce856ede77`。 PY（`logs/py-codec-resume.log`） · R0（`logs/r0-codec.log`）
- 真 12,583,371 字节 GET 编码成功，门卡在 native 已成功通知、接收未取值。冻结版析构发生在 `tokio-rt-worker`，本工作 tracker 为 0。修后析构发生在 `gateway wire`，本工作 tracker 为 1。析构闸内独立真实 HTTP 200 和 Pong，SIGTERM 发出健康端 1001，实例锁仍持有，放行后真实释放和退出 0。在回归中给 spawn 与复用分别门控，核实确切原生线程、tracker 等待、独立作业与退出。先取消、已经运行后取消、正常认领和真实 `pthread_create` EAGAIN 留在矩阵。 冻结析构（`logs/frozen-codec3-codec.log`） · 修后析构（`logs/final2-audit-codec.log`） · 原生退出（`logs/final2-audit-codec-codec-active-gateway.log`）

## 架 B3 · 双用途连接正常派发工具

- 冻结 `Writer::event` 在每个普通事件的首帧也执行 `tools.try_recv()`，后续分片仍有工具和心跳机会。因此固定倾向选择普通事件的外层 select 并未让工具饿死。保留原调度、回执和业务时限，`dbe820d19608d2be9121e251dbaf1cf5a1c16e73` 增加真实 TCP 回归。锁定 PY `gateway/remote_tools.py::_dispatch` 通过该 host 的独立发送锁直写，事件由 `GatewayServer._drain_events` 消费。PY 可以在被门控的普通帧写入前直发。Rust 维持同一物理 writer 的帧完整性。
- 同一个具名 WS 注册 Echo 并订阅。真实 Provider 生成 240 份小单帧，门内有这些普通事件与真实工具同待发。负载远低于 128 MiB。PY 在 0 条、R0 在 120 条、冻结及修后在 1 条普通帧后收到真实调用。全部正文原序，工具真实回复和终态写盘，独立连接 Pong。Rust 门控位于开始写首帧之前，工具当时已确认进入其实际队列。 PY（`logs/py-tools.log`） · R0（`logs/r0-tools.log`） · 冻结（`logs/frozen-tools.log`） · 修后（`logs/final2-audit-tools.log`）
- 原版 `test_remote_tools.py` 4/4，含断连和零期限不发送、过期回复不重生。同轮 Rust TCP 用例保留已开始半帧取消后不可被 Ping flush、真实终止与正常 22 MiB 分片场景。窄裁决保留 Rust 单 writer 的已开始帧语义及 Python 直发发生时点差异。 原用例（`resume/original-remote.log`）

## 架 S1 · 同物理连接普通发布 FIFO

- `f6d1348cec17799fdf0c3be5551b3be2ce701aef` 让已选 session、全局、定向、列表普通帧使用同一物理 `SocketOrder`。全局/定向选中物理实例时取顺位，返回真实编码及每连接准入结果。较晚帧可以先准备、计实际字节，再等待前序。列表只有实际拿到正确 generation 和 seq 的帧时才取顺位。丢弃的顺位通过原守卫结算。相邻连接没有共用等待，握手、Pong、协议回应仍在其直接路径。
- 锁定 PY `gateway/server.py::_schedule_send` 同步加入逐物理连接待发尾部。以真实 Write 选中后门控，真实设置保存回执 200、指纹相同。PY 与修后物理顺序为 `diff_content` → `settings_changed`。R0 和冻结反序。独立连接先收到真实设置变化，核同一个 `fingerprint`；修后门内设置已实际收费。 PY（`logs/py-settings.log`） · R0（`logs/r0-order-settings.log`） · 冻结（`logs/frozen-order-settings.log`） · 修后（`logs/final2-audit-order-settings.log`）
- 在事实扣住后才建立列表代次并实际更新独立目标标题。PY 与修后见事实在目标列表帧前，R0、冻结相反，修后门内实际收费。文档仅将此目标的 `session_list_changed` 计入比较，更早的合法列表事件不纳入倒序判据。撤销已准备的 generation 1 并切换 2 后，最终只见新代的连续 seq，原顺位与收费释放。定向及已取消前序的物理写序另有直属真实 TCP 回归。 PY（`logs/py-list-final-order-list.log`） · R0（`logs/r0-list-final-order-list.log`） · 冻结（`logs/frozen-list-final-order-list.log`） · 修后（`logs/final2-audit-order-list.log`） · 撤销（`logs/final2-audit-order-list-cancel.log`）

精确满额另测。把 16 个实际完整 8 MiB 帧置于同一物理实例已准备的顺位后，账本为 134,217,728。真实设置保存仍返回 200、新指纹和 `settings_changed event failed (Overloaded)`，健康物理连接仍收到相同指纹的通知，满额实例实际收到 1013。 设置满额回执（`resume/final-settings-fault2.log`）

公开 HTTP 没有任意 `Audience::Client` 发布接口。定向普通帧的单独对照由同一生产 registry 发布并读取实际 TCP WS，无需添加产品 API。公开 HTTP 的真实设置保存、会话事实和代次列表使用同一机制。 定向及取消回归（`logs/final-suite-lib.log`）
