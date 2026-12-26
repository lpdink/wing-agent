> 来源 `T/C/verify/handoff.md`，原件第 80–167 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)
>
> 原件分段 [1](handoff-01.md) · **2** · [3](handoff-03.md) · [4](handoff-04.md)

### 单包失败与归属

`cargo test --locked --offline -p wing-gateway` 使用新 HOME、WING_HOME、会话目录、TMPDIR 和独立 user/net/PID/mount namespace，先在 namespace 内启用 loopback，再用 `setpriv --bounding-set=-all --inh-caps=-all --ambient-caps=-all --no-new-privs` 启动 Cargo，`CapEff=0`。起初的 `--map-current-user` 无法开启 loopback，未运行测试。保留 namespace 权限的首次全包跑到 1000 过、1 败、4 ignored，权限故障夹具的 chmod 被能力绕过。去掉 capabilities 后权限用例通过，正式全包仍为 1000 过、1 败、4 ignored，失败项为 `storage::tests::resolve_and_history_open_are_stable_during_archive_moves`。独立运行同一用例，保留原 30 秒时限，也以 `Elapsed` 退出。单独的二进制测试 4/4 通过。网络启动原失败（`evidence/r1/cargo-test.log`） · 保留权限的结果（`evidence/r1/cargo-test-rootns.log:1085`） · 去权限全包（`evidence/r1/cargo-test.log.final:1085`） · 定向测试和二进制测试（`evidence/r1/cargo-test-diagnostic.log`）

归档压力用例在 `crates/wing-gateway/src/storage/tests.rs:1614–1651`，对同 SID 运行 300 次归档加恢复，同时 600 次解析及打开历史。失败栈停在测试已有时限。独立 Linux syscall 计数只观察 `renameat2` 和会话目录上的实际 `fsync`／`fdatasync`，不改生产二进制、路径、测试调用或时限。带计数的独立执行完成 600 次成功 rename，实际 29.29 秒；2784 次同步耗时累计 28.709 秒；过程中持续有成功移动。这说明该次诊断受持久化时延主导且余量小。两次未注入失败仍有效，未对失败轮逐次采集 syscall，无法进一步断定当轮各延迟的分布。责任点是 C/storage 的归档移动事务与并发读时限，按 `storage/session/movement.rs` 的持久化阶段和 `storage/scan.rs::open_history_reader` 的交错定位。现有同 SID 顺序、真实同步、故障语义继续保留。归档诊断源码（`evidence/r1/archive_probe.c`） · 计数及时间（`evidence/r1/archive-probe.log`）

复验范围内没有 B/D 的实际入口阻断。可交接的检查项是 B 的 `session/http/budget.rs` 三个失去生产调用的符号、D 的 `provider/token_count.rs::TokenCount::storage_bytes`，以及 C/storage 的归档压力失败。结果按六项真实验收和整包检查分别记录。无产品改动、无新设施提交、无派工或复审。网关和隔离测试的各次运行都已回收。

## 最终返修组 SHA `799ac0264302c6fe1f68ace4c996f8040a8467d5`

2026-12-25 08:43 +08 从干净的 `4d9534c2b315c00529343730eea2c127db4f4007` 快进。最终 ELF SHA-256 为 `e894d573d5cd63e8f0b7f437fbc5cdd393a90367aa83c5ae3267515e75f7f727`。冻结设施仍是 `ea2b7f4ba78853bf20a7f751677606d6e84d59b8`，断言及故障接线原样生效。锁定构建和六项验收首次均退出 0，设施 stderr 为空。快进日志（`evidence/final-799ac026/fast-forward.log`） · 构建（`evidence/final-799ac026/build.log`） · ELF 绑定（`evidence/final-799ac026/product-bin.sha256`）

```text
cd 〔本地路径〕
step=T/C/verify
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 \
  CARGO_BUILD_JOBS=2 cargo build --locked --bin wing-gateway
"$step/facility/run.sh" parity "$PWD/target/debug/wing-gateway" "$step/evidence/final-799ac026-replay"
python3 -B "$step/evidence/final-799ac026/audit.py" "$step/evidence/final-799ac026"
```

