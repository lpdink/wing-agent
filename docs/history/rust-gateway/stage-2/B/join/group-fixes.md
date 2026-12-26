> 来源 `T/B/join/group-fixes.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B 组双审返修与最终验收

执行树 `〔本地路径〕`。直接起点 `ec4dcd802f6b8b650b7e799703081e0e0ec4b220`，双审树 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`。唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。交付 `84b6d48b98ae9bb66d3f1644602013febe0281fe`，保留两祖先及三支域内返修。独立设施冻结 SHA `9bbdc20c47a69691e7a8a0aa663ec231f8c3e7a5`。只涉及 B 的 `boundary/json`、`platform`、`session/http`。结论为 B 可独立处置项已闭环，C/B 发布切点、C 投影和 Aside，以及依赖和执行器接缝仍是整合待决。没有再派发或复审。

## 双审逐项处置

| 正确性 / 架构 | 处置与证据 |
|---|---|
| S1 / S5 | HTTP 和 WS 复用 `platform/blocking.rs` 中的作业所有权交接。等待者析构可取走仍排队的输入并 abort，阻塞 worker 先取走则由它正常执行至完成。WS 两个 tracker 随输入交接。锁只保护唯一移交，和待执行数量无关。原生 `#[tokio::main]`、同连接顺序锁、阻塞卸载及 WS 真实 writer 保持。16 个调度 worker 的实机，256 真实 HTTP 解码和 256 真实 WS 解码作业同时进入实际默认 512 blocking 工位。6 MiB HTTP 取消输入在 ec4 等到开闸才能析构，交付版在原 512 仍阻塞时回收。WS 队列取消、物理终止，以及真实运行作业在 SIGTERM 下持锁和结算均通过。health、gzip、TCP 升级、Ping/Pong 独立。HTTP body、WS decode/工具/feed、C 真实会话 get 与 D settings get 等待，开闸后均按原语义完成。命令见冻结 `probe/group_pool.py`，原始 `group/pool-{base,fixed}-mixed.log`。 |
| B5 / B1、B2 | B-session `fa3e0e1e` 的同口径紧凑列表帧与完整 JSON 入场已合入。最终库重跑了 DEL 实际 WS 8 MiB/+1、HTTP 两种运行时输入边界、UTF 编码、WS 实际异常清理且相邻连接活跃。B-join 将通用 RuntimeLimit 拆成整数、深度两个内部结果，HTTP 400 不变，WS 异常关闭诊断分别记录。交付 stock 二进制 `group/json-stock-final.log` 有真实 1006 收口的两条精确 reason。ec4 的 `group/json-base.log` 显示深度错误此前会标成 integer。 |
| S2、S3 / S1、S2 | B-ws `f99bb33c` 已合入。最终整包复验排队工具和 decode 及时取消、实际开始后 tracker 占有、写入前取消保留连接、部分写不被控制帧刷出、1013 后过普通帧和 Pong 等实际 echo、保持正常 keepalive。逐项按 `logs/group-final-lib.log` 用例名核对。锁定 PY 的 1012 进程关停和现有 Rust 1001 迁移边界归依赖/协议验收。 |
| S5、S6 / S3、S4 | B-http `d4407e10` 已合入。全量平台和 `main` 测试通过。线程 `EAGAIN`、`EADDRINUSE`、NSS ERANGE 和 holder 精确字节的故障验证见原 SID `B/http/group/logs`，这些是支线报告的证据。D 原生 `config/input.rs` 的 `~user` 64 KiB 仍交 D。 |
| B1 / B3 | 仍是 C/B 合流阻塞。本轮 `group/overlap-final.log` 在真实 Provider 一次发布下，实际旧流 + 新前缀后各一份相同无 UUID 文本，旧 `kinds=["done"]` 时为前零后一。`group/old-only.log` 新增另外一侧实证：旧白名单独有 `text` 已到真实 WS 编码器，重订先提交后文本在两侧都缺。冻结脚本给出失败的 `--expect-once` 以及后继 marker。C 提供发布身份或等价顺序切点，B 接在 `Registry::commit_session_binding`、`Client::forward` 的实例 FIFO，恢复旧流已选、新流独有和已投递交集的正确顺序。 |
| B2 / B4 | 真实合成冷历史 68,162,806 B 经 owner 到 `/get` 和 `/subscribe` 都报 503 `session projection capacity is exhausted`。`group/native_projection-final.log`。生产 owner 的 `live::reserve_snapshot`、projection slots、`http::budget` 和 feed 限额须由 C 清理，最后调用消失后由归属清理 B 残留模块。B 独立 65 MiB 真实 HTTP/WS 重组 + 后继仍通过，`logs/group-final-lib.log`。 |
| B3 / B5 | `group/runtime_tcp-final.log` 的当前交付树在 529 个 HTTP 响应仍锁定时完成 send、Ask/错误 waiter、70 KiB 模拟反馈、interrupt 以及 18 条 `history.jsonl` 记录的复核。529 个响应尾部逐一读取，退出后同数据根重新启动取得实例锁，冷回放两个 Ask settlement。另有实际慢 WS 在 writer `Pending`、初始 ACK 后 12,587,242 B，健康 WS 已收到权威 Aside 结果，原 HTTP 在 2.006s 得 504。由 C `owner/stream.rs::publish_aside` 提供 2s，`owner/operations.rs::aside` 覆盖答案。PY agent `aside.py:333–360` 发布并返回答案，B 继续执行每帧实际写入结算。 |
| B4、S4 / B6、S6 | stock 实测 `group/transport-{py,rust}-stock.log`。150 个合法头 PY 200/Rust 431。425,984 B 字段整块到达存在读分段依赖，Rust 在未补终结 CRLF 时已 431，PY 补终结可进入 200。target 65534/65535/65536 为 PY 200/200/400 对 Rust 200/414/414。17,000 B trailer/extension 改变 Rust 是否进入业务校验。PY 协商 permessage-deflate 且在 16 MiB 非终结帧后的 1 字节续帧声明即作 1009，Rust 补该字节后才 1009。依赖接线应保留 PY URI 边界、消息/单帧计量、真实错误与流控，客户端重组窗口另属客户端。 |
| S4 / S7 | 确认为 D 为主、涉及 B 端口和 C 消费者的真实配置链。`group/retry-stock-final.log` 中锁定 PY `ProviderConfig` 接受 `max_retries=4294967295`、`max_retry_delay=2147483648.0`。Rust 原生 send 已 ACK，但对应 `turn_result` 为配置失败，FakeProvider 实收零次。普通 `max_retries=2` 配合上游 400 只访问一次，原真实错误出现在终态。还实证 Rust 的第 129 条具名 WS 在 B 正常升级后被 D `tools/host/remote.rs::attach_client` 的 128 host 容量以 1011 拒绝，PY 同形连接成功，独立匿名 WS 继续。D 应对具名普通/工具角色、同 ID 唯一与替换、detach、真实失败一起验证。 |

