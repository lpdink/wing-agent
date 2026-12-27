"""Compressed document previews must keep the same media policy as plain files."""

import gzip

import pytest

from wing_probe import Probe


@pytest.mark.asyncio
async def test_compressed_previews_preserve_paths_and_sandbox_headers(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    directory = probe.workspace / "previews"
    directory.mkdir(parents=True)
    xml = gzip.compress(b"<config/>")
    svg = gzip.compress(b'<svg xmlns="http://www.w3.org/2000/svg"/>')
    (directory / "config.xml.gz").write_bytes(xml)
    (directory / "icon.svgz").write_bytes(svg)
    base = f"/{directory}"
    page = await http.request(
        "GET", "/api/workspace/list", params={"path": base + "/./"}
    )
    assert page["path"] == base
    assert [entry["path"] for entry in page["entries"]] == [
        f"{base}/config.xml.gz",
        f"{base}/icon.svgz",
    ]
    # Python's MIME database varies by host. Both XML types require a sandbox.
    assert page["entries"][0]["mime"] in {"text/xml", "application/xml"}
    assert page["entries"][1]["mime"] == "image/svg+xml"
    for entry, expected in zip(page["entries"], (xml, svg), strict=True):
        response, body = await http.request_raw(
            "GET", "/api/workspace/read", params={"path": entry["path"]}
        )
        assert body == expected and entry["size"] == len(expected)
        headers = response.response_headers
        assert headers["content-type"].split(";")[0] == entry["mime"]
        assert headers["content-security-policy"] == "sandbox"
        assert headers["x-content-type-options"] == "nosniff"
