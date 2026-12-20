"""会话 Agent 配置端点与 `/api/session/get` 的同源投影。"""

import pytest
from wing_probe import DriverHttpError, Probe, Turn


@pytest.mark.probe_env(
    model="alpha",
    models=[
        {"id": "alpha", "name": "probe/a", "display_name": "Alpha"},
        {"id": "beta", "name": "probe/b"},
    ],
)
@pytest.mark.asyncio
async def test_session_agent_matches_get_and_has_memory_only_errors(
    probe: Probe,
) -> None:
    probe.register("probe/a", Turn.of(text="ok"))
    session = await probe.session(model="alpha")
    await session.chat("hello")

    http = probe.driver_required.http
    query = {"session_id": session.session_id}
    agent = await http.request("GET", "/api/session/agent", params=query)
    full = await http.request("GET", "/api/session/get", params=query)

    assert agent == full["agent"]
    assert "messages" not in agent
    assert agent["model_id"] == "alpha"
    assert agent["model_name"] == "probe/a"
    assert agent["model_display_name"] == "Alpha"

    await http.unsubscribe(session.session_id, probe.driver_required.client_id)
    released = await http.request("POST", "/api/session/release", body=query)
    assert released["released"] is True
    reloaded = await http.request("GET", "/api/session/agent", params=query)
    assert reloaded == agent
    await http.request("POST", "/api/session/archive", body={**query, "archived": True})

    for session_id, archived in (
        (session.session_id, True),
        ("missing-session", False),
    ):
        for path in ("/api/session/agent", "/api/session/get"):
            with pytest.raises(DriverHttpError) as failure:
                await http.request("GET", path, params={"session_id": session_id})
            assert failure.value.status == 404
            assert (
                failure.value.call.response.get("error") == "session_archived"
            ) is archived
