> 来源 `T/C/join/handoff.md`，原件第 1–173 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C 组接线交付

## 整组 S1 最终接线与终验

当前交付 **`799ac0264302c6fe1f68ace4c996f8040a8467d5`**。从干净 `c7337f12` 快进 `670a9f9f8b662340f6846a2f0da2338e7fbcc317`。祖先已核对 history `866bd0a3`、storage `d1d93cf6`、归档 B2 `c7337f12`、agent `c7e03979` 及 entry `242f1dc3`。B6 候选 `420466cd` 不在交付祖先中。最后一笔仅改 workspace、SQLite owner 关停及同门控测试，原单审和整组双审均已登记，本轮无需新的审查。后文保留前两轮历史原件。最终 SHA（`s1-final/delivery.sha`） · 祖先（`s1-final/ancestry.log`） · [台账](ledger.md)

### 两份 S1 的最后接线

- `session/owner/metadata.rs::canonical_workspace` 复用 Owner 已有独立执行器，在同一个阻塞闭包中规范化实际路径并判定是目录。原有 `~`、空路径、合法 UTF-8、文件/不存在路径诊断、更新前取消及持久化顺序仍生效。`prepare_update` 返回之前不会安装新设置。Python `session/session.py:737–761,1182` 的 `Path.expanduser().resolve()`、目录检查和 `_save_metadata()` 是同步调用，未经过额外固定共享工位。PY 路径（`s1-final/python-paths.log`）
- `storage/database.rs::open` 在启动 SQLite owner 前预置只用于实际 `JoinHandle::join` 的线程。`storage/database/worker.rs::{Joiner,Owners::new}` 把 reader、主 writer 和懒启动的 Memory writer 的真正句柄交给它，先等 Memory 独立读工位退出，随后按既有顺序 join 三类 owner，向所有等待者广播同一关停结果。SQLite worker 中 `CloseOrder::Writer` 仍等 reader 关闭再关闭 writer/WAL。`Storage::shutdown` 仍收齐文件与数据库两侧错误。启动放弃也会交还已经创建的 join 句柄。线程创建的真实 `EAGAIN` 在数据库 owner 创建前向调用方返回，owner panic 与写提交后的真实关停结果继续由库用例验证。Python `gateway/app.py:120–133` 登记关闭顺序，`db/database.py:306,509–512` 持连接锁直接关闭，Audit 自有 writer join 与主连接关闭各自结算。原 Rust `spawn_blocking` 单纯受 Tokio 1.54.1 默认 512 工位卡住 join 观察和对调用方回执，无 PY 限制依据。原失败链（`../agent/s1/after-pool.log`） · 真实 SQLite EAGAIN 与顺序（`s1-final/database.log`）
- 快进基线 `670a9f9f` 在步骤自己的 `git archive` 副本只换测试代码。完全相同的占满闸门先复现 workspace 受阻，再在纯测试副本跳过 workspace 探针以独立定位 SQLite join 受阻。两个模式在 1 和默认 512 个真实工位均复现。交付同一测试保持额外 `spawn_blocking` 任务 Pending，放闸前完成异 SID Ask、答复、两份物理链、workspace 合法符号链接/错误/取消/持久化与冷开、所有四个 SQLite 端口关闭、两次并发 Storage shutdown。库的 39 项数据库定向测试通过，覆盖真实启动线程失败、关停等在飞提交和 join 后报告 panic。基线 workspace（`s1-final/base-workspace.log`） · 基线 SQLite（`s1-final/base-sqlite.log`） · 交付同闸（`s1-final/pool-probes.log`）

### 终验原件

