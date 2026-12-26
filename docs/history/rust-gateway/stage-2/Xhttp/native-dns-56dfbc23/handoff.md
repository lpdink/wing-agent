> 来源 `T/Xhttp/native-dns-56dfbc23/handoff.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp DNS 最小续修交付

交付 `011d0486e86fad0c5b9be2613fd4554b2e8b5c2d`，父提交 `56dfbc23658b592ccac09e25be1c9026b48a78b3`。Provider（直连及代理首跳）和平台监听共享原生系统解析入口。数值 IP 直通，具名地址在已有平台原生作业入口执行原 `ToSocketAddrs`。Provider 请求和平台启动分别用已有任务跟踪关系排空正在运行的解析。产品依赖锁、原生解析地址顺序、原连接期限、池、TLS、代理鉴权和远端名称语义均保持。 [决策](decisions.md) · 日志索引（`logs/matrix-summary.jsonl`）

## 证据

- 重跑 D 的同输入反例，修前 512 个 Tokio `spawn_blocking` 工位占用时，直连、HTTP 前向、CONNECT 和 SOCKS5h 的具名首跳等放闸后才进入 libc。修后四条在闸内完成解析，额外 Tokio 任务仍等待。直连、HTTP 前向、SOCKS5h 各恰一次上游 POST，CONNECT 正确暴露夹具 403。数值地址修前/修后都在闸内完成且无名称解析。锁定 PY 在其默认执行器 20 项全占时也继续解析。真机闸前后（`logs/matrix-summary.jsonl`）
- 12 个候选 DNS 情景通过。含 `EAI_NONAME`、实际地址顺序、原 5 s 连接超时、取消先可见而后物理释放、同 SID 后继请求、Provider 和启动关停。额外的取消复跑验证了系统解析线程 TID 在完成后离开 `/proc`，原取消请求零上游。公共代理/TLS 13 项通过。线程退出（`logs/candidate-dns-cancel-reap/wire.jsonl`） · TLS（`logs/tls.log`）
- 锁定构建、Provider/平台域 **97/97**、原生作业 **4/4**、fmt、Clippy、diff 和注释预算通过。Provider 生产行 **4495/4919（91.38%）**。严格 `-D warnings` 仍遇上游 `session/http/budget.rs` 内的既有 dead code，该文件与父提交一致。域测试（`logs/domain-tests.log`） · 严格 Clippy（`logs/clippy-strict.log`） · 覆盖（`logs/coverage.log`）

## 调度边界

锁定 PY 的 `asyncio` 默认池和 libuv 原生池独立。原生默认总 4、DNS 同时 2，测试进程显式 6 时为 6/3。三个并发 DNS 控制输入下，候选确实有 3 个系统入口，可见其物理调度与 PY 的 2 个不同。候选复用现有原生线程执行，没有引入 libuv/额外部署接口、等待配额或重试。需要 OS 线程余量，创建失败仍暴露真实错误。Rust 在 native 作业尚未取得闭包前可回收，已启动的系统调用必须真实完成。PY 的已提交队列允许晚到解析。`getaddrinfo` 的 service 参数以及 PY 退出时是否等晚到回合也仍有差异。正式网关的监听和 Provider 路径已验证排空。 PY 实装（`logs/python-native/run.log`） · 物理并发（`logs/candidate-dns-concurrency/wire.jsonl`）

复验使用 `facility/run-dns` 的隔离挂载、PID/网络命名空间和系统 libc 观察闸。`pre-observed` 和 `post-observed` 是本组归档，观察端口仅在测试产物中。`PROBE_PY_ROOT` 指向本组锁定 Python 只读副本。各运行的完整命令、原始 WS/HTTP、SHA 和退出码在各自日志子目录。没有执行大规模容量跑次。R0 原件保留。[台账](ledger.md)
