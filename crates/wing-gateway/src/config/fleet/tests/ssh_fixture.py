#!/usr/bin/env python3
"""Test subprocess shaped like the OpenSSH control and forward interfaces."""

import asyncio
import os
import signal
import sys
from contextlib import suppress
from pathlib import Path


async def copy(reader, writer):
    try:
        while data := await reader.read(16384):
            writer.write(data)
            await writer.drain()
        if writer.can_write_eof():
            writer.write_eof()
    except OSError:
        pass


async def tunnel(reader, writer, port):
    try:
        peer_reader, peer_writer = await asyncio.open_connection("127.0.0.1", port)
        try:
            await asyncio.gather(copy(reader, peer_writer), copy(peer_reader, writer))
        finally:
            peer_writer.close()
    except OSError:
        pass
    finally:
        writer.close()


async def serve(control, alias):
    forwards = []
    collision_attempts = 0

    async def handle(reader, writer):
        nonlocal collision_attempts
        try:
            if alias == "slow-forward":
                await asyncio.Future()
            message = (await reader.readline()).decode().strip()
            local, remote = map(int, message.split(":"))
            collision_attempts += 1
            if alias == "collisions" or (alias == "retry" and collision_attempts < 3):
                writer.write(b"0")
            elif alias == "disappears":
                control.unlink()
                writer.write(b"0")
            else:
                forward = await asyncio.start_server(
                    lambda r, w: tunnel(r, w, remote), "127.0.0.1", local
                )
                forwards.append(forward)
                writer.write(b"1")
            await writer.drain()
        except OSError:
            pass
        finally:
            writer.close()

    if alias in ("stall", "slow-forward"):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if alias != "stall":
        server = await asyncio.start_unix_server(handle, str(control))
        async with server:
            await server.serve_forever()
    else:
        await asyncio.Future()


async def install(control, forward):
    try:
        reader, writer = await asyncio.open_unix_connection(str(control))
    except OSError:
        return 1
    parts = forward.split(":")
    assert parts[0] == parts[2] == "127.0.0.1"
    try:
        writer.write(f"{parts[1]}:{parts[3]}\n".encode())
        await writer.drain()
        return int(await reader.read(1) != b"1")
    finally:
        writer.close()
        with suppress(OSError):
            await writer.wait_closed()


args = sys.argv[1:]
control = Path(args[args.index("-S") + 1])
alias = args[-1]
if "-M" in args:
    record = Path(args[args.index("-F") + 1] + ".attempts")
    with record.open("a") as file:
        file.write(f"{alias} {os.getpid()} {control}\n")
    assert os.environ["SSH_ASKPASS_REQUIRE"] == "never"
    assert "ClearAllForwardings=yes" in args
    if alias == "fails":
        sys.stderr.write("host key\n   verification failed\n")
        sys.exit(255)
    asyncio.run(serve(control, alias))
else:
    sys.exit(asyncio.run(install(control, args[args.index("-L") + 1])))