| 验收 | 结果与原件 |
|---|---|
| `cargo build --locked --bin wing-gateway` | 通过。合成网关验收均使用这份固定 ELF。构建（`s1-final/build.log`） · ELF SHA256（`s1-final/build.sha256`） |
| `cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture` | 全程原盘，1012 项库、4 项入口通过，doc 完成。原负载 300 对 archive/restore 与 600 对 resolve/open_reader 在 15.22 秒完成，原 30 秒门保持。原盘全包（`s1-final/full-nvme.log`） |
| `cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture` | 5/5，含真实默认 512 个工位、旧 256 MiB active replay、2 GiB 常驻快照、3 GiB 拓扑计量与 512 MiB 待压缩数据。真实停机之前全部闭环。五项大型用例（`s1-final/heavy.log`） |
| 生产行覆盖率 | 57,569/62,128（**92.6619%**），owner 91.8151%，Agent 92.6632%，storage 91.3516%。沿用独立插桩 production bin 与 rlib 的实际映射行并集为分母，普通库、入口、五项大型用例的执行 profile 为分子。插桩运行使用私有 tmpfs，原盘全包另行实跑。覆盖原件（`s1-final/coverage/report.json`） · 插桩结果（`s1-final/coverage.log`） |
| 1025 条真实 steer | 持真实 Ask 到 1025 条 HTTP ACK 完成。原物理历史中 1025 个唯一接受事实及一条完整合并消息，实际第二个 Provider 请求和下一回合成功。并测 1024/1025 最近窗口区别、部分确认、未知写与 Wake 结算。独立定向（`s1-final/integrated_steer_uses_durable_receipts_past_recent_window.log`） · 原盘全包（`s1-final/full-nvme.log`） |
| 冷开、Inbox 与 B2 | 经实盘接口第五路冷开 200，在四路仍挂起时完成，另外四路用例核对取消、归档与错误。公开 66 条 Inbox 的交付和内部 18 MiB 积压完整且有序。真网关元数据、标题和索引修复三个门中 B 均在 A 放闸前完成提交与 ACK。旧标题切面与恢复/重归档的新时间并存且索引不丢行，读取门内四次归档及后继 restore 通过。冷开定向（`s1-final/cold_open_allows_a_fifth_session.log`） · HTTP Inbox（`s1-final/wire_inbox_accepts_past_64.log`） · 积压（`s1-final/refresh_shares_a_complete_cut.log`） · B2 元数据（`s1-final/b2-metadata.log`） · B2 标题（`s1-final/b2-title.log`） · B2 修复（`s1-final/b2-repair.log`） · B2 索引（`s1-final/b2-index-change.log`） |
| EIO 与真实取消 | 输入 fsync EIO 产生失败终态和 WS 500，失败输入不确认且不进入 Provider，紧随的唯一合法输入确认。真实终态 `done` fsync EIO 后回读只见后继 `done`。17 路实际 Ask 断连、重订并取消后，冷盘有 16 中断、1 已答、17 有序工具事实。网关停止回环服务并成功结算。输入 EIO（`s1-final/input-eio.log`） · 终态 EIO（`s1-final/terminal-eio.log`） · 断连取消（`s1-final/cancel-asks.log`） |
| 静态 | `cargo fmt --all -- --check`、`git diff --check R0..HEAD`、注释扫描通过。严格 Clippy 仍退出 101，B 三条、D 一条既有 `dead_code`。仅放行该诊断类别的全目标运行通过。改动均在 C 专属目录。严格（`s1-final/clippy-strict.log`） · 诊断（`s1-final/clippy-diagnostic.log`） · 格式（`s1-final/fmt.log`） · 注释（`s1-final/comments.log`） |

复验在同一个 C/join 工作树使用现有 `isolated.sh`。`JOIN_TEST_RAM=1` 只供覆盖率阶段，普通全包及五项大型验证均用原盘。默认工位模式使用真实 Tokio 构造与门控，无产品运行配置变更。最初定点构建漏导入测试 `std::fs`，修正后的两个模式、全包和覆盖率均实际通过。初次编译日志（`s1-final/pool-first.log`）

```text
J=T/C/join
"$J/isolated.sh" cargo build --locked --bin wing-gateway
"$J/isolated.sh" cargo test --locked -p wing-gateway -- --test-threads=2 --nocapture
"$J/isolated.sh" cargo test --locked -p wing-gateway --lib agent:: -- --ignored --test-threads=1 --nocapture
"$J/isolated.sh" cargo test --locked -p wing-gateway --lib real_asks_and_history_settle -- --include-ignored --test-threads=1 --nocapture
JOIN_TEST_RAM=1 "$J/isolated.sh" "$J/s1-final/coverage/run"
"$J/isolated.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
"$J/isolated.sh" cargo fmt --all -- --check
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772 HEAD
python3 scripts/ci/comment_budget.py
```

### 合流接线与待决

- C 的组审 B1（1025 steer 与近期 RID 独立）、双 B2（归档目录与列表）、架构 B1（真实存储身份与 lane）、两份 S1、正确性 S2（旧切面和短历史锁）与架构 S3（原盘轮换）已随实际祖先归并和验证。架构 N1 的 64 MiB spill 数值保持现状。S1 每组 SQLite 连接所有者在启动时多一条只负责 join 的线程，真实 OS 线程创建失败保持可见。workspace 文件系统调用与 Agent/owner 的独立准备工作仍受真实 OS 与 IO 进度约束。
- B/D 严格门禁、B 的同连接发布顺序、重绑去重、128 MiB 预算、正常 EOF 以及 B 归属的 65+ 工具 replay 配对，按本文件前次边界交接归属。当前候选实测 88,081,389 B 历史冷开成功，原外围 GET 和初始 replay 仍 503，之后同连接正常拿到 `context_stats`。D 的 Memory 查询接 `Storage.memory_reads`、Audit 独立 writer 以及 Wake 已确认终态到目标的装配与全流程核对仍在全域合流范围。公开边界日志（`s1-final/replay-boundary.log`）
- B6 继续由 Manager 全域接线，候选 `420466cd` 没有进入祖先。保留的失败与 Manager 路径在 storage 交接，包含实际锁定 PY 能读的 1100、1500 与 9986 层，以及孤立候选会在目录、fork、Agent release 析构崩溃的证据。以 `boundary/storage.rs` 的历史记录所有权连接 D catalog/trace、C fork 与 Agent release、B wire 验收。此步骤未改深度规则或 N1 文案。[B6 交接](../storage/handoff.md)
- 真网关六项冻结验收等专职 verify 在整组交付后运行。本轮独立探针及原盘门禁均绑定本 SHA 与对应 ELF，工作树和隔离进程已核对。

