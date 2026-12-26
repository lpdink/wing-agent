> 来源 `T/C/storage/handoff.md`，原件第 1–122 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C storage 最终交接

首轮独立交付 `32d2b78d74ee0dfd9fd3cae8124d5e0265595619`，父提交 `1bc118baa91a13d0034e7793e5461b17014bfc5a`。独立审查对象 `6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3`。三个提交可按该顺序接入，全部仅修改 `crates/wing-gateway/src/storage/`。工作树 `rp-C-storage` 已验干净。提交序列（`commits.log`） · 工作树状态（`final-status.log`） · 二进制散列（`binaries.sha256`） · [逐机制](decisions.md)

## 复现和原日志

在 `rp-C-storage` 执行下列命令。`isolated.sh` 只作用于本次验证子进程，建立独立 user、PID 和网络命名空间、回环、HOME、WING_HOME、TMPDIR 和 Cargo 缓存，取消测试进程的 capabilities 并清除编排身份。它保留普通权限测试的失败信号。`STORAGE_TEST_RAM=1` 仅替换测试临时数据到私有 tmpfs，源码和产物仍在工作树/步骤目录。原始源码快照和交付源码均实际编译。输出日志位于本目录。

```text
step=T/C/storage
"$step/isolated.sh" cargo build --locked -j 2 --bin wing-gateway
"$step/isolated.sh" cargo test --locked -j 2 -p wing-gateway --lib storage:: -- --test-threads=4
"$step/isolated.sh" cargo fmt --all -- --check
"$step/isolated.sh" cargo clippy --locked -j 2 -p wing-gateway --all-targets -- -D warnings
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772 HEAD
STORAGE_TEST_RAM=1 RUSTFLAGS='-C instrument-coverage' LLVM_PROFILE_FILE="$step/coverage-final/%p-%m.profraw" "$step/isolated.sh" cargo test --locked -j 2 -p wing-gateway -- --test-threads=4
```

- 原盘 129 项 storage 全过；私有 tmpfs 插桩同版 958 项库测试和 4 项入口全过。覆盖率以这两份插桩测试二进制为对象，将 profile 合并后对生产路径按文件的实际映射行汇总，剔除 `tests.rs`、`tests/` 和 DB 测试专用 `seams.rs`、`contention.rs`。storage 7281/8045 行，90.503%；网关 66283/71771 行，92.353%。此为单域源码版本的映射测量，合并后的产物另行取证。原盘（`final-storage-nvme.log`） · 整包（`coverage-final/full.log`） · [覆盖率](coverage-final/counts.txt.md) · 逐文件原件（`coverage-final/summary.json`）
- 锁定二进制构建、fmt、Clippy、diff、注释扫描通过。Clippy 期间 Cargo 另报既有清单 `image`、`tracing-appender`、`walkdir` 三个依赖告警，退出 0。构建（`final-build.log`） · fmt（`final-fmt.log`） · Clippy（`final-clippy.log`） · diff（`final-diff-check.log`） · 注释（`final-comment-budget.log`）
- 首次 R0 原版存储 113/113。独立 R0 复制品仅加测试探针，六个新正向探针均按旧行为失败。补测单独区分 8 前台、2 后台、64 接纳、文件编码 256 MiB、trace 聚合 256 MiB，以及两个长度拒绝，旧端均稳定触发。R0 原版（`r0-storage.log`） · 同新探针（`r0-positive-probes.log`） · 分机制（`r0-isolated-ledgers.log`） · 长度（`r0-address-lengths.log`）
- 中途 R0 与初审 SHA 在原盘均出现旧 30 秒 churn `Elapsed`。初审 SHA 的 tmpfs 另复现目录身份用例，R0 在同 tmpfs 同样失败。交付已经改为创建流捕获真实目录身份，并保留旧 churn 30 秒与原 300 对移动、600 次读取。最终原盘及私有 tmpfs 全数经过。早期测试曾因 user namespace 根权限绕过文件权限用例，改用 `setpriv` 后同一权限用例通过。保留早期日志，未调整业务超时或测试负载。R0 churn（`r0-churn-alone.log`） · 初审 SHA churn（`r1-churn-alone.log`） · R0 tmpfs 目录身份（`r0-catalog-tmpfs.log`） · 最终原盘（`final-storage-nvme.log`）

