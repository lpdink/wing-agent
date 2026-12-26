> 来源 `T/D/round3/config/ledger.md`，原件第 1–14 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Fleet 第三批台账

| 原 SID | 独占写区 | 起点 | 产品提交 | 最终验证设施 |
|---|---|---|---|---|
| `〔会话标识〕` | `W/rp-D-config` 的 `crates/wing-gateway/src/config/fleet/` 与 `T/D/round3/config` | `561420da5f8169442d797e7aaa53b6e5924cf6f5` | `59a1a511462f679e89c48f15311bb44b223c8b9b` | `c1ee091148b2aa7d3358619931d8f80941cc00b4` |

- 核对 mission、总决策、A/C/D 交接、AGENTS、原正 S2、架 B1/S2、D-config-17 与上一轮 `round2/config/limits/handoff.md`。沿原 SID，沿用唯一审查，未派工复审。所有产品改动在上述六个 Fleet 文件，Cargo 和其他分工路径无差异。
- 基线完整合流从本材料 Git archive 独立构建，R0 从终验档案复制并在本轮隔离环境实际运行。PY 锁定 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。网关哈希在 `logs/binaries.sha256`，源提交在 `logs/product.sha`，相应设施 SHA 和命令在各案目录。验证独立 Git 从第二批冻结设施复制，所有变化和旧原件均有出处。
- `py-parser-min` 的原 CRLF 过界失配、`fixed-trailers-http` 的 CRLF 按真实读批过界、初次 PY 只阻塞第一条大消息时水位证据不成立，以及 R0 两段 WS 压测间 503 均保留。不依赖原输入重试求绿；分别补了 100 KiB 内 LF 最小合法反例、两种 CRLF 接收批的确定性单测、第二条实际受阻消息和独立六目标广度步骤。非法 trailer/footer 的原测试在 PY 公开层观察到完整 EOF，核对生产日志后补同 target 的 1011 断言，两端真实错误均可见。
- 全部 Cargo 执行使用 jobs 2。短 Unix sockaddr 测试用隔离 mount namespace 的 `〔本地路径〕`。权限故障单项用 `setpriv --bounding-set=-dac_override,-dac_read_search` 以真正触发文件权限错误，结果 `logs/permission-exact.log`；初次遗漏全名只执行零个的 `permission-check.log` 保留。严格 Clippy 的基线和返修日志记录相同域外 dead code，`clippy-diagnostic.log` 的诊断放行只用于核验其他告警，未改变产品或严格门禁结论。
- 最终 `cargo build --locked`、103 项 `config::`、4 项二进制入口、fmt、diff、注释预算和提交钩子通过。最终 ELF 与已运行公开探针的 ELF 逐字节相同，见 `logs/final-artifact-check.log`。真实 R0 独立六目标第 129 条 503，`r0-global/`。
- 严格 Clippy 在基线和最终源码均退出 101，同 10 项 Provider/B 废接口和其测试目标中的同组子集，见 `logs/baseline-clippy.log`、`logs/final-clippy.log`。诊断只放行现有 `dead_code` 后通过。
- 初次全包 1157 过、3 败、5 跳过，失败为 Aside、Compaction、以及 namespace 有 DAC override 时的权限测试。原始基线全包 1151 过、5 败、5 跳过，包含上述三条及两个 B 初始/大 replay subscribe 超时。保留私有短 `〔本地路径〕`，去除 DAC 等两个覆盖能力后，最终全包仍是 1157 过、3 败、5 跳过；权限例已通过，剩 Aside、Compaction、B `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket`，已在基线出现。原日志 `logs/test-full.log`、`logs/baseline-full.log`、`logs/final-full.log`。
- 交付检查确认工作树与验证设施干净，当前执行启动的探针均已退出。普通 HTTP 头容器与物理写故障的接线边界见 `handoff.md`。
