> 来源 `T/A/formal/fix-accept/ledger.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 双审退修台账

延续执行 SID `〔会话标识〕`，直接上级 `〔会话标识〕`，模型 `codex/〔执行身份〕`。使用 Bash/Read/Write/Edit 与原现场工具。没有子会话，最终答复走系统默认收口。归档 2026-12-26T09:47:44+08:00。 [正确性审查](../review/correctness.md) · [架构审查](../review/arch.md)

| 制品 | 版本与证据 |
|---|---|
| 原 R1、正式设施副本、正式旁路 | `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` / `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15` / `730ef0bbede05e26fbd687ee2e0f8b6c50b5de33`，旧材料原状 |
| 退修设施 | `db5aea5b4caba02618b1d242477cfe7fbc78fdfd`，外部库 tools（`tools/`） |
| LLVM 定向诊断执行版本 | `66e42b7088435193b1b440fb0d47baa60c06011b`，先采原插桩 ELF，保留当时观测范围 |
| 默认定向诊断执行版本 | `3549c531046de675babfdcdc8b9c643b3e9daa77`，明确采夹具自己的序列化、persist 和回读 |
| 实证新批路径绑定 | `7345a5ec6637d0072230d1a634af0ad3f85d64b6`，建树和 plan，无测试产出 |

原始清单摘要（`evidence/original-manifest.sha256`） 与原 561916 条校验全部通过。 诊断镜像摘要（`evidence/retained-bindings.json`） · [操作及阶段退出](handoff.md) · 严格原批退出（`evidence/strict-original.exit`） · 离线反例（`evidence/strict-selftest-final.log`） · 工作树身份及清洁（`evidence/final-trees.log`） · 进程回收（`evidence/process-cleanup.log`）

未发新审查，未重跑全量。正式红、原评分及两套基准先后记录均保留。待追踪项是正式条件下第二份夹具候选由写后 guard 到通知之前的具体耗时或提前退出位置。产品未变更。 [逐条处置](decisions.md)
