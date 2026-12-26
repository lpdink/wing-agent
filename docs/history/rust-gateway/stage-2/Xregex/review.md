> 来源 `T/Xregex/review.md`，原件第 1–39 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xregex 正确性审查

**3 B / 2 S / 1 N，需返修。** 审查 `aabed461cb6cd87d7f162989e800874606799afb`，父提交 D `c8d85cc0ded818ab77f460deb45829c722764291`。对照 R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 和 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。工作区 `〔本地路径〕`，HEAD 与审查 SHA 一致，仓库干净。本轮复核源码和现有隔离证据，未另启测试进程。以下用例均指非 yolo 会话的 `safe_command_patterns` 和 Bash 工具调用。

## B1 已知非法规则仍可被跳过，后续规则可以直接放行

- **输入和结果。** 配置 `[r"\q", "printf yes"]`，命令 `printf yes`。CPython `_escape` 明确拒绝未知 ASCII 字母转义，`re.search` 在第一条抛错，执行器返回失败，Ask 和进程创建均不可达。R1 的 `valid_escape` 返回 `false`，`pattern_depth` 返回 `Ok(None)`，`allowed` 继续遍历并被第二条字面量放行。仅配置 `[r"\q"]` 时会进入 Ask，肯定答复也能进入执行。同一缺口还覆盖 `a**` 一类 CPython 明确拒绝的多重重复。反序以命中的字面量开头时，PY 和 R1 短路放行是正确行为。 bash.rs · 逃逸和量词判定 · Ask 答复 · CPython `_parser.py` 转义（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:441`） · CPython 重复判定（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:681`） · PY 白名单顺序（`Xregex/python-base/libs/core/wing/tools/internal/shell_safety.py:37`）
- **判据、证据和置信度。** 遇到当前应求值的确知非法规则时，必须先结束该工具调用。对合法但尚未支持的语法保留安全 Ask。跳过是 D 已有行为，本提交只修复了部分非法规则，仍未达到交付判据。当前隔离矩阵的五条非法路径和组件测试的正反顺序均通过，覆盖面没有包含这些分支。源码确定，高置信度。 组件短路验证 · R1 公开回包（`Xregex/logs/delivery-wire-r1.log:16`）

## B2 去除 Rust AST 门槛后越过了 PY 的真实递归失败边界

- **输入和结果。** 在冷配置中只设 `"^printf " + "(" * 600 + "yes" + ")" * 600 + "$"`，命令 `printf yes`。锁定 CPython 3.12.13 默认递归额度为 1000，每层捕获组在 `_parse` 与 `_parse_sub` 之间再进入两层 Python 调用，600 层会在匹配前产生 `RecursionError`，由工具执行器转成失败。R1 的 AST 上界来自模式字节数，Thompson 编译在按组深增长的栈上执行。这条 ASCII 规则可匹配并直接进入 shell。D 的旧 250 层门槛对此只会 Ask，所以直接放行是此提交启用的路径。 R1 的 AST、栈及放行 · CPython 默认递归额度（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/include/python3.12/internal/pycore_ceval.h:15`） · 官方运行时初始化（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/include/python3.12/internal/pycore_runtime_init.h:129`） · CPython `_parse_sub` 调 `_parse`（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:452`） · 捕获组递归（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:852`） · PY 工具异常映射（`Xregex/python-base/libs/core/wing/agent/tool_executor.py:400`）
- **判据、证据和置信度。** 保留 PY 已有失败及其在 Ask、匹配和进程创建之前发生的顺序，同时继续接受 PY 确实能编译的深模式。递归额度按实际调用层计量，与 AST 组深不是同一对象。现有 300、480 层通过及 300 层近邻不匹配有四端日志，600 层结论来自冻结源码，高置信度，未做公开实跑。 PY 公开日志（`Xregex/logs/delivery-wire-py.log:5`） · R1 公开日志（`Xregex/logs/delivery-wire-r1.log:5`）

## B3 已去掉 NFA 字节门槛，合法计数仍可因强制展开无法编译

- **输入和结果。** 原 29 字节样式只换计数，例如 `^printf yes(?:[xy]{2147483648})?$` 配 `printf yes`。该计数低于 PY `MAXREPEAT`，CPython 写入重复计数及一份子表达式，任选组可跳过，PY 直接匹配。R1 通过 `valid_count`，锚定规则构建核心 NFA。`c_exactly` 为每次重复编译一个子表达式，所需状态超出 `StateID` 的表示范围。资源足以推进到索引检查时，构造返回 `TooManyStates`，工具收到失败回包而非匹配。真实分配失败也可能先发生，未对当前设备声称实测了具体失败方式。 Bash 计数检查 · R1 编译结果映射 · CPython 计数语法（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:654`） · CPython 重复字节码（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_compiler.py:103`） · Thompson 展开 · NFA 状态分配 · 索引表示
- **判据、证据和置信度。** 交付要求消除 PY 没有的编译容量拒绝，并保留真实非法计数。当前主 NFA 错误直接上传，反向 NFA 在 DFA wrapper 之前构建，也会直接上传构造错误。优化引擎的回退要等核心构造成功才可用。消除应用 256 KiB、依赖 10 MiB 门槛及 500000 次案例有现成实证。对应更大计数的构造失败和 PY 语义为锁定源码推导，高置信度。 正向核心构建 · 反向核心构建 · 引擎实证（`Xregex/logs/engine.log:1`）

