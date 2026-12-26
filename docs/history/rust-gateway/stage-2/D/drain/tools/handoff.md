> 来源 `T/D/drain/tools/handoff.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D · Bash drain 交接

独占树 `〔本地路径〕`。起点 `99e6e796039864ea364efabaca82f5f75926b0c1`，最终 `31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`，设施 `e3a6b23041517532d1fa096861a75bed954cf1c5`。三个变动文件均在 `tools/builtin`，改动仅进测试构建。逐项判定见 `global-disposition.md`，原件和各轮身份见 `ledger.md`。

复验从独占树运行。现有目录名是冻结证据，运行器拒绝覆盖。重放在同一材料目录另复制设施及只读种子，使用新的 evidence 名或新的材料子目录。短路径由私有 mount namespace 将每轮独立目录绑定到 `〔本地路径〕`。`HOME`、`WING_HOME`、session 根和 PID/user/net/mount/IPC 隔离，只有私有环回。Cargo 出入口均 `--locked --offline -j2`。

```text
D=T/D/drain/tools
python3 -B "$D/facility/audit.py"
```

`facility/verify llvm` 与 `facility/verify default` 分别构建并从 Cargo JSON 取准确 lib harness，再运行同九项。第一次诊断的命令在 `evidence/diagnostic/{invocation,harness.command}`，材料含诊断补丁及独立 ELF。诊断补丁仅适用于起点。源码交接时以最终 SHA 为准。锁定 bin 与严格 Clippy 的完整命令在 `evidence/locked-build/invocation` 和 `evidence/clippy/invocation`。

风险限于定向复验的范围。真实清理故障通过测试注入，启动、进程组归属、取消和回收都走真实路径。原正式日志无错误详情文本，故障顺序由独立反例明确。A 组接手正式独占复验时可沿用原 LLVM 全包、既有评分和时限。

已完成所有本轮门禁。`evidence/product-status.log`、`evidence/facility-status.log` 均为空，`evidence/acceptance.json` 证明隔离 PID namespace 无残余。构建和测试编排均已退出，工具树可交 A 组独占。
