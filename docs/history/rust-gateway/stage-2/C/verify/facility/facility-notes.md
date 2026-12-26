> 来源 `T/C/verify/facility/README.md`，原件第 1–30 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C 组独立 Gateway 验收设施

设施运行真实 `wing-gateway` 和一个 loopback OpenAI SSE Provider。测试通过公开 HTTP 和 WS 操作。故障注入只针对本次新建会话根下指定 SID 的 `history.jsonl`，通过预加载库在实际文件打开、读取、目录移动或同步调用处通知 Unix socket。归档竞态另外记录网关接收 TCP 正文的时刻。执行环境需要 Linux x86-64、可用的用户/PID/网络/挂载命名空间、`ip`、`addr2line`、C 编译器，以及安装了 aiohttp 的 Python 3.11 或更高版本。本轮使用 Python 3.13.13 和 aiohttp 3.14.1。依赖和生产二进制在命名空间外定位，测试只使用测试副本环境和本地回环网络。

```text
cd 〔本地路径〕
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 \
  CARGO_BUILD_JOBS=2 cargo build --locked --bin wing-gateway
step=T/C/verify
"$step/facility/run.sh" r0 "$PWD/target/debug/wing-gateway" "$step/evidence/r0-replay"
```

收到合并 SHA 并快进后，用同一个构建命令和下面的候选入口。每次取一个新的输出目录。可追加案例 ID 运行单一案例。

```text
"$step/facility/run.sh" parity "$PWD/target/debug/wing-gateway" "$step/evidence/r1-replay"
```

| 案例 | R0 实测模式 | 候选准入模式 |
|---|---|---|
| C-V01 | 首轮悬停时入队 64 条，另 8 条精确 503。同一 ID 两个并发请求只接受一条。完成 65 条输入 | 首轮仍悬停时入队 72 条。相同重复约束。完成 73 条输入 |
| C-V02A | 4 个被逐出的 SID 卡在文件打开处，后 2 个精确 503。暖 SID 独立完成 | 6 个冷 SID 全在文件打开处到达闸口。暖 SID 先完成，再逐个放行冷 SID 并逐个验证持久化 |
| C-V02B | 4 个 owner 持有期间，把前 2 个推进到实际扫描读闸。暖 SID 独立完成，4 个冷 SID 最终保留前缀并继续业务 | 6 个冷 SID 全到实际扫描读闸，暖 SID 在放闸前完成。逐个放行并继续业务 |
| C-V03 | 两种模式均先退订再验证忙态拒绝。中断持久化、旧 Provider 在放闸前已断连，后继完整结束。真正 rename 期间发起同 SID 发送，验证归档字节、恢复与两次发送拒绝 |
| C-V04 | 两种模式均在 `done` 的历史同步注入 EIO，双 WS 核验错误结果、500 和 `done`，核对失败同步时实际字节、精确回滚前缀及健康后继 |
| C-V05 | 两种模式均在 Provider 未释放且有积压时关闭，核验 HTTP 回执、WS 关闭、落盘、积压丢弃记录、服务清理和进程退出 |

出站 `delivered`、`user_message_accepted`、`user_message_committed` 与完整历史按 ID 和内容对账。读取 ACK 时直接校验相应物理记录。卡住首批真实同步调用时还核验 ACK 尚未发布、暖 SID 已完成，此后对账排队帧和重订快照的积压正文。助手帧、Provider 输出、物理记录和完整 UUID 父链逐组核对，冷恢复还核对带旧用户与助手的 Provider 上下文。扫描日志记录系统调用、起始偏移和实际记录游标的符号化栈。两个阈值用小请求与小历史分别触发，可以越过原门槛而不依赖更大帧或更大解析预算。

输出 `wire.jsonl` 记录 HTTP、WS、Provider、闸门和所有断言结果，`gateway.log` 记录进程输出，`sessions/` 保留物理历史。每个对照超时均为一次性失败，夹具依靠实际事件推进。成功和预期失败均分别记录进程退出和 PID 命名空间回收结果。
