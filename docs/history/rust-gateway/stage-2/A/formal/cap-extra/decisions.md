> 来源 `T/A/formal/cap-extra/decisions.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式补充批决策

沿用正式组的 PY 唯一行为基线与资源决策。以下只据补采裁定证据范围。

| 项 | 裁定 | 正式与补采证据 |
|---|---|---|
| 缺 started 的十个 RID | 十轮网关已产生并保存 started，WS 均缺该帧、正文和终帧。窗口结束附近客户端已正常关连接，九轮 started 事件创建晚于客户端关闭，一轮早 2.043 ms。该轮有排队帧，具体过滤或排队到写出阶段仍待证。十轮完成数维持未知。 | 逐 RID（`analysis/started.tsv`） · 逐包及磁盘事实（`analysis/started-audit.json`） |
| R1 池锁和 Go 归还锁 | 用硬件断点观察同一锁实例的指令时点，R1 1,801 个完整配对，Go 961 个。当前证据覆盖各自的归还连接路径，二者算法和职责不同。GDB 全停结果用于确认路径和展示扰动。未经插桩的锁分布、其它锁及池排队成本仍缺实证。 | R1 被动锁（`runs/09-r1-mixed/extra/pool-perf-summary.json`） · Go 被动锁（`runs/11-go-mixed/extra/pool-perf-summary.json`） · GDB 界（`runs/03-r1-pool/extra/lock-summary.json`） |
| CPU、编码与连接 | 各取足量所在 TID 的 CPU 叶和独立线程账本。据同档补采核实 R1 mixed 的上游物理连接 churn、Tokio 和 WS 交付热点，以及 Go 的 JSON 与运行时分配热点。叶类别没有完整调用栈，比例受选择的 TID、符号分组与宿主噪声影响。 | R1 CPU（`runs/01-r1-mixed/supplemental-summary.json`） · Go CPU（`runs/08-go-mixed/supplemental-summary.json`） |
| 文件同步 | 另开两场记录真实路径和 syscall 耗时。R1 既有逐 TID 确认子集也有短命跟踪对象，Go 此场的同步调用均在采到的网关 TID。跟踪暂停与文件系统调度限制了性能推断。 | R1 同步（`runs/12-r1-mixed/sync-summary.json`） · Go 同步（`runs/13-go-mixed/sync-summary.json`） |
| 四个正式启动缺样 | 保留已认领的端口、原启动命令与健康请求。Rust 两份日志有自行报告的 FD。补批在对应形态新采八个 PID/ELF/FD，原四个实例仍缺现场 `/proc` 读数。 | 原旁证和新实采（`analysis/cold-identities.json`） |

上述观测没有产生新增资源策略的授权。产品行为判据及实现决策继续引用正式原表。 [正式决策](../cap/decisions.md)