真实网关的脚本和运行方式如下。Provider 与实际 HTTP/WS 均在独立本机回环，不调用编排网关。fixture 使用本步骤的合成路径。十个会话先各自建立订阅，随后十个回合并发发出。这让网络协议验证越过已知上层订阅投影拒绝，存储的 70 SID 同时进入由单独实测承担。

```text
probe_site=$(python -c 'import site; print(site.getusersitepackages())')
export PYTHONPATH="$probe_site" NO_PROXY=〔IP 地址〕,localhost no_proxy=〔IP 地址〕,localhost
"$step/isolated.sh" python "$step/protocol.py" "$PWD/target/debug/wing-gateway" "$step/protocol-replay" r1
cc -shared -fPIC -Wall -Wextra -o "$step/index-gate.so" "$step/index-gate.c" -ldl
"$step/isolated.sh" python "$step/index-race.py" "$PWD/target/debug/wing-gateway" "$step/index-race-replay" "$step/protocol-replay"
cc -shared -fPIC -Wall -Wextra -o "$step/history-eio.so" "$step/history-eio.c" -ldl
"$step/isolated.sh" python "$step/history-eio.py" "$PWD/target/debug/wing-gateway" "$step/history-eio-replay" "$step/protocol-replay/home/core/config.yaml"
```

- R0 与最终二进制都完成十个并发回合的 HTTP ACK、请求 ID、WS 顺序和单次 committed。R0 读取 67,111,308 字节的有效 archive index 时十个时间字段变空，冷恢复返回 `503 archive move index update is pending`。交付版保留十个时间和十份完整冷恢复数据。真实索引读取栅栏中四次无关 live 发布均返回 200，释放后归档 GET 200 且索引逐字节不动。R0 协议（`protocol-r0-verified.log`） · 交付协议（`protocol-delivery.log`） · 归档读取交错（`index-race-delivery.log`）
- 单次原生历史 `fsync` EIO 走真实网关，WS 有同 RID `turn_result` 失败、500 错误和 `done`。没有成功 committed 或上游调用，新回合正常，盘上只有新输入。另有真实 `RLIMIT_NPROC` 注入 `EAGAIN` 的 fork 回收，Unix 原生 `ENAMETOOLONG`，以及独立审查中的真实 `EMFILE`。所有子进程按隔离脚本生命周期收口。EIO 协议（`eio-delivery.log`） · 网关 EIO 原件（`eio-delivery/eio.log`） · 分域用例（`final-storage-nvme.log`） · [独立审查](review.md)

## 审查收据与处置

唯一正确性审查 `〔会话标识〕`，`codex/〔执行身份〕`，审查工作树 `rp-C-storage-review`。实际范围为 R0..`6582e4cd`，保留默认 done,ask。等候成功并收到该 SID 的整支静息 done，同一份报告收口。按约定无复审，返修由本树补测。派发（`review-run.json`） · 核实（`review-info.json`） · 通知（`review-receipt.json`） · 长等（`review-wait.json`） · [报告](review.md)