## 整组双审归档 B2 返修

当前交付 `c7337f127fa7960720e4b84e9babe7d6c127e4a1`。执行 SID `〔会话标识〕` 从干净 `4d9534c2` 快进至 `06c564bb009141dad30050cfe552b6d0cca729e3`，再追加一个仅涉及 `storage/session` 与相应测试的提交。沿用原单审，按整组正确性及架构两份 B2 退修。后文保存前次交付的原始记录。本轮 SHA（`b2/delivery.sha`） · [正确性 B2](../correctness/review.md) · [架构 B2](../arch/review.md) · [台账](ledger.md)

| B2 交错 | 基线与交付实测 |
|---|---|
| 正确性 B2，公开归档 GET 在 A 的 `metadata.json` 读取处挂起 | 基线 B 在释放前仍位于 live，最终两个请求都完成。交付的独立 B 在 A 仍挂起时得到归档 HTTP 200 和 `changed:true`，已安装目录、索引有时间，显式移动日志已确认移除。A GET 返回先前成员切面，下一次看到 A 和 B。基线（`b2/base-public-metadata.log`） · 交付（`b2/delivery-public-metadata.log`） |
| 架构 B2，A 已持归档历史句柄后暂停标题读取 | 基线 B 等待。交付 B 在闸内完成，A 随后也在闸内经 HTTP 恢复、冷开、改标题、再归档并确认回执。放闸后旧列表只返回原历史标题，新列表返回 A 新标题和新归档时间，索引精确等于新列表的 ID/时间。旧归档索引在夹具中被移除，旧行时间按原 recovery policy 缺省。基线（`b2/base-public-title.log`） · 交付（`b2/delivery-public-title.log`） |
| 架构 B2，先占 A lane，A 恢复排队，随后列表到达，独立 B 移动 | 同一正向用例在基线暴露了 B 未能在闸内提交并 ACK。交付的 B prepare、settle、index 和 ACK 都在释放 A 前成功，A 列表和恢复请求仍等待。随后分别取消，均 `Cancelled`，A 未写新恢复日志。第二次出闸顺序让 A 准备恢复先于旧候选捕获，列表略过已变代的 A，旧快照保有原时间。真实恢复、重新归档及 ACK 完成后，新摘要时间等于新回执、generation 对应新目录所有者，旧 generation 点查 `Conflict`。基线（`b2/base-reverse.log`） · 交付（`b2/delivery-storage-final.log`） |
| 索引 I/O，两类写读交错 | 归档索引修复暂存文件停在真实 `fsync` 时，基线 B 无法返回。交付 B 在放闸前成功且收到 ACK，旧修复无法覆盖 B 的新索引。既有索引读取闸内成功归档四个会话，放闸后 GET 200 且五条时间齐全。67,111,308 字节索引实测十回合冷恢复和时间保真。基线修复（`b2/base-repair-fsync.log`） · 交付修复（`b2/delivery-public-repair.log`） · 索引代次（`b2/delivery-index-race.log`） · 大索引冷恢复（`b2/delivery-large-index.log`） |
| 故障和原负载 | 原盘 `storage::` 133 项通过，真实 300 对 archive/restore 及 600 对 resolve/open_reader 合计 24.91 秒，保留原 30 秒门。归档头部、真实失败、撤销、确认、过期 generation、索引故障继续运行。补已命名档案在无关历史文件故障下仍可由元数据重建，缺标题候选遵循原有故障规则。最终 owner operations 49 项通过，较早返修生产版的全部 owner 定向 155 项通过。最终存储原件（`b2/delivery-storage-final.log`） · 最终 owner 调用链（`b2/delivery-owner-operations.log`） · 早期 owner 全定向（`b2/delivery-owner.log`） |

生产链使用单次目录候选取样、物理目录身份及同 SID 移动序号。取样以后若 SID 换代且尚未取得句柄，本次略过，后续 GET 可读取新代。借助同 SID lane 验证可见性、确认过的移动回执和目录一致性，并捕获稳定文件句柄；读元数据、解码、标题扫描全在 lane 之外的文件工位。读取和解码整份索引全在任何移动或索引发布保护之外。修复在锁外编码、写暂存文件并 `fsync`，沿用索引串行点对文件身份和版本进行提交前比较与原子安装，随后单独同步父目录。正常移动之间对共享索引的读改写仍须串行以免丢更新。真实目录 IO、同 SID 顺序、实际索引写者与原盘波动仍会影响自身耗时。独立公开网关六项及全覆盖率待合流后专职验收。本轮路径范围无需新增 B/D 接线。[B2 决策](decisions.md)

夹具与复现使用本步骤既有 `isolated.sh`。基线 ELF 从指定快进提交真实构建，`b2/base-test` 是同 SHA 的隔离 `git archive` 副本，只移植逆向测试和观察栅栏。`b2/public.py` 用步骤内合成配置和命名空间回环，原生 `read`/`fsync` FIFO 一次性门控。首次标题实验在恢复后直接 update 得到 404，补公开 resume 后确认全链。首次索引实验缺少该独占目录的 preload 文件，在独占路径重新编译后通过。最早反向测试 fixture 用 legacy 初归档保留旧 journal，改显式初次 ACK 后可准确断言取消不产生新 receipt。保留原始失败日志及最终成功原件。

