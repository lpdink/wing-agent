"""Check the published request contracts against SDK calls to the running gateway."""

import pytest

from wing_probe import DriverHttpError, Probe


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
