> 来源 `T/Xin/review.md`，原件第 1–44 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xin 入站 HTTP 正确性审查

## 结论

证据根提交 `f1b6e13d10a167fb26391bc8f54c629fb4f13849` 可作为本组取证交付。产品上下游同为 `14ebaec0f1e65fd260a773cb4493f4b67b59de97`，产品工作树干净，提交数和文件差均为零。R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一行为基线 PY 为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。下列 B 阻挡产品对齐验收。S 限定证据能支持的结论及后续接线判据。N 是核对后可收口的事项。 冻结清单（`Xin/fixture/evidence.sha256:1`） · 任务范围（`Xin/r1.md:9`）

## B1 · 产品仍有七类边界差异

生产使用原锁定 Hyper 1.13.0 HTTP/1 builder，只显式关闭读头超时。下面的 Rust 结果均是 R0 和冻结产品的同形实测。解析槽、未完成头部读拒绝及 trailer 和 extension 额度均缺少对应的 PY 限制。`Uri` 保留 PY 普通 origin-form 的 65,535 B 接受及 65,536 B 返回 400。`HeaderMap` 和 `HeaderName` 是当前类型接线的障碍，不能据此批准产品配额。 Rust 入口 · 三方探针对照（`Xin/fixture/README.md:35`）

| 边界 | 路径、实证与待决 |
|---|---|
| 解析槽 | Hyper 用两组 100 槽解析每个请求头块，`httparse::TooManyHeaders` 映射 431，早于 Axum。保护路由尾随真实 Bearer 的 100 / 101 / 150 项在 Rust 为 200 / 431 / 431，PY 全部 200。计数含 Host、Connection 和 Authorization。PY 每请求创建列表并逐项追加。 Hyper 解析槽 · 错误映射 · PY 列表 · PY 实测（`Xin/logs/py-boundary-final.log:1`） · Rust 实测（`Xin/logs/frozen-boundary-final.log:1`） |
| 聚合读缓冲 | Hyper 先尝试解析，仍不完整时按累计缓冲区长度（含起始行）拒绝。417,791 B 前缀等待补齐后返回 200，417,792 B 和单值 425,984 B 的请求均在最后一个 LF 之前返回 431。PY 三条均等待 LF 后返回 200。单字段值由 `HeaderValue` 逐字节保留。PY 正文超过 high-water 时暂停当前 transport 的读，消费后可继续。 Hyper 未完成分支 · PY 正文流控 · PY 实测（`Xin/logs/py-exact.log:5`） · Rust 实测（`Xin/logs/frozen-exact.log:5`） · 字段值直测（`Xin/logs/representation-final.log:5`） |
| `Uri` / `PathAndQuery` | 65,534 / 65,535 / 65,536 B 的完整 origin-form 目标在 PY 为 200 / 200 / 400，在 Rust 为 200 / 414 / 414。Hyper 先检查长度，再构造 `Uri`。`Uri::from_shared` 和 `scan_path_and_query` 都受 65,534 B 上限约束。源代码和直测均说明只调整 Hyper 会留下合法值丢失。PY 的 65,535 B 守卫保护 URL 分段的 `uint16_t` 偏移和长度，异常由 Uvicorn 在入站返回 400。范围限于普通 HTTP 路径，升级分支另有解析。 Hyper 目标 · `Uri` · `PathAndQuery` · PY 守卫 · PY 实测（`Xin/logs/py-exact.log:8`） · Rust 实测（`Xin/logs/frozen-exact.log:8`） · 类型直测（`Xin/logs/representation-final.log:11`） |
| `HeaderName` | Hyper 在记录索引时对 65,536 B 字段名返回 431。其名值偏移为 `usize`，限制来自前置守卫和下游合法 `HeaderName` 构造路径。带 Bearer 的 65,535 / 65,536 B 字段名在 PY 均 200，Rust 为 200 / 431。`httparse` 对两个值分别验证了完整字段名。单删 Hyper 守卫会使字段流到失败的 `HeaderName::from_bytes`，并走 `header_name!` 的 `maybe_panic!` 路径。trailer 下游也使用 `HeaderName`。 前置守卫 · 构造宏 · 类型长度判断 · PY 实测（`Xin/logs/py-boundary-final.log:8`） · Rust 实测（`Xin/logs/frozen-boundary-final.log:8`） · 类型直测（`Xin/logs/representation-final.log:8`） |
| `HeaderMap` | 真实 24,575 / 24,576 / 24,577 / 26,000 个异名头含末尾 Bearer，均小于聚合读门槛，在 PY 全部 200，Rust 均先撞到 100 槽。独立 270,371 B 请求由 `httparse` 完整解析出 24,577 项，`try_reserve(24_577)` 失败，普通追加也在第 24,577 个不同名称失败。索引表上限 32,768，常规负载系数 3/4。仅增长解析槽会先触发 `reserve(headers_len)` 的 `expect`。这个预留按**字段行数**计算，和不同名称数的表示成本有别。去掉预留这一步只能移开前置失败，异名实际写入和 trailer 的 `append` 仍有失败路径。 Hyper 预留 · `HeaderMap::reserve` · 负载系数 · PY 实测（`Xin/logs/py-boundary-final.log:4`） · Rust 实测（`Xin/logs/frozen-boundary-final.log:4`） · 类型直测（`Xin/fixture/representation/tests/representation.rs:4`） |
| trailer 字节、字段数 | 同一 chunked decoder 的两个独立比较。16,383 B trailer 能进入 Settings 校验，16,384 B 和含 17,000 B **值**的 17,013 B trailer 读体失败。短 trailer 99 / 100 项进入校验，101 / 150 项读体失败。PY 全部到 Settings 请求模型校验。Rust 两条出口都是 422，比较了错误正文。字节计数含 trailer 终止 CRLF，字段计数在字段行收尾递增，最终由 `decode_trailers` 建图并产生 `Frame::trailers`。 字节比较 · 字段比较 · Rust 业务错误出口 · PY 实测（`Xin/logs/py-exact.log:11`） · Rust 字节实测（`Xin/logs/frozen-exact.log:11`） · Rust 字段实测（`Xin/logs/frozen-boundary-final.log:10`） |
| 累计 extension | 单请求 decoder 的 `extensions_cnt` 跨 chunk 保留。比较口径排除进入 extension 状态的首个分号和结束 CRLF，计入 `x=`。单段 16,383 B、两段 8,192+8,191 B 在 Rust 到 Settings 校验。单段 16,384 B、17,002 B（17,000 B 值）和 8,192+8,192 B 读体失败。PY 五例均到模型校验。chunk 十六进制、溢出、CRLF 和读流错误有各自的校验路径。 extension 计数 · chunk size 校验 · PY 实测（`Xin/logs/py-exact.log:14`） · Rust 实测（`Xin/logs/frozen-exact.log:14`） |

