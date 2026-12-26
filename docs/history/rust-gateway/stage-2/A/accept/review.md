> 来源 `T/A/accept/review.md`，原件第 1–60 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A3 独立正确性审查

审查对象为设施提交 `47e466f12ea0e9acf4b2c283cd0174e0685f63e2`，tree `47468af3de53612f38a0a558ed11fb48a16916a0`。**3 B、5 S，当前版本暂缓作为 R1 正式验收设施冻结。** 仅 Hook 原场景的合法路径一定会触发设施误报。源树结束检查和并行进程归属也有可复现的判据缺口。执行者处置 B/S 后，以新的设施 SHA 和证据运行目录交接。

唯一行为基线是 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。独立 Hook 为 `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`，R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`，Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf` 仅作性能参照。历史 `handoff13.md` 仅用于追溯判据。本轮执行的是只读源码、Git 对象与原件核对，未运行正式验收或容量。

## B · 阻断冻结

### B-01 · 仅 Hook 的存储故障场景必被进程审计判为越界

- **位置及范围**　`probe-audit.py:87–91`，仅 Hook 全量 `make test-probe` 及其 `pair` 审计。`test_probe_config_boot.py::test_assembly_failure_degrades_with_a_named_problem` 在固定 Hook `test_probe_config_boot.py:152–207` 把普通文件放在 `probe/wing_home/core/sessions`，显式传 `WING_SESSIONS_PATH=""`，要求进入 setup、报具名 runtime 问题，撤障后同进程恢复并保留 auth 回执。
- **证据**　固定 Hook `wing_probe/env.py:1099–1109` 将 `env_overrides` 覆盖到子进程环境。`observe.py:47–60` 会记录空值，因为它检查键存在。`probe-audit.py` 对这个空值执行 `Path('').is_relative_to(run)`，离线求值为 `False`，即使原场景全绿也会抛 `gateway environment escaped`。PY `config/loader.py:22–29,36–46` 和 R0 `config/mod.rs:210–232` 都将空值解析到各自隔离 `WING_HOME/core/sessions`。同一审计还用纯词法父路径检查，离线确认 `run/../outside` 可以通过当前检查。
- **修法及验证**　落盘保留原始空值，按原解析规则核验有效会话根，同时核对真实 `cwd`、`HOME` 和 `WING_HOME`。使用规范化后的物理路径判断包含关系。用固定 Hook 原 selector 的进程和 setup 证据验证空值通过，并离线核对越界路径拒绝。保留原场景全部业务断言和原始退出。本轮收集含该节点，`smoke-xdist-02` 只跑 Fleet 和 Python coverage 两例，未触及此分支。

### B-02 · 源树结束检查可把已污染的树记录成干净

- **位置及范围**　`gate-inside:7–14`，影响 release、default、probe 和 coverage 的结尾源树证明。`source_snapshot` 会在 `EXIT` trap 的 `&&` 左侧被调用，Bash 在这个调用上下文停用函数内 `errexit`。若受测步骤结束时留下任何既有跟踪文件的修改或未跟踪文件，`git status` 的断言失败后仍会输出 HEAD、tree 和三个锁定文件的哈希，这些字节可以与开始快照相同。
- **证据**　用等价的只读 Bash 片段复核，函数中清洁断言失败、后续快照相同时，整个 trap 仍退出 `0`。五组原件所能提供的正常开始/结束比对与此反例不冲突。`gate:25–27` 又把 release 的两个相同快照与退出 `0` 当成双树的产物绑定条件。典型时序是阶段一度改写 Rust 源文件并完成构建，结束未恢复，后续双树仍接受该 ELF。
- **修法及验证**　在函数内显式检查 Git 命令本身的退出与其内容，任何失败立即 `return`。在收尾显式保留原命令退出、收尾退出和最终准入，确保出现源树漂移时阶段无绿。用设施自检覆盖干净、跟踪源码变化、未跟踪文件、Git 调用失败及原测试先失败五条路径。正式入口的源树只读可行性由各阶段原命令决定，结尾检查应单独成立。

