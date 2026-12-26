> 来源 `T/D/tools/group-fixes.md`，原件第 1–59 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-tools 整组返修

审查基线 `b601787adb3258bf5029fb66f7e43a089d69e12d`，行为基准 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。返修提交 `767ee0502c5133045dca4397e823b18d960bf213`，仅含 `tools/host/routes.rs` 和该域两个测试文件。冻结验证设施提交 `6821e324c79d28f0460418f2302261b2b55bf020`。原整组报告与验证交接保留。所有程序、复现和日志来自本材料目录的隔离环境。 [正确性](../correctness/report.md) · [架构](../arch/report.md) · [整组验证](../verify/handoff.md)

## 正 B3 · 两类上传和热重载

保留收包前的 `Content-Length` 预检。分块暂存只负责收全实际数据、声明长度完整性、断连、Host 停机及真 IO 错误。EOF 后复核请求最初取得的会话文件 capability，再读 `ConfigSource::latest_snapshot()`。`RuntimeConfigSource::snapshot()` 默认返回 HTTP 入口固定的请求快照，直接调用两次会沿用旧值。图片的 `max_bytes` 和 `max_edge` 取自同一个当前快照。存储调用沿用经复核的原代 capability。

`verification/run.sh {py,group-before,group-final} upload_reload` 通过本地原始 HTTP、`100 Continue` 和 chunked 请求制造交错。两类请求先送超过旧小上限的 2 MiB 主块，Rust 通过隔离暂存 FD 大小确认数据已进入，然后编辑独立配置、等 `/api/reload` 的真实 ACK，再发送末尾 17 字节及 EOF。PY 和最终 Rust 均为升限 200、降限 400，成功逐字节核对文件及 HTTP GET 媒体，失败报完整 2,097,169 字节的体量且无文件提交。旧 D 基线两类均为升限提前 400、降限落盘 200。`group-before` 是旧工具提交 `a7c53d4532b333468aba04d10ebdc48484f63fcf` 的二进制，代表同一旧 handler，未用作审查 SHA 的 ELF。Python 不产生该 Rust 暂存 FD，依靠客户端 EOF 屏障。组件测试覆盖稳态超限、两向重载、预检、实际长度与声明不符、归档/代际变化。真实断连暂存 FD 清理及取消无目标路径另有公开验证。 PY（`logs/py-group-matrix.log`） · 旧工具（`logs/group-before-group-matrix.log`） · 最终 Rust（`logs/group-clean-wire.log`） · 断连（`logs/group-permission-cleanup.log`）

## 正 B7 · 注册投影与共享 JSON 表示

注册先借用 `RawValue`，再在请求顶层、tool spec 和参数三个边界取实际消费的字段。锁定 `serde_json 1.0.154` 以堆 scratch 栈跳过完整未知值，检查 JSON 结构和转义，借用切片时也验证 UTF-8。原类型校验、聚合错误与代际绑定保留。真 `/ws` 注册连接加 `/api/tools/register` 验证三个边界各 135 层未知数组，PY 和最终 Rust 返回 200，旧工具仅返回 422。语法错误返回 422 且不会注册 `Broken`。组件测试将深度推进到 512 并检查错误转义和保留 `items` 对象。 三端日志（`logs/group-final-group-verified.log`）

业务字段仍有两个失败边界。将 135 层数组放进合法 `ToolParam.default`，PY 为 200，Rust 为 422。合法的深 `ToolParam.items` 对象也沿用该 `Value` 解码路径。将 `18446744073709551617` 放进 `default`，两端注册均为 200，但假 Provider 捕获的真实 schema 中 PY 保留整数，Rust 发出 `1.8446744073709552e+19`。这两条仍需共享表示修复。最小接线为让 B/Cargo 的 `boundary::Document` 及所用 JSON 类型支持精确宽整数和栈安全的业务树，从输入、构造 schema 和 provider 序列化直到读回、比较、clone/drop 与 C 历史回放。用相同用例验证精确原值和非法 JSON。单独去掉 serde 解析深度时，下游深遍历和释放仍需要栈安全。`default` 与 `items` 必须按原 JSON 类型供模型消费。 PY 真 Provider 请求（`logs/py-group-verified.log`） · Rust 真 Provider 请求（`logs/group-final-group-verified.log`）

## 正 B8 / 架 B4 · Bash 用户正则

