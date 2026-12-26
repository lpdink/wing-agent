> 来源 `T/D/wake/verification/group-repro.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 整组审查 Wake 复验设施

`group-before.patch` 在独立 `b601787adb3258bf5029fb66f7e43a089d69e12d` 副本上添加测试和可单步执行的原调度规则。应用前用 `git apply --check`。补丁里的延后操作仍把事件放到队尾，调度仍只跳过等待当前 revision 的条目。执行 `cargo test --locked -p wing-gateway --lib services::wake::dispatch::tests::source_registration_conflict_preserves_queued_ask_order -- --exact`，原规则在 SQLite 三次记账后断言得到 H/B/A；返修提交得到 H/A/B。测试在 H 已查到订阅者但尚未收到 SQLite 回执时提交 A 和 B，持有登记所用的排他源租约，在 A 延后后释放租约。额外测试证明旧 revision 的扫描不能让 B 越过 A，且另一来源可实际入场并记账。

`run-wire.sh` 使用 `WAKE_WORKSPACE`、`WAKE_PY_TREE` 和 `WAKE_R0_TREE` 来定位三棵隔离验证树。用 `unshare -Urnp --fork --kill-child --mount-proc bash -c 'ip link set lo up && exec "$@"' bash` 运行 `run-wire.sh <py|r0|r1> <case> <独立输出目录>`。`concentrated` 用 24 个真实 Provider 屏障复验同一触发器的重复登记、集中完成和后续再完成。`ask_order` 对一轮三个真实 Ask 核对来源 WS 顺序、同目标 WS 正文、历史和计数。`disjoint` 验证前一 Done 的目标未结算时，同源异目标 Ask 先收到。`run-stock.sh` 复验既有真网关的关闭、归档、重启和真实失败。

`fanout144` 与 `controls` 保持原规模和通过条件。前者核对 144 条实际 WS 接收、历史和 SQLite，后者要求 72 个暂停的请求都确认 `100 Continue`、独立请求成功、解除屏障后 73 次 ACK 均有持久结果。B10 的既有叠加二进制通过 `WAKE_GATEWAY_BIN` 指向具备 B/C 接线的校验目标。运行记录应独立保存二进制 SHA256 与组装 SHA，才能区分叠加证据和本域提交。