```text
T=T
J=$T/C/join
site=$(python3 -c 'import site; print(site.getusersitepackages())')
cc -Wall -Wextra -Werror -shared -fPIC "$J/b2/gate.c" -o "$J/b2/gate.so" -ldl
cc -Wall -Wextra -Werror -shared -fPIC "$T/C/storage/index-gate.c" -o "$J/b2/index-gate.so" -ldl
"$J/isolated.sh" cargo build --locked --bin wing-gateway
"$J/isolated.sh" cargo test --locked -p wing-gateway --lib storage:: -- --test-threads=2 --nocapture
"$J/isolated.sh" cargo test --locked -p wing-gateway --lib session::owner::operations::tests:: -- --test-threads=2
"$J/isolated.sh" env PYTHONPATH="$T/C/storage:$site" PYTHONDONTWRITEBYTECODE=1 python3 "$J/b2/public.py" "$J/b2/gateway-delivery" "$J/b2/repro-title" "$J/wire-archive/home/core/config.yaml" fixed title
"$J/isolated.sh" cargo fmt --all -- --check
"$J/isolated.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
git diff --check 06c564bb009141dad30050cfe552b6d0cca729e3 HEAD
```

对 `public.py` 的最后一个参数分别用 `metadata`、`title`、`repair`，每次使用新的空根目录。锁定二进制构建、fmt、注释、diff 全通过。严格 Clippy 仍报告既有 B/D 四个孤儿声明，`-A dead_code` 的诊断运行通过。ELF SHA256（`b2/delivery-binaries.sha256`） · 锁定构建（`b2/delivery-build.log`） · 严格与外围证据（`b2/delivery-clippy-strict.log`） · Clippy 诊断（`b2/delivery-clippy-diagnostic.log`）

## 前次接线交付

前次交付 `4d9534c2b315c00529343730eea2c127db4f4007`。起点 `5865f1d3e6185f3f5da5e178785a2b6e97c416e9` 已含 history、agent 和 storage。合并 `34757c8424aea5ddd909e2dcb93772149f770aaf` 的第二父是 entry `e0735f27a25c2df658ca4fcc1944ecbd6c9af403`。`73617387ee0a1c5a5d2c7d65bbd9471bead1a441` 是补接线与回归后的受审提交。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。交付树干净。参与范围由 `git diff --name-only R0..HEAD` 和双亲 diff 核验。合并冲突（`logs/remerge.diff`） · [逐机制](decisions.md) · 交付 SHA（`delivery.sha`） · [台账](ledger.md)

## 复现与原始证据

验证从本工作树执行。`isolated.sh` 建独立 user、PID、mount 和网络命名空间及回环，使用步骤专用 HOME、WING_HOME、TMPDIR 和 Cargo 缓存，去掉测试子进程编排身份与额外能力。Cargo jobs 2，禁用增量与 dev/test debug。`JOIN_TEST_RAM=1` 仅令用例临时数据走独立 tmpfs。真实网关、Provider 和故障注入器仅运行在上述回环，进程退出由命名空间和调用者共同收口。Cargo 本机 fork 写入专用 Cargo home 下的 `targets/`，日志中的 `CARGO_TARGET_DIR` 被忽略告警已核实。`R0` 的归档副本只移植两个正向测试探针，使用 R0 原产品实现。PY 仅用 `git show`、`git grep`。本轮用四路原始负对照加三项必要 R0 定向对照。

```text
J=T/C/join
"$J/isolated.sh" cargo build --locked --bin wing-gateway
JOIN_TEST_RAM=1 "$J/isolated.sh" cargo test --locked -p wing-gateway -- --test-threads=2
"$J/isolated.sh" cargo test --locked -p wing-gateway --lib storage::tests::resolve_and_history_open_are_stable_during_archive_moves -- --exact --test-threads=1
"$J/isolated.sh" cargo fmt --check
"$J/isolated.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
"$J/isolated.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings -A dead_code
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772 HEAD
python3 scripts/ci/comment_budget.py
JOIN_TEST_RAM=1 "$J/isolated.sh" "$J/coverage-delivery/run"
```