`^printf yes(?:[xy]{500000})?$` 匹配 `printf yes`。真实网关 PY 直接许可，最终 D 进入正常 Ask 路径，探针拒绝该请求。长字面量和长输入的已支持 lookaround 命中，近邻负例和非法模式 `^printf [` 进入 Ask。锁定直接依赖 `regex 1.13.2` 的 `RegexBuilder::size_limit(usize)` 内部为 `Some`，应用 262,144 字节和库缺省 10,485,760 字节都返回 `CompiledTooBig`。已锁定的传递依赖 `regex-automata 0.4.19` 以 `meta::Regex::config().nfa_size_limit(None)` 实证正例匹配、`printf no` 不匹配。

最小 Cargo 接线是把同一锁定版本的 `regex-automata` 声明为 `wing-gateway` 直接依赖，调用该 `meta::Regex` API。保留当前 `case_insensitive`、`multi_line`、`dot_matches_new_line`、已证明的语法/Unicode 子集、lookaround 分支和 Bash 权限判定。增加公开测试覆盖同一编译量正例、近邻负例、真正非法模式不获得权限。当前编译门仍在，等待该 Cargo 接线。 锁定实现探针（`logs/group-clean-regex-engine.log`） · PY 真实路径（`logs/py-group-matrix.log`） · Rust 真实路径（`logs/group-clean-wire.log`）

## 正 B2 / 架 B5 · C 准备阶段的 Todo 次序

审查基线的异步准入和整组 `5eca2f590511662bdf6613a476cdd0d49b238323` 的 `execute_batch` / `execute_tool` 都在进 D 前等待。后者还等待参数 `compute`。`join_all` 按模型顺序收回结果，实际入场可以倒序。D 在 `Builtins::invoke` 第一次 poll 时同步登记 Write/Edit 与 Todo 顺位，随后发起任务。同规范文件路径和同 SID Todo 分别受本域正确性同步保护，顺位之后的解析、差异回执和取消已由原测试覆盖。D 原接口没有模型批次标识和下标，工具调用 ID 可任意指定，请求 ID 跨多个 ReAct 批次复用。

冻结 `verification/prepare-order.sh` 只在材料区的 `5eca2f59` archive 注入屏障和入场跟踪。真实 HTTP 创建会话，假 Provider 给出同批 pending Todo、completed Todo 和独立 Write，真实 WS 核对调用结果及历史。无有序入场门时，hold 第一个 Todo 直到第二个实际完成和独立文件落盘，D 入场为 `prepare-second, prepare-first`，历史仍为模型顺序，缺少 `marked 3 tasks`。同一 ELF 开启夹具的有序首次 poll 后，独立 Write 仍先完成，D 入场恢复 `prepare-first, prepare-second`，完成提示恢复。标准组件测试 `same_session_todos_apply_in_call_admission_order` 和 `mutation_admission_orders_aliases_without_holding_independent_targets_until_commit` 仍通过。原 64 项有主叠加订阅 `Lagged`、独立 entry 20/32 和独审 18/32 的历史实证。 隔离夹具构建（`logs/group-clean-prep-build.log`） · 真实倒序（`logs/group-c-entry-clean.log`） · 有序首 poll（`logs/group-c-ordered-clean.log`） · 原 64 项（`../verify/logs/entry-final/entry/tools-same_target_todos.log`）

生产接线由 C/D 在异步准入或参数准备前按模型下标登记选中的默认 Write/Edit/Todo，明确批次生命周期。将不透明、可释放的顺位票经 `ToolExecutor` / `ToolRequest`、`SessionTools` 传给 `Builtins::invoke`，复用 D 现有同目标机制。失败、取消、拒绝和 drop 都要结算票。对于当前确知首次 poll 即同步转发进 D 的 adapter，也可在预登记后只等前一个该类调用的首次 D poll，再放行后继首次 poll。要求参数准备可并行、路径解析可并行、已知独立目标可先提交、远端和非变更工具不占位。只有模型下标且没有前驱预登记无法判断较早调用是否潜在同目标。B 的订阅链路接通后，在同一实际合并树复验 64 项和恰好 32 条正确的转换提示、别名 Diff、取消释放及独立目标先行。

## 正 S3 / 架 S1 · 执行器作用域

`verification/pool-audit.sh` 枚举实际 FastAPI 注册路由及依赖，使用 Starlette 的异步 callable 判据处理 Fleet 类实例。同步 handler 只有 `/api/workspace/{roots,list,stat,read}`，同步依赖为零。Health 和 Fleet hosts/refresh 都是 async，Fleet `/m` 的 `__call__` 异步流式读取，`get_server` 是内联函数。媒体读写直接调用同步 runtime，当前无证据将其计入 AnyIO。锁定 Starlette 1.10.0 的 workspace `FileResponse` 经相同 AnyIO 4.16.0 默认 `RunVar` 40 工位分别取得 open、seek、read、close，处理器本身亦使用该默认池。锁定 Starlette gzip 大块路径（至少 128 KiB）拥有独立 40 工位。小块压缩 inline。 依赖实跑（`logs/group-clean-pool.log`）

