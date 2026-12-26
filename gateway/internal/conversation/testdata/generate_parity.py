"""Generate parity.json from the Python gateway implementation."""

import asyncio
import json
import os
from collections.abc import AsyncIterator
from dataclasses import asdict
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

from wing.chain import TrackedList
from wing.context.compaction import Compactor, PendingCompact, pick_cut
from wing.context.manager import ContextManager
from wing.event import EVENT_TYPES, FACT_EVENTS, wire_dump
from wing.event.query_response import BranchTargetInfo
from wing.schema import LLMResponse, LLMUsage, Message, Tool, ToolParam
from wing.session.fork import _fork_slice, _remap_record_uuids
from wing.session.session import Session

STAMP = "2026-01-02T03:04:05.123456"
MEDIA = {"id": "a" * 64, "mime": "image/png", "bytes": 421, "width": 31, "height": 82}
RESPONSE = "outside<summary> \n中 <read-files>kept</read-files> \n</summary><summary>ignored</summary>"
INSTRUCTION = " \n Keep 路径 <>& exactly.\n Preserve open decisions. \n"
ROWS = [
    {
        "role": "user",
        "uuid": "u",
        "content": "  原话\n</last-user-message>\n & 'quote'\t   ",
    },
    {"role": "event", "type": "turn_started", "uuid": "e0", "parent_uuid": "u"},
    {
        "role": "assistant",
        "uuid": "a",
        "parent_uuid": "e0",
        "content_blocks": [
            {"type": "thinking", "thinking": "思考\x00"},
            {"type": "thinking", "redacted": True, "signature": "opaque"},
            {"type": "text", "text": "first"},
            {
                "type": "tool_use",
                "id": "r",
                "name": "Read",
                "input": {"z": None, "path": "./α", "big": 9007199254740993, "f": 1.0},
            },
            {"type": "tool_use", "id": "w", "name": "Write", "input": {"path": "./β"}},
            {
                "type": "tool_use",
                "id": "x",
                "name": "Edit",
                "input": {},
                "input_error": "raw {",
            },
            {"type": "text", "text": " second"},
        ],
        "stop_reason": "tool_calls",
    },
    {
        "role": "tool",
        "uuid": "r",
        "parent_uuid": "a",
        "tool_call_id": "r",
        "tool_success": True,
        "content": "read",
        "media": [MEDIA],
    },
    {
        "role": "tool",
        "uuid": "w",
        "parent_uuid": "r",
        "tool_call_id": "w",
        "tool_success": True,
        "content": "wrote",
    },
    {
        "role": "tool",
        "uuid": "x",
        "parent_uuid": "w",
        "tool_call_id": "x",
        "tool_success": False,
        "content": "error",
    },
    {
        "role": "event",
        "type": "ask",
        "uuid": "e1",
        "parent_uuid": "x",
        "tool_call_id": "q",
        "questions": [{"question": "old"}],
    },
    {
        "role": "event",
        "type": "ask_settled",
        "uuid": "e2",
        "parent_uuid": "e1",
        "tool_call_id": "q",
        "questions": [{"question": "old", "extra": None}],
        "state": "answered",
        "answer": "yes",
    },
    {
        "role": "event",
        "type": "ask",
        "uuid": "e3",
        "parent_uuid": "e2",
        "tool_call_id": "q",
        "questions": [{"question": "new"}],
    },
    {
        "role": "assistant",
        "uuid": "m",
        "parent_uuid": "e3",
        "content_blocks": [{"type": "text", "text": "done"}],
        "usage": {"prompt_tokens": 600, "model": "probe-model"},
        "workspace": "/synthetic/workspace",
    },
    {
        "role": "event",
        "type": "turn_result",
        "uuid": "e4",
        "parent_uuid": "m",
        "duration_ms": 234,
        "result": "live only",
    },
    {
        "role": "user",
        "uuid": "p",
        "parent_uuid": "e4",
        "content": "",
        "media": [MEDIA],
        "origin_session_id": "sender",
        "sender": "agent",
        "workspace": "/synthetic/workspace",
    },
]
for row in ROWS:
    row["ts"] = STAMP
    if row["role"] == "event":
        row.update(created_at=STAMP, request_id="trace", session_id="session")


class FakeProvider:
    async def generate(
        self,
        messages: list[Message],
        model: str,
        *,
        tools: list[Tool] | None,
        stream: bool,
        options: object,
    ) -> AsyncIterator[LLMResponse]:
        assert model == "model" and not stream and options is None
        self.messages = messages
        yield LLMResponse(
            content=RESPONSE, usage=LLMUsage(prompt_tokens=600, completion_tokens=18)
        )


def restore(rows: list[dict[str, object]]) -> TrackedList:
    return TrackedList.load(
        SimpleNamespace(
            iter_all=lambda: iter(rows),
            read_aux=lambda _: None,
            append=lambda _: None,
            delete_aux=lambda _: None,
        ),
        Message,
    )