- 交付版普通全包 1001 项库测试通过，4 项大型用例由同 SHA 的插桩任务另行实际执行并通过，入口 4 项，doc-tests 完成。R0 的原两百万行拒绝断言通过，同量交付用例验证真实回退、新根写入、原物理文件前缀、S4 有序刷新、冷开及后续 Agent 写父 UUID。原盘 archive/restore churn 原 300 次移动对、600 次读取通过，耗时 13.94 秒。全包（`logs/delivery-full.log`） · 原盘（`logs/delivery-churn-nvme.log`） · 两百万行旧断言（`logs/r0-rewind.log`） · 两百万行正向原件（`logs/rewind_commits_past_two_million.log`）
- 生产覆盖率为 57,308/61,871（92.6250%），owner 9,165/9,999（91.6592%）、Agent 5,473/5,907（92.6528%）、storage 6,932/7,594（91.2826%）。分母为真实插桩生产 gateway ELF 与有 coverage section 的 production rlib 对象的映射源行并集。分子取独立执行的普通库、入口及四个大 Agent 用例。原始 LCOV 和归一后的逐文件表可复算。LLVM 导出有一条函数数据不匹配告警，统计只取源行映射。覆盖结果（`coverage-delivery/report.json`） · 原始导出（`coverage-delivery/production-zero.lcov`） · 普通插桩（`coverage-delivery/unit-lib.log`） · 大型用例（`coverage-delivery/unit-ignored.log`）
- 锁定生产构建、fmt、R0 范围 diff 和注释预算通过。严格 Clippy 退出 101，三条 B 和一条 D 孤儿声明。单次诊断放行 `dead_code` 后退出 0，另有 R0 三条 manifest unused-dependency 警告。交付仓库范围保持在 `session/owner/`、`agent/`、`storage/`。构建（`logs/final-build.log`） · ELF SHA256（`logs/final-build.sha256`） · 严格（`logs/delivery-clippy-strict.log`） · 诊断（`logs/delivery-clippy-diagnostic.log`） · 状态（`logs/delivery-status.log`）
- 真实 HTTP/WS 在首个 Ask 仍挂着时见齐 17 个工具调用且另一 SID 已完成。冷盘依次确认 58 行、17 个 Ask settlement、17 个 tool result。断连、重新订阅、取消和冷开留 56 行，16 项中断、1 项已答及 17 个有序结果。真实终态 fsync EIO 可见且无失败 `done` 盘行，输入 fsync EIO 对同 RID 输出失败终态及 WS 500，Provider 未收到失败输入，后继唯一确认并正常完成。十个回合与归档索引 67,111,308 字节冷开恢复、四个无关 live 发布下归档索引字节不动都过。Ask（`logs/delivery-wire-ask.log`） · 断连取消（`logs/delivery-wire-cancel.log`） · 终态 EIO（`logs/delivery-wire-terminal-eio.log`） · 输入 EIO（`logs/delivery-wire-input-eio.log`） · 归档（`logs/delivery-wire-archive.log`） · 归档与 live（`logs/delivery-wire-archive-live-overlap.log`）
- 既有定向回归在最终全包执行，包含五路冷开、五路独立 fork、原生 stage 固定双 reader 切点、等待 writer 取消、未确认不发布、长物理前缀、真实 EAGAIN 后 fork 名称清理、66 条入队、18 MiB 积压和关闭排空、41 Ask Wake FIFO、已确认 Done、Dream 代际。R0 两个新增正向探针分别在确认尾和 16 MiB Inbox 拒绝，记录在原件。初次合并测试编译发现 PendingView 夹具仍带估算元组，已修。长尾的首次正测错误地把 `done` 当冷重放公开事件，改用既有可公开的合法 `interrupted` 终态，18 个 RID、UUID、顺序和后继恢复实测通过。R0 尾（`logs/r0-tail.log`） · R0 Inbox（`logs/r0-pending.log`） · 确认尾（`logs/rework-history_owner_confirms_long_terminal.log`）

真实网关前后对照脚本以独占目录创建数据，以下命令可重放。`wire-archive/home/core/config.yaml` 来自本步骤真实协议测试生成的合成配置。`wing-gateway` 是受审版，`wing-gateway-final` 是交付 ELF。所有新输出根目录应是独立空路径。

```text
T=T
J=$T/C/join
site=$(python3 -c 'import site; print(site.getusersitepackages())')
cc -Wall -Wextra -Werror -shared -fPIC "$T/C/storage/index-gate.c" -o "$J/index-gate.so" -ldl
"$J/isolated.sh" env PYTHONPATH="$T/C/storage:$site" PYTHONDONTWRITEBYTECODE=1 python3 "$J/archive-cut.py" "$J/wing-gateway" "$J/archive-cold-old-repro" "$J/wire-archive/home/core/config.yaml" old
"$J/isolated.sh" env PYTHONPATH="$T/C/storage:$site" PYTHONDONTWRITEBYTECODE=1 python3 "$J/archive-cut.py" "$J/wing-gateway-final" "$J/archive-cold-final-repro" "$J/wire-archive/home/core/config.yaml" fixed
"$J/isolated.sh" env PYTHONPATH="$T/C/storage:$site" PYTHONDONTWRITEBYTECODE=1 python3 "$J/aside-slow.py" "$J/wing-gateway-final" "$J/aside-slow-final-repro" "$J/wire-archive/home/core/config.yaml" fixed
"$J/isolated.sh" env PYTHONPATH="$T/C/storage:$site" PYTHONDONTWRITEBYTECODE=1 python3 "$J/replay-boundary.py" "$J/wing-gateway-final" "$J/replay-boundary-repro" "$J/wire-archive/home/core/config.yaml"
```

## 审查与闭环