Rust 保留生产 router 中工作区共享的 40 个 permit，无满载拒绝，物理作业持有，等候方取消不提前归还已开始的作业。roots/list/stat 与打开/校验及每段 `seek+read` 共用，输出流在传递 chunk 前归还 permit。Rust 打开及重验实际 descriptor 后发头，后续复用 FD，close 随 descriptor 生命周期，Python 响应前检查一次、FileResponse 再开/seek/read/close，每步各借一次。保留 Rust 阻止路径替换和撤销后误读的实际同步。40 个工作经各自屏障确认进入时，第 41 个 workspace body read 挂起，`/api/tools` 同期 200，释放一个后读取完成，HEAD 再次可进。Python 依赖探针证明独立 gzip、Read 和 workspace 与 CPython 默认执行器可同时推进。Read 自有 4 worker 保留。 Rust 组件门禁（`logs/group-clean-checks.log`）

CPython 3.12.13 + uvloop 0.23.0 默认执行器用 `ThreadPoolExecutor`，公式 `min(32,(os.cpu_count() or 1)+4)`，隔离实测 16 CPU → 20，满时等待而无业务容量拒绝。Glob 的 post-rg metadata、文件上传最后存储段、会话查询/列表及若干 cache、Fleet discovery、后台和 Memory Trace 调用 `asyncio.to_thread`，属于另一个默认池。冻结探针持住 20 个真实默认 worker，在生产 Glob 函数和真实 FastAPI 上传/列表 handler 到 `to_thread` 时打点，释放一个后依次完成，使用隔离配置和会话 runtime 夹具。默认执行器的物理工作结束才释放工作线程。Rust 的 Glob metadata 和上传文件最后阶段应通过 B 组合根和 C 接入同一能力，准确纳入有证据的 caller，避免同一工作在 D、C 各借一次。Tokio 1.54.1 blocking 设施目前也服务无相同 Python 作用域的工作，不能作为该策略的实现依据。真实共享默认执行器的跨域移植待接线。 执行器实证（`logs/group-clean-pool.log`）

## 原门禁和验收界限

标准 build、fmt、Clippy、diff、注释预算按冻结 `verification/checks.sh` 在独占 build 和 target 目录复跑，均为 0。工具测试 173 通过、1 失败，退出 101。唯一失败保留 `read_image_uses_generation_bound_s2_file_store` 的 C `storage queue is full` 及 16 张原规模。历史的 B WS 入站/出站与 C 订阅和全包失败见原整组材料，不能算本轮同一 SHA 的重复运行结果。C/Cargo 夹具的结果各自绑定到所测二进制。干净产品 ELF `3dc28b85e6d588bce4ed9d227318eddfdeb9aed6290c99a5611daec51d427bbf` 与先前完成公开矩阵的产品副本一致。 插桩映射生产行 5,492/5,778（95.05%），插桩测试为相同 173 过、1 败。 门禁（`logs/group-clean-checks.log`） · 覆盖（`logs/group-clean-coverage.log`） · 公开矩阵（`logs/group-clean-wire.log`） · [整组验证](../verify/handoff.md)

## 冻结复现入口

从产品工作树运行以下入口，`D` 指本材料目录。产品与夹具的 build 和 target 目录各自独占。

```text
product_artifacts=$(mktemp -d "$D/product-clean.XXXXXXXX")
CARGO_BUILD_BUILD_DIR="$product_artifacts/build" CARGO_TARGET_DIR="$product_artifacts/target" "$D/verification/checks.sh"
cp "$product_artifacts/target/debug/wing-gateway" "$D/wing-gateway-group-final"
"$D/verification/run.sh" group-final upload_reload registration_depth whitelist_regex upload_staging_cleanup
"$D/verification/run.sh" py upload_reload registration_depth whitelist_regex
"$D/verification/pool-audit.sh"
"$D/verification/regex-engine.sh" "$product_artifacts/build"
"$D/verification/prepare-order.sh"
cp "$D/wing-gateway-group-c-entry" "$D/wing-gateway-group-c-ordered"
"$D/verification/run.sh" group-c-entry prep_order
"$D/verification/run.sh" group-c-ordered prep_order
```
