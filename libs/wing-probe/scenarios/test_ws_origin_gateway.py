"""The real gateway gates ``/ws`` on Origin, exactly like ``/ws/term``."""

import asyncio
import json

import pytest
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus
from websockets.typing import Origin

from wing_probe import Probe, ws_url

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(30)]


async def test_ws_origin_gate_rejects_foreign_and_accepts_loopback(
    probe: Probe,
) -> None:
    """外部来源在握手前被 403 拒；loopback 来源照常连上并收到 ``connected``。"""
    url = ws_url(probe.env.gateway_url)
    with pytest.raises(InvalidStatus) as rejection:
        async with connect(url, origin=Origin("https://foreign.example"), proxy=None):
            pytest.fail("a foreign Origin must be rejected before upgrade")
    assert rejection.value.response.status_code == 403

    async with connect(url, origin=Origin("http://127.0.0.1:5199"), proxy=None) as ws:
        async with asyncio.timeout(5):
            hello = json.loads(await ws.recv())
            assert hello["type"] == "connected"
            assert hello["client_id"]