唯一 Reviewer `〔会话标识〕`，〔执行身份〕。收据和 `wing info --json` 确认直接父 SID `〔会话标识〕`、独立审查树和工具。05:29:19 派发，默认 `done,ask` 登记 441。一次 `wing wait ... --timeout 1800 --json` 返回成功，随后收到同 SID 整支静息 done，去重为同一审查报告。独立 20 项用例通过，复算受审 SHA 覆盖率 92.58%。按约定追加返修一次，无复审。[报告](review.md) · 收据（`review-audit.json`） · 长等（`review-wait-01.json`）

| 条目 | 处置和证据 |
|---|---|
| B1 Aside 已生成但被慢端改为 409 | 已修。`Core::aside` 完成业务后释放 RID，已创建的传输 receipt 交现有 TaskTracker 异步结算与错误告警。业务中断仍能取消未完成生成。旧版真 409，交付同样受控停读下健康端完整终帧、HTTP 200 和后继 interrupt，两个阶段均验证 shutdown。仓库独立验证写回执仍挂起时同 RID 可再次入场，首个回执实际失败可结算。旧（`logs/aside-slow-old.log`） · 交付（`logs/aside-slow-delivery.log`） · 组件（`logs/rework-aside_releases_request_ownership.log`） |
| B2 归档四次推进令 GET 409 | 已修清单和 stored summaries 两处。独立档案命名空间切面只与实际 move 可见性冲突，普通 live IO 和横跨独立 SID 的 move 正常并行。相同切面内绑定索引代、档案成员和单 SID generation，过期索引修复单独比对版本与原字节后落盘。第一次返修实验 GET 200 但旧 inode 与新成员时间混合，已绑定实际索引代，最终五行时间全部出现，后续 restore 成功。独立取消等待、旧 generation 拒绝、索引变更和实际 EIO 门保持。旧（`logs/archive-cut-old.log`） · 中间失败（`logs/archive-cut-final.log`） · 交付（`logs/archive-cut-delivery.log`） · 代际与取消（`logs/rework-archive_catalog_cut_cancels.log`） |
| B3 连接级预算、重绑与跨 SID 顺序 | C 当前 API 把接收者确定和单订阅切点保留在 Hub 发布端，已修 C 投影、回放、积压及大小叠加。每连接还需要真实联合投递接口，见下节。按最新 B 代码核对，后继验收不可用分域结果代替。B 门控原始复现（`../../B/join/logs/rework-owner-overlap-final.log`） · C 真大回放外围阻断（`logs/replay-boundary.log`） |
| B4 严格门禁 | 四个无生产调用者的声明跨 B/D。按原文件归属交接，最终重验严格、诊断、fmt、diff 与注释。严格（`logs/delivery-clippy-strict.log`） · 诊断（`logs/delivery-clippy-diagnostic.log`） |
| S1 正常 EOF 与真实失败 | C 流在有序 terminal、dropped IDs 后产正常 EOF，显式失败保留真实 kind/detail，取消不混同正常结束。真 WS writer 的 EOF 映射和其他绑定继续收帧由 B 与 Manager 合流验收。交付全包（`logs/delivery-full.log`） |
| S2 长尾索引锁 | 已改逐节点短借用。历史切面的 ordinal 和被拒根版本不随当前 live tip 改动。门控首节点读后暂停，在原任务阻塞时同 SID 冷切面和另一 SID 回合完成，途中取消后再次取齐 18 条，非 terminal 分支仍要求 Reopen。定向（`logs/rework-history_owner_confirms_long_terminal.log`） |
| S3 首消费端物化时取消 | 实际将首个共享初始化挂在 blocking 闸上，取消该订阅，第二端在闸仍关闭时取得同一 refresh、同 UUID 仅见一次且后续直播有序。再放闸使原 worker 退役。定向（`logs/rework-shared_refresh_deduplicates.log`） |

## Manager 合流的最小接线与联合验收

