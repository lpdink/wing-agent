> 来源 `T/C/verify/handoff.md`，原件第 254–321 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)
>
> 原件分段 [1](handoff-01.md) · [2](handoff-02.md) · [3](handoff-03.md) · **4**

## 第五阶段 · `b903071a` 原盘整包与实际合流终验

专属 `rp-C-verify` 从干净 `831de151f223ce6222a5e30c42f018a64cc0be7d` 快进 `b903071aa789558e7da4205fe176a073fe834d96`。直接父 `82fa09652293462f863481d47a061d3bdfd36520` 的第一、第二亲依次为 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`、`d0941683c53ecc11a9d3904b7496767dca10c9d3`。最终 Git 导出构建的生产 ELF SHA-256 `52bfa67fa4fdb213e19c7bad96576160754e08997adaaa4452ca00b8ba0c82b5`。steer、原重回放及归档测试文件与直接合流父相同，常规门禁无覆盖修改。阶段四原件校验通过。提交链（`phase5/identity.log`） · 夹具（`phase5/unchanged-tests.sha256`） · ELF（`phase5/wing-gateway.sha256`） · 阶段四原件（`phase5/prior-evidence-check.log`）

| 门禁 | 同 SHA 首跑结果 |
|---|---|
| 普通真实原盘全包 | lib 1198 过、5 忽略、0 失败，bin 4/4，doc 0 项退出 0。steer 两批实际子进程 58.14 秒，原 90 秒范围内确认逐条 ACK、落盘、第二轮真实 Provider、窗口首末 RID、1025 首 RID 复用及后继。原首次超限回放、完整初始和刷新及原远端控制均过。归档/恢复 300 对、resolve/open_reader 600 对约 14.88 秒，原限 30 秒。普通全包（`phase5/standard.log`） · 关键行（`phase5/gate-readout.json`） |
| LLVM 全套及生产映射 | lib 1198 过、5 忽略、0 失败，bin 4/4，插桩重样本 5/5，覆盖门禁退出 0。steer 59.36 秒，归档同样两种循环约 14.22 秒。原 HTTP 5 秒逐请求门期限内首次超限，以及 65 MiB 初始和刷新原用例均过。新增宿主精确编码、255 层错误回执无误投和既有过期、取消也通过。49 份 profile，213 个生产文件，61169/66431 行（92.08%），owner 91.08%、Agent 92.71%、storage 91.32%。插桩库（`phase5/coverage/unit-lib.log`） · 门禁（`phase5/coverage.log`） · 报告（`phase5/coverage/report.json`） · 生产映射（`phase5/coverage/production-zero.lcov`） |
| 独立五项与静态 | 大样本 5/5，25.70 秒，原五节点见原件。锁定 build、fmt、相对两个合流父及直接父的 diff、注释 1393 文件零违规、严格 Clippy 均退出 0。Clippy 保留 Cargo manifest 的 `image`、`tokio-stream`、`tracing-appender`、`walkdir` 四条 unused-dependency 提示。重样本（`phase5/agent-heavy.log`） · 构建（`phase5/build.log`） · fmt（`phase5/fmt.log`） · C 父差异（`phase5/diff-first.log`） · B 父差异（`phase5/diff-second.log`） · 注释（`phase5/comments.log`） · Clippy（`phase5/clippy.log`） |

B 观测沿冻结 `90a50837312966f4055063888be2cd432cd6f92b`，在本步独立 Git 先提交私有接线 `548bb0b3eb59cff5f31e69c50ba60aaa7ee42370`。该接线把依赖绑定到私有锁定解释器，并将冻结观测入口里的普通空 `Document` 转为最终 `OwnedDocument`。使用原冻结四个覆盖脚本，仅向另一份最终 SHA Git 导出添加观测点。四项 B 探针断言字节未改，观察用 ELF 与生产 ELF 分别留指纹。普通和 LLVM、真实超额历史以及所有远端精度场景使用未加闸门的源码或生产 ELF。Python 预检初次因复制环境有 `aiohttp` 包而无发行元数据退出，另一装夹预检遇私有空 registry 的悬空链接。用模块版本比对锁并补齐私有空目录后，各实际探针只启动一次。预检无 B 或远端网关启动，原件均保留。接线提交（`phase5/b-adapter.log`） · 观测差异（`phase5/b-observation.patch`） · 观察 ELF（`phase5/b-observed-gateway.sha256`） · 预检原件（`phase5/probe-deps.log`） · 启动目录原件（`phase5/probe-deps-verified.log`） · 依赖确认（`phase5/probe-deps-ready.log`）

- **四项工具事实。** 慢端首投影全程未放行，实际 33 次各 4 MiB Write。原 128 MiB 预算下 31 个帧持费 130,034,967 字节，下一真实帧 4,194,677 字节，合计 134,229,644，慢端收到 1013 `slow consumer`。健康端按物理链 UUID 收齐 33 份完整 diff 正文、HTTP ACK、该测试预期的 `error_max_turns` 和 `done`，另一 SID 在门内独立完成。同 SID tip 测见第一条 native 准入阻塞时，第二条已落盘并完成准入，最终 UUID 顺序保留。快照已收过事实时，晚发只到原连接，新连接零重复收费。真实 errno 11 实验仅故障订阅 1011，文件、持久 UUID、健康错误结果和 `done` 均保持，注入日志一次。压力（`phase5/b-pressure.log`） · tip（`phase5/b-tip.log`） · 去重（`phase5/b-uuid.log`） · 故障（`phase5/b-errno.log`） · 注入原件（`phase5/b-frozen/logs/errno-fact-errno-gateway.log`）
- **真实超额历史。** 134,218,621 字节，冷读 8 条完整正文，订阅 HTTP 200，未先送数据帧即返回 WS 1013。健康 SID 的 ACK、正文和 UUID 终态通过，同名重连通过，真实历史文件哈希前后一致。外部原盘（`phase5/b-real-replay.log`） · 真实网关（`phase5/b-frozen/logs/real-replay-real-replay-window-gateway.log`）
- **远端实际宿主。** Agent 冻结设施 `451181cbca75ecd4db5ec38202df1f3dec960f17` 的私有副本在最终 ELF 上分别跑 OpenAI SSE 和 Anthropic delta 的 wide、mixed、cancel、disconnect、timeout、forbidden，共 12/12。裸 `±18446744073709551617` 及 140 层混合数组/对象逐值和类型到达宿主，工具结果、第二个 Provider、落盘确认、冷开 HTTP/WS 相符。已取消和超时后的迟到回执有真实宿主证据，结果未入历史。断线正常结算，未授权零调用。实际 10 条宿主请求除 call_id 外与锁定 Python 原件逐字节相同。只读复算五版 52 行与 Agent 原矩阵一致，其中旧 Phase4 与合流父宽值的公开失败仍按各自 SHA 保存。直发走原 ToolWrite 独立写入及回执，真实事件预算在 reserve_event 路径。[本轮远端](phase5/remote.tsv.md) · 逐值复算（`phase5/probe-readout.json`） · [五版原件复算](phase5/five-version-recomputed.tsv.md)

普通与 LLVM 顺序运行。各自的私有 PID、网络回环、HOME、WING_HOME、会话和临时目录位于 `/dev/nvme0n1p5` Btrfs，隔离入口 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 在启 loopback 后将有效及边界能力清零并移除编排身份。探针也经同一入口。两次 steer 和归档均通过原期限，风险仍为原盘负载变化。255 层宿主格式深度失败与超时、取消、errno、超限回收均为对应受控场景的预期结果。本轮门禁无失败项。全部隔离进程已回收，主机路径扫描无残留，产品树与设施树干净。普通隔离（`phase5/normal-isolation.log`） · LLVM 隔离（`phase5/coverage-env-isolation.log`） · 原盘设备（`phase5/probe-mount.log`） · 进程（`phase5/process-cleanup.log`） · Git（`phase5/git-cleanup.log`）

```text
S=T/C/verify
P="$S/phase5"
R="$S/phase2/facility/final-isolated.sh"
cd "$P/source"
"$R" "$P/normal" cargo build --locked --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$R" "$P/coverage-env" env RUST_TEST_NOCAPTURE=1 "$P/coverage/run"
"$R" "$P/normal" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$R" "$P/normal" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
```

B 入口按 `phase4_fact.py` 的 `pressure`、`tip`、`uuid`，`phase4_fact_fault.py` 加原 `wire-fault.so`，及 `phase4_real_replay.py` 配未插桩生产 ELF。远端入口 `remote-precision.py` 加原 `config.yaml`，由隔离器显式传入 `TEST_MODE=final`、`PROVIDER_KIND` 与 `ARGS_CASE`。两套探针使用私有锁定 Python 和 `PYTHONPATH` 指向私有三库源，原断言、时限与规模沿用冻结版本。证据摘要（`phase5/primary-evidence.sha256`） · 宿主与历史摘要（`phase5/remote-evidence.sha256`） · 设施标识（`phase5/fixtures.sha`）

## 全局退修正 S1 与 S6 · `33a33408` 独立合流验证

产品 `33a3340870ec4e1e0f5632ae627df0403db27362` 由独占 `rp-C-verify` 从干净 `b903071aa789558e7da4205fe176a073fe834d96` 快进。双亲依次 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`、`9f1841587b42a8ba45a0fe5462bd7d081ce097df`，各自唯一父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。生产程序从最终 Git 导出锁定构建，ELF SHA-256 `f8332bbe2347998d9fa682d95d241b18eeb532e6ce940691f1195ae39a7288f2`。steer、重回放和归档原用例的字节据冻结与合流 Git 对象双核。阶段五原件校验通过。父链（`global/identity.log`） · ELF（`global/wing-gateway.sha256`） · 原测试摘要（`global/original-test-blobs.sha256`） · 阶段五原件（`global/prior-evidence-check.log`）

