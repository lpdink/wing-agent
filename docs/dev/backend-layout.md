# 后端分层规范（libs/core/wing）

本页是 `libs/core/wing/**` 的**分层规范**：谁在哪一层、能依赖谁、东西该放哪。
[`architecture.md`](architecture.md) 讲**机制与数据流**（数据怎么流动、会话怎么跑、事件怎么送）；
本页只讲**静态结构与归属**（回答「这个模块放哪、能不能 import 那个包」）。

§3 / §5 是**已完成迁移的历史记录**（03–13 全部完成、白名单清零）；§1、§2、§4、§6、§7
是当前事实与常态门禁。

规范不是口头约定：由 [`libs/core/tests/test_layering.py`](../../libs/core/tests/test_layering.py)
以 AST 解析 import 关系强制执行（见 §4 守门机制）。新增代码违反分层会直接把测试打红。

## 1. 分层图

依赖方向**只能向下**（↓）；同层之间按 §4 的规则各论。

```
                                           依赖方向 ↓
┌──────────────────────────────────────────────────────────────────────────┐
│ L4 编排与传输   runtime · system · background · gateway/*                │
├──────────────────────────────────────────────────────────────────────────┤
│ L3 核心域       config · context · session · agent · tools · provider    │
│                 db · audit · wake · metrics · commands                   │
├──────────────────────────────────────────────────────────────────────────┤
│ L2 领域设施     store/* · event/* · event_bus · hooks/*                  │
│                 request_context · tool_registry · telemetry/*            │
├──────────────────────────────────────────────────────────────────────────┤
│ L1 领域模型     schema · media · chain · attribution                     │
├──────────────────────────────────────────────────────────────────────────┤
│ L0 基础         common/*（logger / fs / process / with_retry /           │
│                 token_counter / utils）· build_info                      │
└──────────────────────────────────────────────────────────────────────────┘
```

| 层 | 包（路径） | 允许依赖 | 备注 |
|---|---|---|---|
| L0 基础 | `wing.common.*`、`wing.build_info` | 标准库 / L0 | 通用无领域依赖 |
| L1 领域模型 | `wing.schema.*`、`wing.media.*`、`wing.chain`、`wing.attribution` | L0–L1 | `schema` / `media` 是 R5 叶子组；`chain` / `attribution` 属 L1 但不受 R5 叶子约束 |
| L2 领域设施 | `wing.store.*`、`wing.event*`、`wing.event_bus`、`wing.hooks`、`wing.request_context`、`wing.tool_registry`、`wing.telemetry.*` | L0–L2 | 可被任意上层复用 |
| L3 核心域 | `wing.config.*`、`wing.context.*`、`wing.session.*`、`wing.agent.*`、`wing.tools.*`、`wing.provider.*`、`wing.db.*`、`wing.audit.*`、`wing.wake.*`、`wing.metrics.*`、`wing.commands` | L0–L3 | `tools` / `provider` 另有更严规则（R2/R3）；`db` 不 import `store` / `session` / `audit`（下向依赖，评审口径） |
| L4 编排与传输 | `wing.runtime`、`wing.system`、`wing.background`、`wing.gateway.*` | L0–L4 | 唯一允许依赖 gateway 的位置（R1 豁免 `runtime` / `background`） |

两处与「只向下」看似冲突、实为设计批准的依赖（写在这里以免后人误当违规）：

- **`chain → store.base.MessageLog`、`chain → event.EVENT_TYPES`**：链拓扑引擎把 I/O 全部委托
  `MessageLog` 抽象，并按 `role` 分发事件记录——这两条上向边是 chain 的设计依赖。
  `chain` 在层次表里标 L1，但**不受 R5 叶子约束**——R5 按物理路径判定，`chain.py` 不在叶子组里
  （`wing/common/**` / `wing/media*` / `wing/schema*`），它依赖 `logger` 不违反任何规则。
- **`runtime` / `background` 的 gateway 依赖**：R1 豁免（L4 内部依赖）。
  `AgentOverride` 已于 07 归位 `wing.session.override`（域层类型不再住在传输层）；
  豁免本身保留——R1 的豁免集精确为 `{gateway, runtime, background}`（`system` 不在内）。

