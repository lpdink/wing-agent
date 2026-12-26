> 来源 `T/C/join/phase5/verification.md`，原件第 1–34 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C/join phase5 · 双亲版定向原盘复验

合并对象 `82fa09652293462f863481d47a061d3bdfd36520`。工作树 `〔本地路径〕`，分支 `refactor/rp-C-merge`。执行 UID `〔本地编号〕`，原 SID `〔会话标识〕`，直接父 `〔会话标识〕`，模型 `codex/〔执行身份〕`。旧环境枝和真实网关仅以历史记录作为对照。本轮沿默认 `done,ask` 投递，未派发、复审或额外通知。身份、工具版本与盘符（`logs/identity.log`） · [合并与自动接缝](merge-notes.md)

Bwrap 私有 PID 和 net，独立 loopback、只读宿主根与被遮蔽的实际 `~/.wing`，无有效 caps，清除编排身份和在用网关环境。测试各自有临时 HOME、WING_HOME、临时目录和会话根，使用合成输入与随机端口。`TMPDIR` 实处 `/dev/nvme0n1p5[/@home]` 的 Btrfs，原盘运行。Cargo jobs 2，锁定离线，debug 0，incremental 0，普通测试串行并保留各自超时。Python 真网关探针由 B 冻结设施逐字节复制两份测试脚本，唯一适配为 `deps.step` 指向本轮证据根，使用从只读 PY 对象提取的锁定 Probe 和 SDK 源码。设施先提交再运行对应步骤，当前头 `eb672faa70a0158e8d651786c4ce319b28dce064`。隔离（`logs/isolation.log`） · 探针脚本指纹（`logs/probe-origins.sha256`） · Python 运行绑定（`logs/probe-runtime.log`）

```text
S=T/C/join/phase5
run="$S/facility/run"
cargo=〔本地路径〕
"$run" "$cargo" build --locked --bin wing-gateway --message-format=json-render-diagnostics
"$run" "$cargo" test --locked -p wing-gateway --lib --no-run --message-format=json-render-diagnostics
# verify uses the saved Cargo JSON and exit logs and checks the product SHA first.
"$S/facility/verify"
```

完整命令、筛选器与退出记录在 冻结验收入口（`facility/verify`） · 产物指纹（`logs/elf.sha256`） · 步骤状态（`logs/verify-driver.log`）。Cargo fork 的可执行文件路径取 `compiler-artifact.executable`。初次验收启动时在挂载外复制路径，未能打开生产 ELF，尚无测试启动。将复制放回同一只读源挂载，保留该设施错误原件，随后各测试按原规模执行一次。合并初稿的测试编译错误及接线另见上文。设施首错（`logs/verify-artifact-first.log`） · 合并初稿编译错误（`logs/initial-merge/test.log`）

## 同一提交实测

| 原项／用例 | 观察结果 | 原件 |
|---|---|---|
| C 控制帧、B 实际订阅及 owner 组合 | 2 项控制帧、8 项组合通过，包含准确 Pong、非业务帧错误、真实订阅重连、Aside 代际和超过 64 条 Inbox 的原确认。 | 控制帧（`runs/control-frames/stdout.log`） · 组合（`runs/wire-composed/stdout.log`） |
| B 首次超限及大回放 | 原首次超限 2.694 秒、初始与刷新 8.309 秒，原 HTTP 确认、1013、后继顺序和同名重订通过。快照工具 pair 去重、深度判断和 outbox 的两项实际帧预算单测均过。 | 首次超限（`runs/first-oversize-replay/stdout.log`） · 完整刷新（`runs/large-replay-refresh/stdout.log`） · pair（`runs/replay-tool-pair/stdout.log`） · 快照深度（`runs/replay-depth/stdout.log`） · outbox（`runs/socket-outbox/stdout.log`） |
| 原生盘外部首次超限 | 134,218,621 字节历史的八条正文精确读回。超限 subscribe HTTP 200，慢端在数据帧前收到 `1013 slow consumer`。健康 SID 有独立 ACK、完整正文和带 UUID 的 `done`，同名重连成功，盘上原字节哈希不变。 | 汇总（`logs/native-oversize-replay.log`） · 真实网关（`logs/phase5-real-replay-window-gateway.log`） |
| C 正 B1，1024/1025 steer | 52.140 秒，在原单次 90 秒内通过两批全部 ACK、重用 RID、所有物理持久化和后继断言。 | 原始测试（`runs/steer-1024-1025/stdout.log`） · 聚合计时（`runs/steer-1024-1025/summary.json`） |
| C B2/C-S09、Xdeep | 300 对 archive/restore、600 对 resolve/open_reader 全部 14.103 秒通过，原限 30 秒。归档投影、六项 metadata、深 pending、深历史及 cutback 均过。 | 原盘归档（`runs/archive-rotation/stdout.log`） · 归档投影（`runs/archive-projection/stdout.log`） · metadata（`runs/metadata/stdout.log`） · 深 pending（`runs/deep-pending/stdout.log`） · 深历史（`runs/deep-history/stdout.log`） · cutback（`runs/deep-cutback/stdout.log`） |
| C r5 实参与 B-join-G04 | 三项 Agent 测试覆盖工具可执行效果、persist 不确认边界、事实失败与真实文件和批次顺序。三个 Provider 精确整数和深参测试通过。 | 工具参数（`runs/tool-arguments/stdout.log`） · 事实失败（`runs/tool-fact-error/stdout.log`） · 顺序（`runs/tool-fact-order/stdout.log`） · 宽值（`runs/provider-wide/stdout.log`） · 同步深值（`runs/provider-sync-deep/stdout.log`） · Anthropic（`runs/provider-anthropic-wide/stdout.log`） |

普通定向共 **34/34**，此外真实盘探针通过。最终锁定 build、测试 ELF 编译、fmt、注释预算（1,393 文件，0 违规）、相对两个父的 `git diff --check` 及严格 `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 退出 0。Clippy 保留父版四条 manifest 警告，`image`、`tokio-stream`、`tracing-appender`、`walkdir`。真实网关工件与测试工件路径和 SHA 分别保存。构建（`logs/build.log`） · 测试编译（`logs/test.log`） · 严格 Clippy（`logs/clippy.log`） · 注释（`logs/comments.log`） · C 差异退出（`logs/diff-first.exit`） · B 差异退出（`logs/diff-second.exit`）

待决为远端宽整数从 `RemoteWrite` 到实际直发编码的专项贯通和其后的全包普通原盘、LLVM 及真实 128 MiB 工具事件计费复验。本轮运行了 outbox 边界和首次回放回收，包括真实盘 HTTP/WS，33×4 MiB 工具事实的真实压力证据仍归 B 父提交。父版已记录归档和 steer 盘时延波动，本次各一轮通过也不能替代并行整包条件。[B 父原件](../../../B/phase4/join/handoff.md) · [C 远端宽数](../../handoff.md)

Git 产品树和独立设施树均干净，私有进程已全部退出。时刻（`logs/timestamps.log`） · 产品状态（`merge/product-status.log`） · 设施状态（`logs/facility-status.log`） · 进程（`logs/process-cleanup.log`）
