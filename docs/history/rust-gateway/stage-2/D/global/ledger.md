> 来源 `T/D/global/ledger.md`，原件第 1–122 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 调度记录
2026-12-25 +08。Scheduler 〔会话标识〕，〔执行身份〕，W=〔本地路径〕，W/rp-D refactor/rp-D，R0 a97bd697550c1f79ef5fb9ee933c834252755772。直接下级统一 〔执行身份〕，高推理，工具 AskUserQuestion（禁用提问）、Bash、Edit、Read、ReadImage、Write。默认 done,ask。每个 X 在 W/rp-D-X，材料 X/，下级审查登记见 X/ledger.md。

03:33:34 从 R0 并发派出六名实施。终端因独有 PTY、输入、查看与历史流程拆出。首派回执输出管线因环境缺 jq 断开，run.json 空。未重复启动，按 wing ps --parent 回执 receipts.json 和 X/info.json 核准各自 SID、时间、上级、工具、模型和独占树，六人均 working。通知按 wing run 默认传递，逐支按实际 done 确认。风险为跨接口叠加和旧阈值验证，收各分支实测和一轮单审后合并，整组双审并独立实测。

|X|直接 SID|起点|交付|
|---|---|---|---|
|provider|〔会话标识〕|R0|82ad0a9657fde80ded139126bf050be115507722|
|tools|〔会话标识〕|R0|767ee0502c5133045dca4397e823b18d960bf213|
|terminal|〔会话标识〕|R0|09aa4f149494516962d22e707a8a32e091143333|
|config|〔会话标识〕|R0|88df13132b8a890026c890892752fb36492ff354|
|wake|〔会话标识〕|R0|d8aadbbdac6efa48b021971f7df7064fd26c0211|
|background|〔会话标识〕|R0|0dbfe2295a4d7a148b490cfcd3907addd0afbc69|

04:34 wait1 六项 timeout，wait2 收 tools、wake、terminal 的 success 与整支 done。wake e7369f4221710113d544dce1782842b18283603a 快进合入，见 wake/handoff.md。76 测试和 30 实网关场景通过，C 侧扇出仅 64/144、注册 71/73，混合树需实测。tools 6a8dbb71a6029b712ae1b7887b4af49e394c4b25 的 ReadImage、突发受 C、B 阻挡，同目标别名重排仍需修。terminal 53e78797252fc0da72cf24a418dc08c7be767890 的独立 WS 和 JSON 未覆盖。04:35:11 两个原 SID 在原树续派 repair1.md，模型工具同上，回执 notify 〔本地编号〕、〔本地编号〕 done,ask。其他三域继续等。

04:52 wait3 收齐其余五支 success 和对应整支 done。分支头和状态核对干净。无冲突 merge 后 refactor/rp-D 为 c97a381b164b085a689eeb27b7c870d478adb842。

|分工|收到的 SHA|证据和处置|
|---|---|---|
|provider|a5d8ea6a54e0cc773b5c3c4aaee5c34e07b02ada|74 项，provider/review-disposition.md，整型接线退 config，HTTP 依赖跨 Cargo|
|tools|a7c53d4532b333468aba04d10ebdc48484f63fcf|tools/handoff.md，别名与 Todo 顺序补证，regex 需 Cargo|
|terminal|4fbc8eb3ab816ffc3859f06cac86eec32047c97c|terminal/handoff.md，B4/B5 实测，39 测试，14 个网关场景|
|wake|e7369f4221710113d544dce1782842b18283603a|wake/handoff.md，扇出待混验|
|config|146cf697e841b7a4e08d89b1b8eb94b310d5b342|config/review-disposition.md，93 项，依赖深树差异有证据|
|background|98293b22e7a424ec1fb3b305b4bc5e896d21d02a|background/handoff.md，191 服务测试，SQLite 交接|

04:52:57 config 快进 c97a381b 后原 SID 限 config/ 续修 provider B2（notify 〔本地编号〕）。04:52:58 verify 〔会话标识〕，起始 c97a381b，W/rp-D-verify，默认通知 〔本地编号〕 done,ask，均为相同 〔执行身份〕 和前述工具，已核验。验证树叠加已提交 B/C 供实测，不入组树。下一步 config 合入后唯一整组双审。