## S1 · 可分离机制与目前可合入的接线

就产品的锁定依赖及授权范围，未发现能独立合入的入站阈值修复。`max_headers(usize)` 预配两个头解析槽数组，还连到 decoder 的 trailer 字段数。`max_header_size(usize)` 给读头和 trailer 增加有限字节值，聚合缓冲默认拒绝仍在。`max_buf_size(usize)` 同时改读策略和写缓存刷新阈值。成功解析请求头后才进入路由，入站拒绝由 Hyper 直接返回。`HttpSocket` 只看到跨请求、正文、尾部、pipeline 和升级的 TCP 字节流。用它预改写请求会把 framing 交给第二个解析器。仅把 414 改为 400 也无法交付 65,535 B 的完整目标。 公开 builder 参数 · 读写共享入口 · decoder 参数接线 · socket 读入口

最窄的候选是从 **server HTTP/1 入口** 用同一 crate 身份选择原 decoder 去掉累计 extension 拒绝。接点是 `conn.rs` 创建 `Expect` 和普通 `Body` decoder 的两条分支，实际分离点是 `decode.rs::read_extension` 的计数拒绝。已有 CR、裸 LF、size 和 EOF 处理继续走原状态机。该候选与 `http` 三种表示无关，当前缺的是 server 端可调用的依赖接口，再次验收应同时看到两种累积方式和 17,002 B 回到实际校验，以及分段正文、后续独立请求和已有错误/断开测试通过。聚合缓冲同样能在 Hyper 内部单独修。接点是 `Buffered::parse` 的 incomplete 分支和 `poll_read_from_io` 随缓冲容量的预留策略，保持 `WriteBuf::can_buffer` 与慢端可写驱动。trailer 两条额度比较也可分离。字段计数仍用于为语法解析分配实际槽数，解限后还须处理 `HeaderName`/`HeaderMap` 的表示问题。头解析槽可按需要增长，但 release 需结合下游全量表示，避免 panic、数据遗漏和换一处拒绝。以上是读源码得出的接线与回归条件。本组没有修复版运行证据，B 的旧隔离依赖实验只用于排除直接移植。 extension 接点 · 读缓冲预留 · 写缓冲 · trailer 建图 · B 反例（`B/phase2/http/handoff.md:13`）

