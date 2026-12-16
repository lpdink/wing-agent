# wing/gateway/frames.py — wire 帧切分（软上限切分 / 硬上限契约）

"""Wire 帧切分——保证任何出网帧都不超过客户端单帧上限。

背景：客户端（tokio-tungstenite）单帧上限是 **16 MiB** 默认值，超过即读任务
死亡（`Message too long: 22151988 > 16777216`）。PR #68 之后 `sync_session`
载荷可以远超它（2026-09-13 实测 22,151,988 B），因此上界必须由**发送方**保证：
超过软上限（8 MiB）的载荷在唯一 wire 出口按 UTF-8 边界切分为 N 帧，每帧携带
最小信封（`type == "_chunk"`）；接收方在低层合并还原，应用层零感知。

本模块是纯逻辑（无 I/O、不依赖事件类型），便于边界单测：

- `build_frames(payload, of_type) -> list[Frame]`：载荷 → 帧列表。
- `Frame.size` 是**精确**的 UTF-8 字节数（构造期算好，发送侧不再重复 encode）。

不变量（由本模块保证）：

1. 每帧 ≤ `SOFT_LIMIT_BYTES`（含信封与 JSON 转义开销，极小测试预算走末轮兜底）；
2. 所有帧 `data` 顺序拼接后与原始载荷逐字节相等；
3. 切点落在 UTF-8 字符边界；
4. 每帧尽量接近软上限（帧数最小化）；
5. `HARD_LIMIT_BYTES` 是发送侧的最终契约（安全网，正常路径永不触发）。
"""

from __future__ import annotations

import itertools
import json
import re
from collections.abc import Callable
from dataclasses import dataclass

# 软上限：载荷超过它即切分（切分后每帧 ≤ 它）。硬编码——与客户端上限的
# 比例关系是契约（留一倍余量吸收信封与转义开销），不是可调策略。
SOFT_LIMIT_BYTES = 8 * 1024 * 1024

# 硬上限：任何出网帧不得超过它。数值 MUST 等于客户端 tungstenite 默认
# `max_frame_size`（16 MiB）——超过它客户端读任务会直接死亡。
HARD_LIMIT_BYTES = 16 * 1024 * 1024

# 分片信封的 `type`。以 `_` 开头为传输层保留命名（应用事件不得使用）。
CHUNK_EVENT_TYPE = "_chunk"

# 控制字符检测：`json.dumps` 的输出里它们必然是转义形态，因此常态下走快路径
# 的转义计数（`"` / `\`）。真出现裸控制字符时退回逐片精确测量（慢但正确）。
_CONTROL_RE = re.compile(rb"[\x00-\x1f]")

_chunk_ids = itertools.count(1)


@dataclass(frozen=True, slots=True)
class Frame:
    """一个待发送的文本帧 + 精确 UTF-8 字节数。"""

    text: str
    size: int


def _align_back(raw: str | bytes, end: int, start: int) -> int:
    """把字节下标 `end` 回退到 UTF-8 字符边界（不越过 `start`）。"""
    if isinstance(raw, bytes):
        while start < end < len(raw) and (raw[end] & 0xC0) == 0x80:
            end -= 1
    return end


def _next_boundary(raw: str | bytes, start: int) -> int:
    """`start` 之后最近的下一个 UTF-8 字符边界（至少前进一个完整字符）。"""
    end = start + 1
    if isinstance(raw, bytes):
        while end < len(raw) and (raw[end] & 0xC0) == 0x80:
            end += 1
    return end


def _fast_measure(raw: bytes) -> Callable[[int, int], int]:
    """按 UTF-8 字节区间计量 JSON 转义后的正文，裸控制字符走精确测量。"""
    if _CONTROL_RE.search(raw) is None:

        def measure(start: int, end: int) -> int:
            return (
                (end - start)
                + raw.count(b'"', start, end)
                + raw.count(b"\\", start, end)
            )

        return measure

    def exact_measure(start: int, end: int) -> int:
        piece = raw[start:end].decode("utf-8")
        # 去掉 json.dumps 加的首尾引号：与快路径同口径（只数转义后的内容字节）。
        return len(json.dumps(piece, ensure_ascii=False).encode("utf-8")) - 2

    return exact_measure


