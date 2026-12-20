import json
from pathlib import Path
from typing import cast

import pytest

from _support import default_compactor, make_cm
from wing.context import (
    ContextManager,
    HookApiMigrationError,
    SystemPromptFragment,
    SystemPromptFragmentBudgetError,
    SystemPromptFragmentError,
)
from wing.store import FileSessionStore, MemorySessionStore, SessionMetadata
from wing.store.prompt_migration import MetadataMigrationError, migrate_metadata


@pytest.fixture
def context_manager(tmp_path: Path) -> ContextManager:
    return make_cm(tmp_path, session_id="fragment-test", compactor=default_compactor())


class TestPromptFragments:
    def test_set_replace_remove_and_priority(
        self, context_manager: ContextManager
    ) -> None:
        context_manager.set_system_prompt_fragment("hook", "runtime", "one")
        context_manager.set_system_prompt_fragment(
            "agent_override", "explicit", "explicit"
        )
        context_manager.set_system_prompt_fragment("hook", "cwd", "cwd")
        context_manager.set_system_prompt_fragment("hook", "runtime", "updated")

        assert [
            (item.source, item.key) for item in context_manager.system_prompt_fragments
        ] == [
            ("agent_override", "explicit"),
            ("hook", "runtime"),
            ("hook", "cwd"),
        ]
        assert context_manager.append_system_prompt == "explicit\nupdated\ncwd"

        context_manager.remove_system_prompt_fragment("hook", "runtime")
        assert context_manager.append_system_prompt == "explicit\ncwd"

    def test_empty_content_removes_without_empty_fragment(
        self, context_manager: ContextManager
    ) -> None:
        context_manager.set_system_prompt_fragment("hook", "key", "value")
        context_manager.set_system_prompt_fragment("hook", "key", "  ")
        assert context_manager.system_prompt_fragments == []

    def test_non_string_and_duplicate_restore_are_rejected(
        self, context_manager: ContextManager
    ) -> None:
        with pytest.raises(ValueError, match="content"):
            context_manager.set_system_prompt_fragment("hook", "key", cast(str, 1))
        fragment = SystemPromptFragment.create("hook", "key", "value")
        with pytest.raises(ValueError, match="duplicate"):
            context_manager.restore_system_prompt_fragments([fragment, fragment])

    def test_total_budget_failure_is_atomic(
        self, context_manager: ContextManager
    ) -> None:
        for key, value in (
            ("first", "x"),
            ("second", "y"),
            ("third", "z"),
            ("fourth", "w"),
        ):
            context_manager.set_system_prompt_fragment("hook", key, value * (64 * 1024))
        before = context_manager.system_prompt_fragments
        with pytest.raises(SystemPromptFragmentBudgetError):
            context_manager.set_system_prompt_fragment("hook", "fifth", "q")
        assert context_manager.system_prompt_fragments == before

    def test_budget_failure_is_atomic(self, context_manager: ContextManager) -> None:
        context_manager.set_system_prompt_fragment("hook", "key", "stable")
        before = context_manager.system_prompt_fragments
        with pytest.raises(SystemPromptFragmentBudgetError):
            context_manager.set_system_prompt_fragment(
                "hook", "large", "x" * (64 * 1024 + 1)
            )
        assert context_manager.system_prompt_fragments == before

    def test_old_append_api_is_visible(self, context_manager: ContextManager) -> None:
        with pytest.raises(HookApiMigrationError, match="hook_api_migration"):
            context_manager.append_to_system_prompt("old")

    @pytest.mark.parametrize(
        "source, key, content",
        [("", "key", "value"), ("source", "", "value"), ("source", "key", "\ud800")],
    )
    def test_invalid_fragment_names_and_content_are_rejected(
        self,
        context_manager: ContextManager,
        source: str,
        key: str,
        content: str,
    ) -> None:
        with pytest.raises(SystemPromptFragmentError):
            context_manager.set_system_prompt_fragment(source, key, content)
        assert context_manager.system_prompt_fragments == []

    def test_create_rejects_non_utf8_source_and_key(self) -> None:
        with pytest.raises(SystemPromptFragmentError, match="valid UTF-8"):
            SystemPromptFragment.create("hook\ud800", "key", "value")
        with pytest.raises(SystemPromptFragmentError, match="valid UTF-8"):
            SystemPromptFragment.create("hook", "key\ud800", "value")

    def test_pydantic_validators_reject_bad_values(self) -> None:
        with pytest.raises(ValueError, match="non-empty"):
            SystemPromptFragment.model_validate(
                {"source": "", "key": "key", "content": "value"}
            )
        with pytest.raises(ValueError, match="UTF-8"):
            SystemPromptFragment.model_validate(
                {"source": "hook", "key": "key", "content": "\ud800"}
            )
        with pytest.raises(ValueError, match="string"):
            SystemPromptFragment.model_validate(
                {"source": "hook", "key": "key", "content": 1}
            )

    def test_fragment_shape_rejects_unknown_fields(self) -> None:
        with pytest.raises(SystemPromptFragmentError):
            SystemPromptFragment.from_dict(
                {"source": "hook", "key": "key", "content": "value", "extra": "x"}
            )

    def test_file_store_discards_only_its_claim(self, tmp_path: Path) -> None:
        store = FileSessionStore(tmp_path)
        assert store.claim_session_id("temporary") == "temporary"
        store.discard_uncreated_session("temporary")
        assert not (tmp_path / "temporary").exists()
        (tmp_path / "existing").mkdir()
        (tmp_path / "existing" / "history.jsonl").write_text("kept", encoding="utf-8")
        store.discard_uncreated_session("existing")
        assert (tmp_path / "existing").exists()

    def test_memory_store_discards_only_its_claim(self) -> None:
        store = MemorySessionStore()
        store.save_metadata("existing", SessionMetadata(session_name="kept"))
        store.discard_uncreated_session("existing")
        assert store.exists("existing")
        store.claim_session_id("temporary")
        store.open_log("temporary")
        store.discard_uncreated_session("temporary")
        assert not store.exists("temporary")

    def test_metadata_rejects_duplicate_and_oversized_fragments(self) -> None:
        duplicate = SystemPromptFragment.create("hook", "key", "value")
        with pytest.raises(ValueError, match="duplicate"):
            SessionMetadata(system_prompt_fragments=[duplicate, duplicate])
        with pytest.raises(ValueError, match="exceeds"):
            SessionMetadata(
                system_prompt_fragments=[
                    SystemPromptFragment.create("hook", "large", "x" * (64 * 1024 + 1))
                ]
            )


