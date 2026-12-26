> 来源 `T/A/formal/fix-control/handoff.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 组审退修交接

正式产品 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，沿用本组正式树的真实 release ELF SHA-256 `e5d9c946523ac63968ab8e2fdb0d4494a11ab9302c424383d586140dc4299b7a`。核实 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，冻结设施不变 `7d86b00984f066282794ac4807a7eb4855c2722c`。新增独立设施最终 SHA `20f51f84a6127a7fdbacdbcc49d937867f3cbd13`。正式 10/10 与 20/20 的原件和结果继续各自有效。未用新通过来改全量门禁或正式历史。

| 组审 | 处置和现场 | 原件 |
| --- | --- | --- |
| Arch S4，大块 gzip 与慢历史重叠 | R1、锁定 PY 首跑均退出 0。四个 9 MiB 级 identity 历史 TCP 零窗口与最前 16 个 gzip worker 保持时，第 17 个大块 gzip 完整返回。随后持满 40，第 41 个在只放一个原工件后进入并完成，独立 identity、inline gzip、list 和冷回在放闸前已完成。PY 直接记录 `40 40 1`。两侧各核 41 个大块、一个小块、gzip 与慢历史各一条 RST、三条慢历史放读 | `gzip-r1-01/`、`gzip-py-01/`，各 `case/wire.jsonl:120–207` 及 `result.json` |
| Arch S4，默认 executor 与冷回 | R1 首跑退出 0。20 个不同会话上传到临时文件真实 `fsync` 前，独立大 gzip 与冷回后历史读取均完成。仅放第 1 个，第 21 个到 `fsync` 并收口，其他 19 个此时仍受阻；最终 21/21 上传原字节。PY 首跑退出 1，第二个未到 `fsync` 闸就遇到本试验原 15 秒观察期限，源代码的 FileStore 实例级写锁覆盖这个窗口。放闸后两文件有字节，缺此前业务收据；保留原失败，未重跑 | `executor-r1-01/case/wire.jsonl` 中 `upload_entered_fsync`、`distinct_lanes_completed`，`executor-py-01/run.log` 和 `case/runtime/sessions/` |
| Arch S6，A2 入口 | 同树新目录的 `aside-cancel` 复现原冻结设施与正式观察器，产品 Probe 退出 0、旁路独立退出 0、实际监听和映像 1/1。相同目录再调用在 mkdir 退出 1，首次结果逐文件 SHA 未变。正式 A2 292 项原清单复核退出 0 | `replay-smoke-01/`、`replay-collision.log`、`replay-after-verify.status`、`formal-original-verify.status` |
| Arch N2 | 正式 A2 快速 Wake 重启依旧缺联合活体快照。本轮 gzip R1 初启与快速重启均直接核实监听 FD、inode、namespace PID 与同一 ELF 全 SHA。PY gzip 初启、重启也均有相同口径的解释器和监听身份。新证据无回写历史 | `supplement-audit.json`、`gzip-r1-01/case/wire.jsonl:2,328`、`gzip-py-01/case/wire.jsonl:2,328` |

R1 初启 PID 〔本地编号〕、端口 46453、监听 inode 〔本地编号〕，快速重启 PID 〔本地编号〕、端口 40795、监听 inode 〔本地编号〕，都是各自新隔离环境内 PID。旧 Wake PID 〔本地编号〕 和端口 49983 沿原报告保留。PY 同时记录锁定解释器 `d778d0b551287fb5f06c4464f78b616c086f8d42e94d8cfc209b12324cf937a1` 与 CLI 脚本路径。独占 ProbeEnv 的启动和退出日志逐个对账。

## 同树全新目录复现

以下命令不会覆盖已存在目录。只复现待验证的新场景。`executor` 是独立实验，初次 PY 未能填满工位，不应反复执行期待绿色。

```text
A=T/A
D="$A/formal/fix-control"
P=〔本地路径〕
G=〔本地路径〕
F="$A/control/facility"
"$D/facility/run.sh" "$P" "$G" "$D/NEW-gzip-r1" r1 "$F"
"$D/facility/run.sh" "$P" "$P/.venv/bin/wing-gateway" "$D/NEW-gzip-py" py "$F"
"$D/facility/run.sh" "$P" "$G" "$D/NEW-executor-r1" r1 "$F" executor
"$D/facility/replay-frozen.sh" "$P" "$G" "$D/NEW-replay" "$F" "$A/formal/control/observer" control --case aside-cancel
python "$D/facility/audit.py" "$D"
```

本轮实际原始命令各在 `*/command.txt`。`facility/audit.py` 输出复算到 stdout，`supplement-audit.json` 是本轮执行存档。运行时钟用于验证挂闸、入场、释放、正文的先后。R1 未附加 semaphore future 精确停点探针。选中真实出站压缩路线的依据是工作线程入口已持有 permit、正向完整解压和同一调用链源码。对未触发的大块流式路由、其它共享 executor 调用的单独饱和、自然峰值及性能不作推论。逐项处置见 `decisions.md`，原门禁红和现有能力边界均保持。
