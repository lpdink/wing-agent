"""Archived model bindings follow configuration changes without rewriting snapshots."""

from __future__ import annotations

import gzip
import json

import pytest
import yaml

from wing_probe import Probe, Turn

DEFAULT = "probe/archive-default"
ALTERNATE = "probe/archive-alternate"
RECORDED_ID = "archive-recorded-id"
RECORDED_NAME = "probe/archive-recorded"
MOVED_NAME = "probe/archive-moved"
REIDENTIFIED = "archive-reidentified-id"
MODEL_FIELDS = ("model_id", "model_name", "provider_name", "model_display_name")


@pytest.mark.asyncio
@pytest.mark.probe_env(
    model=DEFAULT,
    models=[
        {"name": DEFAULT, "display_name": "Original default"},
        {"name": ALTERNATE, "display_name": "Alternate default"},
        {"id": RECORDED_ID, "name": RECORDED_NAME, "display_name": "Original record"},
    ],
    extra_providers=[{"name": "second", "models": [{"name": "probe/archive-unused"}]}],
    sessions={"archive": {"idle_days": 0}},
)
async def test_archived_models_resolve_from_index_and_current_config(
    probe: Probe,
) -> None:
    probe.register(DEFAULT, Turn.of(text="default transcript"))
    probe.register(RECORDED_NAME, Turn.of(text="recorded transcript"))
    default = await probe.session()
    recorded = await probe.session(model=RECORDED_ID)
    driver = probe.driver_required
    archive = probe.env.sessions_path / ".archive"
    for session in (default, recorded):
        await session.chat("archive model binding")
        sid = session.session_id
        await driver.http.unsubscribe(sid, driver.client_id)
        payload = await driver.http.request(
            "POST", "/api/session/archive", body={"session_id": sid}
        )
        assert payload["archived"] and payload["changed"]
        history = archive / sid / "history.jsonl"
        history.with_suffix(".jsonl.gz").write_bytes(
            gzip.compress(history.read_bytes(), mtime=0)
        )
        history.unlink()

    await probe.restart_gateway()
    http = probe.driver_required.http
    index = archive / "index.json"
    raw_index = index.read_bytes()
    snapshots = {row["id"]: row for row in json.loads(raw_index)["sessions"]}
    default_meta = json.loads(
        (archive / default.session_id / "metadata.json").read_bytes()
    )
    assert default_meta["creation"]["model_id"] == DEFAULT
    assert not set(MODEL_FIELDS).intersection(snapshots[default.session_id])
    assert snapshots[recorded.session_id]["model_id"] == RECORDED_ID
    assert snapshots[recorded.session_id]["model_name"] == RECORDED_NAME
    assert snapshots[recorded.session_id]["provider_name"] == "probe"
    assert "model_display_name" not in snapshots[recorded.session_id]

    async def models() -> list[tuple[str | None, ...]]:
        payload = await http.request("GET", "/api/session/archive")
        rows = {row["id"]: row for row in payload["sessions"]}
        assert rows.keys() == snapshots.keys()
        for sid, row in rows.items():
            assert (
                row["archived_at"]
                and row["archived_at"] == snapshots[sid]["archived_at"]
            )
            assert not (archive / sid / "history.jsonl").exists()
        assert index.read_bytes() == raw_index
        return [
            tuple(rows[sid][field] for field in MODEL_FIELDS)
            for sid in (default.session_id, recorded.session_id)
        ]

    assert await models() == [
        (DEFAULT, DEFAULT, "probe", "Original default"),
        (RECORDED_ID, RECORDED_NAME, "probe", "Original record"),
    ]

    config_path = probe.env.config_path
    config = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    original_provider, second_provider = config["providers"]
    recorded_model = next(
        model for model in original_provider["models"] if model["name"] == RECORDED_NAME
    )
    alternate_model = next(
        model for model in original_provider["models"] if model["name"] == ALTERNATE
    )
    alternate_model["display_name"] = "Refreshed default"
    recorded_model.update(id=REIDENTIFIED, display_name="Snapshot declaration")
    moved = {"id": RECORDED_ID, "name": MOVED_NAME, "display_name": "Moved declaration"}
    second_provider["models"].append(moved)
    config["agents"][0]["model"] = ALTERNATE

    async def reload() -> None:
        config_path.write_text(yaml.safe_dump(config), encoding="utf-8")
        result = await http.reload()
        assert result["ok"], result

    await reload()
    fallback = (ALTERNATE, ALTERNATE, "probe", "Refreshed default")
    assert await models() == [
        fallback,
        (RECORDED_ID, MOVED_NAME, "second", "Moved declaration"),
    ]
    second_provider["models"].remove(moved)
    await reload()
    assert await models() == [
        fallback,
        (REIDENTIFIED, RECORDED_NAME, "probe", "Snapshot declaration"),
    ]
    original_provider["models"].remove(recorded_model)
    await reload()
    assert await models() == [fallback, (None, RECORDED_NAME, "probe", None)]
    config["providers"].remove(original_provider)
    second_provider["models"].append(alternate_model)
    await reload()
    fallback = (ALTERNATE, ALTERNATE, "second", "Refreshed default")
    assert await models() == [fallback, fallback]
