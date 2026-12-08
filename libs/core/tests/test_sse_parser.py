# tests/test_sse_parser.py
"""SSE 解析器单元测试。"""

import httpx
import pytest

from wing.provider.transport import (
    SSEEvent,
    SSEParser,
    parse_json_event,
    parse_sse_stream,
)


class TestSSEParser:
    def test_standard_data_event(self):
        parser = SSEParser()
        assert parser.feed('data: {"a":1}') is None
        event = parser.feed("")
        assert event is not None
        assert event.data == '{"a":1}'
        assert event.event == ""

    def test_multiple_events(self):
        parser = SSEParser()
        events = []
        for line in ['data: {"a":1}', "", 'data: {"b":2}', ""]:
            e = parser.feed(line)
            if e:
                events.append(e)
        assert len(events) == 2
        assert events[0].data == '{"a":1}'
        assert events[1].data == '{"b":2}'

    def test_comment_line_ignored(self):
        parser = SSEParser()
        assert parser.feed(": ping") is None
        assert parser.feed(": keep-alive") is None
        # 注释后接正常事件
        parser.feed('data: {"x":1}')
        event = parser.feed("")
        assert event is not None
        assert event.data == '{"x":1}'

    def test_multiline_data(self):
        parser = SSEParser()
        parser.feed("data: line1")
        parser.feed("data: line2")
        event = parser.feed("")
        assert event is not None
        assert event.data == "line1\nline2"

    def test_event_type_field(self):
        parser = SSEParser()
        parser.feed("event: content_block_delta")
        parser.feed('data: {"delta":"hi"}')
        event = parser.feed("")
        assert event is not None
        assert event.event == "content_block_delta"
        assert event.data == '{"delta":"hi"}'

    def test_empty_lines_without_data_no_event(self):
        parser = SSEParser()
        assert parser.feed("") is None
        assert parser.feed("") is None

    def test_field_without_value(self):
        parser = SSEParser()
        parser.feed("data")
        event = parser.feed("")
        assert event is not None
        assert event.data == ""

    def test_data_with_colon_in_value(self):
        parser = SSEParser()
        parser.feed('data: {"url":"http://example.com"}')
        event = parser.feed("")
        assert event is not None
        assert event.data == '{"url":"http://example.com"}'

    def test_event_type_resets_after_emit(self):
        parser = SSEParser()
        parser.feed("event: foo")
        parser.feed("data: x")
        e1 = parser.feed("")
        assert e1 is not None and e1.event == "foo"
        # 下一个事件没有 event 字段
        parser.feed("data: y")
        e2 = parser.feed("")
        assert e2 is not None and e2.event == ""


class TestParseSSEStream:
    @staticmethod
    async def _chunks_from(lines: list[str]):
        yield "\n".join(lines) + "\n"

    @pytest.mark.asyncio
    async def test_standard_stream(self):
        lines = ['data: {"a":1}', "", 'data: {"b":2}', "", "data: [DONE]", ""]
        events = []
        async for event in parse_sse_stream(self._chunks_from(lines)):
            events.append(event)
        assert len(events) == 2
        assert events[0].data == '{"a":1}'
        assert events[1].data == '{"b":2}'

    @pytest.mark.asyncio
    async def test_done_terminates(self):
        lines = ["data: [DONE]", "", 'data: {"after":true}', ""]
        events = []
        async for event in parse_sse_stream(self._chunks_from(lines)):
            events.append(event)
        assert len(events) == 0

    @pytest.mark.asyncio
    async def test_keepalive_skipped(self):
        lines = [": ping", "", 'data: {"x":1}', ""]
        events = []
        async for event in parse_sse_stream(self._chunks_from(lines)):
            events.append(event)
        assert len(events) == 1
        assert events[0].data == '{"x":1}'

    @pytest.mark.asyncio
    async def test_anthropic_style_events(self):
        lines = [
            "event: content_block_start",
            'data: {"type":"content_block_start","index":0}',
            "",
            "event: content_block_delta",
            'data: {"type":"content_block_delta","delta":{"text":"hi"}}',
            "",
            "event: message_stop",
            'data: {"type":"message_stop"}',
            "",
        ]
        events = []
        async for event in parse_sse_stream(self._chunks_from(lines)):
            events.append(event)
        assert len(events) == 3
        assert events[0].event == "content_block_start"
        assert events[1].event == "content_block_delta"
        assert events[2].event == "message_stop"

    @pytest.mark.asyncio
    async def test_batched_decode_matches_httpx_line_boundaries(self):
        class ResponseBody(httpx.AsyncByteStream):
            async def __aiter__(self):
                for part in parts:
                    yield part

        # Split UTF-8, CRLF, multiline data, and a final bare CR. Multiple
        # lines share one read while some reads produce no complete lines.
        utf8 = "雨🙂".encode()
        parts = [
            b": heartbeat\r",
            b"\nevent: example\r\ndata: " + utf8[:2],
            utf8[2:5],
            utf8[5:] + b"\r\ndata: second\r\n\r",
            b"\ndata: last\n\r",
        ]
        baseline = httpx.Response(200, stream=ResponseBody())
        parser = SSEParser()
        expected = []
        async for line in baseline.aiter_lines():
            if (event := parser.feed(line)) is not None:
                expected.append(event)
        assert expected == [SSEEvent("example", "雨🙂\nsecond"), SSEEvent(data="last")]

        batched = httpx.Response(200, stream=ResponseBody())
        assert [
            event async for event in parse_sse_stream(batched.aiter_text())
        ] == expected

    @pytest.mark.timeout(5)
    @pytest.mark.asyncio
    async def test_cr_terminal_marker_stops_reading_an_open_body(self):
        async def chunks():
            yield "data: first\r\rdata: [DONE]\r\r"
            pytest.fail("the terminal event should stop before another read")

        assert [event.data async for event in parse_sse_stream(chunks())] == ["first"]

    @pytest.mark.asyncio
    async def test_unicode_separators_remain_in_json_payload(self):
        payload = '{"content":"one\u0085two\u2028three"}'
        response = httpx.Response(200, content=f"data: {payload}\r\n\r\n".encode())
        events = [event async for event in parse_sse_stream(response.aiter_text())]
        assert [event.data for event in events] == [payload]
        assert parse_json_event(events[0]) == {"content": "one\u0085two\u2028three"}


class TestParseJsonEvent:
    def test_valid_json(self):
        event = SSEEvent(data='{"key": "value"}')
        result = parse_json_event(event)
        assert result == {"key": "value"}

    def test_invalid_json(self):
        event = SSEEvent(data="not json")
        assert parse_json_event(event) is None

    def test_empty_data(self):
        event = SSEEvent(data="")
        assert parse_json_event(event) is None