| 审查项 | 处置和补测 |
|---|---|
| B 归档 GET 409 | live 首次发布推进历史可见性，fork 只装入 live namespace；archive snapshot 用真正的 archive 版本。归档点查独立验证同 SID 代际，清单共享写 fence 仍在。四次真实 live 创建的索引读取闸与 `unrelated_live_publications_leave_archive_read_cuts_valid` 通过 |
| B EAGAIN 遗留 fork | 接管已登记清理义务，空闲工位耗尽且 OS 拒绝创建时把尚未执行的清理交给在途工位，关停跟踪其结果。子进程用真实软 limit 验普通失败仍有 EAGAIN 原因，旧名字未公开，恢复限额后异名完成、释放前置工位后同名可重建 |
| B Memory HTTP 读写及 32 阈值 | C 已交 `Storage.memory_reads`，实际写锁下 34 个本层只读快照先完成，写解锁后内容可见。D 的路由依然按本树原注入使用 `memory_db`，正常配线和外层阈值删除待 D/集成 |
| S 深层内存历史 | 磁盘 JSON 编解码深度检查限于磁盘。1100 层普通和 tracked append、读取、fork 落地到内存并逐层验内容；磁盘原深层有界错误测试通过 |
| S 外层 fork/history/归档投影 | 交 C owner 和 B。没有用较小请求批次替代底层正向用例。真实 HTTP 初测独立订阅曾得 503 `session read projection is busy`，存证 `protocol-r1b.log` |
| S spill 取消回执和替名 | actor 持有结果，直到调用者确认领取；取消或关闭时清理未领取的已发布文件。替名只因真实目标碰撞，取消写、正常 finish、未收回执、shutdown 与碰撞均通过 |
| S Audit 共用主连接 | 交 D/集成核验同库独立 Audit writer 和 Wake 结果。当前独立 usage read 的受控真实锁证据覆盖存储底座，未把该结果当 Audit 联调 |
| S 文件系统身份与 churn | creation stream 打开时绑定索引提示与目录物理身份，扫描后替换同名不会继承旧数据。原盘和私有 tmpfs 同轮通过。保留 R0 与初次交付的超时和原测试阈值 |
| S 试验证据边界 | 单独复现 R0 三个文件工位规则、文件编码账、聚合读账；没有把上游先受阻当成后续层实测。同 SID archive 排在已挂起的 12 次写后，放闸验证完整持久化及旧句柄错误 |

## 跨层接线和待决

- D 在 `crates/wing-gateway/src/services/mod.rs:83,221` 及 `services/memory/mod.rs:157,271,321,393–462` 带入 `Storage.memory_reads`。初始化、写、索引刷新仍用 `memory_db`，正常 `Port::read_memory` 和可独立的 trace 查询选择 `memory_reads`。保留现有 `sql::read_transaction`，无需增加外层 `BEGIN`。完成写锁下读取和 >32 HTTP 请求的原路复验。`services/memory/routes.rs:137,227–268,358–407` 的容量/请求体工作位归 D。
- D/B/集成在 `platform/gateway.rs:262–311`、`services/ops/mod.rs:59–65` 和 `services/ops/audit.rs:676–682` 核对 Audit 的独立拥有连接与关停顺序。Wake、Ops 只读可继续接已存在的 `Storage.usage_reads`，Audit 业务独立 SQLite writer 的初始化及 WAL 关闭需协调，保留 PY 的 Audit 自有策略。原路合成 Audit 持写锁期间用 Wake/control 查询验证。
- C owner 归 `session/owner/mod.rs:215`、`operations.rs:571–579,1961–1998`、`operations/fork.rs:12–13,149`、`history.rs:491` 和 `history/topology.rs:19–21,180–200`。整合时复验至少五个独立源的 fork 已开始、公开可构造的历史长批和正常清单/订阅；保留拓扑唯一与历史 ACK 顺序。
- B 归 `session/http/budget.rs:8`、`session/http/wire.rs:310–351` 的编码与快照受理。当前 64 MiB 真协议索引是磁盘上的有效 JSON，返回十条短记录。大 HTTP/WS 响应另用公开入口核验，保留 PY 出站分片策略。`boundary/storage.rs:94–110` 的 `ArchiveBudget` 默认值与 PY 一致，无需改变签名。
- 极端并发文件池依 OS 线程和 fd，已验证真实失败可见及已接手的 fork 清理能继续完成。空闲线程保留至存储关闭。真正归档目录连续变化仍可能触发已有有限一致性校验耗尽，最终是显式 `Conflict`。CPython 文件 JSON 与 Rust 的递归边界为近似对应，存储内存路径已消除该闸；公开上游的 JSON、历史和协议约束由所属层核对。

