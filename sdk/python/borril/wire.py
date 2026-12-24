from __future__ import annotations

import asyncio
import json
import struct
from dataclasses import fields, is_dataclass
from datetime import date, time
from decimal import Decimal
from enum import Enum
from pathlib import PurePath
from typing import Any, Optional
from uuid import UUID

PROTOCOL_VERSION = "0.19"
MIN_PROTOCOL_VERSION = "0.16"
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
_READ_CHUNK_BYTES = 1024 * 1024


def _json_form(value: Any) -> Any:
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, (date, time)):
        return value.isoformat()
    if isinstance(value, (set, frozenset)):
        return list(value)
    if isinstance(value, (Decimal, PurePath, UUID)):
        return str(value)
    if not isinstance(value, type):
        if is_dataclass(value):
            return {f.name: getattr(value, f.name) for f in fields(value)}
        if callable(getattr(value, "model_dump", None)):
            return value.model_dump(mode="json", by_alias=True)
        if hasattr(value, "parse_obj") and callable(getattr(value, "json", None)):
            return json.loads(value.json(by_alias=True))
    raise TypeError(f"Object of type {type(value).__name__} is not JSON serializable")


_ENCODER = json.JSONEncoder(
    separators=(",", ":"), ensure_ascii=False, allow_nan=False, default=_json_form
)


class WireError(RuntimeError):
    """Raised when a wire frame is malformed, too large, or truncated."""


class FrameReader:
    """Reads length-prefixed JSON frames from a stream.

    Takes everything that has arrived in one read and serves the frames in it
    without waiting again, so nothing else may read from the same stream.
    """

    def __init__(
        self,
        reader: asyncio.StreamReader,
        *,
        body_timeout: Optional[float] = DEFAULT_FRAME_BODY_TIMEOUT,
    ) -> None:
        """Creates a reader over a stream.

        Args:
            reader: Stream to read the frames from.
            body_timeout: Seconds allowed for the rest of a frame once its
                first byte arrived, or `None` to wait indefinitely.
        """
        self._reader = reader
        self._body_timeout = body_timeout
        self._buffer = bytearray()
        self._offset = 0

    async def read(self) -> Optional[dict[str, Any]]:
        """Reads the next frame.

        Returns without suspending when the frame has already arrived.

        Returns:
            The decoded payload, or `None` on a clean end of stream before a
            header.

        Raises:
            WireError: The stream ends mid-frame, reading the rest times out,
                the length is zero or too large, or the body is not a UTF-8
                JSON object.
        """
        if not self._buffer:
            chunk = await self._reader.read(_READ_CHUNK_BYTES)
            if not chunk:
                return None
            self._buffer += chunk
        end = self._frame_end()
        if end is None or end > len(self._buffer):
            end = await self._receive_rest()
        body = self._buffer[self._offset + _HEADER_STRUCT.size : end]
        if end == len(self._buffer):
            self._buffer = bytearray()
            self._offset = 0
        else:
            self._offset = end
        return _decode_body(body)

    def _frame_end(self) -> Optional[int]:
        body = self._offset + _HEADER_STRUCT.size
        if len(self._buffer) < body:
            return None
        (length,) = _HEADER_STRUCT.unpack_from(self._buffer, self._offset)
        if length == 0:
            raise WireError("received empty zero-length frame")
        if length > MAX_FRAME_BYTES:
            raise WireError(
                f"frame length {length} exceeds max {MAX_FRAME_BYTES} bytes"
            )
        return body + int(length)

    async def _fill(self) -> int:
        del self._buffer[: self._offset]
        self._offset = 0
        while True:
            end = self._frame_end()
            if end is not None and end <= len(self._buffer):
                return end
            chunk = await self._reader.read(_READ_CHUNK_BYTES)
            if not chunk:
                part = "length header" if end is None else "body"
                raise WireError(f"unexpected EOF reading frame {part}")
            self._buffer += chunk

    async def _receive_rest(self) -> int:
        if self._body_timeout is None:
            return await self._fill()
        task = asyncio.ensure_future(self._fill())
        timed_out = False

        def on_timeout() -> None:
            nonlocal timed_out
            timed_out = True
            task.cancel()

        handle = asyncio.get_running_loop().call_later(self._body_timeout, on_timeout)
        try:
            return await task
        except asyncio.CancelledError:
            if not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
            if timed_out:
                raise WireError(
                    f"timed out reading frame body after {self._body_timeout:g} seconds"
                ) from None
            raise
        finally:
            handle.cancel()


def _decode_body(body: bytearray) -> dict[str, Any]:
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

    Dataclasses and Pydantic models become objects, enums their values, sets
    arrays, dates and times ISO 8601 strings, and `Decimal`, `UUID` and path
    values strings.

    Args:
        payload: Dictionary to send.

    Returns:
        The four-byte big-endian length followed by the UTF-8 JSON body.

    Raises:
        TypeError: The payload holds an object with no JSON form.
        WireError: The payload holds a value JSON cannot carry, such as a NaN
            or infinite float or a lone surrogate, or the encoded body exceeds
            `MAX_FRAME_BYTES`.
    """
    try:
        raw = _ENCODER.encode(payload).encode("utf-8")
    except ValueError as exc:
        raise WireError(f"payload cannot be sent as JSON: {exc}") from exc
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
        TypeError: The payload holds an object with no JSON form.
        WireError: The payload cannot be encoded, as `encode_frame` describes.
    """
    encoded = encode_frame(payload)
    async with lock:
        writer.write(encoded)
        await writer.drain()
