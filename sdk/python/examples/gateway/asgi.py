"""A raw ASGI app that serves `Gateway` as JSON routes and server-sent events.

Routes, each answered only for an authenticated principal:

    POST /v1/messages              {"text", "idempotency_key"} -> {"turn_id"}
    GET  /v1/events?cursor=N       durable events after N, as JSON
    GET  /v1/events/stream         SSE; resumes after Last-Event-ID or ?cursor
    GET  /v1/approvals             pending approvals
    POST /v1/approvals/{id}        {"approve", "reason", "idempotency_key"}
                                   -> the applied answer
    POST /v1/cancel                {"turn_id"} -> {"cancelled", "turn_id"}

Serve `GatewayApp(Gateway(socket, agent=...), authenticate=...)` with any ASGI
server; without an authenticator it refuses every request.
"""

from __future__ import annotations

import asyncio
import json
from dataclasses import asdict
from typing import Any, Awaitable, Callable, MutableMapping, Optional
from urllib.parse import parse_qs

from .core import BadRequest, Event, Gateway, GatewayError, Principal

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
Receive = Callable[[], Awaitable[Message]]
Send = Callable[[Message], Awaitable[None]]
Authenticator = Callable[[dict[str, str]], Awaitable[Optional[Principal]]]


async def deny_all(headers: dict[str, str]) -> Optional[Principal]:
    """Authenticates nobody, so a gateway without an authenticator fails closed.

    Args:
        headers: The request's headers, lower-cased.

    Returns:
        Always `None`.
    """
    return None


