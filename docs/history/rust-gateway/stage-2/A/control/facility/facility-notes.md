> 来源 `T/A/control/facility/README.md`，原件第 1–25 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 受控并发对照

使用 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 检出树的 `wing_probe` 和锁定依赖，对各真实 `wing-gateway` 二进制发相同的公开 HTTP/WS 输入。每次启动使用独立回环网络、PID 命名空间、HOME、会话目录和 Provider。目录必须新建。`run.sh` 清除编排身份，返回该次运行的退出码，并留存 `exit.status`。

```text
P=/absolute/path/to/isolated-py-tree
R=/absolute/path/to/isolated-rust-tree
./run.sh "$P" "$P/.venv/bin/wing-gateway" /absolute/new/py-control control --python-baseline
./run.sh "$P" "$R/target/debug/wing-gateway" /absolute/new/rust-control control
./run.sh "$P" "$P/.venv/bin/wing-gateway" /absolute/new/py-probes probes
./run.sh "$P" "$R/target/debug/wing-gateway" /absolute/new/rust-probes probes
```

`--python-baseline` 仅为冷开选择 Python 的单事件循环判据。Rust 默认要求第五条在前四条持有文件打开闸时进入实际打开调用，可在第五条独立收口之后再放开前四条。`--case NAME` 可选一个或多个场景。`probes` 从 PY 树原样运行 `probes.txt` 列出的节点，保留场景自己显式声明的配置与断言。

- `slow-history` 使用真正上游响应生成四段独立历史。各 GET 通过响应头和 Linux `/proc/net/tcp` 的 `timer_active=04` 加未发送队列证明接收窗口关闭。第五个独立 SID 的读必须在四条仍受阻时完成。对一条慢连接发 TCP RST，并在其余三条继续受阻时检查独立读入口。放读后三条核对全量正文。
- `cold-open` 用实际公开请求形成持久历史，重启后恢复五个独立 SID。测试专用 `LD_PRELOAD` 只拦独占根里指定历史的一次正常打开，在 FIFO 收到释放后原参数转发 libc。标记文件记录线程与路径。每条已恢复会话对账 HTTP 历史，五条物理历史逐字节比较。
- `aside-same` 和 `aside-global` 分别尝试 9 个同 SID 和 65 个跨 SID 请求。假 Provider 的首个正文帧到达前明确发信号，所有先进入者的正文都在结束前保持关闭。核对请求计数、正文、同 SID 的 WS Started/Done、重复请求 ID 的 400、物理历史与 metadata。
- `ws-257` 打开 257 条匿名 WS。`ws-named-129` 打开 129 条声明 ID 的 WS，覆盖具名连接进入 ToolHost 登记的分支。保留先打开的客户端，在边界连接上检查业务 ACK、提交、响应、终态以及公开和物理历史。记录 HTTP 握手拒绝与 101 后首帧前关闭两类结果。
- `archive-race` 在主回合上游首正文被卡住且没有订阅者时尝试归档。然后订阅、放闸、对账终态和历史，解除订阅、执行归档，再验证禁止追加和归档原字节。
- `large-wake` 使用两条已注册 done Wake 的独立源。源都完成并写入正文，大源发出超过 9 MiB 的完整结果，小源提供同网关的正对照。记录 target 的实际调用、消息和结算，核对 `/api/wake/list?all=true` 的持久结果及 `fire_count`。

`summary.json` 的 `pass` 表示本场景合同通过，`divergence` 表示观察到的结果偏离合同，`invalid-or-failed` 保留设施或业务断言的原栈。后两者都令进程退出 1。每场景的 `wire.jsonl` 带单调时钟，记录接口、状态、错误正文、因果闸和数据对账。`provider-requests.json` 只含本次合成输入与假密钥。大正文的线上记录保留长度和摘要，合成原文及实际磁盘历史仍可重算。原 Probe 的 JUnit、产物与网关日志完整留存。没有容量矩阵。

设施审查后还加入两个入口。`slow-history-same` 在同一 SID 保持两条慢历史 GET，再验证第三条能读取完整大历史。`aside-cancel` 同时扣住两个 SID 的 Aside，取消其中一个并核对另一项继续收口。WS 场景逐连接记录独特 Pong，具名边界另跑工具注册、真实调用和定向断开注销。Wake 以两个目标各自的持久终态为观察边界，并在重启后核对计数、来源、摘要和历史。`probes` 在运行后逐条核验报告列出的原始产物。纯 HTTP 的 Wake 重启场景允许零条 WS 帧，HTTP 原件和网关日志仍必须存在。