另外 **§6 的两类规则内例外**（叶子组 `common ↔ media ↔ schema` 互依、3 条函数内懒加载）
同样是刻意批准的横向 / 向上依赖，一并登记在那里。

**设置面新增模块的落点**（族按包前缀判定，无需改 `FAMILY_RULES`）：
`config/{spec,problems,catalog,emit,document,boot}.py` 都在 `wing.config.*`（L3）；
`gateway/{setup_guard.py,routes/settings.py,protocol/settings.py}` 都在 `wing.gateway.*`（L4）。
`document.py` 是唯一新增的配置文件读点（与 `loader.py` 同级同责）；`catalog` / `emit` / `problems` 是纯函数、无 I/O。

## 2. 每个包的职责一句话

| 包 / 模块 | 层 | 职责一句话 |
|---|---|---|
| `common/` | L0 | 基础库：日志（按日切分 + 轮转）、原子写、进程组管理、重试、token 估算、路径与 id 工具 |
| `build_info.py`（+`_build_info`、`_version`） | L0 | 构建信息读取口：版本 + commit hash（构建期注入，运行期零 git） |
| `schema/` | L1 | 领域模型：Message / Tool / ToolParam / ToolError / MediaRef 等公共类型与校验 |
| `media/` | L1 | 媒体纯函数层（图片为主）：id / 格式 / 尺寸 / 信封 / 上传闸门与拒绝文案（图片与文件两条通道）/ 请求期投影 |
| `chain.py` | L1 | 链拓扑引擎 TrackedList：uuid/parentUuid 链模型，I/O 全部委托 MessageLog |
| `attribution.py` | L1 | 发送方归属（谁发的）：模型请求里的归属行字面量 + 格式卫生闸门——事实随消息落盘，表征只在 provider 序列化时发生（纯函数） |
| `store/` | L2 | 会话持久状态唯一所有者：SessionStore / MessageLog / SessionMetadata（file / memory 后端） |
| `event/`、`event_bus.py` | L2 | 事件类型 + 注册表 + 序列化边界（WingEvent / EVENT_TYPES / wire_dump）与全局 EventBus 路由 |
| `hooks/`（registry / loader） | L2 | Hook 扩展点注册表 + 配置文件加载（`hook_registry.py` 与 `config.load_hooks` 于 11 归位一处） |
| `request_context.py` | L2 | 每请求上下文（request_id / session_id / client_id，单 ContextVar） |
| `tool_registry.py` | L2 | 工具注册表：命名空间感知注册 + ToolRef 解析 |
| `telemetry/` | L2 | 进程内指标注册、Prometheus 文本渲染、终结事件与重试记录、进程和主机读数及封闭错误词表，见 [observability.md](observability.md) |
| `config/`（spec / models / problems / catalog / groups / emit / document / boot / loader / user_agent） | L3 | 声明层（`S(...)` / `SettingMeta` / `ApplyScope`：字段元信息唯一来源）+ 设置目录树（catalog）+ 业务分组表（groups：界面分类的唯一声明处）+ 规范形 YAML emitter（模板与保存共用）+ 稀疏文档 / 启动读取（`boot_config()` 永不抛）+ WING_HOME 解析与配置单例 |
| `context/`（manager / compaction / resources / cache_ledger / cache_store） | L3 | 上下文窗口跟踪 + 压缩（LLM 摘要）+ rewind + skills/rules 文件加载 + 缓存账本（口径在 `cache_ledger`，SQL 在 `cache_store`；数据住 `wing.db`） |
| `session/`（session / manager / reaper / template / model_binding / override） | L3 | 会话生命周期：Session 状态、多会话与 fork/resume、空闲逐出、agent 模板、生效模型绑定（resume 链的只读投影）、创建期参数覆盖 |
| `agent/` | L3 | WingAgent 运行时：ReAct 主循环、工具并发执行、事件发射、打断收口阶梯、未提交投影 |
| `tools/`（`builtin/` / `internal/`） | L3 | 内置工具（`builtin/` 一工具一文件）与工具基础设施（`internal/`：resolve_path / ripgrep 封装 / diff 窗口 / 命令安全审查） |
| `provider/` | L3 | 模型调用协议层：OpenAI 兼容 / Anthropic 隔离、SSE 传输、无状态 provider 与全进程共享池（`pool.py`） |
| `db/`（database / migrations） | L3 | 进程级 SQLite 门面：`$WING_HOME/core/wing.db`、WAL + `user_version` 迁移、**打开失败即降级**（读写作 no-op）、跨线程单连接（一把可重入锁 + `transaction()`）；与会话持久化（`store/`）正交 |
| `audit/`（recorder；原 `metrics_registry/`） | L3 | 审计：EventBus 订阅 → `wing.db` 的 `audit_*` 表各追加一行（LLM 调用 / 工具调用 / 压缩 / 用户消息；`install()` 由组合根显式调用） |
| `wake/`（spec / model / store / envelope / quiescence / scheduler / ports / service） | L3 | 会话唤醒：`wake_trigger` 表的触发器（事件驱动 + 定时驱动）+ 内置信封投递；`done` 按**静息判据**投递（`quiescence`，它还会自己再动就押住不扣配额）；投递与那条运行时事实由组合根经窄 `WakePorts` 注入（不 import `runtime` / `gateway`），语义见 [wake.md](wake.md) |
| `metrics/`（store / measures / report / catalog） | L3 | 用量统计：`audit_*` + `session_catalog` 的聚合（`store` 读、`catalog` 写；`report` 做窗口 → 维度 → wire 的投影），口径见 [usage.md](usage.md) |
| `commands.py`（原 `magic_command/`） | L3 | prompt 命令：registry 元数据 + `$ARGUMENTS` 展开 |
| `runtime.py` | L4 | WingRuntime：service 层协调者，`post()` 唯一入站，路由到 Session / ContextManager |
| `system.py`（原 `runtime.reload_system`） | L4 | 系统级热重载流程（config → hooks → commands → provider → skills & rules → log level；名字序是对外契约） |
| `background.py` | L4 | BackgroundScheduler：周期任务宿主（逐出、未来的 dreaming 等） |
| `gateway/` | L4 | FastAPI 网关：HTTP 路由 + WS 事件流 + 鉴权 + 远程工具宿主 + setup mode 守门（`setup_guard.py`，503 `error="setup_mode"`）+ CORS 装配（`cors.py`） |
| `gateway/workspace/` | L4 | 只读工作区文件浏览（`service` 本地 provider 实现 / `protocol` wire 模型 / `routes` 端点，自含子包——不 import 会话 / runtime，拆 Gateway 时原样带走） |
| `__init__.py` | — | 包入口；**不得 import 任何 wing 子模块**（R6：顶层无副作用，组合根负责显式装配） |

