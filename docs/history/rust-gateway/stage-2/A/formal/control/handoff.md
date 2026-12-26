> 来源 `T/A/formal/control/handoff.md`，原件第 1–37 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 正式受控与原版 Probe 交接

**本轮 A2 首跑通过。** 正式 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 的受控十项 **10/10**，锁定 PY 树原版 Probe 二十项 **20/20**，两项退出均为 0。早期的慢 WS Close 回归未在正式版复现，原节点这次完整走到两个健康流终态、重新订阅和释放检查。

| 材料 | 结果与路径 |
| --- | --- |
| 固定输入 | `A/control/facility` `7d86b00984f066282794ac4807a7eb4855c2722c`。`r1-control/command.txt` 和 `r1-probes/command.txt` 是冻结设施原 argv，PY Probe 树为新增独占 `rp-A-control-final-py`。未复用旧批作为本批结果。 |
| 实编译 | `cargo build --release --locked --bin wing-gateway -j 2`，`build.log` 退出 0，无 warning，`fmt.status` 与 `diff-check.status` 均 0。锁文件、工具链及源码识别见 `build-origin.txt`。 |
| 实际 ELF | `e5d9c946523ac63968ab8e2fdb0d4494a11ab9302c424383d586140dc4299b7a`，Build ID `6aea6eee9b1936f77772197d7369ed16ea0146dd`。`release-image.txt` 保存 inode，`*-process-image.jsonl` 含 PID、代码映像、监听 FD/端口和命名空间。 |
| 实际启动覆盖 | 日志记 34 次监听与退出，旁路见 34 个进程，33 个有直接 `/proc/<pid>/exe` 摘要与监听 FD 联合证据。唯一漏掉联合采样的是快速 Wake 二次启动，详见下文。全部回收。 |
| 原版 Probe | `r1-probes/junit.xml` 原 20 个同序节点、20 过、0 失败、0 跳过。`artifacts-check.log` 核实 20 个逐场景现场。`probe-audit.json` 补了两个健康流和同 SID 的逐事件、历史位置。 |
| 首错 | 受控 `summary.json` 无意外 HTTP/WS 错误，原 Probe 无意外首错。慢端 `400 client not connected` 是预期回收响应，16 次成功之后。真实 RST、ToolHost 实际断连和在途取消都保留原判据。 |
| 同 PID/线程口径 | `process-audit.json` 给出 82/284（受控样本的线程和 FD 最大值）、29/32（原 Probe）及 cgroup 317/253487，无 PID 限命中计数变化。样本峰值和所有进程同时在线数量是不同量，见决策表。 |

## 正式原件与早期对照

- 冷开 `r1-control/cold-open/wire.jsonl` 的 `cold_open_reached` 与放行顺序证实第五项先实际进入、恢复并读取完整历史，随后再放开另外四个文件闸。慢读 `slow-history` 和 `slow-history-same` 证明前置 TCP 零窗口在边界完整 200 前后均存在。`controlled-audit.json` 带逐行索引。
- 同 SID 9、异 SID 65 条 Aside 都先到 Provider 正文闸才统一释放，HTTP 成功数、同 SID WS Started/Done 及物理历史均按原断言核验。匿名 257、具名 129 全部有唯一 Pong，边界 4 回合都有 ACK、提交、结果与持久证据，具名第 129 个 socket 再通过工具注册、实调用和定向注销。
- 早期唯一失败的 `test_slow_connection_is_recycled_while_live_streams_continue` 本轮通过原 `1013 slow consumer` 断言。健康流左 `〔标识〕`、右 `〔标识〕` 各 120 片、360 字符，两端真实 turn result 与磁盘 assistant 正文完全相符。两条都在 WS 收到同 RID 的 `delivered → user_message_committed → turn_started → turn_result → done`，各有六条原物理历史和完整 parent 关系。慢 socket 直接 Close 由未改的客户端断言覆盖，主要 driver 的 `frames.jsonl` 留存的是健康流，没有独立 pcap。
- 窗边十条来自 `A/formal/cap-extra/analysis/started-audit.json`，与本批正式两组结果单列。流 4854 仍缺前置分发细节。本轮保持原“终态未观察”证据，不以 ACK 或物理 started 代替完整回合。详见 `window-edge-audit.json` 和决策表。

快速重启的唯一直接观察缺口在 `r1-control/large-wake`。`wire.jsonl:58–60` 记录 PID namespace 内 〔本地编号〕 和重启后 Wake 列表真实 200。`runtime/gateway.log:22–30` 记录绝对 release 路径、`〔IP 地址〕:〔端口〕` 监听、健康及退出。两份关键文件说明该重启连接到本次隔离进程并成功读回两条 `done/1`。观察器只发现一个未联合取样的 host PID 〔本地编号〕，记录 25 线程、24 FD；与该重启的对应基于同一串行启动序列，缺直接 host↔namespace PID 配对和活体 inode/hash。未为补采而再次运行。

## 复跑

```text
A=T/A
W=〔本地路径〕
P="$W/rp-A-control-final-py"
G="$W/rp-A-control-final/target/release/wing-gateway"
"$A/control/facility/run.sh" "$P" "$G" "$A/formal/control/NEW-control" control
"$A/control/facility/run.sh" "$P" "$G" "$A/formal/control/NEW-probes" probes
```

如需带同样旁路，`observer/run.sh` 是本批实际启动脚本，使用新隔离结果目录。`observer/audit.py` 只读既有证据。启动旁路 SHA `23e704ad231db90a9887bd8dfeffd740b79bc7fd`，最终旁路设施 SHA `f5fd9159d80a6f288abd7980eb862d37668b9eac` 加入只读核对。两个 SHA 都在本目录 `observer/` 的独立 Git 库。最小慢端入口为原 `libs/wing-probe/scenarios/test_frame_chunking.py::test_slow_connection_is_recycled_while_live_streams_continue`。

受控负载覆盖各原阈值和指定交错。未测满所有组合或真实 OS 故障分支，未运行容量。本批 cgroup 和线程、FD 是被动采样，本次结论不外推未激发的负载。源码和实证边界见 `decisions.md`。
