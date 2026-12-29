"""Check the published request contracts against SDK calls to the running gateway."""

import asyncio

import httpx
import pytest
from _sdk_helpers import client_for
from test_session_settlement import _hold_summary

from wing_probe import DriverHttpError, Probe, Turn, compact_node_text


@pytest.mark.asyncio
async def test_openapi_optional_fields_and_validation_errors(probe: Probe) -> None:
    http = probe.driver_required.http
    spec = await http.request("GET", "/openapi.json")
    schemas = spec["components"]["schemas"]

    def model(schema: dict) -> dict:
        while "$ref" in schema:
            schema = schemas[schema["$ref"].removeprefix("#/components/schemas/")]
        return schema

    def request_model(path: str) -> dict:
        body = spec["paths"][path]["post"]["requestBody"]
        return model(body["content"]["application/json"]["schema"])

    sid = (await http.create_session())["session_id"]
    send = "/api/session/send"
    assert request_model(send)["not"] == {"required": ["scoped_tools"]}
    with pytest.raises(DriverHttpError) as forbidden:
        await http.request(
            "POST", send, body={"session_id": sid, "content": "hi", "scoped_tools": []}
        )
    assert forbidden.value.status == 400
    update = "/api/session/update"
    fields = request_model(update)
    assert fields["required"] == ["session_id"]
    assert {v["type"] for v in fields["properties"]["yolo"]["anyOf"]} == {
        "boolean",
        "null",
    }
    await http.update_session(sid, yolo=False, title=None)
    call = http.last_call(path=update)
    assert call and call.body == {"session_id": sid, "yolo": False}
    assert (await http.get_session_info(sid))["yolo"] is False

    browse = "/api/memory/list"
    filters = request_model(browse)
    assert "limit" not in filters.get("required", [])
    assert model(filters["properties"]["limit"])["type"] == "integer"
    assert "items" in await http.request("POST", browse, body={})
    for path, body in [(browse, {"limit": None}), (update, {"yolo": False})]:
        with pytest.raises(DriverHttpError) as exc:
            await http.request("POST", path, body=body)
        assert exc.value.status == 422
        error = spec["paths"][path]["post"]["responses"]["422"]
        schema = model(error["content"]["application/json"]["schema"])
        result = exc.value.call.response
        assert result["error"] == "validation_error"
        assert set(schema["required"]) <= result.keys() <= schema["properties"].keys()
        assert isinstance(result["detail"], str) and result["detail"]


@pytest.mark.asyncio
async def test_sdk_branch_targets_during_and_after_compaction(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")
    model = "probe/default"
    text = "长摘要" * 50
    probe.register(
        model,
        Turn.of(text="answer"),
        Turn.of(text=f"<summary>{text}</summary>", first_delay=1),
    )
    session = await probe.session(model=model)
    sid = session.session_id
    await session.chat("before compaction")
    await session.watch.expect("done")
    spec = await probe.driver_required.http.request("GET", "/openapi.json")

    def check_error(
        response: httpx.Response, status: int, code: str, detail: str
    ) -> None:
        assert response.status_code == status
        payload = response.json()
        assert payload["error"] == code and detail in payload["detail"]
        responses = spec["paths"][response.url.path]["post"]["responses"]
        content = responses[str(status)]["content"]["application/json"]
        assert content["schema"]["$ref"] == "#/components/schemas/ErrorResponse"

    async with client_for(probe) as client:
        old, current = (await client.get_branches(sid))["targets"]
        assert current["uuid"] == "current"
        async with asyncio.TaskGroup() as group:
            with _hold_summary(probe, monkeypatch) as reached:
                compact = group.create_task(client.compact_session(sid))
                await asyncio.wait_for(reached.wait(), 10)
                for action, target in (
                    (client.fork_session, old["uuid"]),
                    (client.rewind_session, old["uuid"]),
                    (client.rewind_session, "current"),
                ):
                    with pytest.raises(httpx.HTTPStatusError) as error:
                        await action(sid, target)
                    check_error(error.value.response, 409, "conflict", "compacting")
                assert (await client.fork_session(sid, "current"))["draft"] == ""
        assert compact.result()["ok"]
        for action in (client.fork_session, client.rewind_session):
            with pytest.raises(httpx.HTTPStatusError) as error:
                await action(sid, old["uuid"])
            check_error(error.value.response, 400, "bad_request", "active window")
        summary, marker = (await client.get_branches(sid))["targets"]
        assert marker == current
        (message,) = (await client.get_session(sid))["messages"]
        assert summary["uuid"] == message["uuid"]
        assert message["content"] == compact_node_text(
            text, last_user="before compaction"
        )
        assert summary["content"] == message["content"][:100]
        child = await client.fork_session(sid, summary["uuid"])
        rewind = await client.rewind_session(sid, summary["uuid"])
        assert child["draft"] == rewind["draft"] == message["content"]


@pytest.mark.asyncio
async def test_sdk_distinguishes_fork_target_and_source_404(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")
    model = "probe/default"
    probe.register(model, Turn.of(text="answer"))
    session = await probe.session(model=model)
    sid = session.session_id
    await session.chat("original")
    done = await session.watch.expect("done")
    async with client_for(probe) as client:
        before = await client.get_branches(sid)
        message = before["targets"][0]["uuid"]
        # Whitespace is part of an ID. Trimming here would fork at a real message.
        for target, reason in (
            (f" {message} ", "not found in history"),
            (done.data["uuid"], "is not a message node"),
        ):
            with pytest.raises(httpx.HTTPStatusError) as failed:
                await client.fork_session(sid, target)
            response = failed.value.response
            assert response.status_code == 404
            assert response.json()["error"] == "branch_target_not_found"
            assert response.json()["detail"] == f'UUID "{target}" {reason}'
        assert await client.get_branches(sid) == before
        with pytest.raises(httpx.HTTPStatusError) as missing:
            await client.fork_session("no-such-source", message)
        assert missing.value.response.status_code == 404
        assert missing.value.response.json()["error"] == "not_found"
        assert missing.value.response.json()["detail"] == "session not found"