## S1 PY 合法的组内重复旗标被报成非法规则

- **输入和结果。** 配置 `["^printf (?ii:yes)$", "printf yes"]`，命令 `printf yes`。PY 对局部旗标按位或，重复 `i` 合法且第一条命中。R1 的 `valid_group` 放行两次 `i`，锁定 `regex-syntax` 返回 `FlagDuplicate`，R1 立即返回失败并短路掉第二条。D 会跳过 Rust 的解析错误，继续第二条，结果为成功。单条配置下，D 是 Ask，R1 则仍为硬错误。 R1 局部旗标扫描 · R1 解析错误映射 · CPython 局部旗标（`Xregex/python-runtime/cpython-3.12.13-linux-x86_64-gnu/lib/python3.12/re/_parser.py:893`） · 锁定 Rust 解析器
- **判据、证据和置信度。** 硬失败需要 PY 非法依据。对不能证明匹配的合法语法保留安全确认，避免改变正常白名单的错误与短路语义。现有复杂旗标正反例只用单次全局 `i` 和 `m`。源码确定，高置信度。 公开用例列表（`Xregex/wire.py:31`）

## S2 本 SHA 的覆盖率门禁缺结果

- **输入和结果。** 审查任务的生产覆盖率入口 `Xregex/coverage.sh` 已完成插桩构建，到第 13 行读取测试可执行文件时因 `jq` 缺席停止。随后的运行、LCOV 导出和 90% 判定没有本轮结果。已有锁定构建与单测通过证据可独立使用。 任务门禁（`mission.md:6`） · 覆盖入口（`Xregex/coverage.sh:13`） · 失败日志（`Xregex/logs/coverage.log:5`）
- **判据、证据和置信度。** 必须有该交付的独立生产覆盖率证据才能完成门禁验收。现有日志可确证此轮中止，高置信度。

## N1 ReadImage 失败来自旧存储队列

- **输入和结果。** `read_image_uses_generation_bound_s2_file_store` 的 16 图同代回读在旧存储队列处返回 `Overloaded: storage queue is full`，同样的业务失败在冻结 D 已记录。现有工具套件为 176 过、1 败，Bash 子集 29 过。判据为此差异的五文件均无 ReadImage 或存储逻辑改动。两端证据一致，高置信度，此项归跨域集成。 现有断言 · 本轮失败日志（`Xregex/logs/tools.log:187`） · D 基线实证（`D/tools/group-fixes.md:41`）

## 已验证的边界

- **五个文件均属交付范围。** `Cargo.toml` 新增三个现有锁定依赖的直接声明，`Cargo.lock` 仅为 gateway 增加相应依赖边，无版本变化。`bash.rs` 为权限判断实现，`builtin/tests.rs` 和 `tools/tests.rs` 是同一判断与 Ask/执行链路的验证。 Cargo.toml · Cargo.lock · Bash 实现 · 组件测试 · 调用链测试
- **优化容量可回退。** 锁定版本中，one-pass、完整 DFA 和 lazy DFA 的构造容量问题使相应 wrapper 退出候选。DFA 搜索退出则转 `is_match_nofail`，有界回溯不适用时走 PikeVM。这些容量属于优化选择，不截断命令或改变匹配结果。反向 NFA 构造本身有不同的错误传播，见 B3。 one-pass 构造 · lazy DFA 构造 · 完整 DFA 构造 · 匹配回退 · PikeVM 兜底
- **栈与同步。** 按组深扩栈覆盖 `build` 内 AST/HIR 以及正反 Thompson 构建。组、重复、连接和分支可递归进入子树，平铺连接和重复次数由迭代推进。字面量 trie 构建、AST/HIR 的析构和 PikeVM epsilon closure 使用显式堆栈或迭代，因此未发现因长字面、平铺元素或重复次数而漏包的递归路径。16 KiB 每组的栈估算没有单独测量最坏帧大小，现有证据到 480 层 Linux。差异保持持有不可变配置快照的既有阻塞任务、关闭期任务跟踪、等待匹配结果后再 Ask/启进程和取消检查。没有引入 Bash 并发配额或资源锁，未见正确性同步被删除。 编译栈 · stacker 实现 · Thompson 编译 · 字面 trie · AST 析构 · HIR 析构 · PikeVM 遍历 · Bash 调用顺序 · 任务跟踪 · 关停结算
- **隔离验证。** `build`、Bash 子集、`fmt`、`clippy`、`diff`、注释预算退出 0。四端公开矩阵均退出 0，按各基线分别核对 Ask、首个事件、实际 stdout、历史和回包一致、顺序、非法用例无落盘及正常关停。R1 的长字面量、长 lookaround、普通/复杂旗标、Unicode、原大编译量和 300/480 层正例通过，近邻继续 Ask。组件验证未支持的合法 lazy quantifier 和占有量词进入 Ask 且拒答后无文件。待决项为 B1–B3、S1 和本 SHA 的覆盖率证据。 门禁（`Xregex/logs/check-driver.log:1`） · Bash 单测（`Xregex/logs/bash-tests.log:21`） · Ask 组件断言 · 公开探针断言（`Xregex/wire.py:58`） · PY（`Xregex/logs/delivery-wire-py.log:2`） · R0（`Xregex/logs/delivery-wire-r0.log:2`） · D（`Xregex/logs/delivery-wire-d.log:2`） · R1（`Xregex/logs/delivery-wire-r1.log:2`）
