> 来源 `T/A/ledger.md`，原件第 1–61 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# A 第一轮独立验证台账

2026-12-25 +08:00。Scheduler 〔会话标识〕，codex/〔执行身份〕，W=〔本地路径〕，工作区 W/rp-A。组树及以下三份独占树均起于 R0 a97bd697550c1f79ef5fb9ee933c834252755772。03:33:24 同时派发。三个回执和 wing info 已核，均为直接下级 codex/〔执行身份〕，工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write，禁止提问。默认 done,ask 指向本 Scheduler。原件见各 <步骤>-run.json、<步骤>-info.json 和 <步骤>/task.md。

|步骤|SID|工作区|通知|初始状态及下一步|
|---|---|---|---|---|
|cap|〔会话标识〕|W/rp-A-cap|397|唯一容量执行者，首轮可能有编译干扰，待收原件、单审及设施 SHA|
|control|〔会话标识〕|W/rp-A-control|398|受控交错与阈值，待收对照、单审及设施 SHA|
|accept|〔会话标识〕|W/rp-A-accept|399|仅准备最终验收，待收自检、单审及设施 SHA|

三路验证设施不合产品。组级双审保留至完整验收接齐。正式安静交错、R1 复验与全量验收留后批。

## 第一轮收口

首次三 SID 长等 1800 秒，accept、control 已成功且各收到整支 done，cap 仍 working，按原参数只重等 cap 后收到成功及整支 done。三路无 Ask。按 `*-end.json` 和直接下级清单复核，均晚于 03:33:24，idle/success 各只记一次。各自的正确性 Reviewer 均为 〔执行身份〕、各一次、各自专用新树，审查前缀以 cmp 逐字比对。各审查结论均要求返修，原执行者补测后按报告核收，未复审。各自 ledger.md 留有审查回执、工具、通知及时间。

|直接下级|结束时间 +08:00|唯一审查 SID|送审设施 SHA → 交付设施 SHA|处置和证据|
|---|---|---|---|---|
|accept|04:01:36.861380|〔会话标识〕|47e466f12ea0e9acf4b2c283cd0174e0685f63e2 → 50957cfbd63221d231405265a7dff9d0649961ce|3B 5S，[处置](accept/ledger.md)，487 条摘要复核；仍待正式候选|
|control|04:02:55.408480|〔会话标识〕|dfe463ebb7a8261ca1ee67b9d249ac0d1d85ac3c → 7d86b00984f066282794ac4807a7eb4855c2722c|3B 5S，[处置](control/ledger.md)，239 条摘要复核。实跑 c5edb16ac80ab921a072bb38a26f8a8639fe1785，至交付只有 README 改动|
|cap|04:31:43.436483|〔会话标识〕|28e228cc18667fb03a2386b119d41f32a4889e18 → 99bcd1a203831ea30d5283766c4816a4cc40b96a|2B 5S，[离线重解处置](cap/review-closure.md)，7233 原件与 43 派生摘要复核。首轮并行开发、尾包缺失、Go FD 差异见交接|

产品组树、三执行树均干净且保持起始 R0，三处独立设施库交付 HEAD 与登记相同，无产品合并。下一批沿原直接会话复验，先明确 R1 SHA 与安静容量时段。待三路完整接齐后一次组级双审。细项见 decisions.md、handoff.md。

## 第二轮，早期 R1 合流冒烟

2026-12-25 08:52:35 +08:00 沿两个直接原 SID 同时续派。两者上级 〔会话标识〕，均为 codex/〔执行身份〕，工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write，禁止提问。新独占验证树起于 561420da5f8169442d797e7aaa53b6e5924cf6f5，-r 会话工作区仍是原树。回执、info 和任务书见 early/。单审已完成，本轮无复审，组级双审留正式批。

|直接 SID|原工作区 → 本轮验证树|设施 SHA|默认通知和任务|
|---|---|---|---|
|〔会话标识〕|W/rp-A-cap → W/rp-A-cap-early|99bcd1a203831ea30d5283766c4816a4cc40b96a|496 done,ask，8 档真实默认容量冒烟|
|〔会话标识〕|W/rp-A-control → W/rp-A-control-early|7d86b00984f066282794ac4807a7eb4855c2722c|497 done,ask，十项受控跨阈值及单会话顺序|

### 第二轮收口

一次 `wing wait` 同等两个 SID，工具限时 1950 秒，实际 1020 秒。无 Ask。两份整支 done 与 `early/*-end.json` 的时间、SID、SHA 去重，均为本次续派后的 idle/success。两份 R1 树始末均为 `561420da5f8169442d797e7aaa53b6e5924cf6f5` 且干净。两份已审设施 HEAD 保持派发时的 SHA，未改产品或锁定脚本，未派新审查。

- 09:03:25.809827 直接 SID `〔会话标识〕` 交 [A2 证据](early/control/handoff.md)，34 次实际启动，10/10 受控、19/20 原 Probe。阻断为慢端无 1013 Close。原节点及失败栈见 日志（`early/control/r1-probes/run.log`），后续交 WS 归属方定位并按同节点复验。
- 09:09:52.006228 直接 SID `〔会话标识〕` 交 [A1 证据](early/cap/handoff.md)，10 个网关进程，8 档。49 次上游 RST 与 mixed 500 窗沿缺项单列，后续安静交错复测。
- 组核原件与派生摘要 178+38+206 共 422 项通过。正式全档、对齐软硬 FD、全量验收及唯一组级双审留后批。两份 release 为独立构建，各自执行映像均与所在树产物相符。现场并行编译不判性能。

## 第三轮，正式独占验收 2026-12-26 +08:00

