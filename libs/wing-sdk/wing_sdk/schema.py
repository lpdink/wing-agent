"""轻量 schema 模型——不依赖 wing-gateway。"""

from __future__ import annotations

import base64
from dataclasses import dataclass, field
from typing import Any


@dataclass
class ToolParam:
    """工具参数规格（镜像核心 wing.schema.ToolParam）。"""

    name: str
    type: str = "string"  # string|integer|number|boolean|array|object
    description: str = ""
    default: Any = None
    required: bool | None = None
    items: str | None = None  # 数组元素类型

    def to_dict(self) -> dict:
        d: dict[str, Any] = {"name": self.name, "type": self.type}
        if self.description:
            d["description"] = self.description
        if self.default is not None:
            d["default"] = self.default
        if self.required is not None:
            d["required"] = self.required
        if self.items:
            d["items"] = self.items
        return d


@dataclass
class RemoteToolSpec:
    """远程工具规格（注册时用）。"""

    name: str
    description: str = ""
    llm_name: str | None = None
    params: list[ToolParam] = field(default_factory=list)
    input_schema: dict[str, Any] | None = None

    def to_dict(self) -> dict:
        d: dict[str, Any] = {"name": self.name}
        if self.description:
            d["description"] = self.description
        if self.llm_name:
            d["llm_name"] = self.llm_name
        if self.params:
            d["params"] = [p.to_dict() for p in self.params]
        if self.input_schema is not None:
            d["input_schema"] = self.input_schema
        return d


@dataclass(frozen=True)
class ToolImage:
    """Raw image bytes to be validated and stored by the gateway."""

    mime: str
    data: bytes

    def to_dict(self) -> dict[str, str]:
        return {"mime": self.mime, "data": base64.b64encode(self.data).decode("ascii")}


@dataclass
class ToolOutput:
    """A tool reply can contain images even when execution failed."""

    result: str = ""
    media: list[ToolImage] = field(default_factory=list)
    is_error: bool = False
