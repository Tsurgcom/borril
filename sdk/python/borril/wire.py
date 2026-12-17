from __future__ import annotations

import asyncio
import json
import struct
from typing import Any, Optional

PROTOCOL_VERSION = "0.15"
MIN_PROTOCOL_VERSION = "0.1"
MAX_FRAME_BYTES = 16 * 1024 * 1024
_HEADER_STRUCT = struct.Struct(">I")


class WireError(RuntimeError):
    """Raised when a wire frame is malformed, too large, or truncated."""


async def read_frame(reader: asyncio.StreamReader) -> Optional[dict[str, Any]]:
    """Reads one length-prefixed JSON frame from a stream.

    Args:
        reader: Stream to read the frame header and body from.

    Returns:
        The decoded payload, or `None` on a clean end of stream before a header.

    Raises:
        WireError: The stream ends mid-frame, the length is zero or too large,
            or the body is not valid UTF-8 JSON.
    """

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

    try:
        return json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise WireError(f"invalid frame body: {exc}") from exc


def encode_frame(payload: dict[str, Any]) -> bytes:
    """Encodes a payload as a length-prefixed compact JSON frame.

    Args:
        payload: JSON-serializable dictionary to send.

    Returns:
        The four-byte big-endian length followed by the UTF-8 JSON body.

    Raises:
        WireError: The encoded body exceeds `MAX_FRAME_BYTES`.
    """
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
    """Encodes a frame and writes it under the stream's lock.

    Args:
        writer: Stream to write the frame to.
        lock: Lock serializing writes to the stream.
        payload: JSON-serializable dictionary to send.

    Raises:
        WireError: The encoded body exceeds `MAX_FRAME_BYTES`.
    """
    encoded = encode_frame(payload)
    async with lock:
        writer.write(encoded)
        await writer.drain()