class TestPromptMetadataMigration:
    def test_live_and_archive_migrate_once(self, tmp_path: Path) -> None:
        for relative in (
            Path("live") / "metadata.json",
            Path(".archive") / "cold" / "metadata.json",
        ):
            path = tmp_path / relative
            path.parent.mkdir(parents=True)
            path.write_text(
                json.dumps(
                    {"append_system_prompt": "legacy\ntext", "workspace": "/tmp"}
                ),
                encoding="utf-8",
            )

        assert migrate_metadata(tmp_path) == 2
        assert migrate_metadata(tmp_path) == 0
        migrated = json.loads((tmp_path / "live" / "metadata.json").read_text())
        assert migrated["system_prompt_fragments"] == [
            {"source": "migration", "key": "legacy_append", "content": "legacy\ntext"}
        ]
        assert migrated["prompt_fragments_legacy_frozen"] is True

    @pytest.mark.parametrize(
        "metadata",
        [
            {"append_system_prompt": "x", "system_prompt_fragments": []},
            {"append_system_prompt": 1},
            [],
            {"system_prompt_fragments": "bad"},
            {"system_prompt_fragments": [{"source": "hook"}]},
            {
                "system_prompt_fragments": [
                    {"source": "hook", "key": "k", "content": "x"},
                    {"source": "hook", "key": "k", "content": "y"},
                ]
            },
            {"system_prompt_fragments": [], "prompt_fragments_legacy_frozen": "yes"},
        ],
    )
    def test_invalid_metadata_stops_with_path(
        self, tmp_path: Path, metadata: object
    ) -> None:
        path = tmp_path / "bad" / "metadata.json"
        path.parent.mkdir()
        path.write_text(json.dumps(metadata), encoding="utf-8")
        with pytest.raises(MetadataMigrationError, match="bad/metadata.json"):
            migrate_metadata(tmp_path)

    def test_oversized_legacy_metadata_stops_with_path(self, tmp_path: Path) -> None:
        path = tmp_path / "large" / "metadata.json"
        path.parent.mkdir()
        path.write_text(
            json.dumps({"append_system_prompt": "x" * (64 * 1024 + 1)}),
            encoding="utf-8",
        )
        with pytest.raises(MetadataMigrationError, match="large/metadata.json"):
            migrate_metadata(tmp_path)

    def test_metadata_without_prompt_field_is_untouched(self, tmp_path: Path) -> None:
        path = tmp_path / "plain" / "metadata.json"
        path.parent.mkdir()
        path.write_text(json.dumps({"workspace": "/tmp"}), encoding="utf-8")
        before = path.read_bytes()
        assert migrate_metadata(tmp_path) == 0
        assert path.read_bytes() == before

    def test_invalid_fragment_read_keeps_other_metadata(self, tmp_path: Path) -> None:
        path = tmp_path / "session" / "metadata.json"
        path.parent.mkdir()
        path.write_text(
            json.dumps(
                {
                    "session_name": "kept",
                    "system_prompt_fragments": [{"source": "hook"}],
                }
            ),
            encoding="utf-8",
        )
        loaded = FileSessionStore(tmp_path).load_metadata("session")
        assert loaded is not None
        assert loaded.session_name == "kept"
        assert loaded.system_prompt_fragments == []

    def test_corrupt_file_stops_before_any_replacement(self, tmp_path: Path) -> None:
        good = tmp_path / "good" / "metadata.json"
        bad = tmp_path / "bad" / "metadata.json"
        good.parent.mkdir()
        bad.parent.mkdir()
        good.write_text(
            json.dumps({"append_system_prompt": "legacy"}), encoding="utf-8"
        )
        bad.write_text("{broken", encoding="utf-8")
        original = good.read_bytes()

        with pytest.raises(MetadataMigrationError, match="bad/metadata.json"):
            migrate_metadata(tmp_path)
        assert good.read_bytes() == original
