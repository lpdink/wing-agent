> 来源 `T/D/round2/config/ledger.md`，原件第 1–12 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/config/Fleet 第二轮台账

| 原直接 SID | 写区和材料 | 起点 | 产品提交 | 验证设施 |
|---|---|---|---|---|
| `〔会话标识〕` | `W/rp-D-config` 的 `crates/wing-gateway/src/config/fleet/`，`T/D/round2/config` | `9e39af82ff9666dd13209277ace1d085657c6ef0`（D+B） | `0a5bfa12af2220e2820ae06eeccd0b3dd1233f8b` | `8f6c31df7afcb4ce074a043653609ac414572c00` |

- 已读共用 mission、总决策、A/D 交接、A/control 决策、原正 S2 与架 B1/S2、上轮 Fleet `group-fixes.md` 和本树 AGENTS。沿用原会话，无派工或复审。
- 原 R0、锁定 PY、D+B 合流原始和本轮四档二进制来源记录在 `logs/binaries.sha256` 及本表。合流原始用本材料的 Git archive 副本重建。执行树仅上述六个文件变化且提交已收口。四档均使用本轮专属网络/PID、临时用户目录、测试数据和假上游。
- 2026-12-25 约 07:22 +08，`logs/product.sha` 记录本轮产品及直接父提交。构建、97 项配置测试、Clippy、fmt、diff、注释预算和提交钩子全过。Clippy 仍输出四条旧的 manifest unused dependency 提示。验证库、产品域均干净。
- `a2-{r0,py,merge}` 和 `final-a2` 重新运行 A2 原 `ws-named-129` 与 `large-wake`。R0 两个差异原件保留，后三档两项均过。专属大 Wake 按真实目标请求及重启验证各自一次。`logs/final-review.log` 保留旧审核回归和已知深树拒绝。
- 初次 NSS 同时对组合根及 Fleet 返回 ERANGE，Rust 在启动失败，保留 `new-nss` 与 `merge-nss`。后续按用户任务分层，`final-nss` 和 `final-nss-boot` 分别在真实网关中判 Fleet 与 boot。初次 WS fixture 两侧 Ping 时钟没有共同见证，保留 `new-ws/run.log`，最终通过可观测的上游第二 Ping 事件核对原断言。跨读批和 Hyper 依赖差的退出 0 表示差异夹具取得其明确的对照状态，详见 `decisions.md`。
- 终验包括 `final-*` 全部公开用例、`logs/old-probe-{r0,py,merge,final}.log` 与旧 `review_probe.py`。终验的可预期依赖差和 R0 拒绝原件仍在。标准门禁已绑定最终产品 SHA，验证设施绑定见 `logs/verification.sha`。本轮验证进程已退出。
