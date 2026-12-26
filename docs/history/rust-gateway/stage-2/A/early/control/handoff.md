> 来源 `T/A/early/control/handoff.md`，原件第 1–32 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 早期合流 R1 验证交接

被验产品 SHA `561420da5f8169442d797e7aaa53b6e5924cf6f5`。冻结设施 `7d86b00984f066282794ac4807a7eb4855c2722c`，与首轮真正执行的 `c5edb16ac80ab921a072bb38a26f8a8639fe1785` 仅 README 有差异。锁定 PY 依赖来自独占新检出 `rp-A-control-early-py` 的 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。PY/R0 的比较列使用首轮原件 `A/control/{py,r0}-control-final`。R1 两项均由本次实际 release 进程执行。

| 判据 | 结果 | 原件 |
| --- | --- | --- |
| 锁定 release 构建 | `cargo build --release --locked --bin wing-gateway -j 2` 退出 0，`release [optimized]`，10 条 dead-code 类警告 | `build-command.txt`、`build.log`、`build-origin.txt`、`cargo-lock.sha256` |
| 实际 ELF 与进程身份 | ELF SHA-256 `216995d94cd3b527bacb0b01c5ab62b5bf17c93d5d679eb6ddb498723ea40330`，Build ID `20d7c24546b69f38514e5912adfd1b4bd13f1d0e`。所有受控 12 次、Probe 22 次实际 `/proc/<pid>/exe` 同文件 inode 与摘要，隔离身份匹配，全部回收 | `release-image.txt`、`control-process-image.jsonl`、`probes-process-image.jsonl`、`cross-check.json` |
| 冻结受控十项 | **10/10，退出 0**。PY 全通过。R0 旧八项偏离均跨过边界，原来正常的归档和独立 Aside 取消仍通过 | `r1-control/summary.json`、各用例 `wire.jsonl`、`provider-requests.json` 和持久现场，因果顺序和最终回执见 `decisions.md` |
| 冻结原版 Probe | **19/20，退出 1**。原版慢端唯一失败见下，20 个现场全部留存并另行只读核验 | `r1-probes/run.log`、`r1-probes/junit.xml`、`probe-artifacts-readout.tsv` |
| 树与原件 | 产品 R1、PY 探针、设施三树干净。fmt 与 R0..R1 Git diff check 退出 0。206 个原件摘要复核通过 | `fmt.status`、`diff-check.status`、`evidence.sha256`、`evidence.status` |

## 首错

原 Probe `test_frame_chunking.py::test_slow_connection_is_recycled_while_live_streams_continue` 在 `test_frame_chunking.py:296` 首败。慢连接读恢复后遇到 `ConnectionClosedError(None, None, None)`，没有预期的 `1013 slow consumer` Close 帧。此前同一个连接的 16 条订阅请求成功，第 17 条按回收语义返回预期 400 `{"error":"bad_request","detail":"client not connected"}`。两个独立流的 ACK、提交和文本均可在冻结现场查到，原场景在终态断言前失败并清理网关，故此次未核完这两条流的完整终态。具体关闭路径和待验证分支见 `decisions.md`。本轮原件中唯一未达标的公开契约即这个慢端 Close 边界。

## 复跑

下述路径都是既有冻结设施和本轮独占树。复验 R1 时应换新结果目录。旁路观察器仅对自己的启动器后代读取 `/proc`，不介入网关或请求。

```text
A=T/A
W=〔本地路径〕
P="$W/rp-A-control-early-py"
G="$W/rp-A-control-early/target/release/wing-gateway"
"$A/control/facility/run.sh" "$P" "$G" "$A/early/control/NEW-control" control
"$A/control/facility/run.sh" "$P" "$G" "$A/early/control/NEW-probes" probes
```

最小失败复现使用冻结 `probes.txt` 内原节点 `libs/wing-probe/scenarios/test_frame_chunking.py::test_slow_connection_is_recycled_while_live_streams_continue`。从 PY 树用锁定 pytest 执行该节点即可，复用 `r1-probes/command.txt` 和 `run-early.sh` 所载根配置与命名空间，保持原样原端点和默认值。实际本轮完成命令是 `r1-control/command.txt`、`r1-probes/command.txt`，未因该首错改脚本或重新运行。逐节点 HTTP 原件与同会话顺序摘录见 `probe-artifacts-readout.tsv`、`same-session-readout.json`。

本轮范围。本轮验证的是这些旧门槛被跨过、必要的同 SID 顺序仍在，以及已观察的单连接协议行为。没有运行容量矩阵或推导性能。其它边界，包括真实 OS 错误全覆盖、gzip、未施加的存储负载、归档内部 rename/fsync 和未被当前用例触及的传输交错，并无独立实证。下一批需修复慢端 Close 回归，再按同一冻结判据复验。
