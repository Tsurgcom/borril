from __future__ import annotations

import asyncio
import re
import uuid
from pathlib import Path
from typing import Any, Callable, Optional, Sequence, TextIO

from .client import BorrilClient, _StreamClosed, _SubscriberSlot
from .events import (
    AgentEvent,
    Suspended,
    TurnCompleted,
    TurnFailed,
    TurnReply,
    parse_wire_event,
)
from .terminal import TerminalPrinter
from .tools import Tool
from .types import (
    BorrilEvent,
    BorrilSuspendedError,
    BorrilTurnError,
    ContentPart,
    ProviderSpec,
    ReasoningEffort,
    ResumeDecision,
    StreamMode,
)


def _slugify(value: str) -> str:
    slug = re.sub(r"[^a-zA-Z0-9_-]+", "_", value.strip()).strip("_")
    return slug or "agent"


async def _collect(
    stream: "TurnStream",
    on_event: Optional[Callable[[AgentEvent], Any]] = None,
) -> TurnReply:
    async with stream:
        async for ev in stream:
            if on_event is not None:
                on_event(ev)
            if isinstance(ev, TurnCompleted):
                return TurnReply(
                    text=ev.text,
                    output=ev.output,
                    usage=ev.usage,
                    cost=ev.cost,
                    turn_id=ev.turn_id,
                    instance_id=ev.instance_id,
                    event_seq=ev.event_seq,
                )
            if isinstance(ev, TurnFailed):
                raise BorrilTurnError(ev)
            if isinstance(ev, Suspended):
                raise BorrilSuspendedError(ev)
    raise RuntimeError("turn stream ended without a terminal event")


class TurnStream:
    def __init__(
        self,
        client: BorrilClient,
        instance_id: str,
        *,
        port_id: str,
        payload: Any = None,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        idle_timeout: Optional[float] = None,
        resume_interaction_id: Optional[str] = None,
        resume_decision: Optional[ResumeDecision] = None,
    ) -> None:
        self._client = client
        self._instance_id = instance_id
        self._port_id = port_id
        self._payload = payload
        self._attachments = attachments
        self._host_truth = host_truth
        self._idempotency_key = idempotency_key
        self._subscribe_deltas = subscribe_deltas
        self._idle_timeout = (
            client.stream_idle_timeout if idle_timeout is None else idle_timeout
        )
        self._resume_interaction_id = resume_interaction_id
        self._resume_decision = resume_decision

        self._slot: Optional[_SubscriberSlot] = None
        self._started = False
        self._closed = False
        self._terminal_seen = False
        self._cancelled = False
        self.turn_id: Optional[str] = None
        self._loop: Optional[asyncio.AbstractEventLoop] = None

    def __aiter__(self) -> "TurnStream":
        return self

    async def __aenter__(self) -> "TurnStream":
        await self._ensure_started()
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.aclose()

    async def _ensure_started(self) -> None:
        if self._started:
            return
        self._started = True
        self._loop = asyncio.get_running_loop()
        slot = _SubscriberSlot(
            queue=asyncio.Queue(maxsize=self._client.stream_queue_size)
        )
        self._slot = slot
        self._client._subscribe_slot(self._instance_id, slot)
        try:
            if (
                self._resume_interaction_id is not None
                and self._resume_decision is not None
            ):
                res = await self._client.resume(
                    self._instance_id,
                    self._resume_interaction_id,
                    self._resume_decision,
                    subscribe_deltas=self._subscribe_deltas,
                )
                self.turn_id = str(res.get("turn_id") or "") or None
            else:
                self.turn_id = await self._client.dispatch(
                    self._instance_id,
                    self._port_id,
                    self._payload,
                    attachments=self._attachments,
                    host_truth=self._host_truth,
                    idempotency_key=self._idempotency_key,
                    subscribe_deltas=self._subscribe_deltas,
                )
            slot.turn_id = self.turn_id
        except BaseException:
            self._cleanup_slot()
            self._closed = True
            raise

    def _cleanup_slot(self) -> None:
        if self._slot is not None:
            self._client._unsubscribe_slot(self._instance_id, self._slot)
            self._slot = None

    async def steer(self, content: str) -> dict[str, Any]:

        return await self._client.steer(self._instance_id, content)

    async def cancel(self, *, scope: str = "turn") -> None:

        if self._cancelled or self._terminal_seen:
            return
        self._cancelled = True
        if self._client._writer is not None and not self._client._closing:
            try:
                await self._client.cancel(self._instance_id, scope=scope)
            except Exception:
                pass

    async def aclose(self) -> None:

        if self._closed:
            return
        self._closed = True
        self._cleanup_slot()
        if self._started and not self._terminal_seen and not self._cancelled:
            await self.cancel()

    def __del__(self) -> None:

        if (
            self._started
            and not self._terminal_seen
            and not self._cancelled
            and not self._closed
        ):
            self._closed = True
            self._cleanup_slot()
            self._cancelled = True
            loop = self._loop
            if (
                loop is not None
                and not loop.is_closed()
                and self._client._writer is not None
                and not self._client._closing
            ):
                try:
                    loop.create_task(self._client.cancel(self._instance_id))
                except RuntimeError:
                    pass

    async def __anext__(self) -> AgentEvent:
        if self._closed or self._terminal_seen:
            raise StopAsyncIteration
        await self._ensure_started()
        assert self._slot is not None
        try:
            while True:
                item = await self._client._queue_get(
                    self._slot.queue, self._idle_timeout
                )
                if isinstance(item, _StreamClosed):
                    self._cleanup_slot()
                    self._closed = True
                    if item.error is not None:
                        raise item.error
                    raise ConnectionError("connection closed before turn completed")
                assert isinstance(item, BorrilEvent)
                if self.turn_id and item.turn_id and item.turn_id != self.turn_id:
                    continue
                if item.type == "tool.started" and not isinstance(
                    item.data.get("args"), dict
                ):
                    await self._client._wait_for_tool_args(
                        str(item.data.get("call_id", "")),
                        str(item.data.get("tool_name", "")),
                    )
                ev = parse_wire_event(
                    item.type,
                    item.instance_id,
                    item.turn_id,
                    item.data,
                    tool_args_by_call=self._client._tool_args_cache,
                    tool_results_by_call=self._client._tool_results_cache,
                )
                if item.is_terminal:
                    self._terminal_seen = True
                    self._cleanup_slot()
                    self._closed = True
                return ev
        except asyncio.CancelledError:
            self._cleanup_slot()
            self._closed = True
            if not self._terminal_seen and not self._cancelled:
                self._cancelled = True
                if self._client._writer is not None and not self._client._closing:
                    try:
                        asyncio.get_running_loop().create_task(
                            self._client.cancel(self._instance_id)
                        )
                    except RuntimeError:
                        pass
            raise


