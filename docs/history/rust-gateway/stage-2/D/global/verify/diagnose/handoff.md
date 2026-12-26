> 来源 `T/D/global/verify/diagnose/handoff.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 577af613 两条全包首败补充诊断

组合 `577af613db231ad9c7f9c870487549c2d2e97de9`，冻结对照 `44562e4b166291e3ea8d2415332e04e8a989cde8`，设施 `58a69d6368371b0e273f6611ed6c285a1d4f98d3`。单项各一次，均通过。原标准和插桩首轮均仍为两个失败。 [逐项归属](global-disposition.md) · 命令（`verification/DIAGNOSTICS.md`） · [台账](ledger.md)

- **steer 1025**。原整包到 90 秒时尚未完成这一批的公开 ACK。本轮组合 1024 和 1025 共耗 87.97 秒，冻结 75.94 秒。组合两批串行 `send` 的 HTTP 回执累计耗时约 85.61 秒。组合 `steer-1025` 的内核 FD/等待频道样本直接定位到该 SID 的 metadata 暂存文件和会话目录同步。路径为 HTTP send → C 同 SID owner → `Live::save` → C metadata 物理持久化 → HTTP 200。先前缓存和 Provider 快照等待的 B2 成员无此调用。首跑没有逐请求计时，最后超时 RID 未取到。 TCP 与测时（`logs/readout.json`） · 实际同步文件（`logs/combined-steer-wchan-linux.jsonl`）
- **归档移动读取**。固定 30 秒下，冻结 16.80 秒、组合 26.41 秒。同一 `moving` 的实际 rename 各 600 成功、600 对 resolve/open_reader 完成。2,784 次会话路径同步共花 16.452/25.916 秒。C 归档确认与底层盘写主导，旧 C 已有同类超时。没有证据指向 B2 执行器相互等待或重新排序。首轮本身没有 syscall 样本。 冻结（`logs/frozen-storage.test.log`） · 组合（`logs/combined-storage.test.log`）
- **Dream 1011**。既有冻结与组合均在六主回合后的 Dream 通知阶段出现实际 1011。源码中普通 Bus 会丢弃 Dream `aside_done` 返回的结算闭包，活动 WS 的 admission sender 被销毁。C 的事件发布因此可走 `live publication admission stopped`，由 B 转成关闭。公开错误签名与两条总时限失败不同。 既有外部观察（`../logs/ws-diagnostic-gateway.log`） · [源码链及局限](global-disposition.md)