依赖图上共享替换会进入 Reqwest 和 `wing-api-client`。冻结的正负控精确证明同身份别名能直接传递、拆成两份身份时 `Uri` 和 `OnUpgrade` 直接赋值各报一次 E0308。它未排除只改变上游 server 行为、保持同一 crate 身份与客户端行为的发布接口。只分离 Hyper 即使仍共享 `http`，也要处理 `OnUpgrade` 的 TypeId，现有入口不能凭公开 `upgrade::on` 创建原身份的 pending upgrade。分离 `http` 时按公有 API 转换也无法构造当前类型拒绝的值。依赖接线待决应按两条路线所需范围判断，不能把类型直测当作所有可能依赖方案的反证。 Hyper 反向依赖图（`Xin/logs/hyper-tree.log:1`） · `http` 反向依赖图（`Xin/logs/http-tree.log:1`） · 正负控（`Xin/logs/identity.log:3`） · 升级工厂可见性

## S2 · 区分边界接受、完整交付和升级交接

尾随 Bearer 的 200 验证该凭证抵达真实鉴权，`/api/health?x=…` 的 200 验证路由可达，Settings 的 422 分流验证正文能否交给请求校验。三者从响应上都看不到全部非鉴权字段、完整长 query 或 17,000 B trailer 值。`settings_set` 的 Axum `Bytes` extractor 把收集结果转成正文 bytes，处理器也不检查 trailer。已通过的窄帧测试另行读取短 query、大小写等价的重复头值和 trailer 帧，并用先收到首块再发送尾块的条件验证流式交付。PY 的 `httptools` 在 chunk 收尾回调交出字段，Uvicorn 追加到同一 ASGI scope 的头列表。Rust 按现有接口交独立 trailer 帧。应保留各请求的元数据、正文和凭证归属，继续锁住普通头的鉴权时点。未来变更需实测边界通过之后的完整值和相邻请求，尤其是共用 `HeaderName`/`HeaderMap` 的 trailer 构造。 真实 Rust 鉴权 · 真实 PY 鉴权（`Xin/isolation/python/libs/core/wing/gateway/auth.py:130`） · Settings extractor · Axum `Bytes` · 窄帧测试 · PY trailer 回调 · 本组结果（`Xin/logs/platform-first.log:77`）

普通 WS 的 `websockets` 客户端收到 `connected`。平台测试还用 `tokio-tungstenite` 验证升级和驱动关停，Reqwest boot 测试走真实 HTTP 建会话及重载，Fleet 测试核对握手响应和错误。这些是现有常规客户端的正控。升级预读字节的保全由 Hyper 的 `pending.fulfill(Upgraded::new(io, buf))` 及 `Rewind` 静态核实。本组普通升级探针没有断言已经读进 HTTP 缓冲的首个 WS 帧，也没有在 Fleet 与普通 WS 上验证各超界请求。PY `on_headers_complete` 会在 WS 分支提前返回，不能把本组普通 HTTP 的 65,535 B 行为外推到升级。以后变更 crate identity 或读取方式时，需在入口验证正常升级、预读帧、同一 socket 归属及真实拒绝。 普通 WS 探针（`Xin/fixture/tcp.py:140`） · Rust 升级关停实测 · Reqwest 调用 · Fleet 消费升级对象 · 升级移交 · PY 升级分支 · 平台结果（`Xin/logs/platform-first.log:103`）

## N · 保留的正确性和已有 PY 策略