05:23 wait4 config success、整支 done，verify timeout 仍 working。快进 b601787adb3258bf5029fb66f7e43a089d69e12d，见 config/wide/final-r1.log。05:23:48 在该 SHA 并发一次整组双审，correctness 〔会话标识〕（439）和 arch 〔会话标识〕（440）。工具与 〔执行身份〕 模型同上，上级及默认通知 done,ask 核对，独立树 W/rp-D-correctness 和 W/rp-D-arch。报告 X/report.md。收后沿原 SID 修问题，含 image_max_bytes 值域尚待处置。

05:33 wait5 verify 和两个 Reviewer success，均已整支 done。正确性和架构需返修，唯一报告见 correctness/report.md、arch/report.md，审查树 HEAD b601787a 干净。verify/handoff.md 主叠加 5eca2f590511662bdf6613a476cdd0d49b238323，entry 隔离 3e1af015e8ea3cc4c48121aa5449341c84e2a548，设施 bddecfe1c5bf29ebf97cf6994f1883457a065820；旧 D 93.80%，半集成 533 D 域测试通过，Todo、Audit、HTTP 客户端、全包与 Clippy 仍有阻塞。05:34 六个原树已快进到 b601787a，原 SID 逐一派 group.md 沿用上表模型工具，回执和 info 见 X/{r,i}-group.json。统一无复审。下一步合入各域处置并实测已接线部分，跨 Cargo、C 和 B 待决交 Manager。

06:02 wait6 及六支 done，全部 success。原树干净，直接父 b601787adb3258bf5029fb66f7e43a089d69e12d，由调度无冲突合入 c8d85cc0ded818ab77f460deb45829c722764291。每支 X/group-fixes.md 为审后处置，命令证据见相邻 handoff.md 及引用原件。

|原 SID 分工|05:34:42 默认通知|最终 SHA|主要处置和风险|
|---|---|---|---|
|provider|443|82ad0a9657fde80ded139126bf050be115507722|单图和深未知字段，HTTP/1 与通用表示待接|
|config|442|88df13132b8a890026c890892752fb36492ff354|Fleet 双端和发布收窄，极端 HeaderMap、YAML 余项|
|tools|446|767ee0502c5133045dca4397e823b18d960bf213|实际上传、注册，Todo 入场、编译与 CPython 共享执行器待接|
|terminal|447|09aa4f149494516962d22e707a8a32e091143333|同批 Pong 与停机排空，B 待验|
|wake|444|d8aadbbdac6efa48b021971f7df7064fd26c0211|同源租约冲突顺序，C 合入待验|
|background|445|0dbfe2295a4d7a148b490cfcd3907addd0afbc69|真实写等待与二次告警，Audit 与 Memory 端口待装配|

06:02:33 verify 原 SID，同模型工具和工作树，自动通知 〔本地编号〕 done,ask。验证分支当前 5eca2f59，终验以 c8d85cc0 和叠加 3c8fafbb + 4d9534c2 的独立版本各验收，不合入本组。

06:17:40 wait7 与 verify 整支 done 合一。实测 D c8d85cc0ded818ab77f460deb45829c722764291，试合 cbe0dc166ccb048c85589887904875161e325251，设施 7c4f6665bcbbdefd48058e3293c801c22e26f7c1。verify/handoff.md 和 verify/final/logs 记录结果。final-children.json 核对全部九名直属 idle 或 inactive，各轮最后时刻均晚于派发。初次打印回执缺失六人均已有自动 done 和后续续派原始回执。最终审查风险和跨域后续统一见 handoff.md。D 和试合树均干净。只交本地 D SHA。

## 第二批审后退修

2026-12-25 07:06:35 +08，9e39af82ff9666dd13209277ace1d085657c6ef0 为三支与 D 共同起点。原树 rp-D-provider、rp-D-config 快进，rp-D-verify 从此新开本地验证分支，全部沿原 SID。默认 done,ask，模型 〔执行身份〕，工具 AskUserQuestion（禁提问）、Bash、Edit、Read、ReadImage、Write。原上级 〔会话标识〕、SID、树、通知均见 round2/X/{run,info}.json。原件保留，无复审。

|直属 SID|X|通知|范围及待验|
|---|---|---|---|
|〔会话标识〕|provider|471|非 Fleet 配置、重试、深宽表示、设置回执与启动 NSS，核 Cargo 特性不波及客户端|
|〔会话标识〕|config|470|Fleet HTTP/WS 依赖边界、错误流与 NSS|
|〔会话标识〕|verify|472|A2-05、06、13 及回执、NSS 独立重放，后续合并复验|

