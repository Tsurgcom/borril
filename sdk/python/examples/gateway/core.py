"""Gateway operations, each scoped to the authenticated principal that calls it."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, AsyncGenerator, Awaitable, Callable, Optional, TypeVar, cast

from borril import (
    BorrilClient,
    BorrilConnectionLost,
    BorrilEvent,
    BorrilRpcError,
    ResumeDecision,
)
from borril.wire import (
    ALREADY_ANSWERED_CODE,
    IDEMPOTENCY_CONFLICT_CODE,
    INTERACTION_NOT_PENDING_CODE,
    OUT_OF_SCOPE_CODE,
)

T = TypeVar("T")

_NO_STREAM = "gateway-unrouted"


@dataclass(frozen=True)
class Principal:
    """An end user the web backend has already authenticated.

    Attributes:
        user_id: The backend's stable id for the user.
    """

    user_id: str


class GatewayError(Exception):
    """A gateway operation failed in a way the HTTP layer can report.

    Attributes:
        status: HTTP status to answer with.
        reason: Short machine-readable reason.
    """

    status = 502
    reason = "upstream"

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


class BadRequest(GatewayError):
    """The request is malformed."""

    status = 400
    reason = "bad_request"


class Conflict(GatewayError):
    """The request conflicts with the session's state."""

    status = 409
    reason = "conflict"


class CursorInvalid(GatewayError):
    """A follow cursor points past anything the session has stored."""

    status = 409
    reason = "cursor_invalid"


class ConnectionLost(GatewayError):
    """The daemon connection dropped and could not be restored in time."""

    status = 503
    reason = "connection_lost"


class Overloaded(GatewayError):
    """The daemon refused the request because the connection is saturated."""

    status = 503
    reason = "overloaded"


@dataclass(frozen=True)
class SendResult:
    """The turn a message started.

    Attributes:
        turn_id: The daemon's turn id; the same for a replayed idempotency key.
    """

    turn_id: str


@dataclass(frozen=True)
class Event:
    """One event of the principal's session.

    Attributes:
        seq: Durable position to resume after, or `None` for a live-only event.
        type: The event type, such as `"turn.completed"`.
        turn_id: The turn the event belongs to.
        data: The event's fields as the daemon sent them.
    """

    seq: Optional[int]
    type: str
    turn_id: str
    data: dict[str, Any]


@dataclass(frozen=True)
class PendingApproval:
    """A question the principal's session is waiting on.

    Attributes:
        interaction_id: Id to answer it with.
        kind: Interaction kind, such as `"tool_approval"`.
        prompt: Text to show the user.
        tool_name: The tool waiting for approval, if any.
        args: The tool call's arguments, if any.
    """

    interaction_id: str
    kind: str
    prompt: str
    tool_name: Optional[str]
    args: dict[str, Any]


@dataclass(frozen=True)
class Answer:
    """An answer the daemon applied to an approval.

    Attributes:
        interaction_id: The interaction answered.
        approved: Whether it was approved.
        turn_id: The resumed turn.
        replayed: Whether this was a retry of an answer already applied.
    """

    interaction_id: str
    approved: bool
    turn_id: str
    replayed: bool


@dataclass(frozen=True)
class Cancelled:
    """The outcome of a cancel.

    Attributes:
        cancelled: Whether a turn was cancelled.
        turn_id: The cancelled turn, or `None` when nothing was.
    """

    cancelled: bool
    turn_id: Optional[str]


_CONFLICT_CODES = frozenset(
    {
        IDEMPOTENCY_CONFLICT_CODE,
        ALREADY_ANSWERED_CODE,
        INTERACTION_NOT_PENDING_CODE,
        OUT_OF_SCOPE_CODE,
    }
)


def _translate(exc: BorrilRpcError) -> GatewayError:
    text = exc.message
    if "too many requests waiting" in text:
        return Overloaded(text)
    if exc.code in _CONFLICT_CODES:
        return Conflict(text)
    if exc.code == -32602:
        return BadRequest(text)
    return GatewayError(text)


