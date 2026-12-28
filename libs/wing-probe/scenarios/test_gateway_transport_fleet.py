"""Repair activates Fleet in the same gateway process."""

from __future__ import annotations

import asyncio
import json
import signal
from pathlib import Path

import httpx
import pytest
import yaml
from test_gateway_fleet import _auth, _Hub, _masters, _running, install_fake_ssh
from websockets.asyncio.client import connect

from wing_probe import ProbeEnv, ws_url


class _RepairHub(_Hub):
    def _render_config(self, port: int) -> str:
        return "providers: ["

    def repair_document(self) -> dict:
        assert self.port is not None
        return yaml.safe_load(super()._render_config(self.port))


@pytest.mark.asyncio
async def test_transport_setup_repair_starts_fleet(tmp_path: Path) -> None:
    overrides, log = install_fake_ssh(tmp_path / "fake")
    async with ProbeEnv(tmp_path / "remote", auth=_auth("probe-remote-key")) as remote:
        assert remote.port is not None
        hub = _RepairHub(tmp_path / "hub", remote.port, overrides)
        async with (
            hub,
            httpx.AsyncClient(base_url=hub.gateway_url, trust_env=False) as client,
        ):
            holder = hub.process
            assert holder is not None
            status = (await client.get("/api/settings/status")).json()
            assert status["setup_mode"] is True
            assert (await client.post("/api/fleet/refresh")).status_code == 503
            assert not log.exists()

            response = await client.post(
                "/api/settings/set",
                json={"base": status["fingerprint"], "document": hub.repair_document()},
            )
            response.raise_for_status()
            saved = response.json()
            assert saved["ok"] and saved["setup_mode_exited"] and saved["reload"]["ok"]
            assert hub.process is holder and holder.poll() is None
            assert (await client.get("/api/fleet/hosts")).status_code == 401
            client.headers["Authorization"] = "Bearer probe-hub-key"
            refreshed = await client.post("/api/fleet/refresh")
            refreshed.raise_for_status()
            assert [host["status"] for host in refreshed.json()["hosts"]] == [
                "online",
                "online",
            ]
            proxied = await client.get("/m/dev/api/models")
            assert proxied.status_code == 200, proxied.text
            [master] = _masters(log)
            assert _running(master["pid"])
            endpoint = ws_url(hub.gateway_url).removesuffix("/ws")
            async with connect(
                endpoint + "/m/dev/ws?api_key=probe-hub-key", proxy=None
            ) as ws:
                assert json.loads(await ws.recv())["type"] == "connected"
                await hub.shutdown()
                async with asyncio.timeout(5):
                    await ws.wait_closed()
            assert holder.poll() == -signal.SIGTERM
            assert not _running(master["pid"])
            assert not Path(master["control"]).parent.exists()
