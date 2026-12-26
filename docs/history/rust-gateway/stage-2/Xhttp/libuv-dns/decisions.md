> 来源 `T/Xhttp/libuv-dns/decisions.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# S2/S4 DNS 逐项机制

| 位置、对象及生命周期 | 锁定 PY 路径与反例 | 处置、验收及待决 |
|---|---|---|
| `platform::resolve_host`，每个已提交具名查询持有跟踪令牌直至工作结束。Provider 直连及代理首跳、平台监听共用。 | HTTPcore → AnyIO → uvloop 0.23.0 → 内嵌 libuv 1.52.1 `uv_getaddrinfo`。实际提交后取消 Future，队列仍进入 libc，结果丢弃。 | 具名查询使用 `std::thread::Builder::spawn` 将输入和令牌直接移交 DNS 线程。oneshot 只返回结果，等待方取消不再回收线程尚未读取的输入。实际 Rust 启动门和 PY 双 DNS 工位门均确认先 `interrupted`、后 libc、零原请求拨号、同 SID 后继一次上游。Rust 线程真退出。共用 `platform::blocking` 的交接仍由 B 处理。 |
| libuv 全局原生池与 `UV_THREADPOOL_SIZE`，跨 libuv loop 同一池，slow I/O 与其他工作类型并存。 | uvloop 直接发起 `uv_getaddrinfo`/`uv_getnameinfo`；锁定网关源码未找到生产侧主动反查调用。双正查挂起时，真实反查须等其中一个释放。探针另用 `uv_queue_work` 占满余下工位，验证真实共享。libuv 自身有 `uv_fs_*`（fast I/O）等成员，锁定 uvloop 源码未发现对应调用。Memory SQLite、Usage、列表及文件路径的 Python 执行器/同步工作分别见源码和既有 D/C 取证。 | 原生调度仍待决。三路数据为 PY 默认 2、显式 6 时 3，Rust 两种环境均 3。静态构建验证 libuv 1.52.1 在启动池时遇 `pthread_create` 的 EAGAIN 直接 SIGABRT；1.53.1 源码仍如此，调用者拿不到正常连接错误。发布的绑定以 `skip-pkg-config` 可用包内源码静态编译，常规构建还需要 libclang 生成绑定。现有成熟接口无法在本进程内保留这条真实系统失败语义，因此保留 OS 原生作业和原 `ToSocketAddrs`，本轮 Cargo.lock 与客户端依赖闭包一致。 |
| `dial` 原 connect 时钟、物理地址顺序及真正的系统错误；数字地址直接组成 SocketAddr。 | 实测同一混合地址样本的拨号顺序一致。PY 传十进制 service，Rust std 传 null 后补端口。`EAI_SYSTEM/EACCES` 在 PY 公开为 `Permission denied`。 | Rust 连接时钟约 5.19 s 在 libc 退出前触发。数字目标在 512 闸内完成且零 DNS。具名路径修前等待闸，父版/候选均在闸内进入，CONNECT 采用 fixture 403。`EAI_NONAME`、`EAI_SYSTEM/EACCES` 均零上游。Rust 监听保留 errno 13，Provider 使用既有公开通用错误。本轮拨号与时钟的代码无差异。 |
| 中断、关停和工作跟踪。 | 复验 PY 常规关停等在途请求收尾并发出一次已活跃调用，历史样本另有 SIGTERM 先退出。 | Rust 已取消查询保留物理跟踪至完成，迟结果不会拨号。Provider 关停零迟发，启动期 SIGTERM 等监听查询退出后正常结束。取消回归另外查 `/proc` 的 TID 退出与网关仍存活。 |

锁定 PY 源码摘录与 libuv 源码位点（`logs/native-source-audit.log`） · 默认共享（`logs/python-native/run.log`） · 显式 6（`logs/python-native-six/run.log`） · 反查 SLOW_IO（`logs/final-python-native-reverse/run.log`） · 取消 PY（`logs/final-python-dns-python-queued-cancel/wire.jsonl`） · 取消 Rust（`logs/product-dns-queued-cancel/wire.jsonl`） · 静态依赖故障（`logs/libuv-init.log`） · 矩阵（`logs/matrix-summary.jsonl`）