## 整组双审后返修

执行人沿用 SID `〔会话标识〕`。从干净 `32d2b78d74ee0dfd9fd3cae8124d5e0265595619` 快进到实际受审 `4d9534c2b315c00529343730eea2c127db4f4007`。交付分支 `refactor/rp-C-storage` 当前 `d1d93cf6af59f71239681084266baf2f08f4678a`，只包含可独立集成的 B1/S3。`refactor/rp-C-storage-deep-candidate` 是其单提交后继 `420466cd73c0091a7a82457e2e5e0083cd54b981`，存储 B6 可用于联动，公开集成仍被具体的跨域栈崩溃阻断。归档切面 B2 仍由 join 处理。此轮没有再派发或复审。[组审](../arch/review.md) · 安全交付 SHA（`group-fix/ready.sha`） · 深历史候选 SHA（`group-fix/deep-candidate.sha`）

| 组审项 | 验收和处置 |
|---|---|
| B1 名字和锁 | 常规操作按精确 SID，共享锁仍序列化同名跨后端和该 SID 的写、归档和 fork。认领之前和实际落盘后都按真实目录项和 inode 处理别名，恢复交错可用真实 journal 文件名辨认。原生文件系统若在 `/proc/self/fd` 回显用于打开的别名，目录项仍提供实际名字。真 HTTP 中受审版对另一大小写 SID 的 resume 在目录 fsync 闸期间挂起；交付在闸内得到 200 并读取正确 uuid/正文。不同 SID 三个 inode 已查，第一 SID 的 tag 释放后保存。隔离挂载 FUSE 用真实内核路径同时映射一个 inode 原生验证同份代际、双后端预留拒绝、归档/恢复和历史。普通盘同一测试另验两个不同大小写目录可独立认领。见 `group-fix/base-case.log`、`ready-case.log`、`casefold-fuse-mount.log`、`ready-native-alias.log` |
| B6 迭代历史 | 候选对常规历史的编解码、存储持有的记录、未接收和取消路径用迭代算法。输入字段完整保留，继续应用 32 MiB trace 单行和真实无效 JSON 语义。1100/1500 层真实冷开、分支、fork 并二次冷开通过。存储内真实文件追加、跟踪提交、条件追加、fork、坏行、确认及投影通过，四万层在 512 KiB 线程栈完成复制、替换旧字段、重编及析构。见 `group-fix/fixed-deep.log`、`storage-second.log`、`full-nvme.log` |
| B6 独立启用阻断 | 候选实际返回普通 `boundary::Document`（原 `serde_json::Map`）后，上层仍会递归释放树。四万层正常 JSONL 在默认后台的 `services::ops::catalog::log_time` 释放失败，记录 `SIGSEGV`/stack overflow，原始回溯在 `group-fix/extreme-owner-caller/gateway.log`。另以合法创建时间确保目录数据来自 metadata，真实 resume 和 branches 均为 200，随后 `/api/session/release` 经 `Live::close` → `Agent::close` → `agent::compact::Window` / `Vec<Arc<Document>>` 释放失败，见 `group-fix/extreme-with-creation.log` 及 `group-fix/extreme-with-creation/gateway.log`。当前交付保留受审版的文件深度失败，1100/1500 均 HTTP 500 后正常停机，见 `group-fix/ready-deep.log`。该上限仍需删除，但单独启用候选会使网关退出 |
| S3 原盘组合和定点交错 | 保留原 300 对 archive/restore、600 对并发 resolve/open_reader 和 30 秒期限。精确名 lookup 和下一步使用同一 lane 与阻塞作业，复用已有 lane 时避免第二次共享名字查找。没有移除 move 的真实 durability/ACK 证明。补了受控元数据/历史交错，检查 rename 前可见性、已放置未确认时同 SID 读取等待且可取消、旧快照和异名文件进展、确认和 ACK 后历史及旧代句柄。真实组合及原盘耗时见 `group-fix/ready-full-nvme.log`，独立原始 syscall 计数见 `../verify/evidence/r1/archive-probe.log` |

