> 来源 `T/C/join/global-disposition.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C/join · 全局退修处置

## 正 S1 · 存储工作实际完成后物理退场

**已修，交付 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`，父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。** `storage/executor.rs::Blocking::{start,drain,shutdown}` 的 worker 在状态锁下立即接手已有异常 cleanup，或撤销接管资格并退出。tracker 单独判定关停等待范围。线程创建失败和最后可接管 worker 的退出共享一个状态锁，因而不会把 cleanup 留给正退场的 tracker。正常独立作业仍可同时进原生工作，已接纳 cleanup、取消、waiter drop、panic、真实创建失败和 shutdown/cutback 继续可见。[源码判据、原子点及文档](global-s1/mechanism.md) · 提交和范围（`global-s1/product-commit.log`）

- PY `39694111` 的原生文件开在主 TID，冷读挂起时就绪的健康与其它冷读等事件循环。默认池成员按实际 `to_thread` 入口举证。R0 `a97bd697` 冷读四个 Tokio TID，第五个及独立冷 SID 触发已有 owner 503。冻结版六个存储 TID 处理完毕均仍在同一活网关，交付相同六个 TID 全退且健康、正文和盘字节正确。源码和四端采用各自锁定实现。同输入 TID 与副本（`global-s1/public-summary.json`） · [原始输入与执行命令](global-s1/verification.md)
- 下一无 body 状态查询在真实 `RLIMIT_NPROC=0` 遇 `Blocking::start` 创建失败，见 pthread errno 11、HTTP 503 同错和恢复原限后的独立请求 200。冻结/R0 比较中无 body 请求可复用已在池内的线程。测试用实际 OS 创建失败确定性覆盖最后工作者退出前能接管、退出后拒绝两个分支。真实栈（`global-s1/logs/final-spawn-symbols.log`） · 受控回归（`global-s1/runs/storage-nvme/stdout.log`）
- 原盘存储 146 项及 Owner 五冷开、满默认 Tokio 512 定向，锁定 build、fmt、注释、diff 和严格 Clippy 通过。原 300/600 对归档读写在 18.841/18.710 秒结束，30 秒期限与所有断言保留。工作树干净、相关进程全部退出。[复验](global-s1/verification.md) · 静息（`global-s1/logs/process-cleanup.log`）

原生线程更频繁创建，实际内核拒绝不隐藏。整个进程的其它组件依然有各自所有者和池。全局架 B2 共享默认执行器、架 S4 深 aux、正 S6 metadata 送达 ACK、WS 与其余全局测试按独立分工处理。重负载与合流终验待对应验收。