- Hyper dispatcher 每次构造独立 `Request` 和 body 通道，把 data/trailer 送入该通道。连接读写都到 keep-alive 才切换到下一次交换，server dispatch 等当前 future 结束才接领下一条。移除这些约束会让上一正文和下一消息的读取重叠，或使下一响应抢占前一响应。PY 通过每请求 scope 及 cycle、暂停读和响应完成后的 FIFO 派发维持对应的对象归属。已实测同 TCP `401→200`，有效授权的分段 chunked 请求结束后下一条无权请求仍为 `422（已到校验）→401`。这些作用域是单连接。 Hyper 正文与 trailer · Hyper 请求交接 · 连接状态 · PY 响应后派发 · 本组 pipeline 实测（`Xin/logs/frozen-boundary-final.log:14`）
- `UpgradeOwner` 的锁跨注册和 `take` 保护同一已鉴权请求的唯一 driver 和唯一升级句柄。注册内无挂起区间，完成移交后才由 tracker 跟踪驱动。`JoinSet`/`TaskTracker` 使关停等待已接领的连接、升级 driver 和作业。若去掉等待，实例锁可在已有升级的子工作退出前被释放，另一实例就可能开始使用同一会话目录。PY 在事件循环中把当前 transport 移交给 WS protocol，启动层实例锁保持到 Uvicorn 返回。Rust 的测试在 driver 子任务仍挂起时确认实例锁仍被占用，完成后可重取。两个慢读流同时在途时独立 HTTP 请求完成，断掉一条只回收该流，另一条完整读回。断开的上传不提交，未断开的在关停中仍完成。 升级唯一归属 · 关闭顺序 · PY transport 移交 · PY 实例锁（`Xin/isolation/python/libs/core/wing/gateway/server.py:552`） · 实例锁实测 · 慢读实测 · 上传实测
- 冻结生产以 `BindAddress::bind` 调 `listen(2048)`，与 Uvicorn 的内核 backlog 默认一致。入站 accept 计数仅供指标，随后直接派连接。冻结测试在释放前保持 529 个已开响应与 11 个已进 handler 的控制/发送请求，且独立 health/gzip 已完成。这验证已接收连接跨旧业务额度。5 s idle 仅在响应后的读等待生效，新字节解除定时，正文读写保持活跃。Axum 默认正文限额已关闭，专用测试路由的 16 B 只在测试 Router 局部注册。真实错误证据为坏头 400、占用端口 errno 98、实际 FD 耗尽时 accept errno 24，保留了对外诊断。相邻出站 gzip 的 40 个活动压缩工位在锁定 Starlette 有同用途的专用 limiter，不能用来证明任何入站拒绝有依据。 生产 backlog · Uvicorn 默认 · Rust accept · idle 接线 · 测试路由 · 并发实测（`Xin/logs/platform-first.log:103`） · 系统错误原件（`Xin/logs/os-errors.log:1`） · PY gzip limiter
- 取证范围的一个小缺口是 manifest 封存了矩阵、决策和二进制，但 `*-stderr.log` 的监听就绪与 PY 协议选择信息、`handoff.md` 本身未列入。审查直接核对了现有旁证、固定依赖源码、冻结 Python 路径选择器和实际日志。后续引用本 SHA 时应按 manifest 说明封存范围。 哈希清单（`Xin/fixture/evidence.sha256:1`） · 协议选择日志（`Xin/logs/py-exact-stderr.log:1`） · PY 依赖选择（`Xin/fixture/python_paths.py:6`）

## 审查复核结果

只执行只读静态核验。`git rev-list --parents -1` 确认单根提交，`git diff-tree --root --check`、产品 `git diff --check` 通过，两个工作目录均干净。清单 26 个 SHA-256 全部匹配。另将隔离 PY 的 434 个、R0 的 1,473 个归档文件或符号链接逐一对照各自 `git archive`，均匹配。两份 Rust 的 exact 输出和两份 boundary 输出逐字节一致。由 LCOV 在首处 `#[cfg(test)]` 前独立复算生产 `platform/http.rs` 行覆盖 189/207（91.30%）。本组日志记录两个 locked build、123 项平台、4 项入口、4 项表示直测、fmt、Clippy、diff、注释预算及实际 errno 均通过。本次没有重跑服务器、构建或测试。最终待决为可保持同一类型与现有客户端、且能独立控制服务器入站语义的依赖接线，以及共享表示边界的完整交付。 构建原件（`Xin/logs/build.log:1`） · R0 构建原件（`Xin/logs/r0-build.log:1`） · 平台测试（`Xin/logs/platform-first.log:203`） · 入口测试（`Xin/logs/main-tests.log:5`） · 表示直测（`Xin/logs/representation-final.log:18`） · 静态门禁（`Xin/logs/quick-gates.log:1`） · 覆盖原件（`Xin/logs/coverage-http.lcov:1`）
