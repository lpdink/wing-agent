"""送达 ack（``delivered``）与输入拒绝的时序（真网关 + 假 Provider）。

被守的语义（``SessionManager._post`` 的总原则）：**所有输入校验都发生在
``DeliveredEvent`` 之前** —— ack 是「网关收下了」的承诺。

- 被拒的输入（空正文、孤代字符）收到的第一帧是 ``error(400)``，**没有**
  ``delivered``；消息不进历史（``GET /api/session/get`` 的 ``messages`` 长度不变），
  ``metadata.json`` 不被改写（``last_interaction`` 不动 —— 被拒的输入零副作用）；
- ``/``（以及 ``///``、``/   ``）不是 crash 路径：按字面投递，``delivered`` →
  ``user_message_committed`` → 一轮正常收口；HTTP 面回 200（改前是裸 500 文本
  ``list index out of range``，且消息整条丢失）。

孤代字符只能以 ``\\ud800`` 转义形态上线（任何客户端把它编成 UTF-8 都会先炸），
所以那条用原始 JSON 字节体发；其余都走 WS 帧。
"""

from __future__ import annotations

import json

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/message-delivery-ack"

EMPTY_DETAIL = "message content or media is required"
SURROGATE_DETAIL = (
    "message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)"
)


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rejected_input_gets_no_delivered_ack(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(text="slash delivered"), Turn.of(text="tripled slash")
    )
    session = await probe.session(model=MODEL)
    http = session.driver.http

    metadata_before = probe.history(session).metadata()
    assert metadata_before is not None, "会话创建即落盘 metadata"
    assert (await session.get())["messages"] == []

    # ── 被拒的输入：只有 error(400)，没有 delivered ──────────────────

    # 空正文（无媒体）：HTTP 面 400 + 同一句文案。JSON 体走原始字节——孤代字符
    # 那一条也只能这么上线（`json.dumps` 的 `ensure_ascii` 把它转义成 `\ud800`）。
    for content, detail in (("", EMPTY_DETAIL), ("\ud800", SURROGATE_DETAIL)):
        raw = json.dumps({"session_id": session.session_id, "content": content}).encode(
            "utf-8"
        )
        with pytest.raises(DriverHttpError) as failure:
            await http.request(
                "POST",
                "/api/session/send",
                content=raw,
                headers={"content-type": "application/json"},
            )
        call = failure.value.call
        assert call.status == 400, call.render()
        assert (call.response or {}).get("detail") == detail, call.render()

    # WS 面：第一帧就是 error(400) —— 可关联回刚发出的那条消息（request_id /
    # session_id），且**不是**先 delivered 再 error。
    request_id = await session.send("")
    error = await session.watch.expect(
        "error", where={"request_id": request_id}, within=10
    )
    assert error.data["status_code"] == 400, error.data
    assert error.data["message"] == EMPTY_DETAIL, error.data
    assert error.data["session_id"] == session.session_id, error.data

    # 三条被拒的输入都没有送达 ack、不进消息、不对会话产生任何副作用。
    # assert_never 扫的是**已记录的整条时间线**（不是注册未来期望），所以放在下面
    # 发 `/` 之前调用不会与后面的 delivered 断言打架。
    session.watch.assert_never("delivered")
    session.watch.assert_never(
        ["user_message_queued", "user_message_accepted", "user_message_committed"]
    )
    assert (await session.get())["messages"] == []
    assert probe.history(session).messages() == []
    assert probe.history(session).metadata() == metadata_before
    assert not probe.requests_for(MODEL)

    # ── `/` 按字面投递：delivered → 一轮正常收口（改前是裸 500 + 消息丢失）──

    request_id = await session.send("/")
    delivered = await session.watch.expect("delivered", within=10)
    assert delivered.data["request_id"] == request_id, delivered.data
    commit = await session.watch.expect(
        "user_message_committed", where={"origin_request_ids": [request_id]}, within=20
    )
    assert commit.data["content"] == "/", commit.data
    await session.watch.expect("done", within=30)
    # `/` 这一条没有 error（被拒输入那三帧的 error 已在时间线上，按 request_id 圈定）。
    session.watch.assert_never("error", where={"request_id": request_id})

    # HTTP 面同样 200（`///` 也按字面投递），且消息真的进链。
    sent = await http.request(
        "POST",
        "/api/session/send",
        body={
            "session_id": session.session_id,
            "content": "///",
            "request_id": "triple-slash",
        },
    )
    assert sent == {"ok": True, "request_id": "triple-slash"}, sent
    commit = await session.watch.expect(
        "user_message_committed",
        where={"origin_request_ids": ["triple-slash"]},
        within=20,
    )
    assert commit.data["content"] == "///", commit.data
    await session.watch.expect("done", within=30)

    users = [
        m["content"] for m in (await session.get())["messages"] if m["role"] == "user"
    ]
    assert users == ["/", "///"], users
    assert [m["role"] for m in probe.history(session).messages()].count("user") == 2
