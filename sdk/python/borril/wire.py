from __future__ import annotations

import asyncio
import json
import struct
from typing import Any, Optional

PROTOCOL_VERSION = "0.16"
MIN_PROTOCOL_VERSION = "0.15"
MAX_FRAME_BYTES = 16 * 1024 * 1024
DEFAULT_FRAME_BODY_TIMEOUT = 30.0
RPC_PARSE_ERROR = -32700
RPC_INVALID_REQUEST = -32600
RPC_METHOD_NOT_FOUND = -32601
RPC_INVALID_PARAMS = -32602
RPC_INTERNAL_ERROR = -32603
RPC_SERVER_ERROR = -32000
DAILY_SPEND_LIMIT_CODE = -32007
CONFIRMATION_REQUIRED_CODE = -32008
OVERLOADED_CODE = -32009
IDEMPOTENCY_CONFLICT_CODE = -32010
ALREADY_ANSWERED_CODE = -32011
INTERACTION_NOT_PENDING_CODE = -32012
ROLE_FORBIDDEN_CODE = -32013
OUT_OF_SCOPE_CODE = -32014
CURSOR_INVALID_CODE = -32015
CURSOR_EXPIRED_CODE = -32016
MAX_PRINCIPAL_CHARS = 256
_HEADER_STRUCT = struct.Struct(">I")


class WireError(RuntimeError):
    """Raised when a wire frame is malformed, too large, or truncated."""


async def read_frame(
    reader: asyncio.StreamReader,
    *,
    body_timeout: Optional[float] = DEFAULT_FRAME_BODY_TIMEOUT,
) -> Optional[dict[str, Any]]:
    """Reads one length-prefixed JSON frame from a stream.

    Args:
        reader: Stream to read the frame header and body from.
        body_timeout: Seconds allowed for the rest of the header and the body
            once the first byte arrives, or `None` to wait indefinitely.

    Returns:
        The decoded payload, or `None` on a clean end of stream before a header.

    Raises:
        WireError: The stream ends mid-frame, reading the rest times out, the
            length is zero or too large, or the body is not a UTF-8 JSON object.
    """

    try:
        first = await reader.readexactly(1)
    except asyncio.IncompleteReadError as exc:
        if not exc.partial:
            return None
        raise WireError("unexpected EOF reading frame length header") from exc

    async def read_rest() -> bytes:
        try:
            rest = await reader.readexactly(3)
        except asyncio.IncompleteReadError as exc:
            raise WireError("unexpected EOF reading frame length header") from exc
        (length,) = _HEADER_STRUCT.unpack(first + rest)
        if length == 0:
            raise WireError("received empty zero-length frame")
        if length > MAX_FRAME_BYTES:
            raise WireError(
                f"frame length {length} exceeds max {MAX_FRAME_BYTES} bytes"
            )
        try:
            return await reader.readexactly(length)
        except asyncio.IncompleteReadError as exc:
            raise WireError("unexpected EOF reading frame body") from exc

    if body_timeout is None:
        body = await read_rest()
    else:
        task = asyncio.ensure_future(read_rest())
        timed_out = False
        loop = asyncio.get_running_loop()

        def on_timeout() -> None:
            nonlocal timed_out
            timed_out = True
            task.cancel()

        handle = loop.call_later(body_timeout, on_timeout)
        try:
            body = await task
        except asyncio.CancelledError:
            if not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
            if timed_out:
                raise WireError("timed out reading frame body") from None
            raise
        finally:
            handle.cancel()

    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise WireError(f"invalid frame body: {exc}") from exc
    if not isinstance(payload, dict):
        raise WireError(
            f"invalid frame body: expected a JSON object, got {type(payload).__name__}"
        )
    return payload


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


def version_at_least(version: str, minimum: str) -> bool:
    """Returns whether a negotiated protocol `version` is `minimum` or later."""
    try:
        have = tuple(int(part) for part in version.split("."))
        need = tuple(int(part) for part in minimum.split("."))
    except ValueError:
        return False
    return have >= need