Xhttp/Xregex 另属 Manager，B 平台、C 和后批 Memory、Audit 本轮不改。

07:27 wait1 及整支 done 收齐。config 快进合入 0a5bfa12af2220e2820ae06eeccd0b3dd1233f8b（git rev-parse 为准，原分表首行多写一位），设施 8f6c31df7afcb4ce074a043653609ac414572c00。已查真实流与头数残差。verify 设施 c7cdd7f1de4ea033635aaa430f109c60ebe1b799，基线具名/大 Wake 通过，长 NSS 在启动及 roots 均失效，原件 round2/verify/logs。provider 自动压缩后只交摘要，07:17:51 空手收口，未提交工作保留，07:27:42 原 SID 续做（477）。原 tools 〔会话标识〕 从 9e39af82 快进基线在 W/rp-D-tools 修 NSS roots（478）。两者模型、工具同前，回执通知 done,ask，均核对。

07:52 wait2 及对应整支 done。tools f1c1c7216983a0f317ce8fa03e3ebd0c5bf6f4e4，设施 f96427d243aa5a78f62d2a965f2716ce02a53884。provider e51cb7092152aee2b85fdaea16393965c24511ed、b0927d2750b233eeaa9a966e5e0315542f2d7238，设施 0b65582b009ca4a9c83d7f43523de6a500840626。原树干净，真实无冲突合入 dff5d8f8734b763c982e5a6d14ac94f3a3706436。证据见 round2/{tools,provider}/handoff.md。仍有客户端整数范围与扩展深值、依赖差异。07:53:17 原 verify SID 〔会话标识〕 在 rp-D-verify 快进此合入 SHA 后继续，模型工具同前，通知 〔本地编号〕 done,ask；收据与核验 round2/verify/{resume,info2}.json。下一步合入版门禁及真实入口裁决。

08:07:54 verify wait3 和整支 done 合并，dff5d8f8 的独立设施 cde31beeb08d089c53ae5595cdd98723ef1923e7。round2/verify/final/handoff.md 记录覆盖 93.15%、旧客户端提示与回合分离验证、NSS 和 A2 均正向。08:08:44 针对验证明确定位的有效环境 2^80 值域，在 rp-D-config 原 SID 〔会话标识〕 从 dff5d8f8734b763c982e5a6d14ac94f3a3706436 续修，模型工具同前，默认通知 〔本地编号〕 done,ask。证据 round2/config/limits-{run,info}.json。

08:21 wait4 和 Fleet 默认 done，137e319be999f329ca937ac1add695c2512c9726，设施 7bfe32a107f6c5874495708b1807a49be7a63f27。快进 D 和 verify。三档各 38 案实证见 round2/config/limits/handoff.md，跨读批及 B 入口余项有最小复现。08:22 沿原 verify SID 〔会话标识〕、原树和相同模型工具从最终 137e319b 复验门禁，回执及 info 见 round2/verify/gate-{run,info}.json，默认 done,ask。

08:22:15 原 verify 终验派发收据 487。08:29:28 wait5 和整支 done 合并收口，全部原直属 idle/inactive 见 round2/children-final.json。终验投入与交付产品 137e319be999f329ca937ac1add695c2512c9726 相同，冻结设施 1256eda6fc8e037c0f58008e80e14a9ad4d1a7e0。D 及验收树干净。终验见 round2/verify/gate/handoff.md，证据在其 logs/。最终生产行 93.19%，A2 指定实网通过，标准库仍三败。剩余配置表示、Fleet 依赖及启动/入口、C 后批接线按本批 handoff.md 和 decisions.md 传递。本轮无复审。

## 第三批完整上游接线

2026-12-25 08:53:28 +08，统一起点 561420da5f8169442d797e7aaa53b6e5924cf6f5。各自原独占树 W/rp-D-X 已快进，原直属 SID 沿用 〔执行身份〕，工具 AskUserQuestion（禁止提问）、Bash、Edit、Read、ReadImage、Write。上级 〔会话标识〕、模型、工作区及默认 done,ask 经 round3/X/{run,info}.json 核准。无复审，待合入后原 verify 验收。原材料保留。

