> 来源 `T/D/provider/ledger.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/provider 台账

| 角色 | SID 与上级 | 工作区 | 模型与工具 | 通知 | 派发时刻 | 起始 SHA | 当前收口 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Executor | `〔会话标识〕`，直接上级 `〔会话标识〕` | `〔本地路径〕` | `〔执行身份〕`，`info.json` 的 AskUserQuestion、Bash、Edit、Read、ReadImage、Write | 上级默认 done,ask | 2026-12-25 03:33:34 +08:00 | `a97bd697550c1f79ef5fb9ee933c834252755772` | 验证与单次正确性审查见下 |

- PY 基线以 Git archive 展开至本材料目录 `py-baseline/`，在其中独立安装锁定依赖。R0 在执行树尚未编辑时编译，二进制复制至 `r0-wing-gateway`。
- 外部验证在本材料目录 `verification/` Git 库。PID 和网络空间独立，loopback 独立，HOME、WING_HOME、XDG、会话目录与端口每次生成，编排环境不改动。失败日志同样保留。
- R0/PY/R1 跨字节与生命周期对照已有原始日志。默认 2000 和 4096 公开测试发现 C 跨域阻断，保留负证据与 R1 生产端口测试。合并期复验参考 handoff。
- 产品初次交付 `971e1fbfc48cceb7eff77bf3625fb6fc447d2403`。验证库 `f75b78218ea7581e02e442cb16a394bf9b113e90`。提交钩子用锁定 Ruff 0.17.6 与 cargo fmt 实测通过。

- 审查提交 `6d828b1da7cddc78ddbdb0913c52d2508d9142a7`，验证库 `1ac2044309cc0e51422ebd6378449653e9299c18`。池验证按 HTTP ACK 逐项登记，已进入上游的请求同时保持占用。

- 正确性 Reviewer `〔会话标识〕`，上级 `〔会话标识〕`，派发 2026-12-25T04:06:57+08:00，回执开始 2026-12-25 04:06:57。独立树 `〔本地路径〕`，SHA `6d828b1da7cddc78ddbdb0913c52d2508d9142a7`，范围起点 R0。模型 `〔执行身份〕`，工具 AskUserQuestion, Bash, Edit, Read, ReadImage, Write，默认 done,ask `#425`；报告 `review.md`。
- Reviewer `〔会话标识〕` 的 `wing wait` 返回 `idle/success`，完成信封同 SID、19 turns、833.9s，按派发时刻去重。单次审查结论阻塞合入，7 B、5 S、1 N，逐项见 `review-disposition.md`。
- 审后产品提交 `a5d8ea6a54e0cc773b5c3c4aaee5c34e07b02ada`，审后验证设施 `1bc08b0b24079f65c679d31e54f9e61b91db9074`。产品从 R0 起的全部修改仅 provider 目录。
- 终验时刻约 2026-12-25 04:36 +08:00。产品 `a5d8ea6a54e0cc773b5c3c4aaee5c34e07b02ada`，验证设施 `d80da6783055f3cceb0af0e3e6a6d17b985189ee`。`delivery-build`、`delivery-test`、`delivery-fmt`、`delivery-diff`、`delivery-comments`、`fix-clippy`、`delivery-coverage` 均退出 0，74 项本域单测全部通过；插桩含 4 项真实装配测试共 78 通过，生产 provider 行 94.04%、函数 90.95%、区域 91.14%。`r0-provider-admission` 退出 0。交付二进制 SHA256 见 `logs/gateway-binaries.sha256`。
- 公开终验 `delivery-{bytes,lifecycle,anthropic-eof,pool-null,pool-one}` 均通过。`delivery-response-headers` 和三版 `*-wide-connection-limit` 复现仍待接线的差异。执行树、审查树和验证库均干净。已停止自有验证进程，唯一 Reviewer 的整支静息信封已收口。

## 整组双审返修

- 原 SID `〔会话标识〕`，树 `rp-D-provider` 已审起始 `b601787adb3258bf5029fb66f7e43a089d69e12d`，终点 `82ad0a9657fde80ded139126bf050be115507722`，直接父提交为已审 SHA。验证设施 `c636c6e363d06d77840a2c8c15b2785355f6f262`。既有组审报告及验证交接已核对，无本轮派工。所有验证进程按本地隔离运行，依赖源码及不改变实际 TLS/代理的接线方案在 `group-fixes.md`。
- 返修终验于约 05:51 +08:00 收口。77 项 Provider 测试、构建、Clippy、fmt、diff 和注释门禁均通过。插桩 81 项通过，生产行 94.30%、函数 91.52%、区域 91.46%。真实 lifecycle、Anthropic EOF 及 null 100/101 通过。组审差异与 C compaction 负证据同存 `logs/group/`。产品、设施干净，所有自有验证进程退出。
