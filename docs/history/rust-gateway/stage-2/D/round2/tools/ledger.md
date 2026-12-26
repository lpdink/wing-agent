> 来源 `T/D/round2/tools/ledger.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第二轮台账

| 对象 | 标识 |
| --- | --- |
| 原直接执行者 / 父 | `〔会话标识〕` / `〔会话标识〕` |
| 独占产品 worktree | `〔本地路径〕` |
| 合流父 → 本轮产品 | `9e39af82ff9666dd13209277ace1d085657c6ef0` → `f1c1c7216983a0f317ce8fa03e3ebd0c5bf6f4e4` |
| 独立验证设施 | `f96427d243aa5a78f62d2a965f2716ce02a53884`，原夹具 `c7cdd7f1de4ea033635aaa430f109c60ebe1b799` |
| 证据目录 | `T/D/round2/tools/logs`，所有编译产物使用 `T/D/round2/tools/artifacts` |

原唯一审查已结束。本轮沿原 SID 续修，直接处理 NSS workspace 路径。产品只改 workspace roots 与终端查询的工具域内可见性。R0 与 D+B 的二进制副本哈希同原验证记录，Python 源码取锁定提交且依赖副本指向新材料树。四端分别在私有 user、mount、PID、net 和本地会话目录中重跑，测试进程环境与编排身份隔离。验证网关进程和 PTY 子进程退出见证已保留。 [原验证交接](../verify/handoff.md) · [四端结果](handoff.md)

收口四端 NSS 探针均退出 0。build、fmt、Clippy、diff 和注释检查为 0，原工具测试 174 过、1 败，仍是 C `storage queue is full`。本轮无新审查或派发。 原门禁（`logs/checks.log`）
