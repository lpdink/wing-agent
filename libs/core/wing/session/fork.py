# wing/session/fork.py
"""fork 的数据搬迁：记录前缀切片、链拓扑重映射、媒体对象复制。

全部是无 ``self`` 的纯函数（外加一个经 ``SessionStore`` 的 best-effort 复制），
与 ``SessionManager`` 的生命周期 / 逐出 / 归档簿记无关。共同前提：fork 与加载
都是**读路径**——任何一条坏记录都不该炸掉整单（降级或跳过，见各函数说明）。

``session.manager`` 转发 import 前三个（它自己调用 `_fork_slice` /
`_remap_record_uuids` / `_copy_session_media`），因此这三个名字在
``wing.session.manager`` 命名空间里仍可达。
"""

from __future__ import annotations

from collections.abc import Iterable
from uuid import uuid4

from wing.common.logger import log
from wing.event import EVENT_TYPES
from wing.schema import Message
from wing.store import SessionStore, canonical_record


def _fork_slice(
    records: Iterable[dict],
    target_uuid: str,
) -> tuple[list[dict], str | None]:
    """切出 fork 的记录前缀（**append 顺序**）与 draft。

    - ``"current"`` → 全部记录，draft 为空串；
    - 其他 → 目标记录**之前**的全部记录（目标自身不进拷贝：它由响应里的
      draft 重新发送），draft = 目标记录的 content。

    draft 走 ``Message`` 的访问器，因此与"用户看到的那条消息"同源：目标可以是
    任何带文本的记录——assistant 的 ``content`` 由 ``content_blocks`` 派生（记录里
    **不存**副本），压缩节点是 user 记录、正文就是落盘的 ``content``。

    用记录口径（而不是链遍历）是刻意的：被压缩区间的记录原样保留在子会话里
    （用户仍可回退 / 分叉到压缩前的 User Message），而"活跃链从哪里开始"由
    压缩节点自身编码（``parent_uuid=None`` + ``unzip_last_uuid``）——子会话
    加载时沿 parent_uuid 回溯到该节点即止，已摘要内容不会复活。选压缩前的
    节点时，压缩节点是后来追加的记录，切在前缀之外 → 子会话里压缩仿佛没发生
    过（等价于"在压缩点之前分叉"）。

    ``records`` 是**迭代器**：命中目标即停，fork 点之后的记录不读也不解析
    ——只有 ``"current"`` 需要走到末尾（全部记录都是前缀）。

    Raises:
        ValueError: 目标 uuid 不在记录里，或指向的是事件记录（事件不是对话节点）。
    """
    if target_uuid == "current":
        return list(records), ""
    prefix: list[dict] = []
    for record in records:
        if record.get("uuid") == target_uuid:
            if record.get("role") == "event":
                raise ValueError(
                    f"uuid {target_uuid!r} is an event record, not a Message"
                )
            return prefix, _record_draft(record)
        prefix.append(record)
    raise ValueError(f"uuid {target_uuid!r} not found in {len(prefix)} record(s)")


def _record_draft(record: dict) -> str:
    """目标记录的 draft 文本：走 ``Message`` 派生（assistant 的 content 在
    ``content_blocks`` 里，记录本身不带副本）；脏记录按"无文本"降级。

    fork 是**读请求**，不能因为一条记录校验不过就整单失败——降级为空串与
    "目标没有可发送文本"同义。``content`` 不做类型校验（私有属性直通），
    因此非字符串值也在这里折成空串。
    """
    try:
        draft = Message.model_validate(record).content
    except Exception:
        return ""
    return draft if isinstance(draft, str) else ""


def _readable_records(records: list[dict]) -> list[dict]:
    """与 ``TrackedList.load`` 同判据：读不回来的记录不复制，并丢掉配对 tool。

    旧扁平 assistant 记录（没有 ``content_blocks``）在加载路径会被拒绝；fork 若直接
    ``canonical_record`` 会把它们压成「合法但内容全空」的记录写进子会话。这里先按
    同一模型校验，失败就 WARN + 跳过；assistant 的 ``tool_calls`` 同时记下来，配对
    的 tool 记录一起跳过，避免子会话出现孤儿 tool 结果。
    """
    kept: list[dict] = []
    dropped_tool_ids: set[str] = set()
    for record in records:
        role = record.get("role")
        if role == "tool" and record.get("tool_call_id") in dropped_tool_ids:
            continue
        try:
            if role == "event":
                event_cls = EVENT_TYPES.get(record.get("type", ""))
                if event_cls is None:
                    # 与下面 ValidationError 同一归宿，但失败原因不同：先留一行
                    # 可 grep 的 WARN，别让「未知 type」静默消失。
                    log.warning(
                        f"history record skipped during fork (unknown event type):"
                        f" type={record.get('type')!r} uuid={record.get('uuid')!r}"
                    )
                    continue
                event_cls.model_validate(record)
            else:
                Message.model_validate(record)
        except Exception as e:
            if role == "assistant":
                for call in record.get("tool_calls") or []:
                    if isinstance(call, dict) and isinstance(call.get("id"), str):
                        dropped_tool_ids.add(call["id"])
            log.warning(
                f"history record skipped during fork (unreadable):"
                f" role={role!r} uuid={record.get('uuid')!r}:"
                f" {str(e).splitlines()[0]}"
            )
            continue
        kept.append(record)
    return kept


