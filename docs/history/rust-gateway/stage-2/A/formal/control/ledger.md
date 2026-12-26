> 来源 `T/A/formal/control/ledger.md`，原件第 1–18 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 正式独占批台账

原 〔执行身份〕 会话 `〔会话标识〕`，直接上级 `〔会话标识〕`，原登记 `done,ask` 398，模型 `〔执行身份〕`。本轮使用 Bash、Read，收到续派及结束时刻见 `task.md` 时间与 `finalized-at.txt`。未新增编排会话或单独审查。

| 工件 | 身份 | 用途 |
| --- | --- | --- |
| R1 | `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` | `〔本地路径〕`，只读源码验收 |
| PY | `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 唯一行为基线及原版 Probe，新独占 `rp-A-control-final-py` |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772` | 首轮实测旧门对照 |
| Go | `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf` | A2 未调用；不用于行为判定 |
| 冻结设施 | `7d86b00984f066282794ac4807a7eb4855c2722c` | `A/control/facility`，原样运行 |
| 实际旁路启动提交 | `23e704ad231db90a9887bd8dfeffd740b79bc7fd` | 本目录 `observer/` 独立 Git 库，核实际映像、监听、线程和 PID |
| 最终旁路提交 | `f5fd9159d80a6f288abd7980eb862d37668b9eac` | 在上述提交上增加只读对账，产品和冻结设施不带此提交 |
| 实际 release | SHA-256 `e5d9c946523ac63968ab8e2fdb0d4494a11ab9302c424383d586140dc4299b7a` | ELF64，Build ID `6aea6eee9b1936f77772197d7369ed16ea0146dd`，设备 45、inode 〔本地编号〕 |

07:58:30 发起两个作业的锁定 release 和独占 PY 依赖准备，构建于 08:00:40 完成。时间为当地 +08:00。08:00:40 起原受控与原 Probe 串行执行，08:01:15 均结束。`build-command.txt`、`build-origin.txt`、`environment.txt`、`r1-{control,probes}/command.txt` 留原件。锁定 release、安装、fmt、Git diff check 均退出 0。

受控 10/10 与 Probe 20/20 首跑各退出 0。`r1-probes/artifacts-check.log` 确认全部二十个场景原件可读。正式慢 WS 原用例的 1013 与两健康流终态断言全部达到，未因首错重试。`process-audit.json` 对账 34 次实际启动、监听和退出，成功的直接联合观察为 33 次。唯一快速 Wake 重启从原日志、命令、namespace PID 与 HTTP 对账确认，缺活体映像联合快照。资源样本思路及局限、A1 窗边交叉核对、可重复证据和待决由 `decisions.md`、`handoff.md` 提供。材料保存在本目录，所有自启网关均已退出。
