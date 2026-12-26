> 来源 `T/B/phase2/ledger.md`，原件第 1–29 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 编排记录

本组 〔会话标识〕，树 〔本地路径〕，refactor/rp-B。时刻均为本地 +08。R0 a97bd697550c1f79ef5fb9ee933c834252755772。直接下级统一 〔执行身份〕，default 工具 AskUserQuestion、Bash、Edit、Read、ReadImage、Write，禁止提问。默认 done,ask 均指本 SID。各步 receipt.json 与 info.json 已交叉核验模型、上级、工作目录、工具，角色及通知见回执。

|12月25日派发|步骤|SID|同根工作树|起点|通知ID|交付及风险、下一步|
|---|---|---|---|---|---|---|
|03:33:32|ws|〔会话标识〕|rp-B-ws|R0|400|待单审，核对 WS 计费、重订和 ACK|
|03:33:32|http|〔会话标识〕|rp-B-http|R0|401|待单审，核对真实 socket、框架、压缩|
|03:33:32|session|〔会话标识〕|rp-B-session|R0|402|待单审，列与 C 的 owner 共享预算依赖|

04:34:16 收核两支 success 与自动 done。session 用时 2489.3s，交 5de23854eb3cfe530c6fb83a4087c7e43b028834，单审 〔会话标识〕，处置和结果见 session/handoff.md，41 项通过。http 用时 3469.5s，交 be3ad471689fcb12fce9c98c9783096e15a35509，单审 〔会话标识〕，处置和结果见 http/handoff.md，87 项通过，整包两项失败单跑过。http B02 需依赖接线，S02 待合流验证。两树干净，按 http、session 无冲突依次 merge 得 f4e6f32c6e0303ddc2392ec403c12b0e76f25e7b 和 54189b9e18da74a586d6d4a6b536191b3ef3f3d2。等 ws，接齐后验 65 MiB 真实帧、慢读、跨阈值 ACK 和整组双审。

04:49:20 WS success 与整支 done，4541.5s，交 a34a1d5a772be63d48cafa63de558bad7a4f096e，审查 〔会话标识〕，46 项及整包通过，详 ws/handoff.md。无冲突 merge 得 e212f16510ff7af4463c3bf171876cd430964012。WS 协商及续帧时点需依赖交接，首批超限和 ACK 交接线。

04:50:06 直接 SID 〔会话标识〕，B-join，rp-B-join，起点 e212f16510ff7af4463c3bf171876cd430964012，通知 〔本地编号〕，模型工具同上，见 join/receipt.json、join/info.json。核对初始编码临界区、实测 S02 和大帧，单审后待组双审。

05:34:47 join success 与自动 done 一致，2675s。交 eabee25435bb34c9b5a918cda8594ac70707ecfa，单审 〔会话标识〕。独立验证设施冻结 e0b19d4a8585ffafc8b5c04f86de8d631b5853b8，实证见 join/handoff.md。库 985、bin 4 通过，本组生产行 90.69%。跨组 B01 重订重复、B02 owner 投影、B03 Aside、B04 依赖保留待决。无冲突合并标题首次超长，核查 index 与交付树完全一致后缩短标题完成合并得 3c8fafbb865439ae8a452624a6e9ebf9f12eba17。

05:35:46 两位直接 Reviewer 唯一组审，同一 3c8fafbb865439ae8a452624a6e9ebf9f12eba17 起点和只读交付。模型、工具、上级及通知同上。correctness 〔会话标识〕，rp-B-correctness，通知 〔本地编号〕。architecture 〔会话标识〕，rp-B-architecture，通知 〔本地编号〕。各自目录下 receipt.json 和 info.json。待两份报告和沿原 SID 退修。

05:46:35 两份报告 success 和 done 均收到，正确性 586.8s，架构 643.6s。树干净，两方均结论返修，原件 correctness/review.md 与 architecture/review.md。05:47:32 以 3c8fafbb865439ae8a452624a6e9ebf9f12eba17 为基线退修原 SID，模型工具工作区沿用，见各步 rework-{receipt,info}.json。session 〔会话标识〕 通知 〔本地编号〕 接列表与共享 JSON，ws 〔会话标识〕 通知 〔本地编号〕 接调度取消、工具与关闭，http 〔会话标识〕 通知 〔本地编号〕 接日志和 POSIX。跨组重订、投影、Aside、依赖仍待决，整包复验待三支汇合。禁止复审。

06:09:00 三支退修成功和本轮自动 done 分别收齐。http 663.8s，d4407e10f962e322789b5c460a33678ded253a46；session 1152.9s，fa3e0e1e44979cc9b7ecf71fafcebd60828d5782；ws 1280.3s，f99bb33cbd2b45551e5b29586fbba8bb266c9c6d。证据和剩余风险各见 group-fixes.md 与 group-decisions.md。三次无冲突真合并 71d44ecab8200e18a3d179d090e00feab1d654b8、ede550928074bd01a44b812255d30c28966f99ac、ec4dcd802f6b8b650b7e799703081e0e0ec4b220。

06:09:29 原接线 SID 〔会话标识〕 在 rp-B-join 从 ec4dcd802f6b8b650b7e799703081e0e0ec4b220 复验，通知 〔本地编号〕，模型工具同上，见 join/rework-{receipt,info}.json。待共享阻塞调度实证、最终实测和交接。

06:29:06 join 返修 success 和自动 done，1177s，交 84b6d48b98ae9bb66d3f1644602013febe0281fe，验收设施 9bbdc20c47a69691e7a8a0aa663ec231f8c3e7a5，组树快进。999 + 4 通过，证据 join/group-fixes.md。join/group/pool-fixed-mixed.log 证实 B 的 256 HTTP + 256 WS 工位占满后会等，取消释放输入未解决独立请求等待。06:30:07 原 SID 〔会话标识〕 仍在 rp-B-join 从 84b6d48b98ae9bb66d3f1644602013febe0281fe 续修正确 S1、架构 S5 的 B 独占调用链，模型工具同上，通知 〔本地编号〕，见 join/pool-{receipt,info}.json。待反例转正与整包验证，不再审查。

06:50:35 原接线 〔会话标识〕 成功与整支自动 done，1219.1s，产品提交 5ebe1312、c419a134、26ead0c9c9b80b81e96042e8516948ade7391076，验证独立库 join/probe 冻结 4b814e05880833bcf52ed654e3a283ec4ec34c22。06:50:44 组树快进至同一交付 SHA，干净，R0..HEAD diff 检查通过。两组 512 门控均在释放前独立完成四路径，实测 1001 + 4，库生产 90.71%，入口 98.18%，证据 join/pool-fixes.md。六位直接 SID 各派发轮次均已核对 success、自动 done 与 SHA，单审四次，本组双审一轮，未复审。跨组、依赖和成本风险及下一步见 handoff.md。仅交本地 SHA，无 push/PR。
