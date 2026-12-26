> 来源 `T/D/round2/ledger.md`，原件第 1–47 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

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
