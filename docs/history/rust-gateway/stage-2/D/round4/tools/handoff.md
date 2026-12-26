> 来源 `T/D/round4/tools/handoff.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第四轮交接

产品 `f495a9741d0b3d014ff2cf70bb71363299a9753e` 直接基于 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。本域差异为 `tools/` 内 11 个文件。冻结验证设施 `a1a14f301c5d5014bb94e11c67d911ef3e005c14` 基于 C `edfb9e0dfe3de004434ec9c5937f02d4155f7e23`。基线与本轮观察 socket、Glob 阶段标记都只进单独归档。 [增量判据](decisions.md) · [台账](ledger.md) · 命令（`facility/TOOLS.md`）

## 正 S3、架 S1、D-tools-2/17/22

| 相同真实入口与物理闸前判据 | PY `39694111` | R0 `a97bd697` | 入场 `e259ae67` | 修后 `f495a974` |
| --- | --- | --- | --- | --- |
| 默认池满且额外工作未进入时的直达 Read | 完成 | 等 | 等 | 完成 |
| workspace stat、物理读、gzip 列表 | 全部完成 | 等 | 等 | 全部完成 |
| Glob | 已完成 rg，后置排序等默认池 | 进不了准备 | 有预先发起的 rg，后置受阻 | 饱和后发起仍能完成准备、rg 与进程结算，提交后置排序，排序仍等 |
| 两 SID 文件上传与真实正文 | 收体后等最终写 | 等 | 等暂存，直达 C 文件端口可写 | 暂存、C 实际文件提交和正文回读均完成 |
| Read 第 5 个物理打开与取消 | 4 个持有时等待，排队取消未打开，运行取消回执先于工位释放 | 4 个持有时等待，运行回执晚 | 同 R0 | 同 PY。四个不同 TID，取消期间仍四个实占 |
| workspace 同 scope 第 41 个实际打开与 stat | 40 个实占，二者等待 | 第 9 个和 stat 各 503 | 40 个实占，二者等待 | 40 个不同 TID，二者等待。放闸后全部对账 |

Rust 三端各证明 512 个不同 Tokio blocking 工位真实占用且第 513 个尚未进入。PY 锁定执行器实测默认 20、独占 Read 4、AnyIO workspace 40、Starlette 大块 gzip 另外 40。正式候选矩阵还保留 C 的列表、两 SID 历史、发送 ACK、interrupt 与文件端口放闸前进展。候选进展以 `fmx` 为准。 PY（`pym/wire.jsonl`） · R0（`r0m/wire.jsonl`） · 入场（`um/wire.jsonl`） · 候选（`fmx/wire.jsonl`） · 成员原件（`fe/wire.jsonl`） · TID/时序复算（`logs/readout.json`）

- **暂存和实际文件。** 候选在 EOF 前同时持有两个 2,097,152 字节的私有暂存 FD，最终文件尚不存在。跨 SID 半体断连释放其 FD，无迟写。另一 SID 的 2,097,169 字节成功持久并逐字节核对，仍未释放全局闸。入场只在放开后得到同样结果。真实把 TMPDIR 换成普通文件，两端都报告 ENOTDIR，HTTP 503，目标缺席。 入场暂存（`usg/wire.jsonl`） · 修后暂存（`fsg/wire.jsonl`）
- **同目标顺序与不同目标。** 同 SID 的 Write 在原文件真实打开处被闸住，经符号链接的 Edit 仍未提交。跨 SID 独立 Write 先确认且正文已落盘。放开同文件闸后最终为 `second commit`，符号链接仍在。候选过程不需释放全局闸，入场需先放全局闸才能到物理打开。C 现有批次 pre-admission 未改，实际模型工具轮仍用原断言单列。 入场变更（`uw/wire.jsonl`） · 修后变更（`fw/wire.jsonl`）
- **NSS、媒体、Bash 和压缩。** 无 HOME 网关运行中从短记录换到同 UID 〔本地编号〕,536 字节 NSS 记录，候选 roots 为 `home,cwd`；移除当前账户后仅 `cwd`。同闸内 Bash 实际执行与回收，真媒体 POST/GET 的内容哈希一致。大历史 gzip 与 identity 各在全局闸内返回，解压后的 321,089 字节相同。 入场邻接（`ux/wire.jsonl`） · 修后邻接（`fx/wire.jsonl`） · 压缩（`fg/wire.jsonl`）
- **取消和关闭。** 成员测试保留物理 4/40 阻塞和正常后继；排队取消未打开文件。现有关闭测试改用 socket 的已读字节确认物理耗用，投递流取消后仍须等实际读完才结束 Host shutdown。复用原生执行器的四项测试均通过，含真实 panic 回执和取消后的结果释放。 工具测试（`logs/checks.yelVlRBx/tools.log`） · 原生执行器（`logs/native-panic.log`）

## 待组合与风险

完整模型 Read 回合在合流入场和候选都只到 `tool_call_stream`，默认池放闸后工具才进入，随后真实 Provider 收到结果、WS `done` 且同一调用 ID 唯一落盘。Python 到 `done` 时仍持有自己的默认池。直达 Read 已在候选闸内完成，不能把上游阻点归到扫描。Provider/C 组合后用此原断言复验。 PY 工具轮（`pyt/wire.jsonl`） · 入场工具轮（`ut/wire.jsonl`） · 候选工具轮（`ft/wire.jsonl`）

Glob 后排序还有实际共享等待，但 Rust 当前把它交给 Tokio，成员和对象范围与 CPython 默认执行器不同。Rust 上传最终走 C 的按需文件能力，PY 最终同列表/cache/Glob 等等待其默认池。这两项需要组合根及 C 按真实阶段一次借还并共同复验。保持 stage/rg/workspace/Read 独立，不把本机测出的 20 变成新的网关统一阈值。每次已分离的物理作业按需创建线程，线程创建失败沿原结果类可见，线程创建开销和非 Linux 实网未测。保留原 40 的 workspace 资格，未改 B 的 gzip 工位或其实现。

## 门禁

locked build、相关 `tools::` **180/180**、fmt、diff、注释预算通过。严格 Clippy **101**，既有 B `session/http/budget.rs` 的 lib 9 项、lib-test 3 项未使用诊断。没有本域诊断。完整全包和生产覆盖待组合统一执行。 门禁（`logs/checks.log`） · Clippy（`logs/checks.yelVlRBx/clippy.log`）
