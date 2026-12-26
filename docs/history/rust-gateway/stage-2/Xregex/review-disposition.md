> 来源 `T/Xregex/review-disposition.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xregex 审查处置

唯一审查对象为 `aabed461cb6cd87d7f162989e800874606799afb`。审后追加 `8353c2e1`，按派发要求收口。 [审查原文](review.md) · [派发与收口](ledger.md)

| 项 | 实现处置 | 实证 |
|---|---|---|
| B1 | 对已确认为 Python 非法的转义、重复后缀和量词报工具错误，停止继续求值。保留先命中合法规则的短路。复验 Python 的 4,300 位十进制默认转换限制与 MAXREPEAT | 原 R0 / D 对 `\q` 或 `a**` 后有匹配项时执行。最终 Rust 与 PY 返回错误。反序成功。合法 4,300 位命中，4,301 位报错。`verified/wire-*.log` |
| B2 | 锁定 PY 网关正常 Bash 入口的 490 层支持范围及 491 层递归失败，用真实工作栈变化取代 Rust 250 层 AST 代理门槛 | 捕获、非捕获、选择、重复、区间、Unicode 字符类、普通／类内转义和旗标等形状。最终四端矩阵含 300、480、490 层正例及 491、600 层错误。`logs/depth-gateway-py.log`、`logs/depth-extra-gateway-py.log`、`verified/wire-*.log` |
| B3 | 锁定编译器解析后按当前命令消耗语义变换重复子树再建 NFA。无条件与有位置要求的零宽补足分别处理，去掉无法到达的展开 | 原 500,000 次、2,147,483,648 次、4,294,967,294 上界、相近反例及零宽条件。保留实际资源与索引错误。狭域差分 145,800 项。`verified/projection.log`、`verified/wire-*.log` |
| S1 | 已支持局部 i/m/s 旗标按 Python 等价归一，重复声明无硬错误 | `^printf (?ii:yes)$` 对大小写变体命中，负例进正常 Ask。`verified/wire-*.log` |
| S2 | 用 Python 标准库解析 Cargo JSON，覆盖脚本完成采集与阈值检查 | `verified/coverage.log` 与该文件所列插桩原目录 |
| N1 | ReadImage 原 16 图断言原样保留，存储队列错误交跨域集成 | `verified/tools.log`，相同故障见 D/tools/group-fixes.md |