### B-03 · 并行同端口可错领进程，双树证明没有强制核完每个普通监听

- **位置及范围**　`gate-inside:32`、`observe.py:35–60,82–94`、`probe-audit.py:59–139`，影响 default Probe 与两棵正式 Probe 的进程归属。现有匹配从任意 trace 中按 `(exe, -p port, stamp >= spawn.at)` 取最早成功 exec，没有以实际 pytest worker 的 spawn 子 PID 限定候选，也没有按用例结束或进程退出截断。全局只要求至少一个普通候选监听，单次缺监听仍可进入有效结果。
- **证据**　PY `wing_probe/env.py:181–188,860–875` 明确指出先 `bind(0)` 后释放的窗口及同端口碰撞。具体交错是 worker A、B 取得同一已释放端口，A 先进入 Popen audit 后暂停，B 先 exec 并成为真实监听者，A 后 exec 遭端口碰撞。A 的记录可领走 B 的 exec。轮到 B 时会因同一 exec 已领用而将整批标成取证异常，或因时间和条目差异产生错误归属。原 Probe 还跑 `test_gateway_single_instance.py:38–91` 的同根第二进程，换空闲端口仍必须返回 `75`、原进程继续健康，这个正常无监听结果必须核到对应进程的实际终态。
- **修法及验证**　以 Popen 发起者 PID/TID 和其 fork/clone 子代关联 exec，按尝试、进程终态和 socket inode 核对监听。区分原场景明确断言的退出拒绝、原 Probe 识别的端口碰撞以及缺证，普通启动缺证应影响该节点的归属。执行者可离线用同端口交错和实例锁 `75` 的证据小样校验匹配，再用原入口保留真实退出和 holder 健康响应。沿用 PY 已有行为，不加重试或串行化。两份 Python 烟测的现有审计已从原始记录复算一致，只覆盖各自端口和少数进程的正常匹配。

## S · 准入或证据缺口

### S-01 · 复算未把默认门禁、双树与覆盖结果绑定到同次 R1

- **位置及范围**　`README.md:17–37`、`gate:19–28`、`probe-audit.py:34–37,142–158,183–231`、`coverage/score.py:127–138,193–219`。子入口各自有身份校验和部分原始退出，复算命令缺少一个共同的预期 R1、设施 SHA 和新运行标识。`default` 从插件导入路径反推 repo，未调用 `confirm_source`，不消费 `isolate.exit`。`pair` 对两侧 `candidate.sha` 和 `binding.sha256` 只做字节相等检查，未在独立复算时把候选 SHA、release 成功及前后状态重新连起来。覆盖 scorer 校验自己的 receipt，无从确认它属于本次送审 R1。把另一批同机完整证据目录作为参数即可产生独立成绩，汇总时有串批风险。
- **修法及验证**　正式入口和复算消费同一份运行清单，核对设施 SHA/tree、预期 R1 SHA/tree、PY/Hook、各独占目录、实际 release 摘要与对应退出。给 pytest、Make、隔离、解析有效性和最终准入各自保留状态。对原生失败同时保留已完整采到的节点证据，避免一次归属异常使整侧只留下异常栈。用既有烟测原件核对绑定格式，并验证错候选、跨批目录、缺失或非零外层退出会被拒绝。当前仅离线复算了两份 smoke 审计和 LLVM receipt 的 30 条文件摘要。

### S-02 · 仅 Hook 的差异清单可索引首败，尚不足以闭合逐项归因和复跑