## 3. 迁移映射（历史记录：旧路径 → 新路径）

下表记录 03–13 的迁移，**已全部完成**——每行右侧的新路径都能在本仓库直接验证。
保留它，是为了让按旧路径找路的人能直达新家。

| 旧路径（基线 `develop@83751e0`） | 新路径（现状） | 完成于 |
|---|---|---|
| `context_manager.py` | `context/manager.py` | 05 |
| `compactor.py` | `context/compaction.py` | 05 |
| `session.py` / `session_manager.py` / `session_reaper.py` / `agent_template.py` | `session/*`（session / manager / reaper / template） | 07 |
| `common/tracked_list.py` | `chain.py` | 07 |
| `media.py` | `media/*` | 08 |
| `schema.py` | `schema/*` | 08 |
| `config.py` | `config/*`（`default_config.py` 并入；**该手写模板后于设置面改动中删除**——模板现在由 `config/emit.py` 从声明生成） | 08 |
| `provider/anthropic.py` / `provider/openai_compat.py` | `provider/anthropic/*` / `provider/openai/*`；provider registry 抽出为独立模块 | 09 |
| `gateway/protocol.py` | `gateway/protocol/*`（领域需要的类型**移出** gateway） | 10 |
| `magic_command/` | `commands.py` | 11 |
| `metrics_registry/` | `audit/*` | 11 |
| `config.load_hooks` | `hooks/*`（与 `hook_registry` 归位一处） | 11 |
| `tools/*.py` | `tools/builtin/*`（一工具一文件） | 11 |
| `runtime.reload_system` | `system.py`（从 runtime 抽出） | 11 |
| `AgentOverride`（住 `gateway/protocol.py`） | `session/override.py`（领域层） | 07 |
| `session.py` / `session_manager.py` 的 `TYPE_CHECKING` 反向依赖 | 随上一条一并清除 | 07 |

