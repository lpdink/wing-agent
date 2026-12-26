> 来源 `T/Xdeep/global-disposition.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# S4 全局处置

- **通用 aux 已修复**。交付 `ff51ba3126cb967cbac1111123cd5e05b57c6c4f`，包含 `0ca9fb28`，基于 `44562e4b166291e3ea8d2415332e04e8a989cde8`。普通 aux 与 Rust 专用证明按入口区分，移除共享 1000 层拒绝。堆上栈安全所有权贯通内存、磁盘与回卷。存在性栅栏、已确认尖端、压缩最终行及工具设置意图各按实际字段处理，损坏证明保留。 [逐机制、确认边界与实证](global-aux/decisions.md)
- **9988 层空对象标题继续待决**。同输入、同 Python worker 首轮 C 递归余量 9989 并失败，后轮 9993 成功。Python 首轮浅锚点、之后深标题，Rust 始终深标题。固定阈值无法同时对齐两个结果。 冷暖对照（`global-aux/logs/title-comparison.json`） · 原生调用栈（`global-aux/logs/title-python-stack/first.log`）
- 验收与原件见独立目录。 [交接](global-aux/handoff.md) · [台账](global-aux/ledger.md)

最终锁定域测试 storage 146、owner 161、compact 5 项通过，增量覆盖 96.5%。插桩全包 1196 过、5 失败、5 忽略，五项均在最终未插桩域测或单跑通过。 最终全包（`global-aux/release-coverage/suite.log`） · 域验收（`global-aux/logs/release-rust.status`） · 单跑对照（`global-aux/logs/controls.status`）