- B 连接级投递。`boundary/event.rs::{EventSubscription,ConnectionRegistry,PreparedSessionBinding}` 和 `session/api.rs::SessionHttp::subscribe_socket` 负责连接/绑定接口，`session/http/routes.rs::subscribe` 负责初始前缀提交。当前 B `3c8fafbb` 的 `platform/ws/{registry,connection,queue,wire}.rs` 在 `Client::forward` 才对独立 SID feed 编码、排队，无法约束 C 发布端已选中但等待物化的内容。连接级端口须接到 C `owner/stream.rs::{Hub::publish_group,activate_socket,publish_aside}` 与 `owner/mod.rs::subscribe_session` 的接受切点。由同一物理连接 FIFO 完成一次按实际分片待发字节记账至写完，涵盖初始、refresh、后继与 receipt。保留 Python 8 MiB 软分片、16 MiB 单帧硬点及每连接 128 MiB 包含在写项。要测同连接 A 的大型物化被门控时 B 的小事件顺序、带在写项恰好 128 MiB 和加一字节只回收该连接、第三个健康连接继续。重绑按曾进入同一连接的发布身份去重，旧筛选未接受的新筛选事件须交付，复用 B 的 `probe/overlap.py --expect-once` 两种筛选验收。当前 `SocketFilter.active` 仅匹配 Aside 回执实例，单靠它不能解决重绑期间重复和缺件。
- B EOF。把 `session/http/routes.rs::subscribe` 对正常 owner `None` 的 `Unavailable` 转换去掉，并在 `platform/ws/connection.rs::forward_subscription` 只对真正错误结算失败，正常结束仅退役精确绑定，让已收帧由 writer 自己结算。继续区分取消/替代代际。以旧运行时 drain 或受控 owner 关闭测试慢 writer 前后的 terminal、dropped IDs、同连健康绑定及关闭原因，保持真实 Err 可见。
- B HTTP 与编码。归属 `session/http/{budget,wire,routes}.rs` 及 `platform/ws/wire.rs`。删跨 C 无用户的 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes`。若 B 收掉旧预算模块，迁移 `event_resident_bytes_bounded` 给 C 的 `owner/stream.rs::inline_clone`、`owner/live.rs::prepare_snapshot`，耗尽分支仅决定 offload。最终 C 已用 88,081,389 B 合成 JSONL 真网关验证冷开 200、R0 外围 HTTP history/initial replay 503，随后同连接 `context_stats` 正常。owner 对同量 NUL 逐条重放验证通过。用联合候选复验实际大 GET、完整 WS 分片重组及后继直播，不能由 C 阳性推导 B 已核销。
- D Provider/Memory/Audit/Wake。删除 `provider/token_count.rs::TokenCount::storage_bytes` 孤儿，保留实际 token 编解码。Provider、Config、Tools 的既有 C 接口 `ModelProvider`/`ModelLease`、`ResourceSource`、`ToolExecutor`/`ToolEvents`/`ToolFeedback` 已对 R0 可编译。`services/mod.rs` 与 `services/memory/mod.rs::Port::read_memory` 接 `Storage.memory_reads`，初始化、写、索引刷新继续走 writer。核验默认正常 HTTP GET 在真实 WAL 写锁持有时完成及 34 个读请求全部结算。`platform/gateway.rs`、`services/ops/{mod,audit}.rs` 配 Audit 独立同库 writer，真实 SQLite 锁保持原语义，Wake 只读可接 `Storage.usage_reads`。`services/wake/mod.rs::enqueue_signal` 到 target 打开 `SessionPort` 原装配入口，确认 owner handoff 后无旧工位／字节拒绝，联测真实 Wake → 目标历史确认、取消不重复、旧 Ask/Done 撤销、归档 cutoff 和 Shutdown。C 不修改 B、D 装配文件。
- 严格全目标 Clippy 与 B/D 一体网关验证仍需在 Manager 合流提交运行。独立 verify 的六项冻结验收待从本交付随后运行，未用本轮用例替代。归档切面会在缺失或损坏索引时等实际元数据及标题恢复，同 store move 在一致快照冻结期间等待。内部无界积压仍可能增长至连接交付落地、取消或关闭；极端文件工作取决于真实 OS 线程、描述符和 IO 限制。

## 阶段二 · D 正 B10、架 B5/B7 与 C 正 S3、架 B5

本轮提交 **`840140574216e26b46dc32e29fe268c81ef29fe4`**，父 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。从干净的 `799ac0264302c6fe1f68ace4c996f8040a8467d5` 直接快进。交付只含 `agent/aside/tests.rs`、`agent/compact/tests.rs`、`provider/token_count.rs`。提交（`phase2/product-commit.log`） · 祖先（`phase2/ancestry-final.log`）

- D 正 B10／架 B5/B7。原装上游同输入复现两处失败。Aside 用原 262,145 字节验证实际安装、完整 prompt 和来源字节数。Compaction 原九条 delta 和截断都保留。真实 Retry 消费方先等草稿重置确认，再发布 notice 和发 ACK。放行后 Provider 有序记录 Retry、只发一次后继请求并持久化唯一替换。关闭闸时取消先使真实 Provider 归零，放闸后无 notice、重试或错误草稿落盘。原负载、故障和取消检查交付时通过。[对照和命令](phase2/verification.md) · 回环请求摘要（`phase2/product-loopback-index.log`）
- C 正 S3／架 B5，D 架 B7。移除 `TokenCount::storage_bytes` 和旧 Agent 帧夹具。310 位精确 token 数、JSON 报告和 pending 编解码、OpenAI／Anthropic 同步及流式使用量均通过。严格 Clippy 只剩 B `session/http/budget.rs` 九条 lib 诊断，含三条 lib test 重报，保留实际在用的 `event_resident_bytes_bounded`。无 lint 豁免。严格日志（`phase2/product-clippy.log`） · [B 最小接线](phase2/verification.md)
- 锁定构建、121 项 Agent（5 个原有 ignored）、另六项 token/ACK/ReadImage、fmt、注释、diff 均通过。D 历史 16 张 ReadImage 失败在完整基线及交付的定向检查均通过。全包、五项 ignored 与新覆盖率待汇合验收。原 D Todo 顺序、传输/owner/stream、DB 读、Audit、深历史维持原分工。交付树和设施树干净，相关进程退出。设施独立提交 `f92dd001d4ed270629048c3901c800efe1598e6f`。[验收](phase2/verification.md) · [台账](ledger.md) · [逐项决定](decisions.md) · 静息（`phase2/process-cleanup.log`）

## 阶段三 · C 正 B1／C-S09 的 metadata 交易接线

交付 **`cf9d724a5a70a82b90ba29cfa9585f59cbb682ce`**，直接父 `d614cd81f22a50078d127a76540f1d6036296096`。仅修改 `storage/disk.rs`、`storage/session/metadata.rs` 和同模块测试。工作树干净，相关进程退出。提交（`phase3/product-commit.log`） · 静息（`phase3/process-cleanup.log`）

- 已存在 metadata 更新在 storage job 中同步两份独立暂存文件，收齐物理结果后重新核验目录、旧 image 和两份暂存的身份。Proof 无覆盖发布，保留三个目录屏障及原先未知写、恢复、同 SID 锁和取消语义。定向回归覆盖落盘后抢占、真实 IO 错误、取消、归档／恢复和 cutback。[交易与边界](phase3/mechanism.md)
- 夹具哈希与 `d614cd81` 相同，原 1024/1025 两批一次 90 秒及完整 ACK／原文／落盘断言通过。交付普通原盘 **53.436 秒**、LLVM 原盘 **56.284 秒**，同次基线为 74.658／85.911 秒。两份同步采样均记录 10,415 次成功 fsync，交付 2,059 对暂存区间重叠合计 **10.755 秒**，三道目录屏障顺序和次数吻合。Entry 的 LLVM 超时仍属历史样本，盘时延波动仍是风险。[原盘和采样原件](phase3/verification.md)
- 普通原盘存储 **137/137**、LLVM metadata **5/5**，锁定构建、fmt、注释及 diff 通过。严格 Clippy 仅 B 的 `session/http/budget.rs` 原 9 条声明（lib test 重报 3 条）。线程启动／盘错误保持可见，未设置新配额。整包、五项大型用例及完整生产覆盖留汇合终验。[门禁和 B 最小接线](phase3/verification.md) · [台账](ledger.md) · [决策](decisions.md)

## 阶段五 · C r6 与 B r5 可合入双亲版

取 `refactor/rp-C-merge` 的 **`82fa09652293462f863481d47a061d3bdfd36520`**。第一亲 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`，第二亲 `d0941683c53ecc11a9d3904b7496767dca10c9d3`。工作树干净，隔离进程全部退出。真实父链（`phase5/merge/parents.sha`） · 静息（`phase5/logs/process-cleanup.log`）