class GatewayApp:
    """An ASGI application for a `Gateway`.

    Attributes:
        gateway: The gateway the routes call.
        authenticate: Turns request headers into a principal, or `None` to
            refuse the request. Defaults to `deny_all`.
    """

    def __init__(
        self, gateway: Gateway, authenticate: Authenticator = deny_all
    ) -> None:
        self.gateway = gateway
        self.authenticate = authenticate

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] == "lifespan":
            await self._lifespan(receive, send)
            return
        if scope["type"] != "http":
            return
        headers = {
            k.decode("latin-1").lower(): v.decode("latin-1")
            for k, v in scope.get("headers", [])
        }
        principal = await self.authenticate(headers)
        if principal is None:
            await _json(send, 401, {"error": "unauthenticated"})
            return
        try:
            await self._route(scope, receive, send, principal, headers)
        except GatewayError as exc:
            await _json(send, exc.status, {"error": exc.reason, "detail": exc.message})

    async def _lifespan(self, receive: Receive, send: Send) -> None:
        while True:
            msg = await receive()
            if msg["type"] == "lifespan.startup":
                await self.gateway.start()
                await send({"type": "lifespan.startup.complete"})
            elif msg["type"] == "lifespan.shutdown":
                await self.gateway.close()
                await send({"type": "lifespan.shutdown.complete"})
                return

    async def _route(
        self,
        scope: Scope,
        receive: Receive,
        send: Send,
        who: Principal,
        headers: dict[str, str],
    ) -> None:
        method, path = scope["method"], scope["path"]
        query = parse_qs(scope.get("query_string", b"").decode("latin-1"))
        gw = self.gateway
        if method == "POST" and path == "/v1/messages":
            body = await _body(receive)
            key = headers.get("idempotency-key") or str(body.get("idempotency_key", ""))
            res = await gw.send(who, str(body.get("text", "")), key)
            await _json(send, 202, asdict(res))
        elif method == "GET" and path == "/v1/events":
            events, latest = await gw.events(who, _cursor(query.get("cursor")))
            await _json(
                send, 200, {"events": [asdict(e) for e in events], "cursor": latest}
            )
        elif method == "GET" and path == "/v1/events/stream":
            raw = headers.get("last-event-id")
            cursor = _cursor([raw] if raw else query.get("cursor"))
            await self._sse(receive, send, who, cursor)
        elif method == "GET" and path == "/v1/approvals":
            pending = await gw.pending(who)
            await _json(send, 200, {"approvals": [asdict(p) for p in pending]})
        elif method == "POST" and path.startswith("/v1/approvals/"):
            body = await _body(receive)
            interaction_id = path.removeprefix("/v1/approvals/")
            approve = body.get("approve", False)
            if not isinstance(approve, bool):
                raise BadRequest("approve must be true or false")
            reason = body.get("reason")
            answer_key = headers.get("idempotency-key") or body.get("idempotency_key")
            answer = await gw.answer(
                who,
                interaction_id,
                approve,
                str(reason) if reason is not None else None,
                str(answer_key) if answer_key else None,
            )
            await _json(send, 200, asdict(answer))
        elif method == "POST" and path == "/v1/cancel":
            body = await _body(receive)
            turn_id = body.get("turn_id")
            cancelled = await gw.cancel(who, str(turn_id) if turn_id else None)
            await _json(send, 200, asdict(cancelled))
        else:
            await _json(send, 404, {"error": "not_found"})

    async def _sse(
        self, receive: Receive, send: Send, who: Principal, cursor: int
    ) -> None:
        stream = self.gateway.follow(who, cursor)
        try:
            opened = await stream.__anext__()
        except BaseException:
            await stream.aclose()
            raise
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [
                    (b"content-type", b"text/event-stream"),
                    (b"cache-control", b"no-cache"),
                ],
            }
        )
        if opened.data:
            await send(
                {
                    "type": "http.response.body",
                    "body": _sse_frame(opened),
                    "more_body": True,
                }
            )
        disconnect = asyncio.ensure_future(_wait_disconnect(receive))
        try:
            while True:
                nxt: asyncio.Future[Event] = asyncio.ensure_future(stream.__anext__())
                waiting: set[asyncio.Future[Any]] = {nxt, disconnect}
                done, _ = await asyncio.wait(
                    waiting, return_when=asyncio.FIRST_COMPLETED
                )
                if disconnect in done:
                    nxt.cancel()
                    await asyncio.gather(nxt, return_exceptions=True)
                    return
                try:
                    ev = nxt.result()
                except (StopAsyncIteration, GatewayError, ConnectionError):
                    break
                await send(
                    {
                        "type": "http.response.body",
                        "body": _sse_frame(ev),
                        "more_body": True,
                    }
                )
            await send({"type": "http.response.body", "body": b""})
        finally:
            disconnect.cancel()
            await stream.aclose()


def _sse_frame(ev: Event) -> bytes:
    lines = []
    if ev.seq is not None:
        lines.append(f"id: {ev.seq}")
    lines.append(f"event: {ev.type}")
    lines.append("data: " + json.dumps({"turn_id": ev.turn_id, **ev.data}))
    return ("\n".join(lines) + "\n\n").encode("utf-8")


async def _wait_disconnect(receive: Receive) -> None:
    while True:
        msg = await receive()
        if msg["type"] == "http.disconnect":
            return


def _cursor(values: Optional[list[str]]) -> int:
    if not values:
        return 0
    try:
        return int(values[0])
    except ValueError:
        raise BadRequest(f"cursor {values[0]!r} is not an integer") from None


async def _body(receive: Receive) -> dict[str, Any]:
    chunks = []
    while True:
        msg = await receive()
        chunks.append(msg.get("body", b""))
        if not msg.get("more_body"):
            break
    raw = b"".join(chunks)
    if not raw:
        return {}
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        raise BadRequest("body is not JSON") from None
    if not isinstance(data, dict):
        raise BadRequest("body must be a JSON object")
    return data


async def _json(send: Send, status: int, payload: Any) -> None:
    body = json.dumps(payload).encode("utf-8")
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(body)).encode()),
            ],
        }
    )
    await send({"type": "http.response.body", "body": body})