## 可执行交接

- 设置 `D=T/B/join`。从产品根执行 `"$D/probe/group-export.sh" base`、`"$D/probe/group-export.sh" fixed`、`"$D/probe/group-export.sh" old-only`。`group-export.sh` 固定源 Git 对象，只加观测门、合成 HTTP 响应、已存在 WS writer 的观测和定向压力。用 `"$D/isolated.sh" env PYTHONPATH="$PWD/libs/wing-probe:$PWD/libs/wing-sdk" <CPython-3.12.13> -B &lt;script&gt; <binary> [mode]`。所有产物和测试数据落在本步骤 D，锁定依赖离线，PID/user/net/proc 间隔、私有 loopback、临时端口、独立 HOME/WING_HOME/TMPDIR、CARGO_BUILD_JOBS=2，清除编排身份。脚本与参数见冻结 `probe/README.md`。
- B/C 重订，执行 `probe/overlap.py <fixed> --expect-once`。原生 B-only 预期红，当前日志 `group/overlap-positive.log`。`probe/group_old_only.py <old-only>` 给出旧独有 E 丢失反例。若修后在 B 等待旧编码到可交接点，前置门需在等待 ACK 前释放，并在线确认旧独有 E 在新前缀前送达。随后复验两种白名单、换代、只断 HTTP、关停、同名替换和后继事件。
- C 投影，执行 `probe/native_projection.py <fixed>` 复现当前拒绝。C 合流后用同一冷历史经生产 get、首订与历史刷新，连同 65 MiB 大帧重组及后继。Aside 用 `probe/runtime_tcp.py <fixed> r1` 的真实慢端，把当前只在等待阶段由 C 产生的 504 变成权威成功结果验收，并继续验证实际 transport failure、重订、断开与相应实例。
- S7 策略 owner 为 D。`boundary/provider.rs::RetryPolicy::from_config` 的数值读取、`delay_after` 运算和 `RetryNotice` 一起审。`provider/pool.rs::retry_policy` 的缓存/回退、`Transport::prepared` 与 `transport.rs:225–270` 的活动计数/推进、`provider/mod.rs` 的生成租约、`agent/stream.rs:252–276,695–702` 的内容型重试和 notice 都依赖该表示。客户端 `protocol/events.rs` 当前接收 `Option<i64>`，协调域边界保持现有字段形状、失败分类、退避、取消和一条终态。先通过 `probe/group_retry.py` 两个相邻构造的正常首请求，再验证普通 400 终态一次、可重试错误、热更新和关闭期间不越过各消费者契约。D 的 128 具名 host 和实测日志用 `probe/group_transport.py` 对照。D NSS/显式请求、provider 请求/响应、Wake、audit 等其余阈值依对应原生执行链验收。
- 共享执行器继续由总合流和 C/D 协调。实证为真实作业已经提交、生产默认池满时互等，及取消和生命周期外显。C `owner/projection::ProjectionPermit::run`、`owner/stream::copy`，D `config::blocking`、provider 供给/编码和其他阻塞业务共享时，核对哪个执行边界需要解耦。锁定 PY Session HTTP body 和 WS 解码走各自 coroutine 请求路径，列表/cache 的 `asyncio.to_thread`、AnyIO 及 gzip 专用执行器作用域不同。B 的同步 `Registry::publish` 仍经 `event_frames::block_in_place`，真实 D `settings_changed` 是短固定字段发布。此次实证不把短发布误报为全 worker 长同步编码。若合流改变通知或 owner 生命周期，必须把实际错误、排队取消、开始作业所有权、单连接顺序、信号和实例锁一起测试。

## 最终通过结果

- `probe/stable-tests.sh group-final`，库 999/999、入口二进制 4/4、doc 成功，`logs/group-final-{lib,bin,doc}.log`、`logs/group-final-tests.exit`。
- `probe/coverage.sh group-final` 插桩库 999/999，生产 B 库 6450/7110 行（90.72%），`logs/group-final-coverage.log`。`probe/group-main-coverage.sh` 独立入口仪表 4/4，`main.rs` 54/55 行（98.18%），`group/main-coverage.log`。分别排除 test-only 文件、内联 cfg 测试与平台专用测试。
- `cargo build --offline --locked --bin wing-gateway`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`cargo fmt --all --check`、`git diff --check a97bd697..HEAD`、`python3 -B scripts/ci/comment_budget.py` 均通过，日志 `group/final-*`。Manifest 既有三个 unused-dependency 告警。执行树及冻结设施的已跟踪路径干净。
