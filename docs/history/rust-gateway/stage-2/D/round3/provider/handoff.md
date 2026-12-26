> 来源 `T/D/round3/provider/handoff.md`，原件第 1–33 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第三轮交接

产品提交 `ab30d296b4db07835335ab18a09fae98ddf9e37d`，直接接在指定完整合流 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。独立验证设施最终 `8929c17c5f9e5a9442e74ff32bd4d959374fddc0`，物理矩阵的首个冻结提交 `40c0147`，下一提交仅在验证进程去掉额外 DAC 能力。产品只删 Provider 失去最后调用者的 `TokenCount::storage_bytes` 并加强实际池等待队列断言。 产品范围（`logs/product-paths.txt`） · 源码及二进制身份（`logs/binaries.sha256`） · 冻结设施（`verification/README.md`）

## 公开网关

- **默认 2000/2001**。预置 2003 个真实 HTTP 会话和订阅均成功。2000 个物理上游 socket 收到正确的 WS 正文前缀后保持不退出，第 2001 个同池请求在 in-flight 里且尚未到上游，异池先完整返回。另一个排队请求取消时零出网。正常 EOF 释放原池一条物理租约后，第 2001 个实际到达并成功，活跃取消可见上游 EOF。1999 个持有者完整成功、1 个按要求取消，正常 + 异池 + 等待者累计 2002 个上游请求且每个仅一次。PY、合流和最终同结论。R0 的原规模对照在预置遇 503 且零上游，最初两套失配原件均保留。 最终冻结复验（`logs/frozen-final-physical-default/run.log`） · PY（`logs/frozen-py-physical-default/run.log`） · 合流（`logs/frozen-base-physical-default/run.log`） · R0（`logs/frozen-r0-physical-default/run.log`） · 物理顺序复算（`logs/physical-audit.json`）
- **显式和宽值**。1、23 和 null 100 各以真 socket 占满再证明等待。显式 1 正常 EOF 后原 socket 复用。23 特定淘汰对照在 22 条仍活跃时第 23 条完成并关闭，下一次实际拨 socket 24。12 秒无业务时 PY/候选均无主动 EOF，再请求才放弃已过期旧连接，R0 约 9.7 秒便主动关闭。`.yaml` 的 `2^64` 重载及新路由通过，宽池在 2001 条物理连接仍持有时完成第 2002 条。 显式 1（`logs/final-physical-one/run.log`） · 23（`logs/final-pool23/run.log`） · null（`logs/final-physical-null/run.log`） · 空闲（`logs/final-idle/run.log`） · 超宽（`logs/final-physical-wide/run.log`）
- **错误和生命周期**。101 个附加短报头在 PY、合流和最终均一次上游成功，R0 两次后真实终态失败。Anthropic 等待完整 HTTP EOF，真截断继续得到错误。旧代挂流和新代热重载各自继续，后续中断旧代可见实际 socket EOF，原 401/429 断言保留。 头部（`logs/final-response-headers/run.log`） · EOF（`logs/final-anthropic-eof/run.log`） · 代际与取消（`logs/final-lifecycle/run.log`）

## 构建、门禁和余项

独占源码归档的 locked build 和 Provider 92 项通过，插桩 96 项，生产行 **4445/4869（91.29%）**。fmt、diff、注释预算和自检通过。严格 Clippy 的唯一 Provider 错误清除，仍因 B `session/http/budget.rs` 的九项未用定义失败。使用普通权限运行的最终全包库为 **1151 过、5 败、5 忽略**，另跑入口 **4/4**。Aside、Compaction 和 steer 控制 Ping 三项在合流独立复现。重叠运行的两次最终全包另在两个 B 大回放测试的公开 subscribe 发生真实 HTTP 超时，同断言在首轮均通过，尚未归因。首轮权限失败系验证 namespace 额外 DAC 权限，修正 runner 后真实故障断言在全包通过。 构建和目标测试（`logs/final-gates/`） · Provider 覆盖（`logs/coverage/run.log`） · 全包首轮（`logs/current-gates/full.log`） · 最终全包（`logs/full-standard-permissions.log`） · 入口（`logs/entry.log`） · 严格 Clippy（`logs/final-gates/clippy.log`） · 修正权限单项（`logs/real-permission.log`） · [增量决策](decisions.md)

```text
M=T/D/round3/provider
P=$M/verification
export VERIFY_RUNTIME=T/D/round2/verify/runtime
export VERIFY_PRODUCT_SHA=ab30d296b4db07835335ab18a09fae98ddf9e37d
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$P/run-isolated"
"$P/run-gates" "$M/logs/replay-gates"
cargo test --locked -p wing-gateway --bins -- --test-threads=2
"$P/run-probe" r1 physical "$PWD/target/debug/wing-gateway" "$M/logs/replay-default" --limit default
"$P/run-probe" r1 physical "$PWD/target/debug/wing-gateway" "$M/logs/replay-wide" --limit wide
"$P/run-probe" r1 response-headers "$PWD/target/debug/wing-gateway" "$M/logs/replay-headers"
"$P/run-probe" r1 idle "$PWD/target/debug/wing-gateway" "$M/logs/replay-idle"
git diff --check 561420da5f8169442d797e7aaa53b6e5924cf6f5..HEAD
python3 -B scripts/ci/comment_budget.py
python3 -B scripts/ci/comment_budget.py --selftest
```

原 B6/B10、架 B2/B7 在 [台账](ledger.md) 对账。未分派、复审、推送或开 PR。
