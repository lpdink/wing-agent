> 来源 `T/global/disposition.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# 全局唯一双审处置

冻结版 `44562e4b166291e3ea8d2415332e04e8a989cde8`，首个正式受验 SHA `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。两份独立报告在本目录。事实与推断冲突时按实际交错裁决。

| 项 | 审后裁决 | 证据 |
|---|---|---|
| 正 B1、S5，架 S1 | 重订切点保持终态，取消可恢复旧流，按物理连接对已获资格的普通事件排序。未认领 codec 结果持跟踪至析构 | [B 受控交错](../B/global-disposition.md) |
| 架 B3 | 源码复核发现仅让出执行权受首帧条件影响，工具出队每帧触发。冻结与返修均在 240 个小帧中的第一帧后见工具，无需改优先级 | [B 案例](../B/global-disposition.md) |
| 正 S1、S6 | 冷读线程物理退出，保留真实 OS 错误。普通输入在预检后先发 delivered，EIO 时无入箱和 Provider，保留 503 对 500 差异 | [C 证据](../C/global-disposition.md) |
| 架 B2 | 同步设置操作退出 Tokio 队列。对属于锁定 CPython 默认执行器的成员按同一个运行时的实际 CPU 公式共享；不得扩大到其他资源。真实 SQL 20 持有、仅放 1 的混合交错、周期恢复与取消 | [D 实证](../D/global-disposition.md) |
| 正 S2、架 S3 | Fleet 101 退役、1.0 不复用、半关闭和折行、握手环境与原生配置已修。保留公开半关闭与 httpcore 实测分歧和响应类型边界 | [D 证据](../D/global-disposition.md) |
| 正 S3、架 B1 | 未解决。入站 Hyper 默认解析拒绝与 http 对象表示分开登记。已核锁定和新发布 API，后者仍无动态解码开关，修改共享客户端依赖、整体更换传输栈或抬阈值均不符合用户条件 | [分层原件](../Xin/final-c512/decisions.md) |
| 正 S4、架 S2 | 解析提交后的取消仍在 libc 执行，无迟拨。原生运行时共享并发尚有差异，验证候选 libuv 在建线程失败时终止进程，保留可返回的系统错误 | [DNS](../Xhttp/global-disposition.md) |
| 架 S4 | 通用 aux 取消自创 1000 层拒绝，坏形与恢复证明保留。9988 层标题冷暖仍有栈余量差异 | [Xdeep](../Xdeep/global-disposition.md) |
| 组合 Dream | 六回合后 1011 复现，修正终态准入回执丢弃。故障分支仍暴露真实 1011 | [真实七次请求](../B/dream/join/handoff.md) |
