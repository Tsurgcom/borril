from __future__ import annotations

import asyncio
import json
import struct
from typing import Any, Optional

PROTOCOL_VERSION = "0.14"
MIN_PROTOCOL_VERSION = "0.1"
MAX_FRAME_BYTES = 16 * 1024 * 1024
_HEADER_STRUCT = struct.Struct(">I")


class WireError(RuntimeError):
    pass


async def read_frame(reader: asyncio.StreamReader) -> Optional[dict[str, Any]]:

    try:
        header = await reader.readexactly(4)
    except asyncio.IncompleteReadError as exc:
        if not exc.partial:
            return None
        raise WireError("unexpected EOF reading frame length header") from exc

    (length,) = _HEADER_STRUCT.unpack(header)
    if length == 0:
        raise WireError("received empty zero-length frame")
    if length > MAX_FRAME_BYTES:
        raise WireError(f"frame length {length} exceeds max {MAX_FRAME_BYTES} bytes")

    try:
        body = await reader.readexactly(length)
    except asyncio.IncompleteReadError as exc:
        raise WireError("unexpected EOF reading frame body") from exc

    return json.loads(body.decode("utf-8"))


def encode_frame(payload: dict[str, Any]) -> bytes:
    raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    if len(raw) > MAX_FRAME_BYTES:
        raise WireError(
            f"outbound frame length {len(raw)} exceeds max {MAX_FRAME_BYTES} bytes"
        )
    return _HEADER_STRUCT.pack(len(raw)) + raw


async def write_frame(
    writer: asyncio.StreamWriter,
    lock: asyncio.Lock,
    payload: dict[str, Any],
) -> None:
    encoded = encode_frame(payload)
    async with lock:
        writer.write(encoded)
        await writer.drain()