### 最窄跨层接线

- D `crates/wing-gateway/src/services/ops/catalog.rs` 的 `candidate` → `log_time` 当前消费 `HistoryBatch.lines`，释放第一条记录和剩余记录都需要迭代所有权。目录只需 `ts`、`created_at`，可在存储持有的安全包装内抽取这两个字段，或让消费端全量使用栈安全管辖。D 的 `services/memory/trace/worker.rs` 同样消费 `HistoryBatch`，复核丢弃与正常提交。
- C `agent/history.rs` 的 `History::ingest/finish` → `agent/compact/mod.rs` `Window` 当前保留原始 `Arc<Document>`。释放、撤销、重载和覆盖必须把最终所有权导向迭代析构，同时替换针对整棵树的递归复制。C `session/owner/history/topology.rs` 的 `PreparedRow` / `Node` 与 `operations/fork.rs` 的复制和迟来的丢弃需要同样的所有权约定，并保持 fork 物理记录完全一致。公共 `HistoryLog::records` 和 `HistoryBatch` 所有权位于 `boundary/storage.rs`，适合集中定义受管文档接口。B 在 `session/http/wire.rs` 核对实际投影包含深字段时采用非递归输出，保留正常出站行为。
- 联动完成后使用同一启动完成条件，逐条验证四万层目录首次扫、真实 resume、branches、fork、release、关闭、trace 和坏输入。不要以增加深度、栈尺寸、跳过后台作业或忽略样本作为准入。候选已包含本域端到端测试及可复制的存储内递归安全替代，直接更改 C owner、Agent、D 或 B 代码均超出本次目录权限。

### 复验命令和门禁

```text
step=T/C/storage
dir="$step/group-fix"
"$step/isolated.sh" cargo build --offline --locked -j2 --bin wing-gateway
"$step/isolated.sh" cargo test --offline --locked -j2 -p wing-gateway -- --test-threads=4 --nocapture
bash "$dir/ready-alias-run.sh"
"$step/isolated.sh" cargo fmt --all -- --check
"$step/isolated.sh" cargo clippy --offline --locked -j2 -p wing-gateway --all-targets -- -D warnings
git diff --check 4d9534c2b315c00529343730eea2c127db4f4007 HEAD
```

发行版构建、fmt、注释扫描、diff 检查通过。真实 NVMe 整包交付 1003 通过、4 原忽略，入口 4 通过；候选 1004 通过、4 原忽略，入口 4 通过。两套都未修改归档 churn 的阈值或并发负载。严格 Clippy 仍为组审 B5 的四个未使用项。B `session/http/budget.rs:11,12,109` 三处，D `provider/token_count.rs:92` 一处。单独允许 `dead_code` 后 Clippy 无新增诊断，省略该标记的失败原件已保留。交付组合（`group-fix/ready-full-nvme.log`） · 候选组合（`group-fix/full-nvme.log`） · 构建（`group-fix/ready-build.log`） · 严格 Clippy（`group-fix/ready-clippy-strict.log`） · 产物散列（`group-fix/builds.sha256`）

## B6 锁定 Python 网关复核与联动阻断

