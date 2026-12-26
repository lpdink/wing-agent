> 来源 `T/C/verify/handoff.md`，原件第 1–79 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)
>
> 原件分段 **1** · [2](handoff-02.md) · [3](handoff-03.md) · [4](handoff-04.md)

# C/verify 首轮独立验收交接

设施初始 `d8d96b25df5f2a670d7d376a9b0a75baab3262b8`，独审对象 `3151a77ffb3dbe1fd3d490332d18ba59adb30417`，关闭审查后的交付 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`。设施在本目录 `facility/.git`；产品树保持 `a97bd697550c1f79ef5fb9ee933c834252755772`，二进制 SHA-256 `c6388e886f806351185d40d6376e1a17ec3e6d5ee2f27522c33591298044deee`。首轮结果见下文，第二轮结果见末节。

## 冻结复现

```text
cd 〔本地路径〕
step=T/C/verify
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 \
  CARGO_BUILD_JOBS=2 cargo build --locked --bin wing-gateway
"$step/facility/run.sh" r0 "$PWD/target/debug/wing-gateway" "$step/evidence/r0-replay"
```

三项负对照分别运行下面的命令。对 R0 预计均退出 1，检查对应失败内容和退出回收，不用运行退出码代替判据。

```text
for case_name in C-V01 C-V02A C-V02B; do
    "$step/facility/run.sh" parity "$PWD/target/debug/wing-gateway" \
        "$step/evidence/r0-negative-replay-$case_name" "$case_name"