def _split_raw(
    raw: str | bytes, budget: int, measure: Callable[[int, int], int]
) -> list[tuple[int, int, int]]:
    """按转义后预算切分，返回 UTF-8 字节区间 `(start, end)` 和转义后长度。

    切点左闭右开。`str` 只接受可打印 ASCII，字符下标即字节下标。

    每片都尽量吃满预算：先按字节预算取候选，转义膨胀时按「当前片的转义密度」
    等比收缩（`span * budget / used`——对 `"` / `\\` 这类等密度膨胀一步收敛）。
    """
    cuts: list[tuple[int, int, int]] = []
    start = 0
    total = len(raw)
    while start < total:
        end = _align_back(raw, min(start + budget, total), start)
        while end > start:
            used = measure(start, end)
            if used <= budget:
                break
            span = end - start
            # 允许收缩到 start，让装不下的单字符进入兜底。
            end = _align_back(raw, start + span * budget // used, start)
        else:  # 预算小到装不下一个字符，仍前进一个完整字符。
            end = _next_boundary(raw, start)
            used = measure(start, end)
        cuts.append((start, end, used))
        start = end
    return cuts


# 帧的固定收尾开销：`data` 值两侧的引号 + 信封的收尾 `}`（都是 ASCII）。
_FRAME_TAIL = 3


def _head(chunk_id: str, of_type: str, count: int, index: int) -> str:
    """信封除 `data` 值本身以外的部分（纯 ASCII——`len()` 即字节数）。

    注意 `data` 值两侧的引号与收尾 `}` 不在其中，它们计入 `_FRAME_TAIL`。
    """
    return (
        f'{{"type":"{CHUNK_EVENT_TYPE}"'
        f',"id":{json.dumps(chunk_id)}'
        f',"index":{index}'
        f',"count":{count}'
        f',"of_type":{json.dumps(of_type)}'
        f',"data":'
    )


def _frame(
    chunk_id: str,
    of_type: str,
    count: int,
    index: int,
    piece: str | bytes,
    escaped_len: int,
) -> Frame:
    """把一段原始载荷包成信封帧（`size` 精确到字节）。

    ``escaped_len`` 是这段载荷 JSON 转义后的字节数（不含引号），由切分时用的
    ``measure`` 给出——因此这里不必再整片 ``encode`` 一遍（大载荷下那是一份多余的
    memcpy）。``text`` 与 ``size`` 的关系仍是 ``len(text.encode())``。
    """
    head = _head(chunk_id, of_type, count, index)
    text = piece.decode("utf-8") if isinstance(piece, bytes) else piece
    # 切分时的精确计量同时决定 Frame.size 和是否需要转义。
    # 转义只会增加字节数，len(piece) 对 bytes 和可打印 ASCII 都是原始字节数。
    if escaped_len == len(piece):
        framed = "".join((head, '"', text, '"}'))
    else:
        framed = "".join((head, json.dumps(text, ensure_ascii=False), "}"))
    return Frame(text=framed, size=len(head) + escaped_len + _FRAME_TAIL)


def build_frames(payload: str, of_type: str) -> list[Frame]:
    """按软上限切分事件，极小测试预算可能返回超过软上限的末轮分片。

    小载荷（绝大多数事件）原样返回单帧——快路径不 encode、不切分，零额外开销。
    """
    length = len(payload)
    if length <= SOFT_LIMIT_BYTES and payload.isascii():
        return [Frame(text=payload, size=length)]

    raw: str | bytes
    if length > SOFT_LIMIT_BYTES and payload.isascii() and payload.isprintable():
        raw = ascii_text = payload

        def measure_ascii(start: int, end: int) -> int:
            return (
                (end - start)
                + ascii_text.count('"', start, end)
                + ascii_text.count("\\", start, end)
            )

        measure = measure_ascii
    else:
        raw = payload.encode("utf-8")
        if len(raw) <= SOFT_LIMIT_BYTES:
            return [Frame(text=payload, size=len(raw))]
        measure = _fast_measure(raw)

    chunk_id = str(next(_chunk_ids))
    count_hint = len(raw) // SOFT_LIMIT_BYTES + 2

    def overhead(count: int) -> int:
        return len(_head(chunk_id, of_type, count, count - 1)) + _FRAME_TAIL

    reserve = overhead(count_hint)
    for _ in range(4):
        cuts = _split_raw(raw, max(SOFT_LIMIT_BYTES - reserve, 2), measure)
        count = len(cuts)
        # 转义膨胀可能让真实 count 的位宽超过估值，必须缩小预算重切。
        worst = overhead(count)
        fixed = worst - len(str(count - 1))
        if worst <= reserve and all(
            fixed + len(str(index)) + escaped_len <= SOFT_LIMIT_BYTES
            for index, (_, _, escaped_len) in enumerate(cuts)
        ):
            break
        reserve = worst

    # 极小预算可能装不下一个字符。保留末轮切点，硬上限由发送侧兜底。
    return [
        _frame(chunk_id, of_type, count, index, raw[start:end], escaped_len)
        for index, (start, end, escaped_len) in enumerate(cuts)
    ]