本轮无产品代码变更。集成安全 SHA `d1d93cf6af59f71239681084266baf2f08f4678a` 和独立候选 `420466cd73c0091a7a82457e2e5e0083cd54b981` 均未推进。候选的 40,000 层崩溃只说明 Rust 交付树的递归所有权不安全，Python 网关实测会略过那一行。更强的阻断是同字节的 **9,986 层对象**，Python 正常完成，候选的 D 目录扫描、C fork 和 Agent release 三处各自崩溃。保留原交付深度拒绝只是隔离已复现的崩溃分支，B6 仍待修复。现有失败也包括 Python 接受的 1100、1500 层。归档切面相关文件本轮无变更。

### 来源与临界值

仅从 `3969411147d84ad89946a90a1cc1a3e16a94dc95` 用 `git show`导出 Python 网关源码、项目描述和原 `uv.lock`。Python 环境由 `uv sync --offline --frozen --package wing-gateway --no-install-workspace --no-dev` 以锁定缓存建立，直接执行导出树 `python -m wing.gateway.cli`。真实内核进程为 `.python-version` 对应的 CPython 3.12.13、Linux x86_64、Clang 22.1.3，内建 `_json`，FastAPI 0.165.0、uvicorn 0.55.0、uvloop 0.23.0、pydantic-core 2.50.5。未改 CPython 默认入口，未改 gateway 参数的业务语义。版本、锁文件及原生头文件见 依赖安装（`b6-native/py-sync.log`） · 原件散列（`b6-native/native-provenance.sha256`） · 原生检查（`b6-native/cpython-native-headers.txt`）。

`C_RECURSION_LIMIT` 在这份构建的初始化额度为 10000。`_Py_MakeRecCheck` 每次进入检查 `c_recursion_remaining`，离开递归则返还。单独诊断把 Python `sys.setrecursionlimit` 设成 500、1000、3000，内建 decoder 的边界保持同一个，纯 Python 的带缩进 encoder 各有不同边界。应用默认过程未做该环境改动。显式深度为 `vendor_metadata` 下面的容器计数，数组、对象与交替路径的边界在相同调用形态一致，叶为 `[]` 或 `{}` 时比标量少一层。宽度 16000 和两个各 5000 层的并列字段均通过。表内数字是相应测试调用中标量叶的最大成功深度，不是可移植固定策略。

| 入口 | 本样本边界及超出后的真实行为 |
|---|---|
| 直接加速器 `loads` 与 `dumps`，`FileMessageLog.append` | 9996。失败是 native `RecursionError`。写入整个合法前缀加非法项时，文件逐字节保持原状，健康后继可追加 |
| `FileMessageLog.iter_all` / 测量中的增量 `HistoryReader.read` | 9993 / 9996。坏行略过或返回 `record=None, blank=False`。此前已独立验证的 PY 32 MiB trace 行策略属于增量读，不替代这里的 JSON 语义 |
| 真网关 cold resume / 定点 fork / `current` fork | 9988 / 9988 / 9986。相同记录超界被略过，若浅层锚点在，三个接口仍返回 200。点名 40000 层的已略过 UUID fork 返回 404 |
| 真网关目录标题 | 234 行批量首扫测到 9990。单目录对同一份 9988 层空对象的记录，首扫返回浅层锚点，随后 27 次返回深记录的标题。活动调用路径会改变实际可用 C 递归额度，给每个接口硬写常量仍无法匹配这两次调用 |

直接矩阵覆盖数组、对象、交替与标量、空数组、空对象九种组合，每种测到临界前后连续值；公开矩阵 234 个样本，包含 1100、1500、40000、9978–10000。验证真实 `/api/session/list`、`resume`、`branches`、两种 `fork`、`release` 和子会话冷开。另经真实归档、恢复、重启、水合、WS 和本地 Provider 写入并核原物理历史。独立生产写之前的编码批次失败和恢复见原生矩阵。五个跨实现样本用完全相同的 JSONL 和 SHA256。安全版列表与 resume 原行为为 HTTP 500，进程均正常退出。原始证据见 依赖和存储矩阵（`b6-native/native-semantics.jsonl`） · 网关矩阵（`b6-native/py-gateway.jsonl`） · 原盘与业务写（`b6-native/py-normal.log`） · 暖目录（`b6-native/py-warmed-title.jsonl`） · 逐字节对照（`b6-native/exact-comparison.log`）。

