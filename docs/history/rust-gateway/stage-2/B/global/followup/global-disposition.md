> 来源 `T/B/global/followup/global-disposition.md`，原件第 1–25 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 全局退修补充处置

起点 `b04fb8719343f0890d6e40ef35671aca4bb70016`，全局审查冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。上一轮 B3 首帧和 S5 结果保留。仓外装夹以独立导出覆盖实际 HTTP、WS、真实 owner、Provider、工具和文件。 [上轮逐项](../join/global-disposition.md)

## 正 B1 · 激活时已经被替代的候选

A 停在同物理实例的 `commit_session_binding` 检查之后、调用真实 Hub `activate_socket` 之前。B 的 HTTP `Change::begin` 先取得序号，此后异步放行 B 才登记到实装 owner。A 此刻持有 HTTP 变更及物理绑定锁，B 准备阶段只需真实 owner 的成员锁，故两个锁不能排除交错。测试用独立 FIFO 放行 A，B 另从未提交准备路径返回 503。

冻结版 A 实际返回 HTTP 400 `client not connected`。B 失败后旧物理 WS 仍 Pong，但旧流消失，另一个物理连接确实收齐后续同 SID 回合。修后 Hub 在同一个成员锁下先验证匹配的有效候选，再修改现役成员。A 返回既有 superseded 409，B 返回 503，旧流和独立连接均收到同一后继完整正文与 `done`。直属真实 Hub 回归复现替代与撤销后，原流继续读下一事件。 冻结原件（`logs/fifo-status-race.log`） · 修后原件（`logs/checked-race.log`） · [代码提交](handoff.md)

## 正 B1 / 架 S1 · 已选帧的入场、移交与顺位

- 旧独有沿原活跃 feed 立即选定物理顺位及实际帧收费。共用事件如果需要在新快照后交付，首次真正选中共用事件时保留前缀位置，每一份已经获得资格的共用事件仍在原发布点取得物理顺位及实际收费。移交只移动这一份已准备写入。取消时将相同写入和顺位投回旧流的原位置。
- 仅匹配待生效候选的原稿未计费也未占物理顺位。成功提交时，较早的候选独有事件可和后续已选写入共用它已有的位置，仍沿候选流依次写出。同一位置的最后一个持有者退出才交下一位置。当前旧刷新仍待确认 UUID 或配对资格时，不生成一份可能与赢家重复的旧准入。由实际胜出的 cut 决定。所属 B 内部的 `boundary/event.rs` 仅为复用现有物理位置而令顺位持有者共享，wire 字段维持原形。
- 每案仍由 Provider 触发 33 个真实 4 MiB Write，按磁盘 UUID 原序核健康端，并见原 ACK、`turn_result`、`done` 和独立连接的设置指纹。冻结版旧独有和共用的门内收费都为 0，`settings_changed` 已在同一接收端写出。成功测试前 31 项的账由 0 跳为约 130 MiB，取消测试恢复时仍为 0。修后两类原输入为 31 帧约 130 MiB，第 32 项越界后真实 1013。相同 33 个输入中拆开最后两次本地准入交错，成功和取消前后 31 帧的实际费用相等，首投影一直扣住。仅候选匹配在准备门内仍为 0，且没有 1013。 冻结旧独有（`logs/base-pressure-exclusive.log`） · 冻结共用（`logs/base-pressure-common.log`） · 冻结成功（`logs/baseline-split-pressure-success.log`） · 冻结取消（`logs/baseline-split-pressure-cancel.log`） · 修后成功（`logs/checked-pressure-success.log`） · 修后取消（`logs/checked-pressure-cancel.log`） · 修后仅候选（`logs/checked-pressure-candidate.log`）
- 真实设置保存 HTTP 200 与独立物理连接的通知在事实门内继续。旧独有可在 replay 准备仍扣住时依序写事实、设置。共用在前缀后依序写事实、设置。同一物理实例的另一 SID 可在仅有未决候选时先完成，若其发布顺位已经晚于实际选中的事实，则遵守物理 FIFO。锁定 PY 的同步快照和入队区间没有 native 准备悬挂。相同 Write 内容和公开设置保存产生同方向物理顺序。 旧独有（`logs/checked-order-old-exclusive.log`） · 共用（`logs/checked-order-shared.log`） · 同物理跨 SID（`logs/checked-order-side.log`） · PY（`logs/checked-py-order.log`）

## 正 B1 / 架 S1 · Aside 全序与业务回执

冻结端在相同连接真实 replay 编码门内先收到 `aside_done`，放行后才收到 `aside_started` 和全部三个增量。独立连接已先收到完整有序终态，业务 HTTP 200。修后全部 Aside 帧走相同的接收资格与先后规则。共用事件在初始前缀后依次到达，旧独有在旧流业务窗口内直接完成，取消将同一单份事件按原序给旧流。旧流只订增量与终态、候选完整订阅时，候选独有的 opening 仍在共用增量前到达。Aside HTTP 200 与精确正文均在候选解闸之前完成，维持原业务截止和终端写回执。锁定 PY 的同输入复验完整五帧。已经在快照切点前打开的 Aside 卡片仍沿既有快照策略处理，补充用例从切点后开始 Aside。 冻结（`logs/baseline5-aside.log`） · 共用（`logs/checked-aside.log`） · 旧独有（`logs/checked-aside-exclusive.log`） · 过滤（`logs/checked-aside-filter.log`） · 取消（`logs/checked-aside-cancel.log`） · PY（`logs/py-aside.log`）

同输入 PY 33 Write 补测。锁定 Python 在同步 replay 后，实际慢端 31 帧累计 130,034,471 字节，下一帧 4,194,661 字节，真实 1013。独立全量订阅在这次同步突发也触及原上限并收 1013，故不能宣称该输入下 PY 独立全量端等价。额外独立仅终态订阅拿到持久 `done`，33 条磁盘 UUID 与 33 个文件均核实，未变更输入、时间或 Python 限额。先前同输入失败保留。 PY 首次全量端（`logs/py-write-pressure.log`） · 实际字节及磁盘（`logs/py-write-observe.log`）

参考 R0 原阶段的真实公开入口。R0 在快照前后重复终态，已有全局/列表与会话事实的倒序原件。本轮新增 33 Write 专门比较明确接受旧事件却被当前 Rust 暂扣的回归。 R0 重订（`../join/logs/r0-cut-replay-replay.log`） · R0 设置（`../join/logs/r0-order-settings.log`） · R0 列表（`../join/logs/r0-list-final-order-list.log`）