候选 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。Scheduler `〔会话标识〕` 原组树保持 R0。按 A1 → A2 → A3 串行，之后仅一轮组双审。各直接会话使用 codex/〔执行身份〕，工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write，禁提问，默认 done,ask 目标均为本 Scheduler。回执和 info 在 formal/，任务书在各子目录。各新验证与审查树从同一候选开始。

- 06:31:20 续派 A1 `〔会话标识〕`，通知 〔本地编号〕，原工作区 W/rp-A-cap，新树 W/rp-A-cap-final，设施 `99bcd1a203831ea30d5283766c4816a4cc40b96a`。独占容量，禁并发编译及测试。关注上游首尝试、实测 FD、窗边界和 Go 同档差距。
- 07:28:17.089037 A1 首次超时后重等成功并收到整支 done，交 [容量](formal/cap/handoff.md)，观察设施 `534a18f58d2bf8ccaab894794c0133e06dee4b0a` → `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f`。72 主档、12 交错、6 诊断。07:28:47 原 A1 直接 SID 续派同树补证，通知 〔本地编号〕，07:57:37.906330 收到整支 done 和成功，补 14 场，[补证](formal/cap-extra/handoff.md) 设施 `168ce18804f2d7db03eb0e717f172392552f9808`。指定池锁采样有探针开销，原四处短时启动缺独立映像仍保留；观察截止不等于轮次完成。两轮均未再派人，测试进程清零，待双审。
- 07:57:57 续派 A2 `〔会话标识〕`，通知 〔本地编号〕，原工作区 W/rp-A-control，新树 W/rp-A-control-final，设施 `7d86b00984f066282794ac4807a7eb4855c2722c`。保持独占，查慢端 1013、真实交错和余量。
- 08:07:34.727618 A2 成功并收到整支 done，[实证](formal/control/handoff.md) 旁路 `23e704ad231db90a9887bd8dfeffd740b79bc7fd` → `f5fd9159d80a6f288abd7980eb862d37668b9eac`，10/10、20/20 含慢端 1013 通过，34 次启动中有一例缺活体联合快照。待双审。
- 08:07:58 续派 A3 `〔会话标识〕`，通知 〔本地编号〕，原工作区 W/rp-A-accept，新树 W/rp-A-accept-final-release，设施 `50957cfbd63221d231405265a7dff9d0649961ce`。核双树、完整门禁、原生对照及生产单测覆盖；四项 Python 专属原红保留。
- 08:55:25.836364 A3 首次超时后重等成功并收到整支 done，[全量结果](formal/accept/handoff.md)。设施绑定副本 `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15`、补证 `730ef0bbede05e26fbd687ee2e0f8b6c50b5de33`。正式未准入，默认 Wake、压缩候选超时和既有原红保留。全部独立验收已接齐，开始组双审。
- 08:56:20 同时派出唯一组审。正确性 `〔会话标识〕`，W/rp-A-review-correctness，通知 〔本地编号〕。架构 `〔会话标识〕`，W/rp-A-review-arch，通知 〔本地编号〕。各回执与 info 见 formal/review/。两位均从正式 R1 新树只读全部三路独立提交和证据，禁止再派。
- 09:07:16.641236 架构、09:07:20.460124 正确性均成功交报告，工作树干净，整支 done 各一次。报告均要求返修。只此一轮，无复审。各交付范围见 [正确性](formal/review/correctness.md)、[架构](formal/review/arch.md)。以下三次均沿原直接 SID，原模型、工具、原工作区和正式候选验证树保持。回执在 `formal/fix-名称-{run,info,end}.json`。原始材料不回写。

|原直接 SID 与步骤|续派至整支 done 时间 (+08:00)|默认通知|退修设施交付 SHA|处置、风险与下一步|
|---|---|---|---|---|
|〔会话标识〕 A1|09:08:00–09:21:41.386397|593 done,ask|`cbbd3c9a46dff3030f56fa5d3a057c5cb6ff496c`|[容量离线复算](formal/fix-cap/decisions.md) 90 档与 22 个首错计数不变，mixed 终帧分类更新，CPU 差距只核实部分来源|
|〔会话标识〕 A2|09:21:52–09:34:01.545412|594 done,ask|`20f51f84a6127a7fdbacdbcc49d937867f3cbd13`|[组合交错](formal/fix-control/decisions.md) 两侧 gzip 通过，PY 上传在 FileStore 锁之后的第二个观察点超时，未能证明 20 个上传同时进入|
|〔会话标识〕 A3|09:34:12–09:48:34.035190|595 done,ask|`db5aea5b4caba02618b1d242477cfe7fbc78fdfd`，复现树绑定 `7345a5ec6637d0072230d1a634af0ad3f85d64b6`|[门禁与阶段定位](formal/fix-accept/decisions.md) 严格入口退出 1，保留原红，压缩第二样本原失败内部阶段待证|

09:49 收口。所有长等均用 1800 秒，工具超时 1950 秒。无 Ask，按时间、SID、SHA 和自动整支 done 去重。三位执行者和两位组审均静息，见 直接会话终核（`formal/direct-end.json`）。本组复核上列九份正式设施 HEAD，三个主验证树、两个组审树保持 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 且干净，组树保持 `a97bd697550c1f79ef5fb9ee933c834252755772`。无产品合并或推送。已分别在 `formal/{cap,cap-extra,control,accept,fix-cap,fix-control,fix-accept}` 对八份 `evidence*.sha256` 执行 `sha256sum --quiet --strict -c`，共 659,683 条清单记录通过，未按文件去重。完整命令和角色树见各自 ledger.md、handoff.md。后续关注正式门禁失败，不以补证代正式成绩。
