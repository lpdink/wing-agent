> 来源 `T/A/formal/accept/decisions.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 正式验收决策

PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 为唯一行为依据。固定 Hook `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`。候选 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 只作既定验收差异比较。Go 性能参照不进入本批。未在本批作任何产品资源策略裁决。

| ID | Rust 位置与执行链 | 对象、单位、范围、持有期 | R0 满载行为 | PY 路径和证据/具体交错 | 删除、拆分、保留或待决 | R0/R1 验证和风险 |
|---|---|---|---|---|---|---|
| FA3-PROBE | `src/main.rs` → 两次固定源 `make test-probe` | 每 suite 1067，进程寿命与 socket | 本批不测 R0 容量，既定门禁 1032/34/1 与 1062/4/1 | PY `wing_probe/env.py` 网关身份与原 fixture 默认；实例锁同数据根单写者；固定 Python Fleet 显式入口 | 保留原失败、固定 Hook 差异、skip 与监听判据 | R1 同两侧计数，654/657 候选监听，4+1 合法拒绝各侧。详见 `pair-reconciled.json` |
| FA3-HOOK | `agent::prepare_input`，会话、配置与持久化路径 | 30 个原版 call 红点，7 条具体准备闸 | 本批不重复测 R0 | 固定源码与仅 Hook 差异，PID/TID 可见的 FIFO 闩与三类故障标记 | 原 Hook 差异范围内归因，保留最早失败及其余业务判据 | 12 定向全过，7 FIFO 逐案真命中，四共同红不豁免 |
| FA3-WAKE | 默认 Python `wake/service.py:416` 起及原 `test_wake_restart.py:125` | 5 秒周期、重启首次 HTTP 读取 | 无 R0 满载对照 | PY `due_timers(now)` 恢复只扫已到期，原件显示本次第一 tick 到期后才读取 | 原 `make test` 仍红；具体时序归默认 Python。保留排期和正确性约束 | 未观察到周期补发；本轮请求时序见 `default-wake-readout` |
| FA3-COMPACT | `agent/compact/tests.rs:95–97,4409–4463` | 原 10 秒等待，16 MiB+ 节点和 32 MiB+ aux 两种圆整样本 | R0 旧预算并非本项可保留理由 | PY 没有相同自创全局配额。用例等待 `ObservedDisk` 完成记录，只核该事件和既有可见性 | 保留插桩与默认 Rust 两次失败，待定位通知、编码或写完成时序 | 普通包同项通过，未证明实际产品超时分支也必现。禁止调大测试期限或加产品资源控制 |
| FA3-COV | 包 lib/bin 单测 → 生产 ELF、rlib → LCOV | 每源路径/行、同 SHA、分母并集 | R0 旧评分只供方法 | 原契约排测试、前端、Probe、集成、build-only；本版 32 个重合行有 LLVM 零区间与源码依据 | 原评分故障留档、重新判同原始数据；两个 harness 必须通过 | 92.0341%，bin 0/lib 101，严格门禁 1；main 零命中 67/74，备用分母与 SQL 单列 |
| FA3-FLEET | `config/fleet/{ssh,http,ws}` 和 `platform/gzip.rs` | hub/remote，同 release，每条真实连接 | 未测容量 | 固定 PY 三例原行为，SSH peer 版对照保留 4 秒退避窗和 gzip 三态 | 维持原 auth、转发、编码、关闭与原生对照边界，环境修复仅限私有登录 home 和测试清理 | 原生两独立业务面全过，退避 21，原 Python-only synthetic endpoints 按原树证明 |
| FA3-IGNORE | gateway lib 五个 `#[ignore]` | 原样本资源量与专用跑法 | 未重复跑旧版 | 以 PY 无相应额外资源策略和原测试断言为依据 | 显式单个 --ignored --exact，不纳入行覆盖 | 5/5，通过 512 阻塞线程、17 pending、256 MiB 历史、九快照和旧 3 GiB replay 口径。证据为测试而非容量曲线 |
