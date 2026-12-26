> 来源 `T/D/round5/config/ledger.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# config/Fleet 第五批台账

| 原 SID | 写区 | 入场 SHA | 产品 SHA | 最终设施 |
|---|---|---|---|---|
| `〔会话标识〕` | `W/rp-D-config` 的 `crates/wing-gateway/src/config/fleet/` 与 `T/D/round5/config` | `b903071aa789558e7da4205fe176a073fe834d96` | `44562e4b166291e3ea8d2415332e04e8a989cde8` | `05567bb748c7b5145ddc3cfe542c7192654ada44` |

- 既有唯一审查继续收尾。已读 mission、决策、AGENTS、A 交接、Xin 的第 04–06 和原重复线报、D 第三批交接与原始样本。未重派或复审。
- 入场树按精确 Git archive 在本轮材料独立编译。R0 ELF 从已绑定档案复制，PY 使用锁定归档。通过私有网络与 PID 重新跑四档现场，探针新建独占 HOME、WING_HOME 和会话路径。`logs/binaries.sha256`、`logs/product.sha`、`logs/verification.sha`，每案另留命令、ELF、实际设施。验证库 `e91a567abfc9abd429b2a4ad695fba1661dc90767` 冻结四档核心矩阵，最终 commit 补了名称表示端点、CONNECT 和合流深配置断言。旧实体一律只读。
- 首轮 `logs/check.log` 保留 Content-Length 借用与重插编译错误，转成拥有字段值后重新构建。`{r0,baseline,fixed}-head-name-repr` 首轮所设 32,769 B 名称接受，独立正负继续明确实际 65,535/65,536 B 边界。`logs/review-fixed.log` 首轮 Fleet 断言均抵达，旧设施依赖早期深配置拒绝预期而失败；按已合入 Xvalues 的事实增加显式 `--deep-config`，保存原 135 层与 alias 断言，最终 `logs/review-final.log` 通过。
- Cargo `--locked --jobs 2`，相关 config 域及全包运行在隔离网络/PID/mount 的短 `〔本地路径〕`；挂载后用 `setpriv --bounding-set=-dac_override,-dac_read_search` 使真实 EACCES 测试成立。构建、106 项 config 域、严格 Clippy、fmt、diff、注释预算与提交钩子通过。Clippy 有既有四项 manifest 未使用依赖告警。相关 `logs/{build,config-test,clippy,fmt,diff,comments,commit}.log`。
- 最终全包退出 0。库 1199 通过、5 忽略，入口 4 通过，doc 无用例。详见 `logs/full.log`，执行环境为私有短路径 Unix socket 和移除 DAC 越权能力的测试 namespace。业务测试与旧 fixture 首败原件均保留。
- 独立 archive 用锁定 `cargo rustc --jobs 2 --lib --profile test -- -C instrument-coverage` 构建，只插桩 gateway crate。隔离重复 106 项 config 测试均通过。按 `llvm-cov` 生产映射行复算，排除测试文件、inline 测试和两个专用 helper，Fleet 为 2548/2836（89.84%）；本次两个有映射生产行的改动模块合计 508/548（92.70%）。覆盖报告初次缺编译目录映射的失败保留，最终复算与 CLI 源码对应见 `coverage/summary.log` 和冻结设施。
- B 入口同输入独立复跑仍为 `/api/health`、`/m/worker/trailer` 第 101 请求字段 431，PY 200，见 `py-ingress/` 与 `fixed-ingress/`。新实现网关的探针运行已全部退出，产品和设施均干净。