- **位置及范围**　`README.md:48–49`、`contract/hook-candidates.tsv`、`probe-audit.py:164–179,226–231`、`observe.py:113–122`。脚本以历史 selector、BASE `failed` 和 Hook `passed` 生成候选，无阶段筛选，因此 BASE setup 或 teardown 的独立失败也会进入 Hook 候选。`README` 规定人工核对，尚缺实际同绑定单 selector／原组复跑入口及逐项归因证据字段。`LD_PRELOAD` 和文件副本能记录配置，但现行 syscall 列表不能独立证明触发 `prepare_input` 的真实 FIFO 等待和释放发生在哪个 PID/TID。
- **证据及修法**　固定 Hook `_steer_prepare_gate.py:100–119,140–173` 明确读取真实 ready PID、release 和 ack，并据候选 ELF 的符号区间安装闸点。保留该证据以及 Hook 对收尾、UUID、工具顺序和持久史的原判据。只在对照首失败阶段和断言、固定 Hook 源码改动、同 release 对树结果及本轮保留的混合断言均对齐后做归因。对需要证明实际闸点的场景保留同 PID 的 FIFO 等待和释放原件。补设施复跑说明及记录格式，要求新运行 ID、同 ELF、同冻结测试树、原 selector 和原阈值，前次退出持续可见。离线按已冻结节点复核 30 个 selector 唯一且都存在，未重跑这些场景。三条 Python 日志路径与一条 SIGUSR1/Python shard 原断言仍应各自照实计入本轮结果。

### S-03 · 强制实时转储改变原判据的故障面，且全绿现场未确认留存

- **位置及范围**　`gate-inside:75,79,82`、`README.md:44`。固定 PY `libs/wing-probe/conftest.py:77–84,169–191` 的原默认是 `on-fail`。强设 `PROBE_DUMP=always` 会让原本通过的 fixture 在 teardown 执行 `instance.dump()`，而 dump I/O 错误会进 `problems` 并引发 `ProbeInvariantError`。Probe 局部 `pyproject.toml:56–58` 的原 tmp 保留策略为 `failed`，因此始终生成转储也无法单凭该变量保证已通过节点的转储持久留存。
- **修法及验证**　正式入口维持原 dump 触发语义，捕获原始 phase、失败栈及失败目录。如需保留通过现场，用设施独立收集与退出可见的证据步骤，并记录实际归档完整性。补一条能够区分业务 teardown 失败和归档失败的验证，保留两者的原退出。两份烟测验证了选定场景的进程轨迹，未覆盖 `PROBE_DUMP=always` 的原始 teardown 行为。大范围 `strace` 的同步开销也应记录，出现原时限失败时保留现有结果并按同判据作定向复查。

### S-04 · LLVM 烟测尚未验证决定生产分母的分支

- **位置及范围**　`fixtures/llvm/crates/wing-gateway/src/lib.rs:5–8`、`llvm-smoke:8–20`、`coverage/archive_map.py:9–43`、`coverage/scope_inventory.py:189–204,297–303`、`coverage/score.py:73–114,187–219`。真实 `llvm-smoke-04/unit.lcov` 和 `production-zero.lcov` 的 `src/lib.rs:6,7,8` 均已列入映射，前者的命中为 `0`。因为 bin 单测链接普通 lib，这三行虽然标记 `cfg(not(test))`，仍在单测对象映射。`score/result.json` 各文件 `normal_only_mapping` 为空，且 rlib 原件只有一个带覆盖段成员。当前烟测证明了普通对象提取、排除简单测试块、零命中和低于 90% 的拒绝，暂未证明若丢掉生产独有行会被发现，也未覆盖多成员合并、区域重合和高覆盖但 harness 失败的拒绝。
- **修法及验证**　在设施夹具中以 bin 的 `cfg(not(test))` 生产入口产生真实的仅生产映射，断言该行进入 `normal_only_mapping` 且保留在分母。再以可离线复算的多成员样本、测试专属区间和失败 harness 样本钉住关键分支。保留当前整数 90% 及按路径/行号去重的 `unit ∪ production` 公式，另列未映射 Rust 和 SQL。R1 正式 score 仍需从同 SHA 的两个完整单测 harness、生产 bin 和 rlib 原件重算，本轮夹具结果不得用于推断网关生产覆盖达标。

### S-05 · 默认 R1 Probe 将新增节点误判为冻结双树漂移

