> 来源 `T/Xdeep/review.md`，原件第 1–81 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xdeep 独立正确性审查

审查结论为**暂不集成**。范围为 `561420da5f8169442d797e7aaa53b6e5924cf6f5..56c4a4e999488f9af5433300e0e222eea59b44fc`，Python 基线为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，原 R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`。以用户的资源决策为准。保留的拒绝须有对应 Python 入口、对象、边界及满载行为。保留的同步须有具体正确性交错。审查使用现有冻结日志、当前源代码、Git 对照和锁定 Python 的只读内存实验。下文区分已有双方实跑、审查者实跑的 Python 输入和相应的 Rust 源码推导。

## B · 集成阻断

### B1 · 历史通用标量丢精度，或使整个扫描终止

普通 history 的快路径物化为 `serde_json::Value`，慢路径逐标量仍使用同一数值解码器。锁定依赖在无 `arbitrary_precision` 的构建中把超过 `u64` 的普通整数转成 `f64`。`compact_done` 的两个专用计数字段走精确解码，但同一行的 vendor 字段、普通记录字段和嵌套工具参数均走通用解码。实际链为 `Log::records` → `RecordCursor::step` → `decode_history` → owner/Agent，之后 fork 的 `copy_records` → `encode_history` 会把已变值的字段写入孩子。HTTP/WS 投影及 Provider 的工具参数同样读这个数。`1e999` 或 4301 位整数的慢路径报 `Unavailable`，`RecordCursor::step` 因 `?` 提前退出，trace 的 `Cursor::finish_line` 也会退出，后续健康行拿不到正常偏移和记录。源码单测还把 `1e999` 的 `Unavailable` 固定为了期望。storage/json.rs · 标量与断言 · trace · serde_json（`serde_json-1.0.154/src/de.rs:486`） · fork 写出

可重现判据是用 Python 基线 `parse_history_line` 读取合法 user 行，把 vendor 叶分别设成 `18446744073709551617`、`1e999`、`NaN`、`"\ud800"`、4301 个 `9`，每个叶可放在 1100 层数组下。锁定 CPython 3.12.13 的只读内存实验返回精确 `int`、`inf`、`nan`、孤立代理字符串，最后一项为 `(None, False)`。Rust 的整数舍入、`1e999`/超长整数扫描错误，以及拒绝 `NaN` 均可由相应的解析分支判定。冻结上游在浅层已有同类标量问题，且挡住了这批 1100 层输入。新提交贯通深历史后须证明这些字段也保真。最小修复面是历史表示和历史标量解码。可在历史记录内保留精确数字及需延迟处理的原始字段，统一在普通读取、trace 和 fork 按 Python 判定单行。使用已解析的字段做模型投影。按实际输出边界处理非有限值和孤立代理字符，保留 Python JSON/UTF-8 写前错误。用后继合法行、坏行偏移、原盘不动、孩子镜像和实际 Provider 请求验证。该修复应覆盖通用字段，沿用现有真实 I/O 错误通道。Python parse_history_line（`Xdeep/py-source/libs/core/wing/store/history.py:16`） · Python append（`Xdeep/py-source/libs/core/wing/store/file.py:404`）

### B2 · 压缩回执的专用解码漏掉被重复键覆盖的四万层字段

`decode_history` 见 `compact_done` 后优先把行解码为 `IndexMap<String, &RawValue>`，随后才对留下的值检查深度。合成输入为 `{"role":"event","type":"compact_done","original_tokens":8,"compressed_tokens":7,"vendor":` 加 40000 个 `[`、`true`、40000 个 `]`、`,"vendor":true}`。基线只读实验在 1100 层保留末值 `true`，在 40000 层返回 `(None, False)`。Rust 的 `RawValue` 扫过第一份值，`IndexMap` 替换它，剩余字段全部浅，源码路径会接受该行。加 UUID、合法事件时间及干净锚点后，此行还能进入 owner 的事件可见性及 fork 复制，trace 会把它当有效 record，普通流也计入一行。由同路径双方检查 `record`、坏行计数、偏移及下一条合法记录即可推翻或确认。冻结上游的回执特例已有类似旁路，本提交的专用深度回退仍未封住。最小修复是先用同一迭代扫描核对**全部**值，再在同一历史解码里按最后键值语义恢复精确回执计数。用重复键的 1100/40000 两案及任意顺序验证。storage/json.rs · token_count.rs · decode_report · owner 校验 · trace 消费

### B3 · WS 快照一个序列化错误改变订阅结果及连接语义

同字节 `wire-limit-{253,254,255,1500}` 中双方在 253 层均返回 GET 200、订阅 200，首帧 `sync_session`。254 层 GET 都是 200，255/1500 层 GET 都是 500。后三档 Python 订阅均返回 200，首帧为 `session_init`，Rust 均为 HTTP 500 且无初始序列。Python 先挂路由，再逐个 `emit`。`EventBus` 记录快照序列化异常，继续构造初始化、上下文和以后实时事件。Rust 当前在 `prepare_session_binding` 编码完整首段，`encode_initial` 的一个错误在 `Change::apply` 之前退出，旧绑定可保留，新绑定未提交。刷新路径同样命中 `Payload::serialize`。`forward` 对该错误会进入 `fail_subscription`，其后会停当前仍持有这个订阅的物理连接。已有实跑证明初始行为，刷新和同连接传播是代码推导。Python 日志（`Xdeep/verify/python-wire-limits.log:5`） · Rust 日志（`Xdeep/verify/rust-final-wire-limits.log:5`） · Python 绑定（`Xdeep/py-source/libs/core/wing/runtime.py:729`） · Python 初始帧（`Xdeep/py-source/libs/core/wing/runtime.py:1231`） · Python 异常边界（`Xdeep/py-source/libs/core/wing/event_bus.py:141`） · Rust 回放预备 · Rust 原子提交 · Rust 实时转发

最小安全修复可在确定为 Pydantic 等价的快照序列化失败时，记录并跳过单帧，把可编码的初始化前缀和实时流一次提交到原连接代。使用类型化的失败结果，保持连接消失、请求取消、真的投影/I/O 失败和真实出站队列拒绝的处理。首段及刷新都只在发送了快照时更新 replay `Cut`。否则已排队的 `assistant_turn` 或 `tool_result_turn` 可能因从未发出的快照而被去重。刷新失败可沿原有同连接顺序跳过这一帧并继续。反证用同一连接绑定两个 SID，重放 254 层，核 200、`session_init`、`context_stats`、实时事件和旧代退役。另做已绑定后坏刷新、重绑/退订交错及同 WS 的其他 SID 继续。HTTP GET 500 维持原路径。该改法保留原子绑定及可见日志，无需增加资源策略。replay cut · 刷新切面 · 连接代检查

### B4 · 无名目录的第一次标题与基线不同

同一 `target-142-object-9988`、叶 `{}`、SHA256 `2c13795b7674762ae20496e691ee20d770cd0fc919edd0994394b7daf3e4a727`，Python 单目录第一次 `/api/session/list` 取 `shallow anchor`，随后第 2–28 次取 `legal history`。Rust 第一次即取 `legal history`。同字节的 resume 与两种 fork 均略过该深记录，故差异确在标题路径。Rust 的存储清单按 `read_cut` 的版本取得标题，`snapshot_title` 每次使用 9991 个容器的固定余量，含根及该空对象共 9990。Ops catalog 的首记录时间另走 `Log::records` 的 9989 个容器判据，当前样本的时间字段为空，不能据此宣称 catalog/backfill 首条时间对齐。Python 标题是 `_first_user_message` → `iter_all` → native `_json`，现有证据只表明入口的余量会变化，尚不足以把原因具体归给缓存、线程或某次初始化。Python 同字节首扫（`Xdeep/verify/python-comparison.log:29`） · Python 冷暖矩阵（`Xdeep/verify/python-warm-title.log:1`） · Rust 首扫（`Xdeep/verify/rust-final-comparison.log:29`） · Python 标题入口（`Xdeep/py-source/libs/core/wing/store/file.py:1060`） · Rust 存储清单 · Rust 标题扫描 · Ops catalog 取时 · Python catalog 首记录（`Xdeep/py-source/libs/core/wing/metrics/catalog.py:218`）

窄修复应先定位基线 cold/warm 的真实扫描调用形态，再在相应标题消费者传递等价原生读取语义，保留目录物理读切面及 I/O 错误。用首次 HTTP 清单、连续暖扫、首次 list subscription、首条有时间的 catalog 和归档标题验证。单调高或调低 `TITLE_DEPTH` 只能满足现有对照中的一边。现有资料尚无可直接确认的安全等价补丁，无依据用「首个请求少一层」状态标志近似。

### B5 · 全包门禁未收口，两项潜在运行回归缺少同条件归因

`full-two.log` 录得 1156 通过、3 失败、5 忽略。覆盖运行另有大首帧积压测试的 HTTP 超时。Aside loopback 明确在 256 KiB＋1 的规则文件断言预期 `Overloaded`，实际 `configure` 为 `Ok(())`。读到的生产路径及冻结差异支持这是一条保留旧限额的断言，最小修复应令大规则实际进入配置并保留原 loopback 其他校验。Compaction loopback 的覆盖子进程在真实回路等待中 `Elapsed`。Steer 子进程的覆盖日志是测试读帧遇到 Ping，说明等候跨过心跳，也可能是断言或调度问题。两项经过本次改动的投影/写入路径。冻结上游 `upstream-test-build.log` 只展示编译阶段告警，缺少这三项的可比较运行与相同失败。保留负载、真实 Provider 和业务超时，补冻结上游与候选的同环境孤立对跑及全包，保留子进程原始 stderr、ACK、事件时序和物理历史。以该证据定位后修复首次出现的错误，不用缩小负载或允许旧资源拒绝来取得绿灯。全包（`Xdeep/verify/full-two.log`） · 覆盖运行（`Xdeep/verify/coverage-tests.log:357`） · 上游构建（`Xdeep/verify/upstream-test-build.log:1`） · Aside 断言 · Compaction 子进程 · Steer 子进程

## S · 应修改

### S1 · 辅助 JSON 的 1000 层闸仍能拒绝 Python 接受的对象，离线历史检查也误用该闸

`AUX_DOCUMENT_DEPTH` 沿 `Log::write_aux` → `disk::write_object`、`read_aux` → `decode` 生效，元数据与 archive index 也有 `decode` 调用者。Python `FileMessageLog` 的 aux 读写使用普通 `json.loads` 和 `json.dumps`。锁定 Python 的内存实验只替换最终文件写入函数，1100 层对象包含完整整数时 `atomic_write_json` 生成 2230 字节，且可正常解回。Rust 在编码前返回 `HistoryTooLarge`。实际 aux 业务入口对很多字段另有类型约束，影响应按具体 payload 核定。另有确定的文件兼容性路径，生产普通历史允许写入并读取 1100 层，再拿整洁合成目录运行 `wing-gateway --check-cutback` 会走 `inspect_history` → 同一个 1000 层 `decode` 而拒绝。这个离线检查原有的实例锁、标记检查和坏行判定保护接管，1300 一类替代限额不解决判据错位。建议先把 `inspect_history` 改成按目标基线做栈安全、严格的历史行校验，仍报告真实无效行和未结凭证。对通用 aux 使用栈安全所有权并核对实际 Python 编解码约束，保持确有模式限制的专用恢复记录校验。storage/json.rs · aux 调用 · encode_object · 离线入口 · inspect_history · Python aux（`Xdeep/py-source/libs/core/wing/store/file.py:494`） · Python 原子编码（`Xdeep/py-source/libs/core/wing/common/fs.py:122`）

### S2 · `current` fork 的解码跳过发生在业务判定之后

`Core::fork` 用同一普通文件读取入口捕获两份物理流，第一遍 `index` 先调用 `readable_record` 和更新 `bad_calls`，再记 `current_fork_skipped`。`plan` 先用尚未跳过的行推断 compaction 完整性及 tip，最后才去掉该行。Python `iter_all` 先略过原生解码失败的行，`_readable_records` 和 UUID remap 只看到留下的行。可构造介于两档之间的 9987/9988 层文件行作为无效的扁平 assistant，留同 ID 的浅 tool 结果及正常浅锚点。验证 `current` 原始物理流中 assistant 已被原生解码跳过后，其 `tool_calls` 是否仍让 Rust 丢掉浅 tool 行。另用被跳过的 compaction root/终点检查保留集合，且定点 fork 仍可保留对应前缀。现有日志的 9986 和 9988＋空对象分别落在两档之外，没有覆盖这个交错。最小修复是保留原行序号和来源用于两遍一致性验证，在业务筛选、副作用和 compaction 关系计算前形成与 `current` 入口相同的可见行序列。保留确认过的物理快照及代际验收。Core::fork · readable_record · index 跳过位置 · plan · Python fork 调用（`Xdeep/py-source/libs/core/wing/session/manager.py:744`） · Python 筛选（`Xdeep/py-source/libs/core/wing/session/fork.py:80`）

### S3 · Provider 新工具参数入口仍有 Rust 独有拒绝和裸 JSON 持有者

从 OpenAI 的 Provider 完成块 `Pending::finish` 到 Agent/ToolHost，Rust `parse_tool_arguments` 把超出机器整数范围的任何整数字面量拒成工具参数错误，并使用带默认递归限制的 `serde_json::from_str`。Python 的 `parse_tool_args` 对相同 1100 层 JSON 和 `18446744073709551617` 的只读实测返回原整数且 `arguments_error=None`。源码表明这两类提前拒绝均继承自冻结上游，Xdeep 新增的历史出站路径没有消除它们。真实 Provider 可分别发送浅层宽整数、深层小整数并验证工具调用是否进入业务，从而把两种拒绝拆开。当前卷入已存历史的出站路径分别用 OpenAI 的迭代 `python_object` 及 Anthropic 的栈安全外层 `ProviderNumbers`。现有 `/v1/chat/completions` 日志验证的是普通恢复后回合，尚未断言深工具参数实际经过 HTTP 发往 Provider。Rust 入站 · 拒绝分支 · Python 入站（`Xdeep/py-source/libs/core/wing/provider/base.py:166`） · Rust 出站 · 实际请求准备 · 普通 Provider 日志（`Xdeep/verify/rust-final-py-normal-routes.log:1`）

开放这一入口时还需要收口 `blocks_value`、`Generated::wire_blocks` 和 `Snapshot::draft` 的 `json!` 或 `.cloned()`，Agent 日志的 `event_payload` 和 owner 的 `wire_event` 也把 `Event.fields` 裸克隆。远程执行的 `arguments` 被移出 `ToolCall` 后进入普通 `Payload::Document`。大深度还会沿端口对象的析构或普通序列化递归。已存历史的参数重发给 Provider 不必经过这些新生成数据的入口，故当前只有绕路的源码证据，不能据此宣称 9986 层普通主路径仍崩溃。最小修复是采用与 B1 共用的精确、栈安全参数表示，贯穿已存在的事件和工具持有位置，保持 Python 的 UTF-8、参数对象和模型序列化判定。在实际 HTTP 请求体上复验 OpenAI 文本参数和 Anthropic 对象参数及 cache fingerprint，再测能进入现有合成工具的输入。这并不要求更改其他客户端。块持久化 · 实时块 · draft · Agent event_payload · owner wire_event · 远程参数移交 · 远程 WS 编码入口

### S4 · 普通 append 的编码原子性已验证，缺尾换行时仍分两次写

`Log::append_records` 在 `open_history` 与 `write_live` 之前编码整个批次。前面的 `check_writable` 只检查 intent。测试给已有日志附上健康前缀与四万层叶，普通、tracked、CAS 均拒绝且文件逐字节不变。新写法保留这一性质。另一层是确认后的历史末行无 `\n` 时，Rust `disk::append` 的第一次 `write_all` 只写分隔符，第二次才写 payload，Python 把分隔符和 payload 放进同一次 `write`。这属于冻结上游已有差异。Rust 普通 live append 的 durable proof 已覆盖分隔符，fsync 失败走回滚或显式不确定，因此不能从源码推出 Rust API 会公开半批。受控在单个分隔符写后、正文写前终止，并区分旧物理偏移、当前进程可见性及重开恢复结果，可以证伪影响。最小修复是一次提交含分隔符的字节序列，沿用同一长度、指纹、偏移和真实短写处理。若仅按 Xdeep 的序列化前零写入验收，该项通过，物理 syscall 差异另待修复。Rust 普通入口 · check_writable · 回滚凭证 · Rust 写入 · Python 写入（`Xdeep/py-source/libs/core/wing/store/file.py:431`） · 回归断言

### S5 · 严格 Clippy 仍红，遗留预算代码仍被本提交维护

严格日志报库 10 项、库测试 4 项 `dead_code`。`JsonBudget` 以及一组旧 history/WS 限额在该模块中保留，生产调用链当前没有用这些入口作容量拒绝。Xdeep 仍更新了 `WsEvent` 的旧测试/计费序列化。`TokenCount::storage_bytes` 也没有生产调用。冻结上游已有对应声明，可以据源代码确认来源。冻结构建只列出其中 4 项，不能据此把另外 6 项当成严格门禁已经归因或通过。建议删除真死代码，将仍有价值的计费断言移至当前真实 wire 和连接级 pending bytes 入口，或者收窄到实际用到的测试作用域。保留无放行的严格 Clippy 对跑。不得为让预算符号变成「已使用」而接回旧拒绝。budget.rs · 计数遗留 · 严格日志（`Xdeep/verify/clippy-strict.log:1`） · 放行诊断（`Xdeep/verify/clippy-existing-dead-code.log:1`） · 上游构建（`Xdeep/verify/upstream-test-build.log:1`）

## N · 核对通过与保留的同步

### N1 · 深树所有权主链、尾部和 trace 偏移

`HistoryRecord` 的复制、比较、编解码和最终释放走迭代或小深度快路径。`INLINE_DEPTH=32` 只选择实现，树更深仍处理。回放 cursor、owner 拓扑、Agent `Window`、fork staging 和 catalog 首记录持有受管记录。内存日志捕获本次记录数后再逐段复制受管对象，文件打开的 snapshot 捕获确认 fd/上界。当前 storage 测试的 512 KiB 线程栈覆盖四万层，加上文件普通/跟踪/CAS 的整批拒绝、内存普通/跟踪/fork 的逐层保真。这些验证可由同一嵌套值在 drop、替换字段、取消读者和关停路径退出时出现 abort 或内容差异推翻。普通读循环逐物理行，合法的无换行 EOF 行仍可回放。trace completed 坏行保留原 `end` 和 prefix，live 未终止行待续，冻结坏尾不交付该行。`MAX_LINE` 仅在 trace 的 `take_piece` 传入 prefix 时生效，Python trace 同为 32 MiB 每物理行，普通流无此限制。4 MiB/512 行 fork staging 和 cursor read-ahead 是分段提交/工作切片，超出即处理下一批，首条大记录也可通过，未成为单条或整项拒绝。普通和 trace 的标量例外见 B1/B2。迭代所有权测试 · 内存与文件入口 · Trace 上限 · 真实尾部 · Python trace（`Xdeep/py-source/libs/core/wing/store/history.py:205`） · 分批循环 · 全包相关通过（`Xdeep/verify/full-two.log:1055`）

### N2 · 同 SID 写入、fork cut 与 Agent 释放

`Store::at` 的 SID lane 把代际/物理目录身份检查、append 或 archive 变更及确认后的可见性推进放在同一串行区段。去掉它会允许旧能力在通过身份检查后写入已移动或被同名重建的会话，或让第二个 append 基于尚未确认的旧偏移登记 proof。`ObservedLog::writer` 和 `Journal::tip` 保护从读父指针到写入并更新已确认 tip 的顺序。去掉它们，两个已准备好的事件可共享错误的父指针，或让 ACK/拓扑顺序不同于物理顺序。本提交 `append_records` 取的是原有 tip 锁。Python 有同步 append、已确认尾边界及无挂起的 owner 准入作为对应顺序。保留这些锁。Store::at · 代际与目录身份 · owner writer · Agent tip · Python confirmed tail（`Xdeep/py-source/libs/core/wing/store/file.py:434`）

`Core::fork` 在来源 gate 和 writer 以内取 tip、拓扑 cut、guard、两份物理快照，复制阶段释放来源锁。第二遍核每行 UUID 和父节点，子会话按新 UUID 映射并经 stage 落盘，发布前复核来源还是同一个 owner 及代际，恢复 child gate 后重新核同名。去掉冻结切面会让第一次索引和第二次复制处于不同追加边界。发布前核验也防止 archive/release 后的旧 owner 发布。保留这些同步并保持复制阶段释放来源锁。可用受控 cut gate 后在源 SID 或异 SID 提交，再放开复制，验证子会话只含原已确认前缀，来源继续可进展。用交换来源 owner 验拒绝和 staging 清理。owner topology 每步只持索引锁借出 `Arc<HistoryRecord>`，随后释放。`Live::close` 先让 worker 退役，再取得 Agent 实例并关闭，防止关闭与最后一个回合交错写入。源文件 9986 层的早期候选会在 catalog、fork 或 Agent 释放崩溃，现在同字节清单、恢复、两类分叉、释放以及 fork 后冷开完成。来源切面 · 来源发布复核 · 受控交错 · owner 索引短锁 · 释放 · 早期原件（`C/storage/b6-native/exact-comparison.log`） · 字段原型（`C/storage/b6-native/raw-projection-exact.log`） · 候选对照（`Xdeep/verify/rust-final-comparison.log`）

### N3 · 回切、压缩的写前校验和提交次序

对相同哈希的 251 层工具参数，双方定点回切成功并可冷开。252 层均在回切返回 400，原文件未变。候选先投影并校验被复制的 parent，再构建 `PreparedRewind`、开放验证用 replacement，提交后才换 owner。持 session gate 防止用户回合在准入和改链之间进入。Python `runtime.rewind_session` 同步完成准入和改链。Compaction 的 `rewrite` 校验 retained 并使用受管记录，再取得 aux owner 写锁，写 apply guard、提交日志，之后才替换 `Window` 和前缀。该锁防止撤销/清理在新 apply guard 与相应提交之间改动候选。真实 EIO 记录保留底层 `os error 5`，失败请求有 `turn_result`、错误和 `done`，未产生成功提交或上游调用，只有健康后继落盘并得到响应。直接可推翻的信号是失败前出现新 tip、候选已退出但 apply guard 提前可见、EIO 后出现重复/丢失回合，或回切 252 层有任何追加。现有 251/252 同字节实测只覆盖单一回切输入，未证明所有 compaction/手动生成错误映射。回切入口锁 · 回切准备 · Compaction 校验 · Compaction 提交 · Python 回切（`Xdeep/py-source/libs/core/wing/runtime.py:882`） · Python 251（`Xdeep/verify/python-rewind-251.log`） · Rust 251（`Xdeep/verify/rust-rewind-251.log`） · Python 252（`Xdeep/verify/python-rewind-252.log`） · Rust 252（`Xdeep/verify/rust-rewind-252.log`） · 真实 EIO（`Xdeep/verify/rust-final-eio.log`）

### N4 · 同连接顺序及长历史

Rust 为同连接的多个活动 feed 保留转发顺序锁，取得顺序后异步编码，随后入同一 outbox。无此锁时，先选中的大快照编码慢，后选中的实时帧会先排入。同一连接的初始序列和 feed 绑定也需要先确立连接代并在一个提交点生效，防止退订/重绑以后旧流继续推送或其迟到错误回收新连接。Python 的 `_on_event` 同步编码后顺序入队。保留这个顺序保护，并按 B3 收窄快照序列化失败的范围。8 MiB 分片、16 MiB 帧硬限制和 128 MiB 每连接待发事件字节有对应 Python 依据。添加无关会话或输入更深的合法记录不能改变该单位和适用范围。长历史证据为三个独立 16,384 行文件完成 resume/get/release，GET 核验首尾及条数。全包还记录大 HTTP 历史、大文件 fork 及普通首段积压行为通过，有单独的覆盖运行超时待分辨。转发顺序 · 绑定代 fence · 连接队列 · Python 同步输出（`Xdeep/py-source/libs/core/wing/gateway/server.py:603`） · Python 队列核算（`Xdeep/py-source/libs/core/wing/gateway/server.py:659`） · 长历史（`Xdeep/verify/rust-delivery-perf.log`） · 全包长历史与重放（`Xdeep/verify/full-two.log:736`）

## 验证边界、待决与集成建议

- Git 核实受审提交及单一父提交，工作树干净，`git diff --check` 无输出。锁定构建、格式和注释检查有交付日志。Patch coverage 93.4%（1082/1158）达到行门槛，采样运行包含上述失败，不能替代全包通过。没有重跑需新工作树、写入合成目录或启动网关的测试。审查自行执行的锁定 Python 实验仅在内存解析/编码，没有产生 fixture 文件。文件/WS/EIO/长历史与全包数字来自冻结证据。冻结 SHA（`Xdeep/frozen.sha`） · 交付构建（`Xdeep/verify/delivery-build.log`） · 注释（`Xdeep/verify/comment-budget.log`） · 覆盖率（`Xdeep/coverage/patch.log`）
- 未覆盖的主要风险是 9987–9997 附近不同 reader、plain/gzip、首次/后续清单和有时间字段的 catalog 首行组合，修复后须测各入口在真实调用栈的合法与坏行分界。尚缺坏刷新后的同连接与同 SID 重绑证明、已存深工具参数实际发送到两种 Provider 的字段/数值证据、compaction 留存深工具参数的真实正负对照，以及首个分隔符写后中断的普通 append 物理证明。两项运行失败需要冻结上游的同条件结果。若最小修复依赖放宽或固定某条 Python 偶发的原生约束，须先有真实入口证据，无法等价时留给用户决定。现有资源决策已足以删除没有基线依据的拒绝，无需另行授权。
- **暂不建议集成 `56c4a4e999488f9af5433300e0e222eea59b44fc`。** B1–B4 要求在原公开入口或磁盘链闭合行为，B5 要求有效的全包和严格检查证据。保留已验证的迭代所有权与正确性同步。S 项按报告中的边界复验，不借由调大阈值、隐藏失败或替换业务超时收口。
