> 来源 `S/S1/handoff9.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# S1 第九批验收交接

**受验 `6c5549efce5fc9e9858f34cc73724a394d757ba4` 仍未通过原生替换准入。** 本轮没有产品增量。只交付独立验收提交 `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`，父 `8289a96dec4efe025a45c4d3a837b16b2b9854e3`，禁止并入产品。主验收树 `〔本地路径〕`。产品只读树 `rg-S1-full9`、`rg-S1-gate9` 的 tree 均为 `6b43a571310aa6d9cd87fb127a0ebd9581ce9fe4`。空 target 的 唯一 release（`full9/batch/release.provenance.json`） 构建耗时 4m48s，SHA-256 `82c6855a8fa445b05b40c49f5a2c6f9ce32296d081ee25337a19b1faad22f47a`。

## 两轮正式结果

通过／失败／既有跳过，各树同序 1067 个节点，原 24 workers、120 秒。每轮原 Make 均退出 2，pytest 1，全部失败在 call，BASE 与 Hook 分别 653、656 次真实候选监听，清理均为 0。成对采集 0，独立业务准入 1。辅助进程及固定 Python Fleet 另记。原始失败未覆盖。

| 运行 | BASE 39694111 | 隔离 Hook | 去重 | 共同 | 仅 BASE | 仅 Hook |
|---|---|---|---:|---:|---:|---:|
| 指定原验收树 8289a96d（`full9/report.md`） | 1010/56/1 | 1033/33/1 | 56 | 33 | 23 | 0 |
| 返修树 345fd6f6（`assembly9/report.md`） | 1010/56/1 | 1033/33/1 | 57 | 32 | 24 | 1 |

- 首轮 逐节点（`full9/node-pairs.tsv`）、责任分表（`full9/by-owner/`）、和上批对照（`full9/diff-accepted8-previous.tsv`）。S0 至 S8 的 BASE 失败为 3/1/1/13/15/0/4/13/6，Hook 为 1/1/0/6/12/0/4/3/6。
- 返修 逐节点（`assembly9/formal-verified/results/node-pairs.tsv`）、失败明细（`assembly9/formal-verified/results/failures.tsv`）、责任分表（`assembly9/formal-verified/results/by-owner/`）。BASE 各组数相同，Hook 为 0/1/0/6/13/0/4/3/6。两轮仅三个 nodeid 有变化（`assembly9/formal-verified/diff-full9.tsv`）。装配在 Hook 转绿，`test_aside_never_executes_tools` 两树由绿转红，`test_aside_reuses_the_main_request_prefix` 仅 BASE 由红转绿。Aside 原因未定，保留两轮结果。
- B3 及链路实证（`full9/b3-boundaries.json`） 和 新树 B3（`assembly9/formal-verified/results/b3-results.tsv`）。S4/S3 跟进两个订阅首个 drop 错 ID，替换已能拒绝迟发且 update 成功。S4/S3/S2 跟进双协议重连缺媒体 `name:null`。迟退 interrupt 已返回 200 并有错误通知，S4/S8 跟进缺失 `worker/undead`。两轮未发现预期的 TYPE 重复，首轮另实启确认 metrics 原文（`full9/batch/runs/metrics-witness-01/metrics.body`） 中该 TYPE 一条。S3 联查 归档索引 30 秒未重建（`full9/tracebacks/base/0410.txt`）。S1 跟进原 Python SIGUSR1 宿主路径，固定来源红仍计入原表。

## 默认门禁、覆盖率和 POC

默认与精确包命令（`gate9/report.md`） 全部通过，包括 make check、make test、网关 debug build/test、fmt 和 Clippy。默认 Probe 使用候选 Python 网关，1066 过、1 既有跳过。单包 lib 866、bin 1 通过。覆盖率（`gate9/coverage/runs/gate9-r4-02/result.json`） 为 53119/57463，92.4404%，main 12/12，另列无映射 3730 行、SQL 150 行。实启及覆盖判分 0。严格插桩单测判分 1，S6 `tools::tests::group_anchor_tracks_orphans_after_leader_reap_under_unrelated_churn` 进程枚举超时，带追踪和无追踪的定向复跑均过。原因未定。

已有 SID（`gate9/poc/runs/existing-01/proof.jsonl`） 与 新 SID（`gate9/poc/runs/new-01/proof.jsonl`） 的实际原文演练、真实 Write、重启、回切和恢复均通过。禁用工具后 Rust 请求仍见旧 Write 声明，双端实际拒绝调用，无文件产生。仅本地验证，未核远端。复现见 gate9 交接（`gate9/handoff.md`）。

## 夹具审计和下批入口

沿原夹具执行者修复 1e30 不再制造故障的问题。仅改 `test_probe_config_boot.py` 一个原节点的控制条件。两端同装置，Python 命中原 Hook glob，Rust 在私有默认会话路径创建目录得到 EEXIST。保留原合法配置、具名 runtime 问题、解除障碍后同 PID 指纹保存与六步回执和 auth。去掉双障碍均未进入 setup，保留存储障碍使 Rust 无法退出 setup。审计（`assembly9/assembly-verified.json`） 与 正反例（`assembly9/assembly-results.tsv`）。Python 八项全过。首跑封装因旧证据工具拒绝空路径退出 2，保留 原错误（`assembly9/sequences/formal-01/python.proof.stderr`）。仅对指定节点按实际私有会话根复算，原过程证据通过，最终 准入仍 1（`assembly9/formal-verified/admission.json`）。

下批优先使用新合同与复验命令（`assembly9/handoff.md`）。将实测来源替换为新产品干净树与完整 SHA，使用新批目录和 `--build` 或绑定同一候选的冻结发布。新树 输入合同（`assembly9/contracts/hook-accepted9.json`） SHA-256 `e528986c141123b78b9d0954208e044038b3ca4d82c9464e429ae0c26d003e96`，本轮 绑定后合同（`assembly9/batch/probe-contract.json`） `fc276f2ae4963684aa245779b08156ab57ddb8f4abd8effef9b0dd58d3f61fb1`，完整补丁（`assembly9/base-to-accepted9.patch`） `1e7626c1e3afaa0b6ed393b72bf4f78eeb6d5143a07827d76c41ab2ce89e5ce1`。原树复验（`full9/handoff.md`） 继续独立保留。原组审 逐项处置（`group/closure.md`） 沿用，C-B1/A-B1、A-B2/B3/S2 与 POC 相关项在新 SHA 复测，无重复审查。当前为阶段验收，其他完整实链、容量及后续产品候选需另行复验。详见 台账（`ledger.md`）。
