> 来源 `T/Xdeep/repair-storage/handoff.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xdeep 存储返修交付

交付 `aa26842c1908af8383645f992b138ecdd4b3c7aa`，基于真实双亲合并 `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`。四笔追加提交仅涉及 Rust `storage/` 与该域测试。 父链（`delivery.sha`）

- `pending_compact` 的合法 130 层扩展冷开原样保留，真实回合应用后仅有一次重写与一次携带摘要的上游调用。写回 1500 层扩展用迭代编码，宽整数 `18446744073709551617` 冷读精确。 候选应用（`logs/release-apply-pending.log`） · 测试（`logs/release-test-storage_.log`）
- 1000 层 metadata 的列表与恢复为 200。1500 层样本经真实更新、归档复原和二次冷开保留标题与创建快照。128 KiB 独立冷线程验证近原生分界的解析、类型投影和释放。锁、fsync、原始摘要/图像验证沿用原路径。 元数据往返（`logs/release-update-and-reopen.log`） · [逐机制](decisions.md)
- Python 的语法或深度损坏仍分别进入 pending 清理和 metadata 空值回退。R0 与旧合并点对照、回切拒绝和剩余范围见逐机制表。 [台账](ledger.md)

最终锁定构建、storage 141、compact 5、owner 回卷 1、fmt、严格 Clippy 和 diff check 通过。最终插桩全包 1183 通过、3 失败、5 忽略，steer 和两条 HTTP 回放的失败与 join 插桩名单相同。增量覆盖 96.7%。最终输出含独立冷归档分界和合法/损坏字段对照。原有未跟踪 `python/` 保留。 [台账与验收](ledger.md) · 网关精确对照（`logs/release-comparison.log`）
