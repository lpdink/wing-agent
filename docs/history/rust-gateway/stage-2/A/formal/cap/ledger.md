> 来源 `T/A/formal/cap/ledger.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式批执行台账

原 Executor SID `〔会话标识〕`，直接上级 `〔会话标识〕`，模型 `codex/〔执行身份〕`。执行树 `〔本地路径〕`，正式 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。本轮无子会话，通知由原会话最终答复自动投递。验证材料只在本目录。原用户判据及已审设施均从原材料只读核对。

- 2026-12-26 06:31:34 +08:00 核实正式候选及 A 组独占期，核读 A 首轮、早期原件及 Xhttp 上游 TCP 接续证据。按显式 `WING_WORKTREE_ROOT` 另建 `rp-A-cap-final-py`、`rp-A-cap-final-r0`、`rp-A-cap-final-go`。工作树和试验目录分离。
- 06:32 单批串行启动 R1、R0 锁定 release、Go 锁定构建，jobs 2。Python 原锁依赖安装于本材料私有 venv。构建身份、日志及程序绝对路径见 `build/run-builds.sh` 和 `setup/bindings.txt`。Cargo、Go、UV 可用原缓存 reflink 到本轮私有目录，未改旧缓存。
- 06:39:30 四端准备通过后才启动正式主测。已审设施 `99bcd1a203831ea30d5283766c4816a4cc40b96a` 以 Git archive 封存，输入 `scripts/capacity`、假 Provider、Probe 和 SDK 等字节原样。原设施监督器固定硬限 524288。本轮新旁路保持原入口、原 capture C 和原进程采样，实现独立命名空间内的精确软硬 FD 16384，并持久化监听队列、TcpExt 与只读历史。编排 shell 的 FD 未动。
- 运行设施独立 Git 初始提交 `534a18f58d2bf8ccaab894794c0133e06dee4b0a`。离线取证/索引提交 `2b058c58bb7145e3837b5158455dce8bad36f1c2`、`213ecff67acde99acb63e3b483c26dec598a66e3`。实际主测使用初始已冻结的观察入口。只在正式、交错、诊断进程全部退出后做重分析。
- 收到的首轮指令要求保留 Go 自动提升 FD 原件。历史宽硬限下的来源保持原目录，见先前 `A/cap/fd.tsv` 和各 `process.jsonl`。本轮单独记录真实测试进程 `/proc`，保持实际软硬值可复算。
- 外部诊断预检中，perf 包及依赖从系统仓库清单校验后仅解包到材料。普通用户 `cpu-clock:u` 可采叶符号，DWARF、帧指针栈、syscall tracepoint 和 off-CPU BPF 遇到原权限限制。strace 已通过归档源取原包并校验，安排单独的真实 futex／fsync／fdatasync 记录。未更动宿主权限、内核设置或产品。
- 06:38:48 四产品构建完成且返回 0。06:39:30–07:08:29 四版本串行跑完 16 梯、72 档主测。R0 四梯退出 3，共 14 档保留失败。PY、R1、Go 四梯各返回 0，Go 的三个 cold 档仍以包中 404 入档。 主测排程（`runs/primary/series.tsv`）
- 07:08:29–07:14:33 完成 12 个交错 500 档，含纯流式和 mixed 的 R1/Go 相邻与反序配对，另各跑 PY/R0 对照。R0 两档退出 3。首对纯流式宿主一分钟负载较低，其余配对保留各自不同的环境读数。 交错排程（`runs/interleaved/series.tsv`）
- 07:14:33–07:16:33 完成四场 500 档独立 CPU 诊断。07:16:33–07:17:31 完成两场独立 mixed 50 syscall 诊断，全部工作负载退出 0。最后一个实测进程退出后才开始原件解码。07:20:29 首轮离线解码结束，34 场均为 0。随后统一重算 34 场逐请求对账和集中完成指标，全部通过。 CPU 排程（`runs/diagnostics/series.tsv`） · syscall 排程（`runs/syscalls/series.tsv`） · 解码（`analysis/decode-status.tsv`） · 统一重算（`analysis/final-aggregate-status.tsv`）
- 07:26:05 复核四个验证树及已审设施的 SHA 和干净状态，旧批 259 条校验原件只读通过。34 场运行收据保持实际观察入口与冻结捕获源，最终独立设施为 `cdc2ecc124a3a87b9ac00baa365c2a5d4308ee5f`。确认 106 个实采网关进程映像 SHA 与入口对应，R1/PY/R0/Go 分别 30/26/21/29 个，实际 FD 均 16384/16384。四个冷启动端口缺独立 `/proc/exe`，保留快退原件。构建、运行、解码和取证启动器均已退出，未见本轮遗留子进程。 收口复核（`setup/closure-check.txt`） · 实采 FD（`fd.tsv`） · 启动缺项（`unsampled-images.json`）
- 收口保留 R0 原始拒绝、Go cold 404、R1 首尝试 RST 和原 `capped` 标志。Provider 池、具体锁持有时长及 R1 mixed 的 CPU 栈归因仍缺直接证据。 [验收交接](handoff.md) · [决策](decisions.md) · 原件清单（`evidence-raw.sha256`） · 派生清单（`evidence-derived.sha256`）
