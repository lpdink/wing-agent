> 来源 `T/D/global/verify/diagnose/ledger.md`，原件第 1–5 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 独立诊断台账

- 原 SID `〔会话标识〕`，冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，组合 `577af613db231ad9c7f9c870487549c2d2e97de9`，设施 `58a69d6368371b0e273f6611ed6c285a1d4f98d3`。按两个产品 SHA 独立归档，普通锁定 jobs 2 构建。两个 SHA 的观测补丁逐字相同，仅原测试加稀疏测时。分别核准普通 ELF 不含 LLVM coverage section，原件哈希复核通过。 设施（`logs/verification.sha`） · 原件核查（`logs/originals-checked.txt`） · 测法（`verification/DIAGNOSTICS.md`）
- 两 SHA 各两个单项仅一次，退出均 0，网络/PID/私有 HOME 与短 Unix 路径各自独占。所有进程回收。原标准和插桩全包失败状态照留。 各次退出（`logs/paired.log`） · 时序（`logs/readout.json`）
- 唯一补充采样首件因默认解释器没有 `os.pidfd_open` 退出。改用命名空间 runner 同版的系统 Python，对仍在运行的同一组合 steer 子进程取样，未追加测试运行。抓包两次均零捕获丢包。 采样首件（`logs/combined-steer-wchan.stderr`） · 实际内核样本（`logs/combined-steer-wchan-linux.jsonl`）
