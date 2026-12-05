"""瞬态事件黑名单的完备性门禁。

`libs/wing-probe/wing_probe/history/invariants.py` 的 `TRANSIENT_EVENT_TYPES` 自称
「产品中 `persist=False` 的全部事件类型」——它是 probe 判「瞬态记录不得落盘」的黑名单。
那份清单是**手抄**的，产品侧新增一个 `persist=False` 事件时没有任何东西会提醒它跟上。

本测试把这条抄写变成对账：`wing.event.EVENT_TYPES` 里 `persist=False` 的全集必须全在
probe 的黑名单里（漏登记 → 红），反过来黑名单里也不许留已经没有的事件类型（存量 → 红）。

落点是 `libs/core/tests/` 而不是 probe 侧：`wing_probe/guard.py` 的 import 门禁扫描根是
整个 `libs/wing-probe/`（含 `tests/`），probe 的测试不能 import `wing`。因此 probe 一侧的
常量用 AST 抽取（不 import probe，也不执行它的其余代码）。
"""

from __future__ import annotations

import ast
from pathlib import Path
from typing import Any

import pytest
from _support import REPO_ROOT

from wing.event import EVENT_TYPES

INVARIANTS = (
    REPO_ROOT / "libs" / "wing-probe" / "wing_probe" / "history" / "invariants.py"
)
EXTRACTED_CONSTANTS = ("DELTA_EVENT_TYPES", "TRANSIENT_EVENT_TYPES")


def module_constants(path: Path, names: tuple[str, ...]) -> dict[str, Any]:
    """抽取模块级常量赋值并求值（保持文件内的声明顺序，只带需要的名字）。

    只接收 `NAME = <表达式>` / `NAME: T = <表达式>` 两种形态的顶层赋值；表达式的求值
    环境只有内建名字（`frozenset({...})` / `A | B` 这类字面量组合），被抽的常量本身
    也不该依赖别的导入。
    """
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    picked: list[ast.stmt] = []
    for node in tree.body:
        targets: list[ast.expr]
        if isinstance(node, ast.Assign):
            targets = list(node.targets)
            value: ast.expr | None = node.value
        elif isinstance(node, ast.AnnAssign):
            targets = [node.target]
            value = node.value
        else:
            continue
        if value is None:
            continue
        if any(isinstance(t, ast.Name) and t.id in names for t in targets):
            picked.append(
                ast.copy_location(ast.Assign(targets=targets, value=value), node)
            )
    namespace: dict[str, Any] = {}
    module = ast.fix_missing_locations(ast.Module(body=picked, type_ignores=[]))
    try:
        exec(compile(module, str(path), "exec"), namespace)
    except NameError as exc:
        pytest.fail(
            f"{path} 里被抽取的常量依赖了不在抽取范围内的名字（{exc}）："
            "常量顺序 / 定义位置变了，改这个抽取器"
        )
    missing = [name for name in names if name not in namespace]
    assert not missing, f"{path} 里找不到这些模块级常量：{missing}"
    return {name: namespace[name] for name in names}


def transient_event_types() -> frozenset[str]:
    return frozenset(
        module_constants(INVARIANTS, EXTRACTED_CONSTANTS)["TRANSIENT_EVENT_TYPES"]
    )


def transient_product_event_types() -> set[str]:
    """产品里 `persist=False`（落盘后读不回来、下一轮就没了）的事件类型。"""
    return {name for name, cls in EVENT_TYPES.items() if not cls.persist}


def test_probe_blacklist_covers_every_transient_event() -> None:
    if not INVARIANTS.is_file():
        pytest.skip("probe package absent")
    missing = sorted(transient_product_event_types() - transient_event_types())
    assert not missing, (
        "probe 的 TRANSIENT_EVENT_TYPES 漏登记了产品里 persist=False 的事件类型"
        f"（{INVARIANTS.relative_to(REPO_ROOT)}）：\n" + "\n".join(missing)
    )


def test_probe_blacklist_has_no_stale_names() -> None:
    if not INVARIANTS.is_file():
        pytest.skip("probe package absent")
    stale = sorted(transient_event_types() - set(EVENT_TYPES))
    assert not stale, (
        "probe 的 TRANSIENT_EVENT_TYPES 登记了产品里已经没有的事件类型"
        f"（{INVARIANTS.relative_to(REPO_ROOT)}）：\n" + "\n".join(stale)
    )


def test_extraction_matches_the_literal_in_the_source() -> None:
    """抽取面自证：真的从源码里读到了那份清单（而不是读到一个空集）。"""
    if not INVARIANTS.is_file():
        pytest.skip("probe package absent")
    constants = module_constants(INVARIANTS, EXTRACTED_CONSTANTS)
    delta = frozenset(constants["DELTA_EVENT_TYPES"])
    transient = frozenset(constants["TRANSIENT_EVENT_TYPES"])
    assert {"text", "reasoning", "tool_call_stream"} == delta
    assert delta <= transient
    assert len(transient) > len(delta)
