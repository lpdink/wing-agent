> 来源 `T/D/round4/wake/handoff.md`，原件第 1–34 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Wake 第四批交接

产品 `79206a90d772088fc392a8183fb4261471329ef2`，唯一父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。改动仅 `services/wake/{dispatch,routes}.rs`。沿用原生阻塞工作入口，Wake 两种信封渲染、请求体 JSON 解析和响应编码在同一运行时的默认阻塞池饱和时可独立执行。源顺位、认领、确认 SQLite 与归档使用现有接线。设施 `5ddd842e4389feee3838837a91ee10a223457615`，说明在 facility/WAKE.md。

| 场景 | 原始核对结果 |
| --- | --- |
| 真网关饱和矩阵 | Python 默认池 20 个物理 worker 全部占住，Rust 默认池 512 个物理 worker 全部占住。额外闭包保持排队。入场 create/cancel/list 与跨 SID 的 Done/timer 均 0/5，放闸后各正常完成。Python 与修后均在闸内 5/5，修后两个目标逐条 WS、原历史与 SQLite `done/1` 已完成。大注册 prompt 为 262174 字节，创建和列表读回精确。两条实际 Provider 输入正文最终逐字匹配且各一次。PY（`witness-py/wire.jsonl`） · 入场（`witness-before/wire.jsonl`） · 修后（`witness-after/wire.jsonl`） · 复算（`matrix-readout.json`） |
| Provider 归属 | 修后两个目标在释放之前已有 `turn_started`，没有网关发出的目标 Provider 请求。PY 的两条目标 Provider 请求在释放之前到达。Rust 放闸后两个目标各有实际调用与正常结果，归属 Provider 准备或其前置路径继续核对，当前 `provider/mod.rs:339,345` 仍使用 Tokio 默认池。实测（`witness-after/wire.jsonl`） |
| 真实 OS、断连和退出 | 在无能力测试网关上临时降低该进程的 `RLIMIT_NPROC`，内核 `pthread_create` 返回两次 EAGAIN。真实 body parse/list encode 各 500 `wake HTTP worker failed`，恢复限额后登记成功。另一个连接在 `100 Continue` 后少发一字节并半关闭，422，退出后 SQLite 只有健康登记。另一次真实 EAGAIN 使 Done 和 timer 均持久化 `failed/0`，无目标 Provider 调用。派发原件（`native-dispatch-failure/wire.jsonl`）。四项共享原生执行器的 panic、未开始工作取消、运行中资源和 handoff 测试通过。网关（`native-route-failure/gateway.log`） · 协议（`native-route-failure/wire.jsonl`） · 测试（`worker-tests.log`） |
| 原有验证 | 144 目标和 73 个源逐项核对 WS、SQLite、原始 history、实际 Provider 调用。同触发器竞争、冷读同目标顺序、跨 SID、控制、Ask 实际发布顺序、大负载及 30 个 stock 场景通过。A 原 9,437,212 字节与 23 字节对照重新运行。PY 和交付各一条 Provider 调用，重启均 `done/1`。R0 大源原历史 9,437,212 字节、无目标调用、`failed/0`，小源 `done/1`。原归档竞态也通过。144（`isolated-regressions/strict_fanout.log`） · 73（`isolated-regressions/concentrated73.log`） · 冷顺位（`isolated-regressions/cold_order.log`） · A2（`a-after/summary.json`） |
| 门禁 | `cargo build --locked --bin wing-gateway`、80 项 Wake、4 项原生执行器、fmt、diff、注释、提交钩子通过。`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 退出 101，九项库诊断均在 B `session/http/budget.rs`，其中三项也出现在测试目标。组合后统一跑全包与生产覆盖，沿同一观察矩阵和原 144/73/大 Wake 复验。Clippy（`clippy.log`） · Wake 单测（`wake-tests.log`） |

## 复验

从当前产品干净工作树执行。`p` 为当前产品树，`d` 为本交接目录，`py` 和 `r0` 为本专项独立 Python/R0 基线，`candidate` 为 locked build 的同 SHA ELF。观察归档及运行命令见 `facility/WAKE.md`。使用独立 PID、网络回环、短 Unix 地址 `control.sock`、HOME、WING_HOME、会话根与剥离的编排身份。`wake.held` 严格位于 `default-release` 之前，完成后检查实体原历史、SQLite、上游与 PID 回收。

```text
"$d/facility/wake-cargo.sh" "$p" cargo build --locked --bin wing-gateway
"$d/facility/wake-cargo.sh" "$p" cargo test --locked -p wing-gateway --lib services::wake:: -- --test-threads=2
"$d/facility/wake-cargo.sh" "$p" cargo test --locked -p wing-gateway --lib platform::blocking:: -- --test-threads=2
"$d/facility/wake-cargo.sh" "$p" cargo fmt --all --check
"$d/facility/wake-cargo.sh" "$p" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
"$d/facility/wake-cargo.sh" "$p" python3 scripts/ci/comment_budget.py
git -C "$p" diff --check e259ae67816dbe5a2f39b8a61be2821a6af67bd5..HEAD
export WAKE_WORKSPACE="$p" WAKE_PY_TREE="$py" WAKE_R0_TREE="$r0" WAKE_GATEWAY_BIN="$candidate"
for scenario in strict_fanout concentrated73; do
  env -u WING_MODEL_NAME unshare -Urnp --fork --kill-child --mount-proc bash -c 'ip link set lo up && exec "$@"' bash \
    "$d/verification/run-wire.sh" r1 "$scenario" "$d/composed-$scenario"
done
GATEWAY_SOURCE_SHA="$(git -C "$p" rev-parse HEAD)" \
  "$d/a-control/run.sh" "$py" "$candidate" "$d/composed-a" control --case large-wake --case archive-race
```

请求一进入 Wake 编解码或信封 CPU 阶段就可申请原生线程，峰值线程和内存由实际并发决定，创建失败公开可见。渲染与编解码闭包只拥有计算数据，数据库提交和迟写边界仍由原业务任务处理。跨域 Provider 等待和整合门禁仍待组合验证。首败和对应修正见 [台账](ledger.md)。