def _remap_record_uuids(records: list[dict]) -> list[dict]:
    """复制记录（顺带规范化）并把链拓扑 uuid 全量重映射到子会话的 uuid 空间。

    重映射 ``uuid`` / ``parent_uuid`` / ``unzip_last_uuid`` / ``usage_boundary_uuid``
    四个键。``parent_uuid`` / ``unzip_last_uuid`` 的引用必然指向前缀内部（parent 更早
    创建、unzip 指向区间末），重映射后子记录集自洽——压缩节点的 unzip 指向重映射后的
    区间末记录，子会话的 fork 候选列表与源会话一致。

    ``usage_boundary_uuid``（usage 边界）是唯一可能指向前缀之外的键：fork 点
    落在压缩后被保留的 tail 中间时，边界（换入时刻的链尖）在后头。这种情形**钉到前缀
    末条记录**（= 子会话的活跃链尖）——语义精确："子会话链上的东西全部早于那次换入"。
    删键会让读取侧按"没有边界"降级成信任保留区的压缩前 usage，正是 issue #247 要消灭
    的错口径。

    缺省是防御：``parent_uuid`` / ``unzip_last_uuid`` 万一是前缀外引用，宁可让它成为根
    节点（删键 = 缺席即默认），也不留跨 session 的引用。

    ``canonical_record`` 让**复制也走落盘规范形**：fork 直接复用源记录的原始
    dict（不经 ``TrackedList._to_record``），不过这一道，冗余字段（派生扁平字段 /
    null）就会被逐字节搬进子会话，越 fork 越多。

    只做**顶层浅拷贝**：重写的键都在顶层，而记录（含嵌套值）对读取方
    一律只读（``MessageLog`` 的记录契约：file 后端每次重新解析，memory
    后端直接交出内部结构，两边都没有就地改写记录的路径），深拷贝没有额外
    保护面。
    """
    clones = [canonical_record(record) for record in _readable_records(records)]
    uuid_map: dict[str, str] = {}
    for clone in clones:
        uuid = clone.get("uuid")
        if isinstance(uuid, str):
            uuid_map[uuid] = str(uuid4())
    # 前缀末条记录（= 子会话加载后的活跃链尖）：前缀外引用没有更精确的落点。
    # 末条记录缺 uuid（损坏日志）时退到前缀里**最后一条有 uuid 的记录**——宁可钉在
    # 次末条，也不删键：删键 = 「链上没有边界」→ 信任整链，正是 #247 消灭的错口径。
    prefix_tip_uuid: str | None = None
    for clone in reversed(clones):
        last_uuid = clone.get("uuid")
        if isinstance(last_uuid, str):
            prefix_tip_uuid = uuid_map.get(last_uuid)
            break
    for clone in clones:
        for key in ("uuid", "parent_uuid", "unzip_last_uuid"):
            value = clone.get(key)
            if not isinstance(value, str):
                continue
            mapped = uuid_map.get(value)
            if mapped is None:
                # 前缀外引用：**删键**而不是写 None（缺席即默认，与 None 对
                # 加载等价——记录重新成为根节点，且不把 null 带进子会话）。
                clone.pop(key, None)
            else:
                clone[key] = mapped
    # usage 边界是另一种策略（前缀外不是删键而是钉住），单独一段：
    for clone in clones:
        boundary = clone.get("usage_boundary_uuid")
        if not isinstance(boundary, str):
            continue
        pinned = uuid_map.get(boundary) or prefix_tip_uuid
        if pinned is None:  # 空前缀（不会发生）：删键 = 缺席
            clone.pop("usage_boundary_uuid", None)
        else:
            clone["usage_boundary_uuid"] = pinned
    return clones


def _record_media_ids(records: Iterable[dict]) -> list[str]:
    """raw 记录引用的媒体 id（去重、保持出现序；坏形态跳过）。

    记录契约归 ``MessageLog`` 管：这里只做防御性取值（media 不是数组、
    元素不是 dict、id 不是 str 一律跳过）——fork 复制是 best-effort 路径，
    不值得为一条坏记录炸掉整个 fork。
    """
    seen: dict[str, None] = {}
    for record in records:
        refs = record.get("media")
        if not isinstance(refs, list):
            continue
        for ref in refs:
            if isinstance(ref, dict) and isinstance(ref.get("id"), str):
                seen.setdefault(ref["id"], None)
    return list(seen)


def _copy_session_media(
    store: SessionStore, source_id: str, child_id: str, records: Iterable[dict]
) -> None:
    """fork：把子会话记录引用的媒体对象复制进子会话目录（自包含；best-effort）。

    复制源是**源会话目录**（经 ``read_media``）。失败只 WARN 不阻断 fork——
    代价是复制失败的那个对象在子会话里会降级为占位。判据是常规路径全部复制
    成功（probe 钉住）。
    """
    for media_id in _record_media_ids(records):
        try:
            data = store.read_media(source_id, media_id)
            if data is None:
                log.warning(
                    f"fork: media '{media_id[:8]}' referenced by session "
                    f"'{source_id}' not found in its media dir; "
                    f"child '{child_id}' will degrade it to a placeholder"
                )
                continue
            store.write_media(child_id, media_id, data)
        except Exception as e:  # noqa: BLE001 —— 复制失败不能阻断 fork
            log.warning(
                f"fork: copying media '{media_id[:8]}' from '{source_id}' to "
                f"'{child_id}' failed: {e}"
            )
