> 来源 `T/Xregex/handoff.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xregex 交付

`refactor/rp-Xregex` 最终提交为 **`8353c2e13acf527186940a087dd1ed339e169b5d`**。基于 D `c8d85cc0ded818ab77f460deb45829c722764291`，包含首次提交 `aabed461cb6cd87d7f162989e800874606799afb` 和审后追加提交。产品只动 gateway Cargo 依赖边、Bash 权限正则和对应测试。三个依赖均使用既有锁定版本。 最终文件清单（`verified/product-paths.log`） · [台账](ledger.md)

- 去除应用 256 KiB 和依赖 10 MiB NFA 限制。按当前命令能消耗的字节做等价重复归一化，保留空匹配与零宽断言条件。解开 Rust 250 层 AST 深度门槛，保留锁定 PY 网关实测的默认递归失败边界。已确认的非法规则结束当前工具调用，按配置顺序保留先命中的规则。 [机制与依据](decisions.md)
- 同一套 38 例在 PY、R0、D、最终 Rust 的独立真实 HTTP/WS 网关运行。PY 与最终 Rust 的首个权限相关事件和工具成功结果逐例一致。验证原 500,000 次模式、2,147,483,648 次和 4,294,967,294 上界、490／491 层、4,300／4,301 位、非法规则顺序、普通及复杂回归，同时核对输出、历史、Ask 和事件次序。另对零宽、可空、UTF-8 与计数做 145,800 次精确布尔差分。 四端汇总（`verified/parity.log`） · 真实 Rust 回包（`verified/wire-r1.log`） · 精确差分（`verified/projection.log`）
- `cargo build --locked`、Bash 测试 30/30、fmt、Clippy `-D warnings`、diff 和注释预算通过。工具域 177 过、1 败，插桩相同。工具域生产行 5,667/5,964（95.02%），Bash 实现两文件合计 736/773（95.21%）。独立重建的 D 副本也在同一 ReadImage 用例报 `storage queue is full`，保留 16 图断言。 门禁（`verified/check-driver.log`） · 域单测（`verified/tools.log`） · 覆盖（`verified/coverage.log`） · D 独立复现（`verified/baseline-d-read-image.log`）
- 唯一直接 〔执行身份〕 Reviewer 已整支静息，三项 B、两项 S 已处置并实测。保留常规 Ask、取消、配置快照、阻塞工作跟踪和真正进程失败的行为。 [冻结审查](review.md) · [逐项处置](review-disposition.md)

待跨域集成的是 ReadImage 所在存储接线与最终合并验收。Python 递归和十进制转换边界以锁定解释器及真实 Bash 路径为准，改变解释器或入口后应重验。Rust 仍沿用既有已验证的 Python 正则语法子集。复杂可达的正则仍受 Thompson 的实际内存和状态索引表示约束，真实编译错误继续可见。本轮公开回归在 Linux 完成。

复现入口为本目录 `check-verified.sh`、`coverage.sh`、`run.sh {py,r0,d,r1}` 和 `projection-run.sh`。覆盖导出保留了旧存储失败的退出码。`verified/gateway-sha256.log` 绑定实测二进制。所有测试网关使用独立的 PID、网络、HOME、WING_HOME 和会话根。 二进制摘要（`verified/gateway-sha256.log`） · 公开校验源码（`wire.py`）
