"""Gateway operations, each scoped to the authenticated principal that calls it."""

from __future__ import annotations

import hashlib
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, AsyncGenerator, Awaitable, Callable, Optional, TypeVar, cast

from borril import BorrilClient, BorrilEvent, BorrilRpcError, ResumeDecision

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
    """The connection dropped while a non-idempotent request was in flight."""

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
class AnswerRecord:
    """Who answered an approval, as the gateway recorded it.

    Attributes:
        interaction_id: The interaction answered.
        approved: Whether it was approved.
        answered_by: The principal that answered.
        at_ms: When the gateway accepted the answer.
        turn_id: The resumed turn.
    """

    interaction_id: str
    approved: bool
    answered_by: str
    at_ms: int
    turn_id: str


ClientFactory = Callable[[], BorrilClient]


@dataclass
class _Link:
    factory: ClientFactory
    client: Optional[BorrilClient] = None
    reconnects: int = 0

    async def get(self) -> BorrilClient:
        if self.client is None:
            client = self.factory()
            await client.connect()
            self.client = client
        return self.client

    async def reset(self) -> None:
        old, self.client = self.client, None
        self.reconnects += 1
        if old is not None:
            try:
                await old.close(drain_timeout=0.1)
            except Exception:
                pass

    async def call(
        self, op: Callable[[BorrilClient], Awaitable[T]], *, retry: bool = True
    ) -> T:
        try:
            return await op(await self.get())
        except (ConnectionError, OSError) as exc:
            await self.reset()
            if not retry:
                raise ConnectionLost(f"daemon connection lost: {exc}") from exc
            return await op(await self.get())


def _translate(exc: BorrilRpcError) -> GatewayError:
    text = exc.message
    if "too many requests waiting" in text:
        return Overloaded(text)
    if "is not suspended on interaction" in text or "idempotency key" in text:
        return Conflict(text)
    if exc.code == -32602:
        return BadRequest(text)
    return GatewayError(text)


@dataclass
class Gateway:
    """Serves one agent's sessions to authenticated end users.

    Each principal has exactly one session, whose key the gateway derives from
    the principal alone. The gateway connects to `borrild` with the `client`
    role, so a separate host process must have registered the agent.

    Attributes:
        socket: The daemon's Unix socket.
        agent: The agent's name, the template id the host registered.
        port: The agent's input port.
        label: The connection's label, which the daemon records as the
            answerer of every approval sent through this gateway.
    """

    socket: str | Path
    agent: str
    port: str = "chat"
    label: str = "gateway"
    rpc_timeout: float = 10.0
    _link: _Link = field(init=False)
    _answers: dict[str, list[AnswerRecord]] = field(init=False, default_factory=dict)

    def __post_init__(self) -> None:
        self._link = _Link(self._new_client)

    def _new_client(self) -> BorrilClient:
        return BorrilClient(
            socket=str(self.socket),
            host_id="gateway",
            role="client",
            label=self.label,
            auto_reconnect=True,
            rpc_timeout=self.rpc_timeout,
        )

    async def start(self) -> None:
        """Connects to the daemon."""
        await self._link.get()

    async def close(self) -> None:
        """Closes the daemon connection."""
        if self._link.client is not None:
            await self._link.client.close()
            self._link.client = None

    async def __aenter__(self) -> "Gateway":
        await self.start()
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.close()

    @property
    def reconnects(self) -> int:
        """How many times the gateway replaced a dead connection."""
        return self._link.reconnects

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
        self, op: Callable[[BorrilClient], Awaitable[T]], *, retry: bool = True
    ) -> T:
        try:
            return await self._link.call(op, retry=retry)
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
            lambda c: c.dispatch(
                inst,
                self.port,
                text,
                idempotency_key=idempotency_key,
                stream_id=_NO_STREAM,
            )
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
        res = await self._call(lambda c: c.inspect(inst))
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
        res = await self._call(lambda c: c.events_since(inst, cursor, limit))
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
        client = await self._link.get()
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
        inst = self.instance_for(principal)
        res = await self._call(lambda c: c.inspect(inst))
        info = res.get("instance") or {}
        raw = info.get("suspended_interaction")
        if not raw:
            return []
        payload = raw.get("payload") or {}
        return [
            PendingApproval(
                interaction_id=str(raw["interaction_id"]),
                kind=str(raw.get("kind") or ""),
                prompt=str(raw.get("prompt") or ""),
                tool_name=payload.get("tool_name"),
                args=dict(payload.get("args") or {}),
            )
        ]

    async def answer(
        self,
        principal: Principal,
        interaction_id: str,
        approve: bool,
        reason: Optional[str] = None,
    ) -> AnswerRecord:
        """Approves or rejects one of the principal's pending approvals.

        Args:
            principal: The authenticated user answering.
            interaction_id: The approval to answer.
            approve: `True` to approve, `False` to reject.
            reason: Why it was rejected, shown to the model.

        Returns:
            The gateway's record of the answer.

        Raises:
            Conflict: The approval is not pending in this principal's session,
                because it is stale, already answered or someone else's.
            ConnectionLost: The connection dropped before the daemon replied,
                so whether the answer was applied is unknown.
        """
        inst = self.instance_for(principal)
        decision = (
            ResumeDecision.approve()
            if approve
            else ResumeDecision.reject(reason or "rejected")
        )
        res = await self._call(
            lambda c: c.resume(inst, interaction_id, decision, stream_id=_NO_STREAM),
            retry=False,
        )
        record = AnswerRecord(
            interaction_id=interaction_id,
            approved=approve,
            answered_by=principal.user_id,
            at_ms=int(time.time() * 1000),
            turn_id=str(res.get("turn_id") or ""),
        )
        self._answers.setdefault(inst, []).append(record)
        return record

    def answers(self, principal: Principal) -> list[AnswerRecord]:
        """Returns the answers this gateway recorded for the principal's session.

        Args:
            principal: The authenticated user.

        Returns:
            The records, oldest first. They live only in this process.
        """
        return list(self._answers.get(self.instance_for(principal), []))

    async def cancel(self, principal: Principal) -> str:
        """Cancels the principal's running turn.

        Args:
            principal: The authenticated user.

        Returns:
            The daemon's status, such as `"cancelling"` or `"idle"`.
        """
        inst = self.instance_for(principal)
        res = await self._call(lambda c: c.cancel(inst))
        return str(res.get("status") or "")


def _event(ev: BorrilEvent) -> Event:
    return Event(
        seq=ev.event_seq if ev.is_terminal else None,
        type=ev.type,
        turn_id=ev.turn_id,
        data=dict(ev.data),
    )