|X|直接 SID|通知|任务和风险|
|---|---|---|---|
|background|〔会话标识〕|502|Memory/Trace 与 Audit 独立数据库 owner，确认、见证及关闭顺序|
|wake|〔会话标识〕|503|集中扇出、多源同目标、跨 SID 和取消|
|provider|〔会话标识〕|504|Xhttp 物理持有公开 2000+1、null 和显式、严格门禁|
|config|〔会话标识〕|505|Fleet 上游报头、分块与跨批控制帧，禁动 B 入口|

09:16 至 09:24，round3/wait1.json 对账 503、504、505 整支成功。wake 产品 43c3d44312ed7789473228617f2cc4bbca28d94a 设施 dc5c5f048a2626700e17992578bf34d4cf56cd4d，provider 产品 ab30d296b4db07835335ab18a09fae98ddf9e37d 设施 8929c17c5f9e5a9442e74ff32bd4d959374fddc0，config 产品 59a1a511462f679e89c48f15311bb44b223c8b9b 设施 c1ee091148b2aa7d3358619931d8f80941cc00b4。各路 round3/X/handoff.md 含各自门禁及跨域风险。502 初等 timeout，09:41:17.873511 整支异常，见 round3/background/interrupted-{info,wait}.json。

23:18 依 r4.md 恢复。四树干净，同父 561420da，确认后台原产品 414bf6927e90d385269cd6a00373afc38327d79c、设施 988f57da0e2e798abecd0b427e7ead925e768eb7 和物理日志保留，后台报告尚缺。后台 target、venv 在，〔本地路径〕 不在。23:19 无冲突合并 4e652ec14ecc5ca234ae6071dea22de61830fe78，第一条合并标题超长被钩子拒，改短后成功，双亲链 round3/ancestry.log。依新恢复纪律仅原中断 SID 续派完成交接和接线后验收，不重复派他人。

23:19:29 +08，恢复 〔会话标识〕，通知 〔本地编号〕 默认 done,ask，模型 〔执行身份〕、上级 〔会话标识〕、W/rp-D-background、工具 AskUserQuestion（禁提问）、Bash、Edit、Read、ReadImage、Write。见 round3/background/resume-{run,info}.json。继续 414bf6927e90d385269cd6a00373afc38327d79c 及冻结设施 988f57da0e2e798abecd0b427e7ead925e768eb7，无重复提交。终验源与组交付均为 4e652ec14ecc5ca234ae6071dea22de61830fe78，隔离归档和命令见 round3/background/ledger.md。

23:27:31.274365 +08，round3/wait2.json 与 518 整支成功去重，round3/children-final.json 九名直属 idle/inactive。通知 〔本地编号〕、〔本地编号〕、〔本地编号〕 的精确完成时刻依次为 09:16:18.751179、09:19:50.754925、09:20:17.923442。树干净，无再派审。D 生产行 92.77%，组合 248 相关与 4 入口全过，库 1162/3/5，严格 Clippy B 九项失败。各实网通过范围及风险详见 handoff.md、decisions.md。待 Manager 统一集成及分配 B 入口、普通 HTTP 表示、B/C 门禁和其余跨域问题。

## 第四批，r5 默认阻塞池分工

2026-12-25 23:50:37 +08 原直属继续，无复审。统一上游 e259ae67816dbe5a2f39b8a61be2821a6af67bd5。W/rp-D-X 独占原工作树，〔执行身份〕，工具 AskUserQuestion（禁问）、Bash、Edit、Read、ReadImage、Write。上级 〔会话标识〕、默认 done,ask 和工作区核收据 round4/receipts.log、round4/X/{run,info}.json。只分离有证据的额外依赖，防误删专用池、共享成员和顺序，组合后原 verify 验收。

|X|直接 SID|通知|范围|
|---|---|---|---|
|tools|〔会话标识〕|525|Read、Glob、workspace、上传与进程|
|provider|〔会话标识〕|526|请求准备、终态、真实传输|
|background|〔会话标识〕|527|Memory、Usage、Metrics、Audit、Trace、Dream|
|wake|〔会话标识〕|528|信号、路由与 envelope|
|terminal|〔会话标识〕|529|PTY、读写、重放和关闭|

2026-12-26 00:15 +08，round4/wait1.json 对账 525–529 五支 success。产品与设施逐项登记如下，各自分表及首败见 round4/X/{handoff,decisions,ledger}.md。无冲突合流 6f875fcca82e8ffcd9a40414f57c65e8dd67dc35，双亲 round4/ancestry-first.log。交叉重点是工具完整回合、PTY census、Wake 出网，D-provider-33 主机名解析仍有多余等待，沿原 SID 专项退修。

