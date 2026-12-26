> 来源 `T/D/global/verify/final/handoff.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# D 终验交接

原验证 SID `〔会话标识〕`。产品 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，分支 `verify/rp-D-r2`，工作树干净。独立设施 `8ed11a0bca82275552b34454969f888cd3930f5e`，设置副本 `4f7c4af0f1a53a0c8c11e17d72d8513678d014c7`。本轮仅验收，原始结果与命令归档在 `final/`。 产品状态（`logs/final-tree.txt`） · 设施（`logs/fixture-tree.txt`） · [逐原编号处置](global-disposition.md) · [台账](ledger.md)

- 标准 locked build、严格 Clippy、fmt、积累及父版 diff、注释及自检通过，入口 4/4。标准库 1207 过、2 败、5 忽略。插桩库及单独断连设置测试合计仍是 1207 过、2 败、5 忽略，插桩入口 4/4。整体生产行 61,515/66,809（92.08%），历史 D 范围 30,510/33,014（92.42%）。两套均保留 steer 1025 触及原 90 秒期限，以及归档移动读取触及原 30 秒期限。两套全包门禁均失败。标准、覆盖、实网分阶段单轮执行。 标准（`logs/standard.log`） · 标准库及入口（`logs/standard/tests.log`） · D 覆盖（`logs/d-production/summary.log`） · 整体覆盖（`logs/overall/report.json`） · 插桩库（`logs/d-production/tests.log`）
- Usage 的真实 Audit 优先、形状/语义分层、队时、取消后实体退出和 JSON 边界通过。周期同批按五项注册顺位，单工位连同 WS 列表初始快照通过，仍持 19 个读。组合/PY/冻结的 16 个实网用例均退出 0。设置双 WS、实际 Fleet discovery、旧 Tokio 512、握手及选定 Fleet 全通过。运行中更新 Fleet 入口使 Usage 外层在逐案完成后报脚本退出 2，已保存首轮退出与独立复算。 实证复算（`logs/final-readout.json`） · 外层（`logs/sequence.log`） · 逐案（`logs/usage.tsv`） · 复现（`verification/FINAL-USAGE.md`）
- 待决包括两项全包超时，原 Dream 1011，已知 Fleet/握手表示差异，以及目录回填失败计数跨成功仍累积的源码差异。父版的单项隔离诊断曾通过，只属于实际跑过的历史 SHA。原完整压力矩阵归 `577af613`，包括 66/40、4096、144/73、大 Wake、2000+1、完整物理 Read 工具回合。Dream 1011 证据分别归 `44562e4b`、`577af613`。 [父版矩阵](../handoff.md) · [原超时与 1011 诊断](../diagnose/global-disposition.md) · 目录源码差异（`logs/catalog-retry-source.txt`）