@dataclass
class Gateway:
    """Serves one agent's sessions to authenticated end users.

    Each principal has exactly one session, whose key the gateway derives from
    the principal alone. The gateway connects to `borrild` with the `client`
    role, scoped to the `u-` keys it derives, so a separate host process must
    have registered the agent. Every request names the principal it acts for,
    and the daemon stores it with the messages and answers it sends.

    Attributes:
        socket: The daemon's Unix socket.
        agent: The agent's name, the template id the host registered.
        port: The agent's input port.
        label: The connection's label, shown with the principal as the `by`
            of what this gateway sends.
        rpc_timeout: Seconds to wait for each daemon reply.
        reconnect_timeout: Seconds to keep reconnecting after the daemon
            restarts before a request fails with `ConnectionLost`.
    """

    socket: str | Path
    agent: str
    port: str = "chat"
    label: str = "gateway"
    rpc_timeout: float = 10.0
    reconnect_timeout: float = 30.0
    _client: BorrilClient = field(init=False)

    def __post_init__(self) -> None:
        self._client = BorrilClient.connect_uds(
            self.socket,
            host_id="gateway",
            role="client",
            label=self.label,
            reconnect_timeout=self.reconnect_timeout,
            rpc_timeout=self.rpc_timeout,
            scope={"key_prefix": "u-"},
        )

    async def start(self) -> None:
        """Connects to the daemon."""
        await self._client.connect()

    async def close(self) -> None:
        """Closes the daemon connection."""
        await self._client.close()

    async def __aenter__(self) -> "Gateway":
        await self.start()
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.close()

    def instance_for(self, principal: Principal) -> str:
        """Returns the instance id of the principal's only session.

        Args:
            principal: The authenticated user.

        Returns:
            `agent:key`, with a key that encodes the user id so no user id can
            name another user's session.
        """
        if not principal.user_id:
            raise BadRequest("empty principal")
        digest = hashlib.sha256(principal.user_id.encode("utf-8")).hexdigest()
        return f"{self.agent}:u-{digest[:40]}"

    async def _call(
        self, principal: Principal, op: Callable[[BorrilClient], Awaitable[T]]
    ) -> T:
        try:
            return await op(self._client.acting_as(principal.user_id))
        except BorrilConnectionLost as exc:
            raise ConnectionLost(f"daemon connection lost: {exc}") from exc
        except BorrilRpcError as exc:
            raise _translate(exc) from exc

    async def send(
        self, principal: Principal, text: str, idempotency_key: str
    ) -> SendResult:
        """Starts a turn in the principal's session.

        Args:
            principal: The authenticated user.
            text: The user's message.
            idempotency_key: The client's key for this message; a retry with
                the same key returns the same turn.

        Returns:
            The started turn.

        Raises:
            BadRequest: The key or text is empty.
            Conflict: The key was used for a different message.
            Overloaded: The daemon connection is saturated.
        """
        if not idempotency_key or not text:
            raise BadRequest("text and idempotency_key are required")
        inst = self.instance_for(principal)
        turn_id = await self._call(
            principal,
            lambda c: c.dispatch(
                inst,
                self.port,
                text,
                idempotency_key=idempotency_key,
                stream_id=_NO_STREAM,
            ),
        )
        return SendResult(turn_id=turn_id)

    async def latest_seq(self, principal: Principal) -> int:
        """Returns the newest durable event position of the principal's session.

        Args:
            principal: The authenticated user.

        Returns:
            The position, `0` when nothing is stored.
        """
        inst = self.instance_for(principal)
        res = await self._call(principal, lambda c: c.inspect(inst))
        info = res.get("instance") or {}
        return int(info.get("latest_event_seq") or 0)

    async def check_cursor(self, principal: Principal, cursor: int) -> None:
        """Refuses a cursor the principal's session could not have produced.

        Args:
            principal: The authenticated user.
            cursor: The last durable position the caller has seen.

        Raises:
            CursorInvalid: The cursor is negative or past the latest event.
        """
        if cursor < 0:
            raise CursorInvalid(f"cursor {cursor} is negative")
        latest = await self.latest_seq(principal)
        if cursor > latest:
            raise CursorInvalid(f"cursor {cursor} is past the latest event {latest}")

    async def events(
        self, principal: Principal, cursor: int = 0, limit: int = 100
    ) -> tuple[list[Event], int]:
        """Returns the principal's durable events after a cursor.

        Args:
            principal: The authenticated user.
            cursor: The last position the caller has seen.
            limit: Most events to return.

        Returns:
            The events and the cursor to pass next.

        Raises:
            CursorInvalid: The cursor is past anything stored.
        """
        await self.check_cursor(principal, cursor)
        inst = self.instance_for(principal)
        res = await self._call(principal, lambda c: c.events_since(inst, cursor, limit))
        out: list[Event] = []
        for rec in res.get("events", []):
            raw = rec.get("event") or {}
            name = next(iter(raw), "unknown")
            out.append(
                Event(
                    seq=int(rec["event_seq"]),
                    type=name,
                    turn_id=str(rec.get("turn_id") or ""),
                    data=dict(raw.get(name) or {}),
                )
            )
        return out, int(res.get("latest_seq") or cursor)

    async def follow(
        self, principal: Principal, cursor: int = 0
    ) -> AsyncGenerator[Event, None]:
        """Yields the principal's stored events after a cursor, then live ones.

        Args:
            principal: The authenticated user.
            cursor: The last durable position the caller has seen.

        Yields:
            Each event; durable ones carry `seq` and come in `seq` order, once
            each, even when a live event overtakes the stored replay.

        Raises:
            CursorInvalid: The cursor is past anything stored.
        """
        await self.check_cursor(principal, cursor)
        inst = self.instance_for(principal)
        client = self._client
        stream = cast(
            AsyncGenerator[BorrilEvent, None],
            client.subscribe_stream(inst, after_seq=cursor, idle_timeout=None),
        )
        expected = cursor
        held: dict[int, Event] = {}
        try:
            async for ev in stream:
                out = _event(ev)
                if out.seq is None:
                    yield out
                    continue
                if out.seq <= expected:
                    continue
                held[out.seq] = out
                while expected + 1 in held:
                    expected += 1
                    yield held.pop(expected)
        finally:
            await stream.aclose()

    async def pending(self, principal: Principal) -> list[PendingApproval]:
        """Lists what the principal's session waits for a person to answer.

        Args:
            principal: The authenticated user.

        Returns:
            The pending approvals, empty when none.
        """
        key = self.instance_for(principal).split(":", 1)[1]
        listed = await self._call(
            principal,
            lambda c: c.list_instances(
                template_id=self.agent, lifecycle="suspended", key=key
            ),
        )
        out: list[PendingApproval] = []
        for info in listed:
            raw = info.get("suspended_interaction")
            if not raw:
                continue
            payload = raw.get("payload") or {}
            out.append(
                PendingApproval(
                    interaction_id=str(raw["interaction_id"]),
                    kind=str(raw.get("kind") or ""),
                    prompt=str(raw.get("prompt") or ""),
                    tool_name=payload.get("tool_name"),
                    args=dict(payload.get("args") or {}),
                )
            )
        return out

    async def answer(
        self,
        principal: Principal,
        interaction_id: str,
        approve: bool,
        reason: Optional[str] = None,
        idempotency_key: Optional[str] = None,
    ) -> Answer:
        """Approves or rejects one of the principal's pending approvals.

        The daemon stores the answer with the principal that gave it.

        Args:
            principal: The authenticated user answering.
            interaction_id: The approval to answer.
            approve: `True` to approve, `False` to reject.
            reason: Why it was rejected, shown to the model.
            idempotency_key: The client's key for this answer; a retry with
                the same key returns the applied answer again.

        Returns:
            The applied answer.

        Raises:
            Conflict: The approval is not pending in this principal's session,
                because it is stale, already answered or someone else's.
        """
        inst = self.instance_for(principal)
        decision = (
            ResumeDecision.approve()
            if approve
            else ResumeDecision.reject(reason or "rejected")
        )
        res = await self._call(
            principal,
            lambda c: c.resume(
                inst,
                interaction_id,
                decision,
                stream_id=_NO_STREAM,
                idempotency_key=idempotency_key,
            ),
        )
        return Answer(
            interaction_id=interaction_id,
            approved=approve,
            turn_id=str(res.get("turn_id") or ""),
            replayed=bool(res.get("replayed")),
        )

    async def cancel(
        self, principal: Principal, turn_id: Optional[str] = None
    ) -> Cancelled:
        """Cancels the principal's running turn, or one named turn.

        Args:
            principal: The authenticated user.
            turn_id: Cancel only this turn: running, suspended or queued.

        Returns:
            Whether a turn was cancelled, and which.
        """
        inst = self.instance_for(principal)
        res = await self._call(principal, lambda c: c.cancel(inst, turn_id=turn_id))
        return Cancelled(
            cancelled=bool(res.get("cancelled")), turn_id=res.get("turn_id")
        )


def _event(ev: BorrilEvent) -> Event:
    return Event(
        seq=ev.event_seq if ev.is_terminal else None,
        type=ev.type,
        turn_id=ev.turn_id,
        data=dict(ev.data),
    )