- **位置及范围**　`probe-audit.py:159–163,212–219`。默认 `make test` 经 R1 自己的 `Makefile` 和 `scripts/collect_output.sh` 执行 R1 Probe。离线审计却强制该集合逐项等于冻结 PY/Hook 的 1,067 项。若 R1 增加回归、原默认入口完整执行且通过，审计会因新节点拒绝整批。若本次 R1 的集合确实未变，现行判据可用。
- **修法及验证**　双树继续严格使用已冻结的同序节点清单。默认入口另留同 SHA、同配置的收集清单，与 R1 实跑双向核对，逐项交代原节点缺失或删弱和新增回归的来源。用仅含合法新增节点、缺失原节点和 worker 收集漂移的证据小样验证处置。本轮 `collect-base-01` 和 `collect-hook-01` 两侧逐项同序，各 1,067；无可用的 R1 默认收集原件。

## N · 已核对与判定边界

- **原入口与排除**　固定 PY/Hook `Makefile:108–125` 的原入口为每树锁定构建 CLI、`WING_BIN` 指本树 `target/debug/wing`，随后 `uv run pytest libs/wing-probe/ --timeout=120`，按原公式 16 核为 24 worker、`loadfile`。R0 `Makefile:47–57` 和 `scripts/collect_output.sh:21–29,138–194` 对应 `make check/test` 和独立分组状态。固定对象差异 SHA-256 与契约一致，为 `1e7626c1e3afaa0b6ed393b72bf4f78eeb6d5143a07827d76c41ab2ce89e5ce1`。Linux 大小写敏感文件系统上的原跳过有 PY `test_no_deferred_materialization.py:125–130` 的直接判据。固定 Fleet 三例自身启动同树 Python `_fleet_gateway.py`；替身与固定 Python 的结果只有这一归属。两份 collect 退出均为 `0`，对应原件没有 `dry.log`，因此原 Make 命令形状已从精确对象静态核对，尚无这两次 collect 的 `make -n` 实证。
- **正确性同步与资源控制**　设施提交位于独立验证库，检查文件未触及产品同步或接入产品配额。测试 worker 配置源自原 Make，Cargo jobs 为本任务编译约定，两者不支配网关业务请求。PY `gateway/frames.py:33–39` 的 8 MiB 软阈值、16 MiB 硬阈值与 `gateway/server.py:644–709` 的每连接 128 MiB 待发语义须保留。R0 `platform/ws/queue.rs:379–430` 的同连接入队顺序和全局预算/条数配额需分别用交错与 PY 依据判断。若把初始批次逐条发布且没有顺序同步，另一生产者可在快照前缀与后续初始化事件之间插入同连接事件，破坏原顺序。若去掉同数据根实例锁，旧监听先关闭、旧网关仍落盘时，新实例可追加同一历史而分叉，PY `gateway/instance_lock.py:3–24,195–208` 和固定实例锁场景已有依据。Wake 的 `WakeWrite` 要原子协调开始、见到在写和关闭，避免一方已关闭并确认，另一方用此前读到的 Queued 状态开始迟写。绕开样本中的配额复现不能证明这些同步可删。
- **实验证明力**　节点清单 SHA-256 为 `e70f0c5a99c38cd30e9d2fd4d531afee7531418a3272787e17bf81e1fd7d2f94`。`smoke-python-01` 一项通过，`trace.103` 同 PID 监听 `45871`、收到 SIGUSR1 后 SIGKILL。`smoke-xdist-02` 两项通过，两个固定 Python Fleet 监听和一个普通 Python 监听，worker、阶段和原记录一致。`llvm-smoke-04` 两个各一例 harness 退出 `0`，夹具为 `6/9`，score 拒绝 90%，外层烟测预期退出 `0`。早期 `llvm-smoke-01` 的对象提取错误和 `llvm-smoke-02` 的外层断言错误原样留档。五组样本显示专属环境和不同于宿主的 PID、网络、IPC、挂载命名空间，网络仅有 loopback，LLVM 烟测 checkout 为只读。未验证 R1 全量、真实 Rust 候选监听、生产覆盖或跨越任何 R0 业务阈值后的进入时序与完成质量。

待执行者处置 B/S 后冻结复跑设施。正式 R1 准入仍需以同次明确候选的 default、原版/仅 Hook 全量、原退出及生产单测覆盖原件裁决。移除 R0 配额和保留正确性同步的行为结论仍须联读独立域实证。