class Session:
    def __init__(self, agent: "Agent", key: str) -> None:
        self._agent = agent
        self.key = key
        self.instance_id = f"{agent.template_id}:{key}"

    def _normalize_payload(self, message: Any) -> Any:
        if isinstance(message, str):
            return {"message": message}
        return message

    def stream(
        self,
        message: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        timeout: Optional[float] = None,
    ) -> TurnStream:

        return TurnStream(
            self._agent.client,
            self.instance_id,
            port_id=self._agent.port_id,
            payload=self._normalize_payload(message),
            attachments=attachments,
            host_truth=host_truth,
            idempotency_key=idempotency_key,
            subscribe_deltas=subscribe_deltas,
            idle_timeout=timeout,
        )

    async def run(
        self,
        message: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:

        return await _collect(
            self.stream(
                message,
                attachments=attachments,
                host_truth=host_truth,
                idempotency_key=idempotency_key,
                subscribe_deltas=False,
                timeout=timeout,
            )
        )

    async def print(
        self,
        message: Any,
        *,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = False,
        out: Optional[TextIO] = None,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        printer = TerminalPrinter(out, reasoning=reasoning, tools=tools, usage=usage)
        printer.start_turn()
        return await _collect(
            self.stream(
                message,
                attachments=attachments,
                host_truth=host_truth,
                idempotency_key=idempotency_key,
                timeout=timeout,
            ),
            printer.handle,
        )

    def resume_stream(
        self,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        subscribe_deltas: bool = True,
        timeout: Optional[float] = None,
    ) -> TurnStream:

        return TurnStream(
            self._agent.client,
            self.instance_id,
            port_id=self._agent.port_id,
            subscribe_deltas=subscribe_deltas,
            idle_timeout=timeout,
            resume_interaction_id=interaction_id,
            resume_decision=decision,
        )

    async def resume(
        self,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        timeout: Optional[float] = None,
    ) -> TurnReply:

        return await _collect(
            self.resume_stream(
                interaction_id,
                decision,
                subscribe_deltas=False,
                timeout=timeout,
            )
        )

    async def steer(self, content: str) -> dict[str, Any]:
        return await self._agent.client.steer(self.instance_id, content)

    async def cancel(self, *, scope: str = "turn") -> dict[str, Any]:
        return await self._agent.client.cancel(self.instance_id, scope=scope)

    async def inspect(self) -> dict[str, Any]:
        return await self._agent.client.inspect(self.instance_id)

    async def history(self, *, after_seq: int = 0, limit: int = 100) -> dict[str, Any]:
        return await self._agent.client.instance_history(
            self.instance_id, after_seq=after_seq, limit=limit
        )

    async def fork(self, new_key: str) -> "Session":
        target = Session(self._agent, new_key)
        await self._agent.client.fork(self.instance_id, target.instance_id)
        return target


class Agent:
    def __init__(
        self,
        *,
        model: str,
        instructions: str = "",
        tools: Sequence[Tool | Callable[..., Any]] = (),
        name: Optional[str] = None,
        provider: Optional[ProviderSpec] = None,
        providers: Sequence[ProviderSpec] = (),
        fallback_model: Optional[str] = None,
        reasoning_effort: Optional[ReasoningEffort] = None,
        port_id: str = "chat",
        stream_mode: StreamMode = StreamMode.LIVE_TEXT,
        output_schema: Optional[dict[str, Any]] = None,
        max_steps_per_turn: int = 20,
        max_context_tokens: int = 128_000,
        idle_evict_ms: int = 30_000,
        db: str | Path = ":memory:",
        socket: Optional[str | Path] = None,
        borrild_bin: Optional[str | Path] = None,
        otel_file: Optional[str | Path] = None,
        client: Optional[BorrilClient] = None,
        rpc_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        host_id: str = "borril-agent",
    ) -> None:
        self.model = model
        self.instructions = instructions
        self.tools: list[Tool] = [t if isinstance(t, Tool) else Tool(t) for t in tools]
        self.template_id = _slugify(name) if name else f"agent_{uuid.uuid4().hex[:8]}"
        self.port_id = port_id
        self.stream_mode = stream_mode
        self.output_schema = output_schema
        self.fallback_model = fallback_model
        self.reasoning_effort = reasoning_effort
        self.max_steps_per_turn = max_steps_per_turn
        self.max_context_tokens = max_context_tokens
        self.idle_evict_ms = idle_evict_ms

        self._providers: list[ProviderSpec] = list(providers)
        if provider is not None:
            self._providers.append(provider)

        self._started = False
        self._owns_client = client is None
        if client is not None:
            self.client = client
        elif socket is not None:
            self.client = BorrilClient.connect_uds(
                socket,
                host_id=host_id,
                role="host",
                rpc_timeout=rpc_timeout,
                stream_idle_timeout=stream_idle_timeout,
            )
        else:
            self.client = BorrilClient.local(
                db=db,
                borrild_bin=borrild_bin,
                otel_file=otel_file,
                host_id=host_id,
                rpc_timeout=rpc_timeout,
                stream_idle_timeout=stream_idle_timeout,
            )

    async def start(self) -> "Agent":
        for prov in self._providers:
            self.client.add_provider(prov)
        for t in self.tools:
            self.client.add_tool(t)

        if self._owns_client:
            await self.client.connect()
        else:
            for prov in self._providers:
                await self.client.register_provider(prov)
            for t in self.tools:
                await self.client.register_tool(t)

        await self.client.upsert_template(
            id=self.template_id,
            model=self.model,
            instructions=self.instructions,
            tools=[t.name for t in self.tools],
            fallback_model=self.fallback_model,
            reasoning_effort=self.reasoning_effort,
            port_id=self.port_id,
            stream_mode=self.stream_mode,
            output_schema=self.output_schema,
            max_steps_per_turn=self.max_steps_per_turn,
            max_context_tokens=self.max_context_tokens,
            idle_evict_ms=self.idle_evict_ms,
        )
        self._started = True
        return self

    async def close(self) -> None:
        self._started = False
        if self._owns_client:
            await self.client.close()

    async def __aenter__(self) -> "Agent":
        return await self.start()

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    def session(self, key: str = "default") -> Session:

        return Session(self, key)

    def stream(
        self,
        message: Any,
        *,
        session: str = "default",
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnStream:
        return self.session(session).stream(
            message,
            attachments=attachments,
            host_truth=host_truth,
            idempotency_key=idempotency_key,
            timeout=timeout,
        )

    async def run(
        self,
        message: Any,
        *,
        session: str = "default",
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        return await self.session(session).run(
            message,
            attachments=attachments,
            host_truth=host_truth,
            idempotency_key=idempotency_key,
            timeout=timeout,
        )

    async def print(
        self,
        message: Any,
        *,
        session: str = "default",
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = False,
        out: Optional[TextIO] = None,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        return await self.session(session).print(
            message,
            reasoning=reasoning,
            tools=tools,
            usage=usage,
            out=out,
            attachments=attachments,
            host_truth=host_truth,
            idempotency_key=idempotency_key,
            timeout=timeout,
        )

    async def arepl(
        self,
        *,
        session: Optional[str] = None,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = True,
    ) -> None:
        from .repl import Repl

        owns_start = not self._started
        if owns_start:
            await self.start()
        try:
            await Repl(
                self, session=session, reasoning=reasoning, tools=tools, usage=usage
            ).run()
        finally:
            if owns_start:
                await self.close()

    def repl(
        self,
        *,
        session: Optional[str] = None,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = True,
    ) -> None:
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            pass
        else:
            raise RuntimeError(
                "Agent.repl() runs its own event loop; use `await agent.arepl()` "
                "inside async code"
            )
        try:
            asyncio.run(
                self.arepl(
                    session=session, reasoning=reasoning, tools=tools, usage=usage
                )
            )
        except KeyboardInterrupt:
            pass