| 门禁 | 首跑结果 |
|---|---|
| 普通真实原盘整包 | lib 1202 过、0 败、5 忽略，bin 4/4，doc 0 项通过；独立入口/doc 同结果。普通（`global/standard.log`） · 独立入口（`global/bin.log`） · 独立 doc（`global/doc.log`） |
| LLVM 生产分母与插桩 | lib 1202 过、0 败、5 忽略，bin 4/4，插桩五项 5/5。50 份 profile，212 个生产文件，61131/66405 行 **92.06%**，owner 91.11%、Agent 92.71%、storage 91.30%。覆盖收集器退出 0。入口测试映射有一个函数数据不匹配警告，对原 profile 仅重新导出，入口重现该警告、库无警告，未发现具体函数。原 profile、映射和日志均保留。LLVM（`global/coverage.log`） · 生产映射（`global/coverage/production-zero.lcov`） · 统计（`global/coverage/report.json`） |
| 关键原节点 | steer 90 秒期限下普通 71.84 秒、LLVM 67.00 秒，两批的逐条 HTTP/WS ACK、按序物理确认、第二次 Provider、近期首末 RID、1025 首 RID 重发和后继均通过。两套均过首次超限回放、65 MiB 初始和完整刷新、300 archive/restore 与 600 resolve/open_reader 原规模、恢复取消、正 S1 和 S6。并发归档循环普通约 20.02 秒、LLVM 27.85 秒，后者距原 30 秒期限约 2.15 秒。两套顺序运行，两次 steer 余量约 18.16/23.00 秒。没有期限失败；跨 SHA 和负载时刻的对照仅提供波动范围。原节点与时序（`global/gate-readout.json`） |
| 大样本与静态 | 原 Agent 五项单跑全过，25.53 秒。锁定 build、fmt、相对双亲及冻结的 diff、注释预算 1394 文件零违规、严格 Clippy 均通过。Clippy 有 `image`、`tokio-stream`、`tracing-appender`、`walkdir` 四条 Cargo manifest 提示。五项（`global/agent-heavy.log`） · 构建（`global/build.log`） · fmt（`global/fmt.log`） · S1 父差异（`global/diff-s1.log`） · S6 父差异（`global/diff-s6.log`） · 冻结差异（`global/diff-frozen.log`） · 注释（`global/comments.log`） · Clippy（`global/clippy.log`） |

