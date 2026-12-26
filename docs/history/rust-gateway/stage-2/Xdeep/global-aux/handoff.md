> 来源 `T/Xdeep/global-aux/handoff.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# S4 交付

交付 `ff51ba3126cb967cbac1111123cd5e05b57c6c4f`，包含 `0ca9fb28`，基于 `44562e4b166291e3ea8d2415332e04e8a989cde8`。通用 aux 改为迭代解析、编码、克隆和释放。实际恢复只读取对应类型字段，仍由原 SID 写序与持久证据决定确认。 父链（`delivery.sha`） · [逐机制](decisions.md)

1500 层合法 guard 不再误拒。真实冷开只显示确认历史，分叉排除残缺压缩；坏已知形和坏语法保持证明原字节。适用通用 aux 的 Python 原生边界有独立读写证据。 矩阵（`logs/guard-comparison.tsv`） · [冷栈与域验收](ledger.md)

9988 层标题仍有可复现的原生冷暖差异。Python 同一 worker 在相同标题扫描链观察到 9989 与 9993 的 C 层余量。 冷暖证据（`logs/title-python-stack/first.log`）

最终锁定构建、storage 146、owner 161、compact 5、fmt、严格 Clippy 和 diff check 通过。最终插桩全包 1196 过、5 失败、5 忽略，增量覆盖 96.5%。五条失败在最终未插桩域测或单跑通过。留有未清理证明的试验网关关闭为 `settled=false`。工作树原有未跟踪 `python/`，已跟踪文件干净。 最终构建和域验收（`logs/release-rust.status`） · 最终覆盖（`release-coverage/patch.log`） · 全包原件（`release-coverage/suite.log`） · [台账](ledger.md)