def main() -> dict[str, object]:
    with TemporaryDirectory() as workspace:
        old_dir = Path.cwd()
        try:
            os.chdir(workspace)
            files = {
                "rules/z.md": "z\r\nline\r",
                "rules/a.md": "a <>& 中文\n",
                "skills/one/SKILL.md": '---\r\nname: same\r\ndescription: "First <>&"\r\n---\r\n',
                "skills/two/nested/SKILL.md": "---\nname: 测试\ndescription: |\n  two\n  lines\n---\n",
                "skills/z-duplicate/SKILL.md": "---\nname: same\ndescription: duplicate\n---\n",
                "skills/.hidden/SKILL.md": "---\nname: hidden\ndescription: not loaded\n---\n",
                "skills/broken/SKILL.md": "---\nname: broken\n---\n",
            }
            for name, text in files.items():
                path = Path(name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(text.encode())
            patterns = {
                "rules_patterns": ["rules/*.md", "rules/a.md"],
                "skills_patterns": ["skills/**/SKILL.md"],
            }
            chain = restore(ROWS)
            cm = ContextManager(
                "session", chain, "base <>&", Compactor(1000, 400), **patterns
            )
            cm.append_system_prompt = "  saved \n"
            cm.append_to_system_prompt("\x1c appended\r\n text \x1f")
            system = cm.system_prompt
            cache = [asdict(part) for part in cm.cache_system_parts()]
            for part in cache:
                if part["src"]:
                    del part["src"]["mtime"]
            replay = Session.serialize_messages(SimpleNamespace(_messages=chain))
            facts = [wire_dump(event) for event in cm.get_active_events({"q"})]
            window = cm.get_context_window()
            stats = cm.get_context_stats()
            anchor = cm._usage_anchor()
            cut = pick_cut(window, measured_end=anchor[0])
            provider = FakeProvider()
            compact = asyncio.run(
                cm.compactor.do_compact(
                    [system, *window], "model", provider, instruction=INSTRUCTION
                )
            )
            manual_request = [
                message.dump_for_history() for message in provider.messages
            ]
            pending_result = asyncio.run(
                cm.compactor.do_compact([system, *window[:cut]], "model", provider)
            )
            pending = PendingCompact(
                pending_result.content,
                window[0].uuid,
                window[cut - 1].uuid,
                compact.usage,
                STAMP,
            )
            fork_prefix, fork_draft = _fork_slice(iter(ROWS), "m")
            with patch(
                "wing.session.fork.uuid4",
                side_effect=(f"fork-{i}" for i in range(len(fork_prefix))),
            ):
                fork = _remap_record_uuids(fork_prefix)
            fork_current_prefix, _ = _fork_slice(iter(ROWS), "current")
            with patch(
                "wing.session.fork.uuid4",
                side_effect=(f"full-{i}" for i in range(len(fork_current_prefix))),
            ):
                fork_current = _remap_record_uuids(fork_current_prefix)
            with patch("wing.context.manager.uuid.uuid4", return_value="rewind-id"):
                rewind_context = ContextManager("session", restore(ROWS), "", None)
                draft = rewind_context.rewind("p")
                rewind = rewind_context.get_context_window()[-1].dump_for_history()
                rewind["ts"] = STAMP
            tail_context = ContextManager("session", restore(ROWS), "", None)
            tail_context._pending_compact_result = pending
            with patch(
                "wing.context.manager.uuid.uuid4",
                side_effect=(f"auto-{i}" for i in range(4)),
            ):
                tail_context._apply_pending_compact(
                    window,
                    cut - 1,
                    next_message=Message(role="user", content="new input", ts=STAMP),
                )
            applied = [
                message.dump_for_history()
                for message in tail_context.get_context_window()
            ]
            applied[0]["ts"] = STAMP
            old = Tool(
                name="Remove",
                namespace="z-client",
                description="old",
                params=[],
                function=lambda: None,
            )
            new = Tool(
                name="internal",
                namespace="a-client",
                llm_name="New",
                description="新 <>&\u2028",
                params=[
                    ToolParam(name="z", type="boolean", default=False),
                    ToolParam(name="a", type="number", default=1.0),
                    ToolParam(
                        name="messages",
                        type="array",
                        items={"type": "object", "x": None},
                    ),
                ],
                function=lambda: None,
            )
            cm.on_tools_changed([old])
            cm.on_tools_changed([new])
            with patch("wing.chain.datetime") as clock:
                clock.now.return_value = datetime.fromisoformat(STAMP)
                canonical = [TrackedList._to_record(node) for node in restore(ROWS)]
            return {
                "rows": ROWS,
                "canonical": canonical,
                "replay": replay,
                "facts": facts,
                "branches": [
                    BranchTargetInfo(**target).model_dump()
                    for target in rewind_context.get_branch_targets()
                ],
                "stats": stats,
                "window_tokens": [message.estimate_tokens() for message in window],
                "anchor": anchor,
                "resource_files": files,
                "resource_patterns": patterns,
                "system": system.content,
                "system_cache": cache,
                "append": cm.append_system_prompt,
                "instruction": INSTRUCTION,
                "response": RESPONSE,
                "compact": compact.content,
                "request": manual_request,
                "pending": pending.__dict__ | {"usage": pending.usage.model_dump()},
                "applied": applied,
                "fork": fork,
                "fork_draft": fork_draft,
                "fork_current": fork_current,
                "rewind": rewind,
                "rewind_draft": draft,
                "tool_old": old.to_openai(),
                "tool_new": new.to_openai(),
                "reminder": cm.get_context_window()[-1].content,
                "resources_info": cm.get_skills_info(),
                "event_policy": {
                    name: {"persist": cls.persist, "replay": name in FACT_EVENTS}
                    for name, cls in sorted(EVENT_TYPES.items())
                },
            }
        finally:
            os.chdir(old_dir)


if __name__ == "__main__":
    print(
        json.dumps(
            main(), ensure_ascii=False, indent=2, default=lambda model: model.model_dump(mode="json")
        )
    )