守门的包族表在迁移前就**预登记了目标路径**（`wing/chain`、`wing/context`、`wing/session`、
`wing/audit`、`wing/commands`、`wing/hooks`…），所以目标模块一落地，
断言自动按新路径生效；迁移期间守门代码的改动只有**白名单条目的增删**（每条清除都在条目上
标注了步骤，见 §5）与 `wing.system` 这一个新族的登记——**规则本身一次都没有放宽**。

## 4. 守门机制（`libs/core/tests/test_layering.py`）

**违规检测方式**：解析 `libs/core/wing/**` 全部 `.py` 的 AST，收集每一条 import：

- `ast.Import` 与 `ast.ImportFrom` 都记为「依赖目标模块」；
- **`if TYPE_CHECKING:` 块与函数内懒加载一样计入**——import 即依赖，懒加载只是延迟代价；
- 相对 import 按文件所在包换算成绝对模块名（`wing/agent/core.py` 的 `from .inbox import X`
  → `wing.agent.inbox`；`from ..schema import Y` → `wing.schema`）；包属性形态
  `from wing import store` / `from . import store` 先用**文件系统判定**（`wing/store/`
  存在，不 import）解析成子模块 `wing.store`，只有名字不是子模块时才退回包根
  （如 `from wing import execute_shell` 记 `wing`——R6 之后包根不 re-export 任何符号，
  此形态只作为解析兜底存在）；
- 每个模块与每个 `wing.*` 目标都必须映射到一个「包族」；**未登记 = 测试失败**（新包必须登记，
  不允许绕过守门）；扫描到的 import 边过少也会失败（防扫描器失效假绿）。

**规则**（每条一个测试，失败信息给出 `规则 + 文件:行 + import 源码 + 修复提示`）：

| 规则 | 名称 | 断言 |
|---|---|---|
| R1 | 传输隔离 | 除 `gateway` / `runtime` / `background` 外，任何模块不得 import `wing.gateway.*` |
| R2 | 工具不越层 | `tools` 不得 import `gateway` / `runtime` / `background` / `session` / `context` / `store`；agent 侧只允许 `wing.agent` 包根的**窄接口符号**（`ToolContext` / `current_tool_call_id`）与 `wing.agent.tool_context`，不得 import `wing.agent.*` 其它子模块 |
| R3 | provider 独立 | `provider` 不得 import `agent` / `session` / `context` / `runtime` / `gateway` / `tools` |
| R4 | 存储不反向 | `store` 不得 import L3 / L4 任一族 |
| R5 | 叶子纯净 | `wing/common/**`、`wing/media*`、`wing/schema*` 不得 import 叶子组 `{common, media, schema}` 之外的 wing 包（例外见 §6） |
| R6 | 顶层无副作用 | `wing/__init__.py` 不得 import 任何 `wing.*` 子模块 |

**断言的子集**：R1–R6 是机器强制的**断言子集**；§1 层表「允许依赖」列的其余单元格
（如 L2 各包不向上 import）是目标约定，靠评审把关，不是守门测试的一条断言。

**已知边界**：本守门只做**静态 AST** 判定——动态导入（`importlib.import_module("wing…")`、
`__import__`、运行时拼接的模块名）不猜（口径对齐
[`libs/wing-probe/wing_probe/guard.py`](../../libs/wing-probe/wing_probe/guard.py) 的
「明确接受的残余风险」声明）；运行时才能定名的形态由 review 兜底。
仓内有**两个** AST import 扫描器，分工与覆盖差异如下（互补，不共用代码——两个包的依赖方向相反）：

| | 本页守门（`libs/core/tests/test_layering.py`） | probe 门禁（`libs/wing-probe/wing_probe/guard.py`） |
|---|---|---|
| 禁用面 | `wing` **内部的分层方向**（按包族判 R1–R6） | probe 代码**不得 import `wing`**（任何形态） |
| 扫描面 | `libs/core/wing/**` | `libs/wing-probe/**` |
| 形态覆盖 | 相对 import 展开、包属性形态（文件系统判定）、函数体位置维度 | 字符串导入入口（`importlib.import_module` / `__import__`）与别名追踪 |
| 动态导入 | 不检（显式边界） | 检字面量形态，其余显式残余风险 |

