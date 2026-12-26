> 来源 `T/B/phase2/join/handoff.md`，原件第 1–42 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 第二批合流与活跃编解码

产品 `b1e8efb23912f9467397fe3378376a7bcbdc506d`。合流起点 `46676d4a2d53087d87cd69490b6319cbf270fed1`，保留上游 `9e39af82ff9666dd13209277ace1d085657c6ef0` 与 515bff4b、688da4be 的实际祖先。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。独立设施 Git `81e4dd7acb2c850f71a73024d4acb81cdd5aac17`。产品四文件均位于 `platform/blocking.rs` 与 `platform/ws/`，工作树干净。两轮原件原样保留。本轮无派发、无复审。[逐项表](decisions.md)

**B 验收、最终锁定构建和静态通过。整包有三项失败，已用精确合流起点和交付 SHA 各自的固定工件独立复现。** 普通和插桩包均为 1062 通过、3 失败，入口 4/4，文档 0 项成功。B 库生产行 6870/7585（90.57%），独立 main 54/55（98.18%）。普通整包（`logs/final-lib.log`） · 插桩整包（`logs/final-coverage-tests.log`） · 库覆盖（`logs/final-coverage.log`） · 入口覆盖（`logs/main-coverage.log`） · Clippy（`logs/clippy.log`）

| 失败 | 精确基线及交付证据 |
|---|---|
| `agent::tests::aside_tests::real_config_and_provider_loopback` | 缩去的规则资源拒绝仍被测试期望，`aside/tests.rs:908` 的 `unwrap_err()` 收到 `Ok(())`。两者退出 101。`logs/{base,delivered}-real_config_and_provider_loopback.log` |
| `agent::tests::compaction::real_config_provider_compaction_loopback` | `real_cancel_with_full_retry_queue` 未到达原测试的 discard gate，`agent/compact/tests.rs:3734` 和测试 gate 均超时。两者退出 101。`logs/{base,delivered}-real_config_provider_compaction_loopback.log` |
| `tools::builtin::tests::read_image_uses_generation_bound_s2_file_store` | 同一 generation 的 16 次并行文件操作收到 `storage queue is full`。两者退出 101。`logs/{base-lib,lib}-storage-comparison.log` |

## 多会话负载

沿已按连接选择顺序的 `forward_subscription`，当前事件完成才返还该原生线程的下一次投递权。下一条立即可读则直接移交，流进入 Pending 或任务结束即释放。没有共享 worker、后续令牌队列、批次或闲置计时。已有同连接 feed 顺序锁保持原持有范围。HTTP、普通 WS 输入、工具直写、首批与刷新及大压缩输入仍可独立直接派发，避免等同连接其他工作或通用池。取消前的输入、已运行的寿命和逐连接真实字节归属沿原路径。分片信封只序列化一次空壳再按数字位数计算长度，保持各种转义和分片编号的字节口径。多连接 fan-out 没有发布身份，保持每条订阅独立编码。

| 16 会话、96 轮 | 初始化原生 wire | 活跃原生 wire | 网关活跃 CPU 秒 | 帧/秒 | 轮次 p50 / p95 / p99 毫秒 |
|---|---:|---:|---:|---:|---|
| HTTP send、独立明文 WS，2400 帧 | 48→48 | 2496→578 | 1.31→1.25 | 767→759 | 500/584/674 → 506/560/606 |
| 协商 deflate 的 WS send，2400 帧 | 48→48 | 2496→577 | 1.35→1.25 | 759→755 | 499/560/608 → 502/553/590 |
| 协商 deflate 的 WS send，16 个专属订阅加 1 个跨 16 SID 订阅，4800 帧 | 80→80 | 4896→1038 | 1.62→1.56 | 1521→1515 | 498/559/652 → 503/588/683 |

活跃窗口从 16 个请求发起到全部终态和接收端验收，进程 CPU 为 `/proc/<pid>/stat` 的用户态与内核态差分。`pthread_setname_np` 共享计数在启动、预置及活跃各窗口交界读取。逐 SID 核对请求 ID、内容和终态次序，fan-out 对同一 SID 的两个真实连接独立断言，并核跨 SID 同连接终态。两个 fan-out 网关另以 gzip GET 解压并核会话历史。复跑旧不加观测负载保留 2544→632 原生线程、2400/2400 帧。证据说明线程频率下降与 CPU 小幅下降。三档吞吐约在 1% 内，fan-out p95/p99 上升。单机短样本的持续吞吐和稀疏流量会随生产者实际就绪情况变化。性能原始数据（`logs/isolated-performance.log`） · 旧形基线计数（`logs/isolated-performance-legacy-flow-base-stdout.log`） · 旧形交付计数（`logs/isolated-performance-legacy-flow-delivered-stdout.log`）

锁定 PY 通过原生 `GatewayServer.start()` 同样完成三档 96 轮，分别收到 2400、2400、4800 帧。三档进程 CPU 为 0.82、0.74、0.74 秒，组内吞吐比较仍以相同 Rust 产品和测量窗口为准。首轮 Python TCP 启动器直接启动 ASGI，遗漏生产 `event_bus` 注册，在进入负载前等待首批超时。修正验证设施为实际启动后重新核对同样 HTTP 反例和原样三档工作量。两次原始记录均保留。 PY HTTP（`B/phase2/join/logs/py-locked-http.log`） · PY WS（`B/phase2/join/logs/py-locked-ws.log`） · PY 双订阅（`B/phase2/join/logs/py-locked-fanout.log`）