### 最小跨域联动

- `boundary/storage.rs` 的 `HistoryLog::records`、`HistoryLine.record` 及 fork 提交侧需要共享一种保真历史记录表示，避免无意把任意深字段交给会递归析构的裸 `Document`。最窄可行路线是经验证的原始 JSON 字段加必要字段按需解码，明确断点的坏行、时间、UUID、物理偏移与 prefix 语义。针对需要真 `Document` 的深字段，必须在整个所有权或编码链使用栈安全包装。作用域要沿真实读取和重编调用携带。实测 C 额度用于描述依赖行为，单一硬编码数值覆盖不了目录冷暖、resume、两种 fork 与写入的区别。
- D `services/ops/catalog.rs:463` 只需要首条有效记录的 `ts` / `created_at`。接入按需读取或栈安全所有权，避免 `find_map` 自带的尾部析构；`services/memory/trace/worker.rs:575` 复核 `HistoryBatch` 的完整消费与取消。目录崩溃的 GDB 底帧为 `catalog::log_time`。见 合法输入的 D 崩溃（`b6-native/known-good-before-catalog/gateway.log`）。
- C owner `session/owner/operations/fork.rs:82` 的 `index_source` 只需要校验与拓扑字段，第二遍 remap 保留全部原始字段，只改顶层 ID。`session/owner/operations.rs:1914–1915` 对两遍读取选择真正的处理范围，`history/topology.rs:59–73` 的共享记录所有权按新约定分配。真实候选的 9986 层记录在 resume、branches 返回 200 后进入 fork，再在 `index_source` 递归析构崩溃。见 合法输入的 fork 崩溃（`b6-native/legal-fork/gateway.log`）。
- C Agent `agent/history.rs:465,677` 到 `agent/compact/mod.rs` `Window` 持有历史；释放、换窗、取消和错误路径都要安全丢弃，包括 Agent `close` 卸载原对话。实际同字节 9986 层的样本在可信 creation 已存在时，resume/branches 均 200，`release` 走 `Window` 析构崩溃。单独更改 Agent 无法修复 D 和 fork。B 复核真正包含深字段时的编码，保留出站分片及 500/404 各自条件。见 同字节 Agent 释放崩溃（`b6-native/legal-same-release/gateway.log`）。
- 512 KiB 栈的 Rust 探针使用与网关锁定相同的 serde_json、serde 和 indexmap。只取得 role/UUID/正文等必要字段，保真保留 raw 部分。换 UUID 后 9986 层样本仍有 59920 个相同嵌套字节，未构建完整 `Document`。它证明可行接线形状，没有接入产品，也没有把测得的额度变成生产设置。见 原始字段原型（`b6-native/raw-projection/src/main.rs`） · 验证日志（`b6-native/raw-projection-exact.log`）。

复验使用步骤目录 `isolated.sh` 和本目录各脚本。Python 可直接用 `PYTHONPATH="$step/b6-native/py-source/libs/core" "$step/isolated.sh" "$step/b6-native/py-env/bin/python" -B "$step/b6-native/native-semantics.py"`。真实探针使用同目录 `measure-gateway.py` 和 `py-normal-routes.py`，传入新建测试目录后选择 `python` 或指定二进制，配置原件为 `protocol-delivery/home/core/config.yaml`。原始输入的 SHA256 通过 `B6_MEASURED_SOURCE` 在每次重放前逐字节核实。原盘重验安全 SHA 的锁定构建、存储 132 项、原 300 对轮换 22.614 秒、fmt 和 diff 检查通过。见 安全原盘（`b6-native/safe-storage.log`） · 安全构建（`b6-native/safe-build.log`）。
