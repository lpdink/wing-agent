"""
TrackedList — 链拓扑引擎，UUID + parentUuid 链模型。

核心设计：
- TrackedList 只负责内存中的链拓扑（uuid/parentUuid 填充、trace、find、set_tip）
- 所有耐久 I/O 委托给组合的 MessageLog（wing.store.base）；log=None 时纯内存
- 消息以 uuid 为唯一标识，以 parentUuid 构建链拓扑
- 日志语义 append-only（只追加，不修改已有记录）
- 链节点是 ChainNode 家族：Message（LLM 上下文投影）与 WingEvent（事件
  记录，role="event"）混合成链——history.jsonl 单一日志承载两种记录，
  记录级判别靠 role 字段。加载时按 role 分发（事件走 EVENT_TYPES 注册表）。
  加载期还有第三种、只活在链上的节点：UnreadableRecord（读不回来的记录的
  拓扑占位，不是 Message 也不是 WingEvent——不进窗口、不下发、不落盘）。
- 始终以类型化对象工作，存储层传输 raw dict
- 内存中维护 full chain map（_all_items），find/trace_chain 从内存读取
- 写端由会话串行调用。自动压缩通过 extend_detached 批量追加摘要和重链接节点，
  写入成功后才更新内存并切换 tip。文件后端的回截与冷读契约见 FileMessageLog。
"""

from __future__ import annotations

import uuid as uuid_mod
from datetime import datetime
from typing import Any, Generic, Iterator, List, Type, TypeVar, Union, overload

from wing.common.logger import log as logger
from wing.schema import ChainNode, Message
from wing.store import MessageLog, canonical_record

T = TypeVar("T", bound=ChainNode)


class UnreadableRecord(ChainNode):
    """读不回来的历史记录在内存链上的拓扑替身——加载期构造，不下沉到任何出口。

    跳过的记录会切断它之前的链前缀（链是沿 ``parent_uuid`` 从叶回溯重建的），
    所以加载期为它按自己的 uuid / parent_uuid 放一个占位，把链接回去。

    它**不是** Message、也**不是** WingEvent：消费方全部按 ``isinstance`` 过滤
    （上下文窗口 / 前端重放 / 历史投影 / /rewind 候选），因此它不进窗口、不下发、
    不落盘——写路径拒绝它（见 ``TrackedList._require_node``），``history.jsonl``
    一个字节不变。

    已知边界：占位只接拓扑，不修 tool 配对——坏记录若是 tool 结果（或 ``tool_use``
    的宿主），窗口里那一对仍然是断的（见 issue #318 的后续：请求期兜底）。
    """

    role: str = "unreadable"
    kind: str | None = None
    """原记录的判别词：事件 type 或消息 role（只做诊断）。"""
    error: str = ""
    """读不回来的原因首行（校验失败的首行，截 200 字符，只做诊断）。"""