| 验收项 | 最终原始证据 |
|---|---|
| C-V01 | 首轮物理同步闸期间无提交 ACK。首轮 Provider 挂起时 72 条确实进入 inbox，最终 73 条输入正文、有序回执和两次成功 `done` 对账。两条并发同 RID 请求只有一个胜者，提交后的重复请求仍拒绝。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:348`） |
| C-V02A | 6 个打开闸同时持有，暖 SID 先 `done`，六个冷 SID 各获 200 且续聊完成。终态、原历史前缀和 seed 用户／助手上下文一致。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:674`） |
| C-V02B | 6 个真正记录扫描闸逐个命中且同时持有，暖 SID 在任何放闸前完成。六个冷 SID 均恢复并完成，扫描符号与 Provider 上下文在原件内。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:992`） |
| C-V03 | 忙态 409，取消后原 Provider 未放闸即断开，终态持久化。真实移动期间捕获同 SID 发送，竞争 500 是 `WriteUncertain`；归档后另一次发送 404。恢复历史摘要与移动前一致。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:1162`） |
| C-V04 | 双 WS 都看到终态错误、500、`done`，失败 `done` UUID 缺席于最终历史，实际已确认前缀精确保留，健康后继正常。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:1240`） · 同步前原字节（`evidence/final-799ac026/frozen/disk-before-eio.jsonl`） |
| C-V05 | 有未消费输入时关闭，HTTP 200、WS 1001、`settled=true`、SIGTERM -15、残留 PID 与故障处理错误均为空。原始日志（`evidence/final-799ac026/frozen/wire.jsonl:1296`） |

独立复算逐项核对了 HTTP、WS 到达顺序、Provider 进入、真实盘文件字节、内容和 UUID 父链，并保存两个冷开层的逐 SID 时序与摘要。所有原始历史保存在 `evidence/final-799ac026/frozen/sessions/`。复算脚本（`evidence/final-799ac026/audit.py`） · 复算输出（`evidence/final-799ac026/audit.json`） · 退出和回收（`evidence/final-799ac026/frozen/wire.jsonl:1303`）

待决为构建中仍出现的 B/D 四处未使用符号。前一 SHA 的归档整包压力超时保留为历史证据，本轮最终现场交错通过，整包单测、覆盖与静态按交接由 join 负责。没有改产品、设施或断言，没有新增审查或派工。验收树和设施 Git 均干净。

## 阶段二断点补记 · `561420da5f8169442d797e7aaa53b6e5924cf6f5`

锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，本阶段冻结设施 `28816e6ad6f2f65fa73338e1a129973d01ce0d44`。已落盘的 15 组正向运行与两组 stock 六项均复算。真实默认池为同一运行时内的物理作业门，额外工作仍在等待时核验业务、HTTP/WS 回执、Provider 请求及物理历史。Rust 的生产归档只接观察 Unix socket，直接工具和文件端口取实际组合根对象。效果分类和可修阻断见决策表。复算（`phase2/records/summary.json`） · 依赖与路由（`phase2/records/py-inventory.log`） · 锁定上游构建（`phase2/records/build-upstream.log`）

`phase2/facility/run.sh {python,r0,upstream} <新隔离目录> {matrix,members,services,compression,toolflow}`。`matrix` 对应 `py3/r03/u3`，`members` 对应 `pym2/r0m2/um2`，后缀 `s/g/t2` 分别是服务、压缩及模型工具轮。各目录保留 `wire.jsonl`、`gateway.log`、物理历史、上传文件及 SQLite 验证数据库。每轮以真实 -15 结算，隔离 PID 无残留。现场命令和材料不跨用其他工作树数据。

`py1/u1` 是 URL 参数冲突，`r01/r02` 则实测 R0 已先占一个 Glob 扫描工位，到原 60 秒期限过后才凑齐 512 个合成 holders，rg 喂出阶段因此失败。正式 R0 先饱和再发相同调用，明确记录差异。`u2` 的上游上传/工作区在 512 饱和时没有完成，保留此负证；新增真实文件端口证明等候发生在暂存或入口而非最终存储。`pym` 已经过实际 4/40，但 Py 工具错误在 `error` 字段，正式观测补齐字段与实际取消。`pyt/r0t` 暴露夹具使用了错误的 `tool_result` WS 类型，应用实际为 `tool_call_result`；`ut` 的暂态帧后等待为真实上游事实，正式用完整业务链与直接工具两层定位。上述原件均保留。失败和退出原件（`phase2/records/`）

供实施的最窄接线是固定 Read 的原 4 工位真正承载扫描工作。外域分别拥有 Provider 准备及终态、workspace/上传暂存、Memory 路由解析与 DB 读/Audit 和 Usage/metrics 编码。C 的输入确认、列表和读取已能在闸内完成，维持同 SID 顺序与历史确认。没有把 PY 的 20 或 Tokio 的 512 变成新策略。

## 阶段二组汇合终验 · `0052d747dc7ffeaac4af65863fa02047d3ad5170`

双亲按提交顺序为 `840140574216e26b46dc32e29fe268c81ef29fe4` 和 `4c6768296c46515afc4685f2685116d50a754701`。原 SID 从干净 `561420da` 快进。本轮冻结隔离器 SHA `c748f4a77fb0e8a6b6e8efa3f9d261125cfbaa76`，复算设施最终 `2ae6836b24b82443b028e7863964df8e1361e5d1`，原执行器矩阵设施仍可按提交 `28816e6ad6f2f65fa73338e1a129973d01ce0d44` 重建。产品 ELF SHA-256 `54c370b052c69a005a72c6519694bbbb8ba55c4f2f9e0142c7298f21013bedf8`。双亲与 SID（`phase2/final-0052d747/identity.txt`） · 快进（`phase2/final-0052d747/fast-forward.log`） · 隔离（`phase2/final-0052d747/isolation.log`） · ELF（`phase2/final-0052d747/wing-gateway.sha256`）

| 项 | 结果 |
|---|---|
| 原盘锁定构建 | 成功。构建留下 B `session/http/budget.rs` 九处未使用诊断。日志（`phase2/final-0052d747/build.log`） |
| 原盘全包 | 库 1158 过、1 败、5 ignored，退出 101。真实子进程已执行，权限注入、归档压力、Aside、Compact 等原用例通过。失败是 1024/1025 steer 测试夹具的 WS 读者拒收真实 Ping。独立入口 4/4 与 doc 完成，已记录独立退出。全包（`phase2/final-0052d747/standard.log:1056`） · 入口（`phase2/final-0052d747/bin.log`） · doc（`phase2/final-0052d747/doc.log`） |
| 五项真实 Agent 大样本 | 5/5，26.46 秒，退出 0。完整名称见下表。原始日志（`phase2/final-0052d747/agent-heavy.log`） |
| 静态 | fmt、全仓注释 1386 文件 0 违规、R0..HEAD `diff --check` 均退出 0。严格 Clippy 101，九项 lib／三项 lib-test 均为 B budget，准确位置见下。fmt（`phase2/final-0052d747/fmt.log`） · 注释（`phase2/final-0052d747/comments.log`） · diff（`phase2/final-0052d747/diff.log`） · Clippy（`phase2/final-0052d747/clippy.log`） |
| 生产行映射覆盖 | 用原 join 分母方法：实际生产 ELF 和所有带 `__llvm_covmap` 的生产 rlib 成员以 `--empty-profile` 建并集，用普通库、入口、五项重测的 49 份 profile 合并后取有命中交集。205 个映射文件，58,436/63,247，**92.3933%**。owner 9276/10104（91.8052%），Agent 5518/5955（92.6616%），storage 7056/7724（91.3516%）。插桩库 1157 过、2 败、5 ignored，入口 4/4、重测 5/5。覆盖数值过 90%；原收集器按测试失败退出 1。覆盖报告（`phase2/final-0052d747/coverage/report.json`） · 插桩失败（`phase2/final-0052d747/coverage/unit-lib.log:1233`） · 归档对象（`phase2/final-0052d747/coverage/archive-members.json`） |
| 公开 64 Todo 与六项 | 64/64 正文、成功位、实际调用 ID 和顺序对应，32/32 奇数位置转换，2 次上游调用，71 条物理链和唯一成功 `done`。六项原冻结首次全部通过，72 条积压/73 唯一落盘、打开与扫描各六冷 SID、独立暖进展、取消、归档、EIO 和关闭完整。Todo（`phase2/final-0052d747/todo-complete.log`） · Todo 物理复算（`phase2/final-0052d747/todo-audit.json`） · 六项原件（`phase2/final-0052d747/six/wire.jsonl`） · 六项独立复算（`phase2/final-0052d747/six-audit.json`） |
| 最终默认池复验 | 原型向真实组合根接观察 socket 的最终归档。混合矩阵和真实工具轮均成功完成。仍成功验证列表、文件端口、热历史和输入/取消在全饱和中可达，并复现 Read/Glob、host 暂存/workspace、Provider 阻塞。见决策表的归属。混合矩阵（`phase2/f52-matrix/wire.jsonl:122`） · 工具轮（`phase2/f52-toolflow/wire.jsonl:83`） · 构建及摘要（`phase2/final-0052d747/pool-elf.sha256`） |

| 五项实际测试名 | 结果 |
|---|---|
| `agent::tests::blocking::real_asks_and_history_settle_while_the_default_blocking_pool_is_full` | 过。512 实际占满，额外作业仍排队时两个物理链确认、冷恢复、Agent/Owner 和 SQLite 关停结束。 |
| `agent::tests::compaction::resident_pending_compaction_candidates_cross_the_old_global_budget` | 过。 |
| `agent::tests::parity::bounds::active_replay_over_256_mib_preserves_first_and_last_messages` | 过。 |
| `agent::tests::parity::bounds::nine_active_snapshots_cross_the_old_resident_byte_budget` | 过。 |
| `agent::tests::parity::bounds::replay_no_longer_rejects_a_topology_above_the_global_charge` | 过。 |

原盘与插桩各自有新 HOME、WING_HOME、CARGO_HOME、会话根、临时目录、网络/PID/mount namespace，并在启 loopback 后用 `setpriv` 降为 `CapEff=0`。原盘测试使用直接工作盘，两批 Cargo 各 jobs 2，在本宿主时间重叠。原盘 1024/1025 和插桩超时均保留，现有证据不足以判断 replay 超时与重叠负载的因果。附加入口、doc 是因全包失败在 lib 阶段而单独完成的不同目标。Todo 首次装夹因为旧虚拟环境缺 `aiohttp` 在启动网关前失败，单独按 PY 锁重建后原样使用原件 `65191ed447e590759146553fbae8127cc2839389`。第一轮离线六项复算脚本误取了请求行，已在独立设施追加修正，真实验收只运行一次。原依赖失败（`phase2/final-0052d747/todo.log`） · 私有锁定恢复（`phase2/final-0052d747/todo-deps.log`） · 设施原件哈希（`phase2/final-0052d747/copied-fixtures.sha256`）

```text
P=T/C/verify/phase2
F="$P/final-0052d747"
R="$P/facility/final-isolated.sh"
"$R" "$F/normal" cargo build --locked --bin wing-gateway
"$R" "$F/normal" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$R" "$F/normal" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$R" "$F/normal" cargo test --locked -p wing-gateway --bin wing-gateway
"$R" "$F/normal" cargo test --locked -p wing-gateway --doc
"$R" "$F/normal" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
"$R" "$F/static-fmt" cargo fmt --all -- --check
"$R" "$F/static-comments" python3 scripts/ci/comment_budget.py
"$R" "$F/static-diff" git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD
(cd "$F/coverage-src" && "$R" "$F/coverage" "$F/coverage/run")
python3 -B "$P/facility/final-six-audit.py" "$F"
python3 -B "$P/facility/final-todo-audit.py" "$F"
```

严格 Clippy 的 B 文件 `crates/wing-gateway/src/session/http/budget.rs` 位置为 `:8 MAX_SNAPSHOT_BYTES`、`:9 MAX_HTTP_HISTORY_BYTES`、`:10 MAX_WS_EVENT_BYTES`、`:11 MAX_PROJECTION_SOURCE_BYTES`、`:12 MAX_RESIDENT_EVENT_BYTES`、`:21/25 charge/charge_event`、`:53 check_replay_event`、`:66 WsEvent`、`:109 event_resident_bytes`。B 继续处理实际大 replay 和 WS 接缝。Read 专有 4 与使用的 Tokio 共享 work 尚有错配，Provider 请求/终态、workspace 前置和上传暂存、服务/DB/Audit 按上表交接；`0052d747` 主要验证已落地的 Todo/ACK 变更。没有新增执行者或审查。两仓干净，隔离进程全部回收。