## 最终真实链路

- 256 HTTP 和 256 WS codec 作业在 worker 内真正保持时，独立 HTTP 校验解码、相关 WS 输入、真实 owner live feed、工具 writer 回执和 192 KiB HTTP gzip 都在释放前完成。独立运行时实占 512 个默认 `spawn_blocking` 工位时同样通过。放行后核全部 256+256 内容和关联性。已运行 6 MiB HTTP 作业断开后仍持自己的输入，完成时未走到 owner。SIGTERM 在 WS 已关闭且 HTTP 已断后仍等唯一运行作业才释放实例锁。 B 双门控（`logs/wire-gzip-native.log`） · 默认池占满（`logs/wire-gzip-shared.log`） · SIGTERM（`logs/wire-shutdown.log`）
- 冷 feed 首次创建线程、独立 HTTP 和 WS 解码均在未插桩最终二进制中注入实际 `pthread_create` EAGAIN。观察原 errno 11、HTTP 500、对应 WS 1011 或仅该订阅实例关闭，独立握手、Pong、health 正常。库回归覆盖复用线程两次及尚未接领时取消，实际运行还覆盖放弃结果的析构生命周期。 HTTP/WS 故障（`logs/delivered-fault.log`） · 冷 feed 故障（`logs/delivered-feed-fault.log`）
- 两个 D Settings 保存实际有并行交错。第一代持发布 gate，第二代已写盘，健康端继续，两份收据等待实际有序发布。开闸后二个 WS fingerprint 与真实 HTTP 收据按序一致。第三代在一条真实慢 socket 已有精确 128 MiB 计费时触发实际回收，健康观察者仍收到事件，HTTP 和 settings 诊断都报告 `Overloaded`。该路径保留同步 `EventSink` 接缝与 D 实际结果归属。 保存复验（`logs/settings-ordered.log`）
- 锁定 PY 与最终原装 Rust 均实测 129 具名 + 257 匿名同时保持、独立真实 owner、身份/鉴权、同名释放重连、续帧声明提前超限、16 MiB 解压上界/+1 和窗口协商。R0 具名第 129 条 1011，匿名第 257 条 503。最终包覆盖合法分段、工具写、慢端、精确 128 MiB/+1、升级取消和部分写。平台和原生 D 启动 NSS 对 2 MiB 合成记录成功取得账号路径，仍保留真实锁拒绝、EIO、未找到。实测 bind errno 98、accept errno 24。 WS 交付（`logs/ws-delivered.log`） · WS PY（`logs/ws-py.log`） · NSS（`logs/delivered-nss.log`） · 系统错误（`logs/delivered-os.log`）

## 待决和覆盖边界

- 原装 Hyper 1.13.0/http 1.5.0 的 HTTP 头组、请求目标及 chunk 元数据反例在最终原生二进制仍可复现。正确 B4、架构 B6、B-join-G05。150 头、425984 字节字段、65535/65536 字节 target 和 17000 字节元数据见同输入日志。HTTP 步独立解析实验有 `HeaderMap` 24576 表示上限，且共享依赖会影响旧客户端。网关单独接源产生 `OnUpgrade`/`Uri` 类型身份分裂。处置需专职依赖接线。 最终 Rust（`logs/tcp-delivered.log`） · 相同 PY 输入（`logs/tcp-py-locked.log`） · [HTTP 实验边界](../http/handoff.md)
- WS 协商后，本端出站欢迎帧 RSV1=0，PY 该帧 RSV1=1，原有 1001/1012 关停码差异和客户端重组限见原交接。`zlib-rs` 0.6.9 直接边来自已合并的 688da4be，最终四文件提交不涉及 Cargo 或客户端。 [WS 原交接](../ws/handoff.md)
- 529 个真实 HTTP 响应在途时，send、Ask、interrupt、18 行历史、同名复连以及冷回放通过，529 个尾块全部收齐。原生 C Aside 在健康端已有终态时仍因慢端 fence 约 2.003 秒返回 504。C/B Hub 重订、大历史、Aside、残留调用链由下一批处理。D 的设置同步接缝若迁移执行方式，需要 D 保持 settlement 顺序和收据中的真实准入失败。本轮 D 与 C 均使用已交付上游，未取中间产物。 混载（`logs/wire-529.log`） · [上一轮跨域交接](../../handoff.md)

## 复现

入口、证据与准备命令见冻结设施的 [README](facility-notes.md)。构建和包测试使用 `E/isolated.sh` 与 Cargo jobs 2。完整顺序是 `probe/stock.sh delivered`、`probe/run-transport.sh`、`probe/run-acceptance.sh <新标签> <最终 SHA>`、`probe/run-flow.sh <新标签>`、`probe/run-final.sh`、`probe/base-regressions.sh`。静态 `cargo fmt --all --check`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`python3 -B scripts/ci/comment_budget.py`、`git diff --check 46676d4a..HEAD`。隔离进程五组 capability 均为零，独立 loopback、HOME、WING_HOME 和会话目录，编排身份未传递。Clippy 原有四条 Cargo manifest 未用依赖诊断有原始日志。 隔离证明（`logs/isolation.log`） · 最终 stock SHA（`logs/delivered-sha.txt`） · 二进制 hash（`logs/delivered-binary.sha256`）