done
```

收到合并 SHA，用 `git merge --ff-only <合并SHA>` 快进本产品树；同一构建命令之后，固定设施与相同工作负载执行以下准入。观察两个冷开层的所有六个闸都已进入时，独立暖 SID 完成，然后检查六个冷 SID 的历史和 rehydration Provider 上下文；同 SID 流程必须出现 72 条首轮悬停期间积压以及 73 条入盘输入。若任意旧门槛残留，验证保持失败并报告精确层次。

```text
"$step/facility/run.sh" parity "$PWD/target/debug/wing-gateway" "$step/evidence/r1-replay"
```

首次构建（`evidence/r0-build.log`） · 锁定构建复核（`evidence/r0-build-recheck.log`） · 最终 R0 原始协议和闸门（`evidence/r0-final/wire.jsonl`） · 网关日志（`evidence/r0-final/gateway.log`） · 审查前冻结证据（`evidence/r0-frozen/wire.jsonl`） · 独立复算（`evidence/final-audit.json`）。`evidence/r0-final/sessions/` 保留隔离会话的物理历史。配置、二进制身份、PID 及各命名空间 ID 在日志头。正对照退出 0，六项 `case.pass`；负对照原失败严格来自 65 条积压（`evidence/r0-final-negative-C-V01/wire.jsonl:307`）、第 5 个冷恢复（`evidence/r0-final-negative-C-V02A/wire.jsonl:167`） 与 第 3 个扫描闸（`evidence/r0-final-negative-C-V02B/wire.jsonl:164`）。四轮均记录真实退出，PID 命名空间内残留为零。`r0-review-dev01` 至 `dev03` 是夹具校准记录，先后修正初始同步选点、助手事件与磁盘用不同 UUID、归档竞争 500 的实际公开字段；最终证据只用 `r0-final*`。

## 边界与移交

- B 的 `crates/wing-gateway/src/session/http/mod.rs:67–70`、`wire.rs:259–288,294–352` 和 `platform/http.rs:46–71,561` 负责 send HTTP body、长 JSON 解码、TCP 与传输 admission。两个主入口经 `session/http/routes.rs:45,77`，小 JSON 直达 owner，本样本的公开 HTTP 503 精确来自 C 层。已知每连接 WS 出站分片由 `platform/ws/mod.rs`、`platform/ws/connection.rs` 和 `session/http/budget.rs` 接线。PY `gateway/frames.py:35–39` 及 `gateway/server.py:82` 的 8 MiB 分片软门、16 MiB 单帧硬门和每连接 128 MiB 待发事件语义须由 B 负载单独证明。16 MiB send body、64 KiB 解码分界及 TCP 512/480 会先影响某些大样本，若候选出现 B 层拒绝，保留原 HTTP/WS 断言和证据，另由对口域在自身真实入口验证；积压字节不可用放宽这些入口作为绕行。
- D 的 `crates/wing-gateway/src/provider/transport.rs:132–149,278–308` 和 `provider/pool.rs:224,341` 分别是实际 Reqwest 请求和 Provider 工位/刷新层。配置无资源覆盖。rust `reqwest 0.13.5`，`hyper 1.13.0`，`axum 0.8.9`，`tokio 1.54.1`，WS 依赖有两版 `tungstenite 0.29.0/0.30.0`，SQLite `rusqlite 0.38.0`。PY 锁定 `fastapi 0.165.0`、`uvicorn 0.55.0`、`websockets 17.4`、`httpx 0.29.0`、`httpcore 1.0.9`；`gateway/server.py:580–585` 默认未传 Uvicorn 并发限制。`config/models.py:250`、`provider/transport.py:40–50` 的 Provider 缺省 2000、null 的 HTTPX 默认 100 和空闲保留 20 维持原语义。本轮同一时刻最多旧 SSE 加暖工作，样本未命中任何上游 Provider 门槛。D 用高并发/大响应路线核其旧 worker、body、流式与后台门槛；无需为本设施改 D 接口。
- C 层还有请求 256/控制 64、单 SID 请求等待 16、inbox 字节预留、投影/历史视图和存储预算、SQLite 64 条 owner 队列；小样本不会逐一耗尽这些旧限制。各产品属主的回归和决策表负责这些机制。命名空间里的扫描闸命中经实际 gateway 映像、`read`/偏移 0 和 `RecordCursor::step` 调用栈核实，阻塞应用接线归 `storage/scan.rs` 和 `storage/executor.rs`。候选符号或磁盘读系统调用如果变更，需要新栈佐证，保留跨阈值和预先持有的强断言。
- 仅设施交接，产品接口无需为本步骤接线。候选只通过极小真实端点场景无法证明所有大规模控制已移除；R1 需要同时联读 C/B/D 的源码变更，排除加大阈值、延期排队或搬家。归档竞争只允许现有 `WriteUncertain` 对应的 500 或完成移动后的 `session_archived` 404。匹配符号的设施要求原生 Linux 和未去符号的锁定开发构建。

## 正确性单审闭环

[原报告](review.md) · 派发收据（`evidence/reviewer-receipt.json`） · 终态信息（`evidence/reviewer-final-info.json`） · 长等结果（`evidence/reviewer-wait.json`）。审查 SID `〔会话标识〕`，唯一 `〔执行身份〕`，已收直接默认 done 并与 `wait` 归并。下列处置全部在追加提交内。

| 项 | 处置 | 最终补测 |
|---|---|---|
| B1 | 先显式退订再测真实 pinned；另在已开始的真实目录移动处卡住，网关实际 `recv` 同 SID send 后才放闸，检查新旧目录、移动前完整字节、竞争回执和后续归档拒绝 | 忙态、中断和归档原件（`evidence/r0-final/wire.jsonl:1046`）；实际发生 `renameat2 → recv → 放闸`，竞争回 500 且网关记 `WriteUncertain`，稳定归档后 404 |
| B2 | Provider 对端断连单独通过 `handler_cancellation` 感知。旧门关闭期间，验证 `interrupted` UUID 存盘、三个丢弃 ID、后继 Provider 成功与写入；旧轮不能出现助手、成功结果或 `done` | 主动断连（`evidence/r0-final/wire.jsonl:1066`），后继成为该 SID 唯一的 `done` |
| B3 | 将活 WS 帧、Provider 输出、实际助手记录按请求 ID、时间戳、模型、正文和 `turn_result` 父记录关联。所有记录检查 UUID 唯一和父节点先于子节点。冷开续聊要求 Provider 看见原 seed 用户和助手；EIO 错误前的 `done` 字节及截回前缀另存 | R0 六项通过（`evidence/final-audit.json`）。离线对真实历史删除助手和改助手正文，实际断言拒收三个反例 |
| S1 | 排队帧和首轮悬停期重订快照逐 ID、顺序及正文核对。重复 RID 使用不同合法正文并核对胜出内容，已提交再发同 RID 仍 400。首批真实 fsync 挂住时，通过同 WS 上独立业务完成确证没有发布提交 ACK，放闸后即时核对实际记录 | 同步顺序（`evidence/r0-final/wire.jsonl:39`） 并发竞争与快照（`evidence/r0-final/wire.jsonl:299`） |
| S2 | 扫描消息记录 syscall、offset 和二进制相对调用栈，解析符号并强制命中 `RecordCursor` 和记录流。单闸观察 15 秒独立于 HTTP 回执寿命 90 秒，日志精确点名当时所持闸 | 栈与暖请求（`evidence/r0-final/wire.jsonl:915`） 扫描负例（`evidence/r0-final-negative-C-V02B/wire.jsonl:164`） |
| S3 | 分别记录场景原失败与进程 wait 退出码，处理清理阶段对端关闭，Provider runner 在 `finally` 回收。每次核对 namespace PID 1 外无残留与故障 handler 异常 | 正例清理（`evidence/r0-final/wire.jsonl:1198`） 三负例复算（`evidence/final-audit.json`） |

N1–N3 的三阈值、真实故障和隔离证据保留。按首轮约定只构建产品，设施执行了 shell 语法、C `-Wall -Wextra -Werror`、Python AST、Git `diff --check` 和真实全套正负实测。产品静态检查与生产单测归实施工位。当前产品树、设施仓和审查树均干净。

## 第二轮，已复验组候选 `4d9534c2b315c00529343730eea2c127db4f4007`

2026-12-25 06:13 +08 使用原 SID 复验。工作树从干净 R0 快进至指定组 SHA。设施保持冻结 SHA `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`，符号、文件路径和断言全部原样适用。复验只用 C 组交接候选和隔离目录，未触碰其他工位或在用网关。候选 ELF SHA-256 `f241fe8605c2e6499bd7c354b5f60ef132b900a909d86fc5f8ad7048f97d63e6`。保留 R0 ELF 副本作为对照，未变更 R0 证据。快进（`evidence/r1/fast-forward.log`） · 候选哈希（`evidence/r1/product-bin.sha256`） · R0 副本哈希（`evidence/r1/r0-bin/sha256.txt`）

```text
cd 〔本地路径〕
step=T/C/verify
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
cargo build --locked --bin wing-gateway
"$step/facility/run.sh" parity "$PWD/target/debug/wing-gateway" "$step/evidence/r1-replay"
cargo fmt --check
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD
cargo clippy --locked --offline -p wing-gateway --all-targets -- -D warnings
```

| 用例 | 冻结 R1 结果和原件 |
|---|---|
| C-V01 | 72 条仍在同一 SID 的 inbox，重订快照逐项可见，73 条输入全部按序持久化，2 次 Provider 与 2 次成功回合。验过同 RID 冲突和最终助手父链。收口（`evidence/r1/frozen/wire.jsonl:519`） |
| C-V02A | 6 个冷 SID 同时进入真实打开闸。在第一处放闸前，暖 SID 已 `done`；6 个冷恢复全 200，种子字节前缀、上下文和续轮 `done` 全对账。同时持有（`evidence/r1/frozen/wire.jsonl:698`） |
| C-V02B | 6 个冷 SID 同时进入实际扫描，带真实扫描栈。暖 SID 先结束，6 个冷 SID 逐一完成恢复和续轮。同时持有（`evidence/r1/frozen/wire.jsonl:1007`） |
| C-V03 | 明确 409 pinned；积压三条取消，旧 Provider 未放闸就断开，唯一健康后继完整入盘。目录移动挂起时收到竞争发送，写 fenced 500；归档后 404，恢复前后字节一致。中断与归档（`evidence/r1/frozen/wire.jsonl:1171`） |
| C-V04 | 真同步触发一次 EIO，两条 WS 都可见完整错误序列。失败 `done` 从原始同步前字节中精确截去，保留确认前缀，后继正常。同步前原字节（`evidence/r1/frozen/disk-before-eio.jsonl`） · 双订阅（`evidence/r1/frozen/wire.jsonl:1240`） |
| C-V05 | 关闭确认、WS 1001、日志 `settled=true`、丢弃一个未提交积压，退出码 -15。隔离进程清理后 PID 列表为空。Bash 与网关回执（`evidence/r1/frozen/wire.jsonl:1289`） |

六项首次退出 0，stderr 空，核心因果和物理文件由独立只读脚本再次对账。冻结原始协议（`evidence/r1/frozen/wire.jsonl`） · 真实网关日志（`evidence/r1/frozen/gateway.log`） · 审计（`evidence/r1/audit.json`）。锁定构建退出 0，`cargo fmt --check` 与 `git diff --check` 均为 0。严格 Clippy 退出 101，准确位置和跨域移交见决策表。构建（`evidence/r1/build.log`） · 严格 Clippy（`evidence/r1/clippy.log`）
