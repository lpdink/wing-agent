> 来源 `T/Xdeep/join/ledger.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xdeep 合并台账

- 工作树 `〔本地路径〕`，分支 `refactor/rp-Xdeep-join`。真实 merge `09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa`，第一亲 `011d0486e86fad0c5b9be2613fd4554b2e8b5c2d`，第二亲 `8880f9c682ba65da4f6e0054498d9d2b2be0a92d`。Xvalues `df8219e3397586fa6dfcd81918cce5a7042c2c3e` 和 R0 可从合并点追溯。三处冲突在 `boundary/json.rs`、`boundary/json/decode.rs`、`platform/ws/wire.rs`。 父链（`merge.sha`） · 二进制散列（`binary.sha256`）
- 新验收使用独立 PID/网络/HOME/WING_HOME/session root、锁定 Python `3969411147d84ad89946a90a1cc1a3e16a94dc95` 源码、两个 Cargo jobs；网关、fake Provider 和旧 CLI 均在隔离网内。冻结语料按输入 SHA 校验。 隔离入口（`isolated.sh`） · 域测试入口（`run-domain.sh`） · 实网关入口（`run-real.sh`） · 覆盖入口（`run-coverage.sh`）
- 锁定构建、fmt、注释预算、两亲的 `git diff --check` 通过。普通域结果为边界树 1、配置 105、Provider 93、WS 60、storage 138、trace 30、catalog 2、session HTTP 51 条通过。Storage 日志有子进程的单测结果，主进程合计 138。 构建（`logs/merge-build.log`） · 域状态（`logs/domain.status`） · Storage（`logs/domain-storage_.log`） · fmt（`logs/fmt.log`） · 注释（`logs/comment-budget.log`）
- 真实网关两侧通过历史精确整数与非有限值、原盘字节、历史与设置各自的编码、两类 Provider 串联配置扩展与深历史、冷开、归档恢复、单次 EIO、settings 别名保存/回滚、非有限 retry、宽 Notice、旧接收器/CLI、取消后同 SID 和跨 SID、管理员授权。 真实探针状态（`logs/real.status`） · 修正 EIO 启动实参后的双端结果（`logs/eio-listen.status`） · 配置与客户端（`logs/values-final.status`） · 组合请求（`logs/combined.status`）
- 未插桩全包 1181 通过、2 失败、5 忽略。插桩全包 1180 通过、3 失败、5 忽略。HTTP 域测试 51 项全过；单独验证的结果见交接。 普通全包（`logs/full-suite.log`） · 插桩全包（`coverage/suite.log`） · 第一亲控制（`logs/control-suite.log`）
- LLVM 插桩单测合并五个新真实网关入口。对第一亲增量覆盖 93.1%（1507/1619），对第二亲 92.1%（3163/3433）。网关映射行 95.04%（141233/148606），剔除专用测试文件后 91.85%（66640/72555），该口径含源文件内联测试。 第一亲（`coverage/patch-first-parent.log`） · 第二亲（`coverage/patch-second-parent.log`） · 网关行统计（`coverage/gateway-lines.log`）
- aux、metadata、新工具生成和 9988 层空对象标题保留可复现的未决边界。新审没有重复派发。 [逐项机制与最小边界](decisions.md)
- 普通及 `-D warnings` Clippy 均返回 0；四项 unused dependency 是 Cargo manifest 提示。CLI 入口 4 项通过，精确 token count、compaction 和两条回放单跑通过。第一亲独立全包 1175 过、1 失败、5 忽略，失败为同一 steer。 严格 Clippy（`logs/clippy-strict.log`） · CLI（`logs/bin-tests.log`） · 单跑（`logs/targeted.status`） · 控制全包（`logs/control-suite.log`）
- R0 独立锁定构建后，用同一套合成文件复现了 aux 删除、metadata 恢复 500，以及新工具宽整数和深值未到磁盘/下一上游。R0 同 SHA 历史精确值样本 GET 500，合并点为 200 且精确整数、非有限值和原始文件字节断言通过。 R0 构建（`logs/r0-build.log`） · R0 aux/metadata（`logs/remaining-boundaries-r0.log`） · R0 精确值负例（`logs/history-scalars-r0.log`） · 合并点正例（`logs/history-scalars-candidate.log`） · R0 生成工具（`logs/tool-openai-shallow-deep-r0.log`）
