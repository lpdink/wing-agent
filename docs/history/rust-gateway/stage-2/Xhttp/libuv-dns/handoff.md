> 来源 `T/Xhttp/libuv-dns/handoff.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp DNS 返修交接

提交 `e27e3c587f6fea8eb802e864c0980f91c120b44e`，父提交 `44562e4b166291e3ea8d2415332e04e8a989cde8`。只改 `platform/mod.rs` 的共享 DNS 入口。具名解析成功提交后，即使等待方提前取消也会实际完成。Provider 和监听继续使用原任务跟踪；取消后解析结果无迟拨。 提交（`commit.txt`） · [机制决策](decisions.md) · [台账](ledger.md)

- **实测取消入队**。锁定 PY 占住两个原生 DNS 工位并观察到真实 Provider 查询入队。Rust 直接在 DNS 线程进入闭包前停住。两端均先 `interrupted`，放闸后 libc 查询确实执行，取消请求零拨号，同 SID 后继恰一次上游。Rust 另核对该 worker TID 退出。两个夹具的物理等待位置有差异。 PY（`logs/final-python-dns-python-queued-cancel/wire.jsonl`） · Rust（`logs/product-dns-queued-cancel/wire.jsonl`）
- **512 Tokio 工位**。独立复跑旧 `lookup_host` 负对照，具名直连、前向代理、CONNECT 和 SOCKS5h 都等到放闸。冻结父版和候选四路均在闸内到达 libc，额外 Tokio 任务保持排队。数字地址闸内成功、零解析。CONNECT 得到夹具的 403，其余成功路径各一次假上游。 原始日志索引（`logs/matrix-summary.jsonl`）
- **保持连接和关停语义**。实际地址顺序 `〔IPv6 地址〕 → 〔IP 地址〕`，原 5 秒超时在 libc 仍被挡住时对客户端可见。Provider 与监听启动关停排空，候选零迟拨。`EAI_NONAME` 和 `EAI_SYSTEM/EACCES` 均失败且零上游；监听对外显示 13，Provider 沿用已有错误投影。 地址（`logs/final-product-dns-order/wire.jsonl`） · 超时（`logs/final-product-dns-timeout/wire.jsonl`） · 关停（`logs/final-product-dns-shutdown/wire.jsonl`） · 监听（`logs/product-dns-bind-shutdown/wire.jsonl`） · errno（`logs/final-product-dns-bind-errno/wire.jsonl`）
- 锁定离线构建、Provider／平台域 **104/104**、普通及严格 Clippy、fmt、diff、注释预算通过。真实代理及 TLS **13/13**。插桩测试 **100/100**，Provider 生产行 **4486/4921（91.16%）**。原始双 jobs 构建命令、隔离 runner 及退出码存档。 构建（`logs/build.log`） · 域测试（`logs/domain-tests.log`） · 严格 Clippy（`logs/clippy-strict.log`） · 格式（`logs/fmt-diff-comment.log`） · TLS（`logs/tls.log`） · 覆盖率（`logs/coverage.log`）

**待决为 libuv 的原生调度。** PY 默认 4 个共享 worker、两路慢 DNS；显式 `UV_THREADPOOL_SIZE=6` 得 6/3。反查共用慢作业，`uv_queue_work` 占共享剩余工位。三路业务时 Rust 默认与显式 6 都观察到 3 路。static libuv 正常控制成功，但池初始化时 `pthread_create → EAGAIN` 使 1.52.1 退出 134，1.53.1 同分支仍调用 `abort()`。保留 Rust 按需 DNS 线程，线程创建失败走原连接错误，继续承受实际 OS 线程余量。共享需要依赖提供可恢复的初始化失败语义。 静态探针（`logs/libuv-init.log`） · PY 反查（`logs/final-python-native-reverse/run.log`） · 对照（`logs/matrix-summary.jsonl`）