**S1 原盘同场实证。** 从 `7c9b42a0d1b81ec1c03b54bf56e4912f7f3479fd` 私有导出的原探针在五个不同 SID 真实冷 history open 停住时，让第六个冷 SID 与健康请求先完成。六个被观察 TID 均从仍存活的网关 `/proc/〔进程〕/task` 消失，健康 200。下一无 body status 在受控的目标进程 `RLIMIT_NPROC=0` 触发真实 `pthread_create` errno 11，`addr2line` 绑定到 `Blocking::start` 和 `Store::canonical`，HTTP 503 保留原因。恢复目标软限后独立冷开 200 并读回正文，八份原物理历史字节一致。两套库各保留取消等待方时工作仍受关闭跟踪、已接受 cleanup 在退场前接手及退场后拒绝的真实错误节点。PY、R0、冻结不同执行器的 TID 和故障状态复算自原件。原场景（`global/s1/public.log`） · 内核及符号（`global/s1/spawn-symbols.log`） · 对照复算（`global/probe-readout.json`）

**S6 原盘同场实证。** 从 `2bff50c26d2ef051c59d7e9530be777d23627301` 私有导出的原探针在 metadata staging 真实 `fsync` 门点一次注入 EIO。普通 `delivered` 在本次实际入闸前约 0.098 ms 到达客户端，随后 HTTP 503 原样含 errno 5；没有入队、提交或终态，Provider 零次，旧元数据及历史保持。用同 RID 重发 200，后续重复 400，盘上仅一份接受和正文，实际执行一次。持闸取消首 HTTP 同时发送重复，后者 400，真实 Provider 和接受事实各一次。Python 原件的公开错误为 500，R0 与冻结为 503 且无送达。Python 已在失败写入前同步入 WS FIFO，原件的客户端实收在门后。普通 delivered 与 metadata 先后是语义，客户端与 fsync 入口相对时刻是具体调度样本。时序（`global/s6/results/merge/timeline.jsonl`） · 回环 Provider（`global/s6/results/merge/provider.json`） · 逐项复算（`global/probe-readout.json`）

