> 来源 `T/Xhttp/native-dns-56dfbc23/decisions.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# DNS 机制决策

| Rust 路径与计量 | PY 原因和证据 | 处置与对照 |
|---|---|---|
| 直连或本机代理的 `Connector::open → dial`，每个实际解析作业。监听入口 `BindAddress::bind_tracked` 共享。 | 锁定 AnyIO 4.16.0 `connect_tcp` 经活动 uvloop 0.23.0 的 `getaddrinfo` 使用内嵌 libuv 1.52.1 与 libc。它与 20 个 `asyncio` 默认作业独立。 | 数值地址立即构造，具名地址用既有 `platform::blocking::spawn` 在原生线程执行原 `ToSocketAddrs`。修前 512 闸内具名请求只到业务启动，修后闸内直连、HTTP proxy、CONNECT 和 SOCKS5h 均进入真实 libc，额外 Tokio 任务仍在等待。CONNECT 返回测试指定的 403，没有上游 POST。 |
| 系统解析工作已提交、开始或已有结果。 | 已入队 uvloop Future 即使被取消，真实 libc 仍可晚到并丢弃结果；已运行调用物理占工位直至退出。 | Rust 束缚 DNS worker 于现有任务 token。开始前丢弃可回收该项，开始后 libc 正常完成，代际关闭等待物理退出，丢弃响应不会再拨号。公开取消立即 `interrupted`，libc 解闸后见真实 TID 已退出、零已取消请求的上游流。同 SID 后续请求成功。 |
| Native 解析的物理调度和真实系统失败。 | 默认 libuv 4 个线程，其中 DNS 同时 2 个。测试显式 `UV_THREADPOOL_SIZE=6` 时为 6/3。 | 当前锁无等义 libuv 入口，使用现有本地作业而没有额外队列/门槛。三个具名输入同时挂起，PY 有 2 个 libc 入场，Rust 有 3 个。每次具名解析需 OS 作业线程，真实线程创建失败经现有连接错误路径返回。原 Rust 使用 libc `service=null` 并补端口，PY 传实际十进制 service；保留原 Rust 地址对象和错误，实际拨号序列对齐。 |
| 连接时钟与平台初始化关停。 | 解析在原 5 秒 connect 时钟内，通信超时可先于 libc 返回。平台启动在原实例锁后 bind。 | 原时钟、IPv6/IPv4 顺序、后续地址错峰、SOCKS 远端解析、TLS 和连接池沿用。Provider 关停和监听启动中断持有跟踪至 libc 返回，后者不会再 bind。平台启动的其他前置工作在本轮边界外。 |
