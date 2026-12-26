> 来源 `T/Xhttp/libuv-dns/ledger.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp 全局审查返修台账

- 从 `011d0486` 快进到 `44562e4b166291e3ea8d2415332e04e8a989cde8`，按架构 S2、正确性 S4 检查锁定 PY 源码、真实 uvloop 和 Rust 共享入口。快进记录（`../libuv-fast-forward.log`） · 运行时源码审计（`logs/native-source-audit.log`）
- 编译所发布绑定包自带的 libuv 1.52.1 静态归档，先运行成功控制，再向首次启动 pool 注入真实错误形状 `pthread_create → EAGAIN(11)`。提交函数直接终止进程，退出 134。查阅了 1.53.1 的同一实现。保留独立探针源码与构建输出。C 探针（`facility/libuv-init.c`） · 故障记录（`logs/libuv-init.log`）
- DNS 返修提交 `e27e3c587f6fea8eb802e864c0980f91c120b44e`，工作树干净。单文件接线提交后执行后续黑盒。R0 原件逐项验 SHA，观测副本及新结果均位于本组目录。冻结提交（`commit.txt`） · 工作树（`logs/final-tree.log`） · R0 原件校验（`logs/r0-reference-check.log`）
- Provider `EAI_SYSTEM` 首次探针误将 PY 的 errno 文本当成 Rust 的公开契约。保留首轮红例。后续分别断言 PY `Permission denied`、Rust Provider 既有通用连接错误、Rust 监听报 `os error 13`，均通过。首轮（`logs/product-dns-errno/run.log`） · Provider 复验（`logs/final-product-dns-errno/wire.jsonl`） · 监听复验（`logs/final-product-dns-bind-errno/wire.jsonl`）
- 三端门控、域测试、构建和代理/TLS 档案均随交接索引。矩阵（`logs/matrix-summary.jsonl`） · [交接](handoff.md)