定向 Ask 继续由 Rust 先结算 waiter，metadata EIO HTTP 200 并记录原因，答复不入普通队列；Python HTTP 500 保留 waiter，原 RID 再答后完成。内部 Wake 的 Rust 故障目标无 delivered，盘上 `failed/0` 且无 Provider 调用。健康目标携源 SID 和 `sender=wake`，Provider 一次、持久 `done/1`；Python 故障目标有 delivered 且同样无实际执行。真实 SQLite 状态从本轮已停实例的数据库/WAL 私有副本只读复算。S6 原冻结探针在结束时有意 fast stop（`-9`）；其业务断言与进程回收通过。优雅关停证据由 S1 与六项 C-V05 独立提供。实际日志（`global/s6/results/merge/runtime/gateway.log`） · Wake 持久状态（`global/probe-readout.json`）

**冻结六项。** 6/6。72 条排队及首输入为 73 条盘上唯一记录，冷开、冷扫各六路时暖 SID 独立推进，取消、归档、真实 EIO、确认前缀和关停通过。设施源 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`，本次独立先提交 `72b1cb6b08e4f9068d9c160e1659dd211e1bc29d` 固定私有解释器及降权。`verify.py` 和 `faults.c` 保留原字节。上批工具和默认池矩阵按原 SHA 保留，本轮沿整包及原五项覆盖相关重样本。设施差异（`global/six-facility.patch`） · 原协议（`global/six/wire.jsonl`） · 物理复算（`global/six-audit.json`） · 阶段五工具（`phase5/probe-readout.json`）

普通及 LLVM 全套依序运行，使用独立 HOME、WING_HOME、会话目录、端口、PID/网络，以及真实 `/dev/nvme0n1p5` Btrfs 的会话与临时目录。公共 S1 用既有 `final-isolated.sh`，S6 用原 Bwrap 隔离且有效和边界能力为零。S6 的私有 `〔本地路径〕` 只放 Unix socket，实际磁盘由独立会话目录承担。六项进程在启回环后以 `setpriv` 清除能力。退出状态和原始证据均封存，工作树及设施干净，主机扫描无本轮残留。其他域全局审查项沿各自验收。普通隔离（`global/normal-isolation.log`） · LLVM 隔离（`global/coverage-env-isolation.log`） · S6 隔离（`global/s6/isolation.log`） · 回收（`global/process-cleanup.log`） · Git（`global/git-cleanup.log`）

```text
S=T/C/verify
P="$S/global"
R="$S/phase2/facility/final-isolated.sh"
cd "$P/source"
"$R" "$P/normal" cargo build --locked --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$R" "$P/coverage-env" env RUST_TEST_NOCAPTURE=1 "$P/coverage/run"
"$R" "$P/normal" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$R" "$P/normal" cargo test --locked -p wing-gateway --bin wing-gateway
"$R" "$P/normal" cargo test --locked -p wing-gateway --doc
"$R" "$P/normal" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
```

公开 S1 入口为私有冻结 `matrix.py final merge-public`，S6 为私有冻结 `probe.py fix` 加最终 ELF 与单次结果目录。六项以 `C_VERIFY_SIX_PYTHON` 绑定 `global/s6/venv/bin/python`，执行私有 `run.sh parity`。探针依赖、注入器与本 SHA ELF 指纹、门禁原件、设施源字节校验和路径一并封存。冻结来源（`global/fixture-origin-check.log`） · 探针二进制（`global/probe-binaries.sha256`） · 原件摘要（`global/primary-evidence.sha256`） · 时序（`global/timestamps.log`）
