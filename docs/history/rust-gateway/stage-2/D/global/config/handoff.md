> 来源 `T/D/global/config/handoff.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/config 全局审后交接

取 `logs/product.sha` 第一行，直接父 `44562e4b166291e3ea8d2415332e04e8a989cde8`；验证库 `logs/verification.sha`。改动集中在普通 Fleet socket 的上传至读头交接、101 代际退役、HTTP/1.0 回收、折行和满表 CL，以及同域回归。不改 WS 独占路径、B 入站、C 或 Cargo。[逐编号处置](global-disposition.md) · [台账及首败](ledger.md)

- 普通意外 101 变成同代退役，旧代和其他 target 继续有自己的连接生命周期。正常 103、合法 WS 和普通 CONNECT 由独立用例观察。
- 内核写半关闭有可读侧时读取同一个交换的真实 409，异常 socket 必退。全断保留 502。保留写入及读取的诊断。锁定 PY 默认 AnyIO/uvloop 网关在这个具体注入仍 502；独立锁定 HTTPcore 保留读侧后同样实际读到 409。
- HTTP/1.0 即使上游明确 `Connection: keep-alive` 也退出物理连接。1.1 复用及 `close` 的 TCP 身份与 PY 相同。旧式合法折行保留行内部 SP/HTAB，NUL 依旧使该 target 退役。
- 待决边界为 65,536 B 名称、满异名索引和跨不同字段名的完整原始顺序；当前公共 `HeaderMap` 无跨名线序，`try_append` 满表还会在找键前预留。成功普通 CONNECT 的 PY 空 200 与既有 Rust 502 单独记录。架 S3 的本地 WS 握手另属专人。组合树需全包与生产覆盖。

锁定门禁命令见 `final-gates/*.command`、原始输出见 `final-gates/*.log`。验证仓 README（`verification/README.md`） 有真实 EPIPE、四档阶段、上游 TCP 身份、原回归和隔离命令；每个 `verified/` 和 `regression/` 子目录也记录实际入口。

最终提交 `3a90a53c6a0081ac206b7368aed44e9813553ed5`，验证设施 `a0c8c2b28e4c328f72fd77b6fd5ccb8db8879d51`。配置域 109 项与所需锁定门禁通过，四端普通上游 60 个现场和保留回归 51 个现场均退出 0。产物 digest（`logs/binaries.sha256`） · 实际矩阵（`logs/matrix.tsv`） · 配置日志（`final-gates/config-test.log`）
