> 来源 `T/A/control/ledger.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A2 执行和独立审查台账

| 角色 | SID | 上级 | 模型与工具 | 工作区 | 通知 | 起止时间（当地 +08:00） |
| --- | --- | --- | --- | --- | --- | --- |
| Executor | `〔会话标识〕` | `〔会话标识〕` | `〔执行身份〕` · `AskUserQuestion,Bash,Edit,Read,ReadImage,Write` | `〔本地路径〕` | 默认 `done,ask`，登记 398 | 2026-12-25 03:33:24 到 `executor-finalized-at.txt` 所记材料冻结时刻 |
| Correctness Reviewer | `〔会话标识〕` | `〔会话标识〕` | `〔执行身份〕` · `AskUserQuestion,Bash,Edit,Read,ReadImage,Write` | `〔本地路径〕` | 默认 `done,ask`，登记 415 | 2026-12-25 03:48:08 到 03:53:54.838752 |

Executor 回执来自 A 组的 `../control-run.json` 和本目录 `executor-info.json`。Reviewer 首回执 `reviewer-run.json`，核对 `reviewer-info.json` 和 `reviewer-verified.json`。任务书字节前缀复核通过。按 `wing wait 〔会话标识〕 --timeout 1800 --json` 长等一次，退出 0，`idle/success`。`reviewer-final-info.json` 的本轮结束时间晚于派发时间。相同 SID 的自动 done 同报 `subtype=success`、17 轮，与本轮报告和 SHA 去重。一次审查，未续派。`review.md` 的报告结论为需返修，进程收口 success 表示 Reviewer 已交报告。

| SHA | 作用 |
| --- | --- |
| `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 唯一 PY 行为基线，独占 `rp-A-control-py` |
| `a97bd697550c1f79ef5fb9ee933c834252755772` | R0 产品对照，执行和审查均从此检出 |
| `dfe463ebb7a8261ca1ee67b9d249ac0d1d85ac3c` | Reviewer 审查至此，设施是本目录独立 Git 库 |
| `c5edb16ac80ab921a072bb38a26f8a8639fe1785` | 处置后四次最终实测的设施及操作脚本 |
| `7d86b00984f066282794ac4807a7eb4855c2722c` | 最终设施，上一项之后只有 README 证据说明 |

## 回执与处置

- B1 修正 pytest 产物保留策略。双端最终 20/20，20 个产物路径均有对应现场、HTTP/WS 文件和网关日志。Wake 重启节点只用 HTTP，WS 文件为空且 HTTP 文件非空。两端 `artifacts-check.log` 各 20 条。早期删除现场的 JUnit 和中间留存检查失败均保留。
- B2 双端边界连接获取 HTTP 101 和唯一应用欢迎后，做两轮逐连接独特 Pong；具名边界实际注册、调用工具、持久化反馈、断开后只注销自身。PY 最终 257/129，R0 256/128 条分别由存活证据确认。R0 带 101 的具名拒绝发生在应用欢迎前；邻近已接纳客户端的边界工具业务完成。
- B3 重写 Wake 观察边界和信封校验。两个目标可独立先后完成；PY 两个目标各一次，精确校验大、小信封及其 Provider、历史。R0 大源持久失败、小源一发，双端重启后再次对账。该重复检查限定在收口到重启复读之间。
- S1 补足独立第五条大历史、同 SID 第三条大历史和 RST 后的全量正文。已证全局 4 和同 SID 2。相邻 read/work、gzip 和尺寸门的证据等级在决策表中分开。
- S2 同 SID 观察者必须可用，借独立业务 `done` 核对意外终态和遗漏，按模型和侧问正文对应 Provider。另以两 SID 首正文闸验证互不干扰的取消；被取消的一条只落合法 `interrupted` 记录。
- S3 Rust 先等四个历史打开包装器标记，再发送第五个请求。PY 窗口独立记账。R0 四个到闸并在放闸前产生明确的第五项 503。补强后的正向 R1 分支先放第五条、读其历史，再放前四条。部署或无闸等待的速度不由这个夹具判定。
- S4 和 S5 按来源和满载行为拆列静态门，见 A2-10 至 A2-13。本轮仅明确实测入口和相邻路径的区别，并记录必要同步；待决测试列在同表。未以 grep 或功能场景通过替代跨阈值证据。
- N1 四次最终运行各带实际设施、产品源树和二进制摘要。HTTP 101、应用欢迎、关闭码分别落档。首个预期冲突与首个意外失败分别可查。大 Wake 的首错出现在持久触发器 `last_error`，HTTP 列表响应仍是 200。

最终原件索引在 `handoff.md`，239 份重要文件由 `evidence-final.sha256` 核验，退出 0。R0 锁定构建 22.81 秒，HTTP Rust 单测 25 过，fmt、clippy 和 Git diff check 通过。Clippy 清单有三个既有 unused dependency 警告。每次隔离网关在本次独占命名空间内回收，最终双端受控各 10 个场景均记录网关退出。无产品提交、无部署、无容量矩阵。

待决为 R1 同法重跑，以及额外队列和存储裁决、内部归档提交窗口、真实 OS 错误覆盖的专项证据。仅在原执行会话收到 R1 指定 SHA 后开始相应复验。