**白名单机制**：违规锁定在测试的 `KNOWN_VIOLATIONS`（规则名 → 条目集合），条目格式与
失败信息中的违规一致（历史条目示例）：

```
"wing/session.py:36 → wing.gateway.protocol"
```

判定是**集合严格相等**：未登记的新违规 → 红；白名单里已不存在的条目（stale，含行号漂移）
→ 也红（附「删除条目 / 更新行号」提示）。

**13 之后白名单为空、守门即常态门禁**：`KNOWN_VIOLATIONS` 现在是全空集合
（03–13 期间它是待办清单，逐条注明清除步骤；历史见 §5）——任何时候出现违规都直接打红，
不存在豁免开关，也没有"过渡期"这一档。

### Rust 侧的分层守门（`crates/wing/tests/layer_guard.rs`）

前端（`crates/wing/src/**`）用的是同一套思路的**文本扫描**版本：每条规则一个 `#[test]`，
禁止名单是该文件规则区里的常量（`UI_FORBIDDEN_LAYERS` / `SHARED_FORBIDDEN_LAYERS` 等，与
分层无关的「只有出帧口能画帧」那条规则也在同一文件），失败信息给出的也是「文件:行 +
命中原文 + 修法」。

- **扫描形态**：源码先去掉全部空白再匹配（`crate :: app` / 跨行的 `crate::{` 与
  `crate::app` 同命），命中 `crate::NAME` / `crate::{NAME`（嵌套 import 的首个成员）/
  `super::NAME`；注释也算——反向依赖不许以任何形态存在，过期的文档指针正是下一条反向
  依赖的写法。
- **为什么是文本而不是 AST**：规则本身是「某个层里不得出现某个路径」，文本匹配足够且零
  依赖；代价是**显式声明的覆盖边界**（`use crate::{ui, app}` 里非首成员、宏展开与
  `include!` 的产物不在扫描面内——那需要真正的 Rust parser），残余风险与本节「已知边界」
  同性质：由 review 兜底。
- **与本节的分工**：本页管 **Python 包之间**的依赖方向（AST，按包族判 R1–R6）；
  `layer_guard.rs` 管 **Rust 模块之间**的依赖方向（文本，按层判禁止名单）。两侧互不覆盖，
  改任何一侧都不影响另一侧。
- 另有 `crates/wing/tests/session_guard.rs` 钉终端的**时序**不变量（不是分层，语义见
  [`tui-input.md`](tui-input.md)）与 `crates/wing/tests/program_status_guard.rs` 钉 OSC 7501 的
  `kind`（语义见 [`tui-signals.md`](tui-signals.md)）；三者的扫描原语与「生产源码」装配共用
  `crates/wing/tests/common/guard.rs`。
- **扫描域不是同一个，这是刻意的**：两条分层规则判**整份文件**（`#[cfg(test)]` 边也算违规 ——
  它们禁的是名字本身，而测试往上层伸手是同一种反向依赖）；时序 / `kind` / 「谁在画帧」三条规则
  判**生产正文**（测试里调 `TestBackend` 画帧、构造 `State::Blocked(BlockKind::Permission)` 都是
  合法的）。

## 5. 白名单：从基线 10 条到零（历史记录）

**当前基线 = 零**（`test_layering.py` 的 `KNOWN_VIOLATIONS` 四个规则集全空）。
下表的 10 条是基线 `develop@83751e0` 的真实违规快照，03–13 已逐条清除；保留它仅作历史核对，
不对应当前代码（表内旧路径见 §3 的迁移映射）：

