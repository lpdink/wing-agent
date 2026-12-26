> 来源 `T/D/global/verify/handoff.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 全局组合终验交接

组合 `577af613db231ad9c7f9c870487549c2d2e97de9`，冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，独立设施 `d08565b1598cc9009903cc01f9019f4dbd067b73`。原验证 SID `〔会话标识〕`。架 B2、架 S3 和正 S2a/b/c 的组合实证已归档。产品全包和插桩门禁仍为非零，Dream 公共 WS 仍复现 1011。 [逐项决定](global-disposition.md) · [台账](ledger.md) · 命令（`verification/GLOBAL.md`）

- **实际共享池与旧 Tokio 闸。** 20 个真实 Memory 读闭包各占一个不同物理工位时，组合与锁定 PY 的 Glob 后排序、最终 FILE、列表、Memory 读、健康 Usage、cache 报告和记账、Fleet discovery 等待，冻结同输入仍先行。释放一条时其余 19 条仍在，物理和下一项因果成立。真实排队取消、活跃取消、同 SID 文件顺序、跨 SID、失败与关闭通过。旧 Tokio 512+1 在组合已经不阻塞这些共享成员；旧五矩阵仍通过，包括物理 Read、工具结果、下一次实际 Provider 请求及 done、两个 SID、原 Read 4/workspace 40、上传副作用与退场。 共享闸（`evidence/shared-cancel/wire.jsonl`） · 旧 Tokio 复算（`logs/archived-readout.json`）
- **设置。** 512+1 下双 WS 均先收到两次有序唯一回执，主文件与 `.bak` 精确匹配，断连已开始的写在关停前结算，新进程读回。默认 Fleet 的 discovery 在旧 Tokio 闸内独立进入并完成，专门的实际共享池闸内仍等。R0、锁定 PY、冻结证据可区分物理读写、后置与完整回执。 双回执（`evidence/config-save/wire.jsonl`） · Fleet 分层（`evidence/config-fleet-save-physical/wire.jsonl`） · 三端（`logs/comparison-settings.tsv`）
- **Fleet。** S2a 同目标 101 退役、旧代与新代分离通过。S2b 真实半关闭读回 409，全断 502，取消与关停保持实际关闭，锁定 PY 网关同半关闭注入仍 502。S2c 1.0 每次新 TCP，1.1 可复用，折行空白按原判据。架 S3 三类本地路由 18 启动档、177 请求、38 上游、普通 HTTP 对照通过。仍有入口第 101 项、负行长 EOF/414、URI fragment、重复 Content-Length，以及输出 HeaderName/异名索引和跨名线序差异。 S2（`logs/physical-http.tsv`） · 原宽头（`logs/physical-headers.tsv`） · S3 四端（`logs/handshake-four-way.json`）
- **标准 ELF 回归。** 66/40 真写锁、重启 106 行，4096 个 Audit FIFO 与一个原策略拒绝，144 Wake、73 控制和集中复发、冷读同目标顺位、原 A 大小 Wake 各一次且重启 `done/1`。默认 Provider 2000/2001、异池、null、显式 1/23、超宽 2001/2002、取消及 EOF 全过，64 Todo 原顺位通过。Dream 六回合冻版与合流同现 1011，独立观察定位 `live publication admission stopped`，交 B/C 路径核查。 [未插桩回归](global-disposition.md) · 1011（`logs/ws-diagnostic-gateway.log`）

门禁首轮标准库 **1207 过、2 败、5 忽略**，入口 **4/4**。失败为 steer 样本 1024 完整后续对账、1025 到原 90 秒期限，以及归档移动与历史读取测试 `Elapsed`。锁定构建、Clippy `-D warnings`、fmt、diff、注释与自检通过，相关 **598/598**。生产整体 **92.09%（61,501/66,783）**，D **92.43%（30,492/32,988）**。插桩首轮同两项失败，库 **1206 过、2 败、5 忽略**，另行运行的断连写者测试通过并计入覆盖，插桩入口 **4/4**。 标准首轮（`logs/standard/tests.log`） · 严格 Clippy（`logs/standard/clippy.log`） · 整体（`logs/overall/report.json`） · D（`logs/d-production/summary.log`） · 插桩首轮（`logs/d-production/tests.log`）

首轮装夹的四类错误和继承的 Provider 标签偏差按台账保留。修正只涉及独立设施的路径、入口信号、观察等待调用和 profile 参数。成熟原输入的产品失败保持原样，实际候选 ELF 的每案哈希已核。产品和设施仓干净，全部探针进程回收。 [首件与映射](ledger.md)