|X|产品|设施|
|---|---|---|
|tools|f495a9741d0b3d014ff2cf70bb71363299a9753e|a1a14f301c5d5014bb94e11c67d911ef3e005c14|
|terminal|a56d0bc32f91ddc53583b9281fe806471e160ac6|5ed80d347a25a8b38ae9c650faced1a6458c2f7d|
|background|cb0480b472e4264026a542f1bd1a51e129302abb|c5acc5d4a80e8ce86000f27f2809a09f9b49922a|
|wake|79206a90d772088fc392a8183fb4261471329ef2|5ddd842e4389feee3838837a91ee10a223457615|
|provider|1f059066ad8a7eba6a93f9b7f9b7f7e19cbe69ed|50ce2b9e0a5056e0da6e5030e6e00454e0e1a3a9|

00:16:38–00:29:01.379540 +08，D-provider-33 沿原 〔会话标识〕、同树模型工具，通知 〔本地编号〕 默认 done,ask，round4/provider/dns-{run,info}.json 和 round4/wait2.json 核准。起止 6f875fcca82e8ffcd9a40414f57c65e8dd67dc35，设施 2f08fc55ec40da682abb931b967bd45dc9c3e206。锁定 uvloop 物理共享 4/2 和 6/3 及排队取消已实证，Provider 私有配额不等价，留共同原生运行时接线，见 round4/provider/dns/handoff.md。

00:29:33 +08，原独立验证 〔会话标识〕，工作区 W/rp-D-verify，起止产品均为 6f875fcca82e8ffcd9a40414f57c65e8dd67dc35。核 round4/verify/{run,info}.json，父 〔会话标识〕、模型 〔执行身份〕、工具 AskUserQuestion（禁问）、Bash、Edit、Read、ReadImage、Write，通知 〔本地编号〕 默认 done,ask。00:39:28.974476 收到 success，round4/wait3.json 和整支 done 去重。设施 35aec7afd9db08023f7bedd1723a3353e3522ae9。终验五套 C 进展矩阵及前次重点回归成立，485 相关、4 入口全过，D 行 92.69%，全包 1172/1/5，严格 Clippy B 九项诊断。跨域 DNS、共享成员、B/C 门禁据 round4/verify/handoff.md 与本组决策表交接 Manager。

2026-12-26 +08 完成时刻对账，528 Wake 00:03:26，525 tools 00:05:24，526 Provider 约 00:06（精确值已被 531 更新，按首轮自动 done 的 926.7 秒登记），527 background 00:08:23，529 terminal 00:15:47。round4/children-final.json 确认 9 名原直属均 idle/inactive。组树和终验树同 SHA 干净，非产品设施不合入。无复审，无推送或 PR。

## 第五批 r6 Fleet 普通上游响应

2026-12-26 03:43:28 +08。W/rp-D 与 W/rp-D-config 均干净快进至 b903071aa789558e7da4205fe176a073fe834d96。原直属 〔会话标识〕，〔执行身份〕，工具 AskUserQuestion（禁止提问）、Bash、Edit、Read、ReadImage、Write，父 〔会话标识〕、工作区 W/rp-D-config 和默认 done,ask 〔本地编号〕 核准于 round5/config/{run,info}.json。任务书 round5/config/task.md，原 SID 无复审。Xin2-04/05 表明 HeaderMap 可逐项存及转发，第三批归因须修正，真实 64 KiB 批和 100 KiB 未完成事件要分别验收。

2026-12-26 03:58:55.274460 +08，556 整支 done 与 round5/wait1.json 成功去重，03:59 快进组树到 44562e4b166291e3ea8d2415332e04e8a989cde8，直接父 b903071aa789558e7da4205fe176a073fe834d96，冻结设施 05567bb748c7b5145ddc3cfe542c7192654ada44。round5/children-final.json 九名直属均 idle/inactive。D 及 config、验证设施干净。原重复头、读批、未完成事件分界及关联回归见 round5/config/decisions.md，门禁及首败见 round5/config/ledger.md。1199 过、5 忽略、入口 4 过、严格 Clippy 通过；配置测试下 Fleet 生产行 89.84%。后续由 Manager 合流，字段名表示与跨名称顺序需出站端口共同处理，普通 101 的 WS 退役差异、B 入口和 EPIPE 见 handoff.md。