class TrackedList(Generic[T]):
    """链拓扑引擎 + 可空 MessageLog 委托。log=None 时为纯内存列表。

    类型参数 T 是链的"主类型"标注（session 场景为 ChainNode——Message 与
    事件混排）。Message 投影（过滤事件节点）由 ContextManager 的
    get_context_window() 集中提供。
    """

    def __init__(self, log: MessageLog | None = None) -> None:
        self._log: MessageLog | None = log
        self._data: list[T] = []
        self._last_uuid: str | None = None

        # 内存 full chain map：仅 load / 写操作维护，find/trace_chain 从此读取
        self._all_items: dict[str, T] = {}  # uuid -> item
        self._all_parent_uuids: set[str] = set()
        self._lines_order: list[str] = []

    # ── 属性 ──────────────────────────────────

    @property
    def active_chain(self) -> list[T]:
        """当前上下文窗口（_data 的副本）。"""
        return list(self._data)

    @property
    def last_uuid(self) -> str | None:
        """活跃链末尾消息的 uuid。"""
        return self._last_uuid

    # ── 内部：类型与序列化 ────────────────────

    @staticmethod
    def _require_node(item: object) -> None:
        """ChainNode 家族约束（Message 与 WingEvent 可任意混排）；违者 TypeError。

        ``UnreadableRecord`` 是加载期的拓扑占位，不是可落盘的记录——写路径一律
        拒绝它（否则它会以 ``role="unreadable"`` 被写进 history.jsonl，下次加载又是
        一条读不回来的记录，自我污染）。
        """
        if isinstance(item, UnreadableRecord):
            raise TypeError(
                "UnreadableRecord is load-only: it stands in for a record that could"
                " not be read and must never be persisted"
            )
        if not isinstance(item, ChainNode):
            raise TypeError(
                f"expected ChainNode (Message or WingEvent), got {type(item).__name__}"
            )

    def _prepare_append(self, items: list[T]) -> None:
        """检查 ChainNode 家族约束，同时填充 uuid/parentUuid。"""
        parent_uuid = self._last_uuid
        for it in items:
            self._require_node(it)
            if it.uuid is None:
                it.uuid = str(uuid_mod.uuid4())
            if it.parent_uuid is None:
                it.parent_uuid = parent_uuid
            if it.uuid:
                parent_uuid = it.uuid

    def _check_type(self, items: list[T]) -> None:
        """检查 ChainNode 家族约束（detached 场景，不填充拓扑字段）。"""
        for it in items:
            self._require_node(it)

    @staticmethod
    def _to_record(item: T) -> dict[str, Any]:
        """序列化为存储记录（model_dump + 规范形 + ts）。

        剥离三类：
        - `target`：EventBus 注入的传输路由元数据，不属于事实记录
          （Message 无该字段，pop 为 NOP）；
        - `disk_exclude` 列出的字段（事件 ClassVar）：只服务直播、落盘即孪生
          （如 TurnResultEvent.result）——wire 帧仍携带，仅磁盘记录剥离；
        - `exclude_none` 剥 model 字段的 null（含嵌套）；:func:`canonical_record`
          兜顶层 null 并剥掉 assistant 的派生扁平字段（content /
          reasoning_content / tool_calls 由 content_blocks 派生，落盘只留
          blocks）。两条规则在 canonical_record 里，是因为 fork 的**原始 dict
          复制**也要走同一规范形（那里没有 pydantic 兜着）。

        链拓扑与记录判别字段（role / uuid / parent_uuid / unzip_last_uuid /
        usage_boundary_uuid）在非 null 时保留。加载路径对"键缺失"与"值为 null"
        一视同仁（TrackedList.load 用 record.get，Message._route_flat 用 pop(...,None)）。
        """
        entry = (
            item.dump_for_history()
            if isinstance(item, Message)
            else item.model_dump(mode="json", exclude_none=True)
        )
        entry.pop("target", None)
        disk_exclude = getattr(item, "disk_exclude", None)
        if disk_exclude:
            for key in disk_exclude:
                entry.pop(key, None)
        entry = canonical_record(entry)
        if "ts" not in entry:
            entry["ts"] = datetime.now().isoformat()
        return entry

    # ── 内部：I/O 委托 ────────────────────────

    def _persist_append(self, items: list[T]) -> None:
        """为新消息赋时并追加到已绑定的日志。"""
        for item in items:
            if isinstance(item, Message):
                item.stamp()
        if self._log is not None:
            self._log.append([self._to_record(it) for it in items])

    def seal(self) -> None:
        """封住底层 MessageLog 的写口（会话摘除时调用；log=None 时 NOP）。

        链的内存态照旧（读、查询不受影响），只是**不再落盘**——摘除后的写会把
        live 目录连父目录一起重建（见 `MessageLog.seal` 与 `Session.detach`）。
        """
        if self._log is not None:
            self._log.seal()

    # ── 内部：内存 map 维护 ───────────────────

    def _update_memory(self, item: T) -> None:
        """将一条消息同步到内存 full chain map。"""
        if item.uuid:
            self._all_items[item.uuid] = item
            if item.parent_uuid:
                self._all_parent_uuids.add(item.parent_uuid)
            self._lines_order.append(item.uuid)

    # ── aux 透传 ──────────────────────────────

    def read_aux(self, key: str) -> dict[str, Any] | None:
        """读取辅助数据（如 pending_compact）。log=None 时返回 None。"""
        if self._log is None:
            return None
        return self._log.read_aux(key)

    def write_aux(self, key: str, data: dict[str, Any]) -> None:
        """写入辅助数据。log=None 时 NOP。"""
        if self._log is not None:
            self._log.write_aux(key, data)

    def delete_aux(self, key: str) -> None:
        """删除辅助数据。log=None 时 NOP。"""
        if self._log is not None:
            self._log.delete_aux(key)

    # ── 静态恢复接口 ──────────────────────────

    def _place_unreadable(self, record: dict, error: str = "") -> None:
        """给一条读不回来的记录在链上放拓扑占位节点；桥接不了时什么也不做。

        没有 ``uuid`` 的记录不可能被谁当作 ``parent_uuid`` 指着，它不可能是断点，
        跳过即可（链与基线同形）。``parent_uuid`` / ``unzip_last_uuid`` 原样带上：
        前者把链接回前缀，后者让 ``walk_full_chain`` 能跨过坏掉的压缩节点。
        同 uuid 的好节点已经在链上时不覆盖它——重复 uuid 的日志里，坏记录不该抹掉
        一条活消息。
        """
        node_uuid = record.get("uuid")
        if not isinstance(node_uuid, str) or not node_uuid:
            return
        if self.find(node_uuid) is not None:
            return

        def _link(key: str) -> str | None:
            value = record.get(key)
            return value if isinstance(value, str) and value else None

        kind = (
            record.get("type") if record.get("role") == "event" else record.get("role")
        )
        placeholder = UnreadableRecord(
            uuid=node_uuid,
            parent_uuid=_link("parent_uuid"),
            unzip_last_uuid=_link("unzip_last_uuid"),
            kind=kind if isinstance(kind, str) else None,
            error=error[:200],
        )
        self._update_memory(placeholder)  # ty: ignore[invalid-argument-type]

    @classmethod
    def load(cls, log: MessageLog, item_type: Type[T]) -> TrackedList[T]:
        """从 MessageLog 完全恢复状态（冷启动）。

        混合日志按记录级 role 字段分发：
        - role="event" → EVENT_TYPES 注册表按 type 还原事件节点
          （未知事件 type 跳过——前向容忍；校验失败的记录跳过）
        - 其余 → item_type.model_validate（Message）

        1. 将全部记录读入内存 map
        2. 从内存 map 重建活跃链（trace_chain）——事件节点与消息同链

        记录按流式消费（``MessageLog.iter_all``）：raw dict 列表与类型化对象
        不同时整份在世——MiB 级历史的装载峰值因此显著下降。逐条容错分两种：
        未知事件 type 走静默跳过（前向容忍），校验失败的记录跳过 + 留一行 WARN；
        两种都在链上留一个 :class:`UnreadableRecord` 占位节点（按它自己的
        uuid / parent_uuid 接回前缀——不占位的话，跳过的这条会连带吞掉它之前的
        整段会话，窗口首条成了孤儿 tool，此后每轮 400）。
        """
        from wing.event import EVENT_TYPES

        tl = cls(log)

        for record in log.iter_all():
            try:
                if record.get("role") == "event":
                    event_cls = EVENT_TYPES.get(record.get("type", ""))
                    if event_cls is None:
                        # 未知事件 type：不 WARN、不进窗口，但它和坏记录一样是
                        # 链上的断点。
                        tl._place_unreadable(record)
                        continue
                    item: ChainNode = event_cls.model_validate(record)
                else:
                    item = item_type.model_validate(record)
            except Exception as e:
                # 留一行可 grep 的 WARN，再在链上放一个拓扑占位节点：只少这一条
                # 记录，不连带它之前的整段会话。
                kind = (
                    f" type={record.get('type')!r}"
                    if record.get("role") == "event"
                    else ""
                )
                detail = str(e).splitlines()[0]
                logger.warning(
                    f"history record skipped (unreadable):"
                    f" role={record.get('role')!r} uuid={record.get('uuid')!r}{kind}:"
                    f" {detail}"
                )
                tl._place_unreadable(record, detail)
                continue
            # 恢复路径把事件与消息混排进同一条链（T 在此退化为 ChainNode）
            tl._update_memory(item)  # ty: ignore[invalid-argument-type]

        tl._data = tl.trace_chain()

        for item in tl._data:
            if item.uuid:
                tl._last_uuid = item.uuid

        return tl

    # ── 写操作（日志语义 append-only）─────────

    def append(self, item: T) -> None:
        """追加元素。填充 uuid/parentUuid，写日志。"""
        self.extend([item])

    def extend(self, items: Union[Iterator[T], List[T]]) -> None:
        """批量追加多条消息。每条填充 uuid/parentUuid，写日志。"""
        lst = list(items)
        self._prepare_append(lst)
        self._persist_append(lst)
        self._data.extend(lst)
        for item in lst:
            self._update_memory(item)
            self._last_uuid = item.uuid

    def append_detached(self, item: T) -> None:
        """追加消息，但不自动填充 uuid/parentUuid。

        调用方已自行设置好拓扑关系时使用（compact/rewind 场景）。
        """
        self.extend_detached([item])

    def extend_detached(self, items: list[T]) -> None:
        """Append prelinked nodes as one log batch."""
        self._check_type(items)
        self._persist_append(items)
        self._data.extend(items)
        for item in items:
            self._last_uuid = item.uuid
            self._update_memory(item)

    def set_tip(self, uuid: str) -> None:
        """将活跃链末尾切换到指定 uuid。

        1. 从内存 map 重建以 uuid 为叶的链（沿 parent_uuid 回溯到根）
        2. 用重建结果替换 _data
        3. 更新 _last_uuid = uuid
        """
        chain = self.trace_chain(from_uuid=uuid)
        if not chain and uuid is not None:
            raise ValueError(f"uuid {uuid} not found in history")
        self._data = chain
        self._last_uuid = uuid

    # ── 查询（从内存读取）─────────────────────

    def _leaf_uuid(self) -> str:
        """未指定起点时的叶节点：uuid 不在 `_all_parent_uuids` 中的最后一个；没有则取末条。

        这是「活跃链从哪里开始」的唯一规则——`trace_chain` 与 `walk_full_chain`
        共用（两份就是两个口径）。
        """
        for uuid in reversed(self._lines_order):
            if uuid not in self._all_parent_uuids:
                return uuid
        return self._lines_order[-1]

    def trace_chain(self, from_uuid: str | None = None) -> list[T]:
        """从内存 map 沿 parent_uuid 回溯构建链（倒序遍历）。

        - from_uuid=None → 从内存 map 的叶节点开始
        - from_uuid=uuid → 从该 uuid 开始
        - 回溯终止条件：parent_uuid is None

        始终以类型化对象工作，返回 [根, ..., 叶] 顺序。
        """
        return self._walk_chain(from_uuid, across_compact=False)

    def find(self, uuid: str) -> T | None:
        """在内存 map 中按 uuid 查找消息（last-write-wins），返回类型化对象。"""
        return self._all_items.get(uuid)

    def walk_full_chain(self, from_uuid: str | None = None) -> list[T]:
        """从内存 map 回溯构建完整链，**包含**压缩节点（可跨压缩继续回溯）。

        与 trace_chain（活跃链）的区别：压缩节点的 ``parent_uuid is None``，
        trace_chain 到此即止（活跃链从压缩节点开始）；本方法沿压缩节点的
        ``unzip_last_uuid`` 继续回溯，因此能覆盖压缩**之前**的全部历史
        （/rewind 与 /fork 的候选列表据此列出压缩前的节点）。

        返回 [根, ..., 叶] 顺序，包含压缩节点（``unzip_last_uuid is not None``
        可识别）。
        """
        return self._walk_chain(from_uuid, across_compact=True)

    def _walk_chain(self, from_uuid: str | None, *, across_compact: bool) -> list[T]:
        if not self._all_items:
            return []

        current_uuid = from_uuid if from_uuid is not None else self._leaf_uuid()
        chain: list[T] = []
        seen: set[str] = set()
        while current_uuid:
            if current_uuid in seen:
                # 环（损坏日志里的 parent 指回自己 / 互相指）：截断链，别挂死。
                # 加载期占位节点会把坏拓扑接进内存 map，这条防线因此更必要。
                break
            item = self._all_items.get(current_uuid)
            if not item:
                break
            seen.add(current_uuid)
            chain.append(item)
            current_uuid = item.parent_uuid
            if current_uuid is None and across_compact:
                current_uuid = item.unzip_last_uuid

        chain.reverse()
        return chain

    # ── 只读接口 ──────────────────────────────

    @overload
    def __getitem__(self, key: int) -> T: ...
    @overload
    def __getitem__(self, key: slice) -> list[T]: ...

    def __getitem__(self, key: int | slice) -> T | list[T]:
        return self._data[key]

    def __len__(self) -> int:
        return len(self._data)

    def __iter__(self) -> Iterator[T]:
        return iter(self._data)

    def __reversed__(self) -> Iterator[T]:
        return reversed(self._data)

    def __contains__(self, item: object) -> bool:
        return item in self._data

    def __repr__(self) -> str:
        return f"TrackedList({self._data!r})"
