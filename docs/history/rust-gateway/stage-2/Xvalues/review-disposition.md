> 来源 `T/Xvalues/review-disposition.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# 唯一 Reviewer 处置

审查对象 `01f6d0944a30fe27ef9fd09c161a9d4f35f6cea4`。直属 `〔会话标识〕`，`〔执行身份〕`，默认 `done,ask`。首轮收自动错误 done，确实执行 14 条消息。两次同 SID 恢复均收 `error_during_execution` 且零条消息。独立报告未落盘，下面为 Executor 的处理记录。 派发（`reviewer-run-check.log`） · 首轮实测输出（`reviewer-tail.log`） · 首次恢复（`reviewer-resume-wait.json`） · 用户确认后恢复（`reviewer-after-outage-wait.json`）

- 用同一测试和隔离 GDB 复现 SIGSEGV，定位冷启动的 YAML 标量正则编译，配置解析在 128 KiB 线程动态增长所需栈。保留原 4096 层、两次共享引用、精确整数、同形数组、相等和释放断言，独立冷执行通过。原栈（`logs/deep-backtrace.log`） · 修复后（`logs/deep-cold-repair.log`）
- 锁定 PyYAML 验明简单未知递归引用、非法显式整数、不可哈希映射键。保留递归锚点，真实设置编辑与备份后安全回读。显式 `!!int 1_0.5` 和集合键失败时运行代继续服务，未定义 alias 继续拒绝。PY（`logs/checked-edges-py/run.log`） · 原门禁（`logs/gate-frozen/full.log`）
- Decimal 扩展中的数值键及数值 `max_retry_delay=2^64` 补齐，保留 GET 和实际 HTTP 语义。Python 的 GET 将自由对象整数键投为字符串，Rust 已有未知扩展遮盖与回填将磁盘整数键保住，出站两者都为精确十进制字符串。非有限自由扩展保持原验证断言，Python 的失败点实测在 httpx JSON 出站。

12 月 26 日恢复先保存了原尾部和观察。已用同模型正在运行的 Executor 核对路由可用。原会话压缩因模型端 HTTP 400 `cyber_policy` 失败，Gateway 响应 HTTP 500。随后原 SID、原冻结版本的续跑接纳成功，静息结果及自动 done 为 `error_during_execution`、0 条消息。独立报告仍未落盘，此轮没有新增可核对的审查项。 恢复结论（`reviewer-recovery/outcome.json`） · 压缩错误（`reviewer-recovery/compact.stderr`） · 原尾部（`reviewer-recovery/before-tail.json`）
