"""Public routing and live provider projection at the transport boundary."""

from __future__ import annotations

import httpx
import pytest
import yaml

from wing_probe import Probe, Turn
from wing_probe.metrics_text import parse as parse_metrics

ADMIN_KEY = "transport-memory-admin"
RUNTIME_KEY = "transport-memory-runtime"
MEMORY = "/api/memory"
MODEL = "probe/transport-effective-provider"


@pytest.mark.probe_env(
    auth={
        "enabled": True,
        "keys": [{"key": ADMIN_KEY}, {"key": RUNTIME_KEY, "role": "tool_runtime"}],
    },
    api_key=ADMIN_KEY,
)
@pytest.mark.asyncio
async def test_memory_id_dispatch_keeps_transport_policy(probe: Probe) -> None:
    async with httpx.AsyncClient(
        base_url=probe.env.gateway_url, trust_env=False
    ) as client:
        admin = {"Authorization": f"Bearer {ADMIN_KEY}"}
        tool = {"Authorization": f"Bearer {RUNTIME_KEY}"}
        origin = {"Origin": "http://localhost:5199"}
        first = await client.post(
            MEMORY, headers=admin, json={"summary": "initial", "content": "evidence"}
        )
        assert first.status_code == 201, first.text
        receipt = first.json()
        path = f"{MEMORY}/{receipt['id']}"
        for method in ("GET", "PATCH", "DELETE"):
            no_key = await client.request(method, path, params={"api_key": ADMIN_KEY})
            assert no_key.status_code == 401
            scoped = await client.request(method, path, headers=tool)
            assert scoped.status_code == 403
        allowed = await client.get(path, headers=admin | origin)
        assert allowed.status_code == 200, allowed.text
        assert allowed.headers["access-control-allow-origin"] == origin["Origin"]
        assert allowed.json() == receipt | {"summary": "initial", "content": "evidence"}

        invalid = await client.get(f"{MEMORY}/list", headers=admin)
        assert (
            invalid.status_code == 422 and "decimal integer memory ID" in invalid.text
        )
        assert (await client.get(f"{MEMORY}/12%2F3", headers=admin)).status_code == 404
        assert (
            await client.post(f"{MEMORY}/list", headers=admin, json={})
        ).status_code == 200
        assert (await client.head(path, headers=admin)).status_code == 405
        redirect = await client.get(path + "/", headers=admin, params={"probe": "yes"})
        assert redirect.status_code == 307
        assert redirect.headers["location"].endswith(path + "?probe=yes")
        changed = await client.patch(path, headers=admin, json={"summary": "updated"})
        assert changed.status_code == 200 and changed.json()["id"] == receipt["id"]
        assert (await client.get(path, headers=admin)).json()["summary"] == "updated"
        deleted = await client.delete(path, headers=admin)
        assert deleted.status_code == 200 and deleted.json() == {"id": receipt["id"]}
        assert (await client.get(path, headers=admin)).status_code == 404

        metrics = parse_metrics((await client.get("/metrics", headers=admin)).text)
        for method in ("GET", "PATCH", "DELETE"):
            assert (
                metrics.value(
                    "wing_http_requests_total",
                    method=method,
                    route=MEMORY + "/{id}",
                    status="200",
                )
                >= 1
            )


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"extra_body": {"enable_thinking": True}, "reasoning_effort": "low"},
)
@pytest.mark.asyncio
async def test_session_info_reports_surviving_provider_after_failed_reload(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="effective options"))
    session = await probe.session(model=MODEL)
    assert (await session.chat("use provider")).data["result"] == "first"

    path = probe.env.config_path
    config = yaml.safe_load(path.read_text(encoding="utf-8"))
    config["providers"][0].update(
        base_url="http://[::1",
        extra_body={"enable_thinking": False},
        reasoning_effort="high",
    )
    path.write_text(yaml.safe_dump(config), encoding="utf-8")
    http = probe.driver_required.http
    reload = await http.reload()
    assert not reload["ok"]
    assert not next(row for row in reload["results"] if row["name"] == "provider")["ok"]
    info = await session.info()
    assert info["api_url"] == probe.provider.base_url
    assert info["thinking"] is True and info["reasoning_effort"] == "low"

    await http.update_session(
        session.session_id, thinking=False, reasoning_effort="xhigh"
    )
    overridden = await session.info()
    assert overridden["api_url"] == info["api_url"]
    assert overridden["thinking"] is False and overridden["reasoning_effort"] == "xhigh"
    assert (await session.chat("use explicit settings")).data[
        "result"
    ] == "effective options"
    latest = probe.requests.last(MODEL).body
    assert latest["enable_thinking"] is False and latest["reasoning_effort"] == "xhigh"
