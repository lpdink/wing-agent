"""有来源、可替换的会话级系统提示词片段。"""

from __future__ import annotations

from pydantic import BaseModel, ConfigDict, field_validator


MAX_FRAGMENT_BYTES = 64 * 1024
MAX_FRAGMENT_TOTAL_BYTES = 256 * 1024
MAX_FRAGMENT_COUNT = 4096
MAX_FRAGMENT_NAME_BYTES = 1024


class SystemPromptFragmentError(ValueError):
    """片段输入不满足会话提示词契约。"""


class SystemPromptFragmentBudgetError(SystemPromptFragmentError):
    """片段会超出单片段或总量预算。"""


class HookApiMigrationError(SystemPromptFragmentError):
    """Hook 仍在使用已移除的无来源追加 API。"""

    error_code = "hook_api_migration"


class SystemPromptFragment(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid")

    source: str
    key: str
    content: str

    @field_validator("source", "key")
    @classmethod
    def _require_name(cls, value: str) -> str:
        if not value.strip():
            raise SystemPromptFragmentError("fragment source and key must be non-empty")
        try:
            value.encode("utf-8")
        except UnicodeEncodeError as exc:
            raise SystemPromptFragmentError(
                "fragment source and key must be valid UTF-8"
            ) from exc
        return value

    @field_validator("content")
    @classmethod
    def _require_utf8(cls, value: str) -> str:
        try:
            value.encode("utf-8")
        except UnicodeEncodeError as exc:
            raise SystemPromptFragmentError(
                "fragment content is not valid UTF-8"
            ) from exc
        return value

    @classmethod
    def create(cls, source: str, key: str, content: str) -> "SystemPromptFragment":
        if not isinstance(source, str) or not source.strip():
            raise SystemPromptFragmentError(
                "fragment source must be a non-empty string"
            )
        if not isinstance(key, str) or not key.strip():
            raise SystemPromptFragmentError("fragment key must be a non-empty string")
        try:
            source.encode("utf-8")
            key.encode("utf-8")
        except UnicodeEncodeError as exc:
            raise SystemPromptFragmentError(
                "fragment source and key must be valid UTF-8"
            ) from exc
        if (
            len(source.encode("utf-8")) > MAX_FRAGMENT_NAME_BYTES
            or len(key.encode("utf-8")) > MAX_FRAGMENT_NAME_BYTES
        ):
            raise SystemPromptFragmentError(
                f"fragment source and key must be at most {MAX_FRAGMENT_NAME_BYTES} bytes"
            )
        if not isinstance(content, str):
            raise SystemPromptFragmentError("fragment content must be a string")
        try:
            content.encode("utf-8")
        except UnicodeEncodeError as exc:
            raise SystemPromptFragmentError(
                "fragment content is not valid UTF-8"
            ) from exc
        return cls.model_construct(source=source, key=key, content=content)

    @property
    def identity(self) -> tuple[str, str]:
        return self.source, self.key

    @property
    def bytes(self) -> int:
        return len(self.content.encode("utf-8"))

    def as_dict(self) -> dict[str, str]:
        return self.model_dump()

    @classmethod
    def from_dict(cls, value: object) -> "SystemPromptFragment":
        if not isinstance(value, dict) or set(value) != {"source", "key", "content"}:
            raise SystemPromptFragmentError(
                "system_prompt_fragments entries must contain only source, key, content"
            )
        return cls.create(value["source"], value["key"], value["content"])


def fragment_total_bytes(fragments: list[SystemPromptFragment]) -> int:
    return sum(fragment.bytes for fragment in fragments)


def validate_fragment_budget(
    fragments: list[SystemPromptFragment], *, changed: SystemPromptFragment
) -> None:
    if len(fragments) > MAX_FRAGMENT_COUNT:
        raise SystemPromptFragmentBudgetError(
            f"system prompt fragments exceed the {MAX_FRAGMENT_COUNT}-item limit"
        )
    if changed.bytes > MAX_FRAGMENT_BYTES:
        raise SystemPromptFragmentBudgetError(
            f"fragment {changed.source}/{changed.key} is {changed.bytes} bytes, "
            f"exceeding the {MAX_FRAGMENT_BYTES}-byte limit"
        )
    total = fragment_total_bytes(fragments)
    if total > MAX_FRAGMENT_TOTAL_BYTES:
        raise SystemPromptFragmentBudgetError(
            f"fragment {changed.source}/{changed.key} would use {total} bytes, "
            f"exceeding the {MAX_FRAGMENT_TOTAL_BYTES}-byte total limit"
        )