- 唯一冲突在 `wire.rs`。保留 C 泛型双端控制帧、8 秒同一业务帧、同载荷 Pong、非业务失败及 B 的订阅结构和业务断言。首次编译发现 C 父测试引用已删除的 `disk::json_object`，一行改接生产 `disk::read_metadata` 后同一双亲树通过。自动合流核了 tip 锁外帧准入、128 MiB 连接实际帧账、快照/实参校验、owner ACK 和存储深历史。[冲突与接缝](phase5/merge-notes.md)
- 34 项定向库测试通过。原 1024/1025 两批在 **52.140 秒** 内完成，归档 300 对、并发 resolve/open 600 对在 **14.103 秒** 内完成。真实 134,218,621 字节首次超限保留 HTTP 200、慢端 1013、独立健康请求与同名重连。锁定构建、fmt、注释、双父差异和严格 Clippy 均通过，四条旧 manifest 警告仍在。[实测与原件](phase5/verification.md)
- 未决是原 Agent 接通远端宽值直发后的全包原盘、LLVM、覆盖与 B 真实工具待发计费。原盘 ACK 和归档时长仍随负载波动。设施头 `eb672faa70a0158e8d651786c4ce319b28dce064`。[台账](ledger.md) · [逐项裁决](decisions.md)

## 全局正 S1 · 存储 worker 物理退场

交付 **`9d338ee836c9934f4d8b949470152c6c3e3a6fc6`**，直接父 `44562e4b166291e3ea8d2415332e04e8a989cde8`，`refactor/rp-C-merge` 干净。仅存储执行器和对应回归。原生工作结束后仅接手已经登记的异常 cleanup，或原锁内撤销接管资格后退场。上报异常仍由原 actor/回执结算。提交（`global-s1/product-commit.log`） · [源码判据](global-s1/mechanism.md)

交付在五个冷读真实 open 被扣住时，第六 SID 先完成。全部请求和正文检查结束后六个受观察 TID 全从健康网关退出，冻结同输入六个均存留。下一真实 storage `pthread_create` errno 11 外显为 HTTP 503，恢复进程软限后独立冷开和读回通过。原盘 146 项存储、原 300/600 轮转、Owner 五冷开、满 Tokio 512、锁定构建、fmt、diff、注释和严格 Clippy 均通过。[四端和用例](global-s1/verification.md) · [原项交接](global-disposition.md)

线程创建开销仍随真实工作量变化；全包和重负载待合流复验。D 默认池成员、Xdeep aux、Owner ACK 与 WS 留原单独任务。进程清零，设施和产品树均已核。静息（`global-s1/logs/process-cleanup.log`） · [台账](ledger.md) · [决策](decisions.md)