| 规则 | 条目（基线） | 清除于 |
|---|---|---|
| R1 | `wing/session.py:36 → wing.gateway.protocol` | 07：`AgentOverride` 移出 gateway |
| R1 | `wing/session_manager.py:44 → wing.gateway.protocol` | 07 |
| R2 | `wing/tools/explorer.py:21 → wing.context_manager` | 03：删除 Explorer |
| R2 | `wing/tools/explorer.py:25 → wing.store` | 03 |
| R2 | `wing/tools/explorer.py:29 → wing.agent.core` | 03 |
| R2 | `wing/tools/explorer.py:81 → wing.agent.core` | 03 |
| R5 | `wing/common/tracked_list.py:28 → wing.store.base` | 07：迁出 `wing/common/`（chain 不受 R5 约束） |
| R5 | `wing/common/tracked_list.py:171 → wing.event` | 07 |
| R6 | `wing/__init__.py:1 → wing.tools` | 06：顶层无副作用化 |
| R6 | `wing/__init__.py:2 → wing.metrics_registry` | 06 |

## 6. 规则内例外（不是白名单）

两类**经确认的设计依赖**直接写进规则（`test_layering.py` 的 `LEAF_GROUP` /
`LEAF_LAZY_EXCEPTIONS`），新出现其它跨组依赖照常变红：

1. **叶子组内互依允许**：`common` ↔ `media` ↔ `schema` 相互 import 不算违规。现状：
   `media → schema`、`schema → common.token_counter`（`Message.estimate_tokens` 懒加载）、
   `common.token_counter → schema/media`（token 估算需要消息与图片类型）。
2. **3 条精确到「源文件 → 目标模块」的懒加载例外（仅函数体内生效）**：
   - `wing/common/logger.py → wing.config`：`setup_logging()` 需要 `get_wing_home()` 决定日志目录；
   - `wing/common/with_retry.py → wing.event`、`→ wing.event_bus`：仅在重试真正发生时发 NoticeEvent。

   三条都是函数内懒加载（import 期零结构依赖、无加载副作用），且没有重构步骤负责它们；
   登记为规则的一部分，而不是「待清理违规」。**位置维度是强制的**：同样的
   `文件 → 目标模块` 若写成模块级 import 照常变红（`in_function` 由扫描器跟踪，并有
   `test_leaf_exceptions_are_function_local` 守护例外条目本身）。若未来要收紧
   （例如依赖注入化），改的是规则与测试常量，不是绕过守门。

## 7. 怎么加新代码

1. **新工具** → `tools/builtin/`（一工具一文件，文件名与工具名对应）；工具共用的内部件 → `tools/internal/`。工具**不得** import `session` / `context` /
   `store` / `runtime` / `gateway` / `background`，以及 `wing.agent.*` 子模块与 `wing.agent`
   包根的非窄接口符号（只放行 `ToolContext` / `current_tool_call_id`）——这就是 R2 的全部禁令；
   其余依赖（`schema` / `media` / `common` / `event` / `tool_registry` / `config` 等）由评审
   判断：**允许清单是评审期望，守门只拦上述禁令**。远程工具走 `wing-sdk`，不在本包内。
2. **新 provider（协议）** → `provider/` 下独立子包，实现 `ModelProvider`；协议差异收敛在子包内，
   不得 import `agent` / `session` / `context` / `runtime` / `gateway` / `tools`（R3）。
3. **跨层类型** → 领域层需要的类型放 `schema`（模型）或 `event`（事件）；只在网关边界出现的
   传输模型放 `gateway/protocol/`。域层**不得**反向 import `gateway`（R1）——所以领域类型
   不能写在 `gateway/protocol.py`（`AgentOverride` 这名前车之鉴已于 07 迁往
   `session/override.py`）。
4. **新包** → 在 `test_layering.py` 的 `FAMILY_RULES` 登记包族，并到本页补一行职责——
   未登记会让守门测试直接失败（这是刻意的）。
5. **新指标** → 事件派生指标进 `telemetry` 的事件记录器，状态读数和罕见路径指标在所属包声明。
   接入细节见 [observability.md §4](observability.md#4-指标接入方式)。

## 8. 与 architecture.md 的分工

- **本页**：静态结构——分层、职责归属、允许的依赖方向、迁移映射、「东西放哪」；
- **[architecture.md](architecture.md)**：运行机制——三层架构数据流、前端形态、会话生命周期、
  持久化与压缩、事件系统。

改结构（移动 / 新增 / 删除模块）时同步本页与 `test_layering.py` 的族表；改机制时同步
architecture.md。
