from __future__ import annotations

import asyncio
import atexit
import os
import re
import threading
from datetime import datetime
from pathlib import Path
from typing import (
    Any,
    AsyncGenerator,
    Awaitable,
    Callable,
    Mapping,
    Optional,
    Protocol,
    Sequence,
    TextIO,
    TypeVar,
    Union,
    overload,
)

from .client import (
    BorrilClient,
    ProactiveCallback,
    ReplyCallback,
    _SubscriberSlot,
)
from .client_tokens import (
    ClientDetail,
    ClientPermission,
    ClientToken,
    ClientTokenInfo,
)
from .commands import Command, CommandInfo, CommandResult
from .dialogs import ASK_USER_TOOL, Confirmation, DialogAnswer
from .events import (
    AgentEvent,
    Suspended,
    TurnCompleted,
    TurnFailed,
    TurnReply,
    parse_wire_event,
)
from .limits import Limit, MoneyLimit, Profile
from .plugins import (
    McpServer,
    Plugin,
    PluginSource,
    WasmPlugin,
    _tool_definition,
    plugin_name,
    reload_entries,
    resolve_plugins,
)
from .prompts import PromptChoice, prompt_to_wire
from .sandbox import Sandbox
from .schedules import Interval, Schedule
from .skills import Skill, SkillSource, resolve_skills
from .subagents import Subagent, SubagentResult
from .terminal import TerminalPrinter
from .timekeeping import TimeSettings
from .tools import Tool
from .types import (
    PROPOSE_PLAN_TOOL,
    BorrilEvent,
    BorrilRpcError,
    BorrilSuspendedError,
    BorrilTurnError,
    CancelResult,
    CompactionReport,
    ContentPart,
    DailySpend,
    HistoryPage,
    InstanceInspection,
    NotebookConfig,
    NotebookDoc,
    NotebookEntry,
    NotebookUsage,
    PermissionMode,
    ProviderSpec,
    ReasoningEffort,
    ResumeDecision,
    RuleScope,
    ScopedRule,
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
                    budget_exhausted=ev.budget_exhausted,
                )
            if isinstance(ev, TurnFailed):
                raise BorrilTurnError(ev)
            if isinstance(ev, Suspended):
                raise BorrilSuspendedError(ev)
    raise RuntimeError("turn stream ended without a terminal event")


async def _cancel_quietly(
    client: BorrilClient, instance_id: str, turn_id: str, scope: str = "tree"
) -> None:
    if client._closing:
        return
    try:
        await client.cancel(instance_id, scope=scope, turn_id=turn_id)
    except Exception:
        pass


class TurnStream:
    """An async iterator of `AgentEvent`s for one turn.

    Returned by `Session.stream`, `Agent.stream`, `submit_stream`,
    `resume_stream` and `edit_stream`. The turn starts when iteration starts;
    use it with `async for event in stream:` or, to guarantee cleanup,
    `async with stream:`. It ends after a terminal event (`TurnCompleted`,
    `TurnFailed` or `Suspended`). While the turn runs, use `steer` to add a
    message, `cancel` to stop it, or `aclose` to stop reading and cancel it.
    Cancelling the task that reads the stream also cancels the turn.

    Attributes:
        turn_id: The turn's id, or `None` until the turn has started.
        command: For `submit_stream`, the result of the command the line ran
            instead of a turn, or `None`.
        undone: For `edit_stream`, the report of the turns the edit hid, as
            `Session.undo` returns it, or `None`.
    """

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
        prepare: Optional[Callable[[], Awaitable[None]]] = None,
        parse_commands: bool = False,
        edit_turn_id: Optional[str] = None,
    ) -> None:
        self._client = client
        self._parse_commands = parse_commands
        self.command: Optional[CommandResult] = None
        self._edit_turn_id = edit_turn_id
        self.undone: Optional[dict[str, Any]] = None
        self._prepare = prepare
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
        self._events: Optional[AsyncGenerator[BorrilEvent, None]] = None
        self._started = False
        self._closed = False
        self._terminal_seen = False
        self._cancelled = False
        self._cancel_scope = "tree"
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
            queue=asyncio.Queue(),
            limit=self._client.stream_queue_size,
            subscribe_deltas=self._subscribe_deltas,
            until_terminal=True,
        )
        self._slot = slot
        self._client._subscribe_slot(self._instance_id, slot)
        try:
            if self._prepare is not None:
                await self._prepare()
            if self._cancelled:
                self._closed = True
                await self._cleanup_slot()
                return
            starting = asyncio.ensure_future(self._start_turn(slot.stream_id))
            try:
                await asyncio.shield(starting)
            except asyncio.CancelledError:
                self._loop.create_task(self._cancel_when_started(starting))
                raise
            if self.command is not None:
                self._terminal_seen = True
                self._closed = True
                await self._cleanup_slot()
                return
            slot.turn_id = self.turn_id
            if self._cancelled:
                await self._send_cancel()
        except BaseException:
            await self._cleanup_slot()
            self._closed = True
            raise

    async def _start_turn(self, stream_id: str) -> None:
        if (
            self._resume_interaction_id is not None
            and self._resume_decision is not None
        ):
            resumed = await self._client.resume(
                self._instance_id,
                self._resume_interaction_id,
                self._resume_decision,
                subscribe_deltas=self._subscribe_deltas,
                stream_id=stream_id,
            )
            self.turn_id = resumed.turn_id or None
        elif self._parse_commands:
            res = await self._client.dispatch_line(
                self._instance_id,
                self._port_id,
                str((self._payload or {}).get("message", "")),
                idempotency_key=self._idempotency_key,
                subscribe_deltas=self._subscribe_deltas,
                stream_id=stream_id,
            )
            self.command = res.get("command")
            if self.command is None:
                self.turn_id = str(res.get("turn_id") or "") or None
        elif self._edit_turn_id is not None:
            res = await self._client.edit(
                self._instance_id,
                self._edit_turn_id,
                self._port_id,
                self._payload,
                attachments=self._attachments,
                host_truth=self._host_truth,
                subscribe_deltas=self._subscribe_deltas,
                stream_id=stream_id,
            )
            self.turn_id = str(res["turn_id"])
            self.undone = res.get("undone")
        else:
            self.turn_id = await self._client.dispatch(
                self._instance_id,
                self._port_id,
                self._payload,
                attachments=self._attachments,
                host_truth=self._host_truth,
                idempotency_key=self._idempotency_key,
                subscribe_deltas=self._subscribe_deltas,
                stream_id=stream_id,
            )

    async def _cancel_when_started(self, starting: "asyncio.Future[None]") -> None:
        await asyncio.wait({starting})
        if not starting.cancelled() and starting.exception() is None:
            await self._send_cancel()

    async def _send_cancel(self) -> None:
        if self.turn_id is not None:
            await _cancel_quietly(
                self._client, self._instance_id, self.turn_id, self._cancel_scope
            )

    async def _cleanup_slot(self) -> None:
        slot = self._slot
        self._slot = None
        if slot is not None:
            await self._client._teardown_slot(self._instance_id, slot)

    async def _close_events(self) -> None:
        events = self._events
        self._events = None
        if events is not None:
            try:
                await events.aclose()
            except Exception:
                pass

    async def steer(self, content: str) -> dict[str, Any]:
        """Adds a message to the running turn of this stream.

        Args:
            content: Text to add for the model.

        Returns:
            `{"applied": True, ...}` when the model will read it in this turn,
            or `{"applied": False, ...}` when the turn cannot take it.
        """
        return await self._client.steer(self._instance_id, content)

    async def cancel(self, *, scope: str = "tree") -> None:
        """Cancels this stream's turn, or keeps it from starting.

        Args:
            scope: `"tree"` cancels this turn and all the session's running
                subagents; `"turn"` cancels this turn and the subagents it is
                waiting for.
        """

        if self._cancelled or self._terminal_seen:
            return
        self._cancelled = True
        self._cancel_scope = scope
        if not self._started:
            self._closed = True
            return
        await self._send_cancel()

    async def aclose(self) -> None:
        """Closes the stream, cancelling the turn if it has not finished."""

        if self._closed:
            return
        self._closed = True
        await self._cleanup_slot()
        await self._close_events()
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
            self._cancelled = True
            slot = self._slot
            self._slot = None
            loop = self._loop
            client = self._client
            if slot is not None:
                client._unsubscribe_slot(self._instance_id, slot)
            if (
                loop is not None
                and not loop.is_closed()
                and client._writer is not None
                and not client._closing
            ):
                if slot is not None:
                    try:
                        loop.create_task(client._teardown_slot(self._instance_id, slot))
                    except RuntimeError:
                        pass
                if self.turn_id is not None:
                    try:
                        loop.create_task(
                            _cancel_quietly(client, self._instance_id, self.turn_id)
                        )
                    except RuntimeError:
                        pass

    async def __anext__(self) -> AgentEvent:
        if self._closed or self._terminal_seen:
            raise StopAsyncIteration
        await self._ensure_started()
        if self._closed:
            raise StopAsyncIteration
        assert self._slot is not None
        try:
            events = self._events
            if events is None:
                events = self._client._consume_stream(
                    self._slot,
                    self._instance_id,
                    idle_timeout=self._idle_timeout,
                    close_message="connection closed before turn completed",
                )
                self._events = events
            try:
                item = await events.__anext__()
            except StopAsyncIteration:
                self._terminal_seen = True
                await self._cleanup_slot()
                self._closed = True
                raise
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
            )
            if item.is_terminal:
                self._terminal_seen = True
                await self._cleanup_slot()
                self._closed = True
                await self._close_events()
            return ev
        except asyncio.CancelledError:
            self._closed = True
            if not self._terminal_seen and not self._cancelled:
                self._cancelled = True
                asyncio.get_running_loop().create_task(self._send_cancel())
            await self._cleanup_slot()
            raise
        except BaseException:
            await self._cleanup_slot()
            self._closed = True
            raise


class Session:
    """One durable conversation with an `Agent`.

    Obtain a session with `Agent.session(key)`. The same key always reopens
    the same stored conversation, including its history, pending interactions,
    schedules and subagents. Use `run` for one turn's final reply, `stream`
    for live events, or `print` to render a turn in the terminal.

    Attributes:
        key: Session key, such as a user id.
        template_id: Agent template the session belongs to.
        instance_id: `template_id:key`, the daemon's identifier for it.
    """

    def __init__(
        self,
        agent: "Agent",
        key: str,
        *,
        template_id: Optional[str] = None,
        timezone: Optional[str] = None,
    ) -> None:
        self._agent = agent
        self.key = key
        self.template_id = template_id or agent.template_id
        self.instance_id = f"{self.template_id}:{key}"
        self._pending_timezone = timezone

    async def _apply_pending_timezone(self) -> None:
        if self._pending_timezone is not None:
            await self.set_timezone(self._pending_timezone)

    async def set_timezone(self, timezone: Optional[str]) -> Optional[str]:
        """Sets the time zone that stamps this session's future messages.

        Stamps already in the history keep the zone they were written with.

        Args:
            timezone: IANA time zone such as `Europe/Berlin`, matched without
                regard to case, or `None` to use the agent's zone again.

        Returns:
            The canonical zone name, or `None` when cleared.

        Raises:
            BorrilRpcError: The zone is unknown.
        """
        canonical = await self._agent.client.set_timezone(
            self.template_id, self.key, timezone
        )
        self._pending_timezone = None
        return canonical

    async def set_permission_mode(
        self, mode: Optional[PermissionMode]
    ) -> PermissionMode:
        """Sets who approves this session's calls that need approval.

        Only the host sets a mode. Undo, redo and edit keep it.

        Args:
            mode: The session's mode, or `None` to use the agent's again.

        Returns:
            The mode the session's next call is decided in.

        Raises:
            BorrilRpcError: The session is being deleted.
        """
        return await self._agent.client.set_permission_mode(
            self.template_id, self.key, mode
        )

    async def permission_mode(self) -> PermissionMode:
        """Returns the permission mode this session's next call is decided in."""
        return await self._agent.client.permission_mode(self.template_id, self.key)

    async def add_permission_rule(
        self, rule: str, *, scope: RuleScope = RuleScope.CONVERSATION
    ) -> bool:
        """Adds an allow, ask or deny rule on a tool and its argument.

        See `BorrilClient.add_permission_rule` for the rule syntax and order.

        Args:
            rule: The rule, such as `bash(git status*)` or `read(~/.ssh/**)=deny`.
            scope: `CONVERSATION` for this session, or `DEVELOPER` for every
                session in the daemon.

        Returns:
            Whether the rule was new.

        Raises:
            BorrilRpcError: The rule or the scope doesn't parse.
        """
        return await self._agent.client.add_permission_rule(
            self.template_id, self.key, rule, scope=scope
        )

    async def remove_permission_rule(
        self, rule: str, *, scope: RuleScope = RuleScope.CONVERSATION
    ) -> bool:
        """Removes a permission rule and returns whether it was there.

        Args:
            rule: The rule as it was added, such as `bash(git status*)`.
            scope: Where it was added: `CONVERSATION` for this session, or
                `DEVELOPER` for every session in the daemon.

        Returns:
            Whether the rule was there.

        Raises:
            BorrilRpcError: The rule or the scope doesn't parse.
        """
        return await self._agent.client.remove_permission_rule(
            self.template_id, self.key, rule, scope=scope
        )

    async def permission_rules(self) -> list[ScopedRule]:
        """Returns the permission rules in effect, in the order they are tried."""
        return await self._agent.client.permission_rules(self.template_id, self.key)

    async def suggest_rule(self, suspended: Suspended) -> Optional[str]:
        """Suggests the rule an "always allow" answer to an approval would add.

        Args:
            suspended: The suspension asking for approval.

        Returns:
            A rule such as `bash(git status *)=allow`, or `None` when the
            suspension names no tool or the daemon cannot describe the call
            safely.
        """
        payload = suspended.payload if isinstance(suspended.payload, dict) else {}
        tool_name = payload.get("tool_name")
        if not isinstance(tool_name, str):
            return None
        return await self._agent.client.suggest_rule(
            self.template_id,
            self.key,
            tool_name,
            payload.get("args"),
            interaction_id=suspended.interaction_id,
        )

    async def approve_always(
        self,
        interaction_id: str,
        rule: str,
        *,
        scope: RuleScope = RuleScope.CONVERSATION,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        """Adds `rule` and approves the pending call, so matching calls run
        without asking from now on.

        When the daemon refuses the approval, for example because it was
        already answered or is unknown, a rule this call added is removed
        again before the error is raised.

        Args:
            interaction_id: The approval to answer.
            rule: The rule to add, usually from `suggest_rule`.
            scope: Where the rule applies.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply of the resumed turn.

        Raises:
            BorrilRpcError: The rule doesn't parse or the approval is unknown.
        """
        added = await self.add_permission_rule(rule, scope=scope)
        try:
            return await self.resume(
                interaction_id, ResumeDecision.approve(), timeout=timeout
            )
        except BorrilRpcError:
            if added:
                await self.remove_permission_rule(rule, scope=scope)
            raise

    async def approve_for_session(
        self,
        interaction_id: str,
        *,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        """Approves the pending tool call and lets this session call that
        tool again without asking.

        The daemon takes the tool from the pending approval and grants it
        only when this answer wins. Unlike `approve_always`, this adds no
        rule: the grant lives in the daemon's memory, ends when the daemon
        restarts or the session is cleared, and a changed tool definition
        asks again.

        Args:
            interaction_id: The tool approval to answer.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply of the resumed turn.

        Raises:
            BorrilRpcError: The approval is unknown, already answered, or not
                this session's own approval of a tool call.
            BorrilProtocolError: The daemon speaks a protocol below 0.17.
        """
        return await self.resume(
            interaction_id,
            ResumeDecision.approve_for_session(),
            timeout=timeout,
        )

    async def answer(
        self,
        interaction_id: str,
        answers: Sequence[DialogAnswer],
        *,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        """Answers the dialog the turn waits on and lets the turn go on.

        Read the dialog from the suspension's `dialog`. The answers to a
        question the model asked with `ask_user` become the call's result and
        never approve anything. A tool or plan approval takes the answer to
        its own dialog: `approve`, `always` (tool approvals, adding the
        suggested rule) or `reject`, with free text as the reason. The first
        valid answer from any client wins.

        Args:
            interaction_id: The interaction to answer.
            answers: One answer per question of the dialog.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply of the resumed turn.

        Raises:
            BorrilRpcError: The answers don't fit the dialog, or the turn is
                not waiting on that interaction.
        """
        return await self.resume(
            interaction_id, ResumeDecision.answer(answers), timeout=timeout
        )

    async def approve_plan(
        self,
        interaction_id: str,
        *,
        mode: Optional[PermissionMode] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        """Approves the plan the model proposed, ends plan mode and lets the
        turn go on.

        Reject a plan with `resume(interaction_id, ResumeDecision.reject(...))`;
        the session stays in plan mode and the model reads the feedback.

        Args:
            interaction_id: The plan approval to answer.
            mode: The mode the session continues in. `None` follows the
                agent's mode, or `ask` when that is plan.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply of the resumed turn.

        Raises:
            BorrilRpcError: The session isn't waiting on that plan approval,
                or `mode` is plan.
        """
        return await self.resume(
            interaction_id, ResumeDecision.approve_plan(mode), timeout=timeout
        )

    async def model_status(self) -> dict[str, Any]:
        """Returns the model this session runs on and the models it may switch to.

        Returns:
            `current`, `definition`, `overridden` and `allowed`, as
            `BorrilClient.model_status` returns them.
        """
        return await self._agent.client.model_status(self.template_id, self.key)

    async def switch_model(
        self,
        model: str,
        effort: Optional[ReasoningEffort] = None,
        *,
        confirm: Optional[Confirmation] = None,
    ) -> dict[str, Any]:
        """Switches this session to a model its agent allows, keeping its history.

        The switch applies from the session's next turn and survives restarts.
        An agent allows its own model and fallback, plus those it lists in
        `switchable_models`. When the conversation's context reaches
        `switch_confirm_context_tokens`, a switch to another model asks a
        person first, because the new model re-reads it uncached.

        Args:
            model: `provider/model`, or a model name only one allowed model has.
            effort: Reasoning effort, or `None` for the one the agent gives
                the model.
            confirm: The person's answer to the confirmation an earlier
                attempt raised, such as `error.confirm()`.

        Returns:
            The switch, with the context measured against the new model and
            the uncached prompt the next turn sends.

        Raises:
            BorrilConfirmationRequired: The switch waits for a person to
                confirm it; show its `dialog` and call again with `confirm`.
            BorrilRpcError: The agent does not allow the model or effort, the
                session is suspended on an interaction, or the person chose to
                keep the current model.
        """
        return await self._agent.client.switch_model(
            self.template_id, self.key, model, effort, confirm=confirm
        )

    async def set_reasoning_effort(self, effort: ReasoningEffort) -> dict[str, Any]:
        """Changes the reasoning effort of this session's model, from its next turn.

        Args:
            effort: An effort the model catalog lists for the model.

        Returns:
            The switch, as `switch_model` returns it.

        Raises:
            BorrilRpcError: The model does not support the effort, the agent
                sets its port's effort itself, or the session is suspended on
                an interaction.
        """
        return await self._agent.client.set_reasoning_effort(
            self.template_id, self.key, effort
        )

    async def reset_model(
        self, *, confirm: Optional[Confirmation] = None
    ) -> dict[str, Any]:
        """Puts this session back on its agent's model and effort, from its next turn.

        Args:
            confirm: The person's answer to the confirmation an earlier
                attempt raised.

        Returns:
            The switch, as `switch_model` returns it.

        Raises:
            BorrilConfirmationRequired: The switch waits for a person to
                confirm it, as with `switch_model`.
        """
        return await self._agent.client.reset_model(
            self.template_id, self.key, confirm=confirm
        )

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
        """Returns a stream that starts the turn on first iteration.

        Iterate with `async for` to receive text, reasoning, tool and terminal
        events. Use `run` if you only need the final reply.

        Args:
            message: Text, or a JSON payload dict for a custom input port.
            attachments: Images, PDFs or text files attached to the message.
            host_truth: Host-provided facts the model should treat as true.
            idempotency_key: Deduplicates retrying the same turn.
            subscribe_deltas: Whether to include text and reasoning deltas.
            timeout: Seconds the stream may stay silent before checking the
                daemon that the turn is still running or queued.

        Returns:
            A `TurnStream`; iterate or use `async with` on it.
        """
        return TurnStream(
            self._agent.client,
            self.instance_id,
            port_id=self._agent.port_id,
            prepare=self._apply_pending_timezone,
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
        """Runs one turn in this session and returns its final reply.

        Args:
            message: Text, or a JSON payload dict for a custom input port.
            attachments: Images, PDFs or text files attached to the message.
            host_truth: Host-provided facts the model should treat as true.
            idempotency_key: Deduplicates retrying the same turn.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The final `TurnReply`, with the answer text, structured output,
            usage and cost.

        Raises:
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting for a person; inspect
                `error.suspended` and continue with `answer`, `resume`,
                `approve_always` or `approve_plan`.
        """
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
        """Runs one turn, printing its text and details to the terminal.

        Args:
            message: Text, or a JSON payload dict for a custom input port.
            reasoning: Show the model's reasoning deltas.
            tools: Show tool calls and their results.
            usage: Print tokens and cost after the turn.
            out: Text stream to write to; defaults to stdout.
            attachments: Images, PDFs or text files attached to the message.
            host_truth: Host-provided facts the model should treat as true.
            idempotency_key: Deduplicates retrying the same turn.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The final `TurnReply`.

        Raises:
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting for a person.
        """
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
        """Resumes a suspended turn and streams its events.

        Args:
            interaction_id: The interaction the session is waiting on.
            decision: What to do, built with `ResumeDecision.approve()`,
                `.reject()`, `.answer()`, `.edit()` or `.approve_plan()`.
            subscribe_deltas: Whether to include text and reasoning deltas.
            timeout: Seconds the stream may stay silent before checking that
                the turn is still running.

        Returns:
            A `TurnStream` for the resumed turn.
        """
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
        """Resumes a suspended turn and waits for its final reply.

        Args:
            interaction_id: The interaction the session is waiting on.
            decision: What to do, built with `ResumeDecision.approve()`,
                `.reject()`, `.answer()`, `.edit()` or `.approve_plan()`.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The final `TurnReply`.

        Raises:
            BorrilRpcError: The interaction is unknown or the decision does not
                fit it.
            BorrilTurnError: The resumed turn failed.
            BorrilSuspendedError: The turn suspended on another interaction.
        """
        return await _collect(
            self.resume_stream(
                interaction_id,
                decision,
                subscribe_deltas=False,
                timeout=timeout,
            )
        )

    async def steer(self, content: str) -> dict[str, Any]:
        """Adds a message to the running turn.

        Args:
            content: The message for the model.

        Returns:
            `{"applied": True, ...}` when the model will read it in this turn.
            `applied` is `False` when no turn could read it: none is running, the
            turn is suspended on an interaction, or its final answer is being
            checked or committed. Send the text with `run` or `stream` then.
        """
        return await self._agent.client.steer(self.instance_id, content)

    async def submit(
        self,
        line: str,
        *,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply | CommandResult:
        """Sends a line the user typed, running slash commands in it.

        `/compact`, `/fork` and other session commands run on their own.
        Prompt and skill commands chain: `/review /tests fix this` loads
        both, then sends `fix this` as the message. A loaded skill stays
        loaded for the rest of the session. A line with no command is sent
        as it is. Only text sent through `submit` or `submit_stream` is read
        as a command.

        Args:
            line: The line as typed.
            idempotency_key: Deduplicates retries of the same line.
            timeout: Seconds the turn's stream may stay silent; see `stream`.

        Returns:
            The turn's reply, or the command's result when the line ran a
            session, handler or UI command. A `"ui"` result is left for the
            interface to handle, and `switch_to` names the session to
            continue in after `/new` or `/fork`.

        Raises:
            BorrilRpcError: The line names an unknown command, chains a
                command that must stand alone, or has invalid arguments.
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting on an interaction.
        """
        stream = self.submit_stream(
            line,
            idempotency_key=idempotency_key,
            subscribe_deltas=False,
            timeout=timeout,
        )
        await stream._ensure_started()
        if stream.command is not None:
            return stream.command
        return await _collect(stream)

    def submit_stream(
        self,
        line: str,
        *,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        timeout: Optional[float] = None,
    ) -> TurnStream:
        """Streams the turn a typed line starts, running slash commands in it.

        Works like `submit`. When the line ran a command instead of starting
        a turn, the stream ends at once and its `command` attribute holds
        the result.

        Args:
            line: The line as typed.
            idempotency_key: Deduplicates retries of the same line.
            subscribe_deltas: Also stream text and reasoning deltas.
            timeout: Seconds the stream may stay silent; see `stream`.

        Returns:
            A stream of the turn's events.
        """
        return TurnStream(
            self._agent.client,
            self.instance_id,
            port_id=self._agent.port_id,
            prepare=self._apply_pending_timezone,
            payload={"message": line},
            idempotency_key=idempotency_key,
            subscribe_deltas=subscribe_deltas,
            idle_timeout=timeout,
            parse_commands=True,
        )

    async def commands(self) -> list[CommandInfo]:
        """Lists the slash commands this session accepts.

        Returns:
            Every command with its kind, source and argument schema, for a
            menu.
        """
        return await self._agent.client.command_list(instance_id=self.instance_id)

    async def command(self, name: str, args: Any = None) -> CommandResult:
        """Runs a session, handler or UI command by name.

        Args:
            name: Command name without the `/`.
            args: Arguments matching the command's `args_schema`.

        Returns:
            The command's result.

        Raises:
            BorrilRpcError: The command is unknown, is a prompt or skill
                command (send those with `submit`), or its arguments are
                invalid.
        """
        return await self._agent.client.command_invoke(self.instance_id, name, args)

    async def undo(self, turns: int = 1) -> dict[str, Any]:
        """Takes back the last turns, as if they had not happened.

        The turns stay stored but hidden: the model no longer sees them, history
        leaves them out and export marks them. Their side effects stay, such as
        tools that ran, profile and memory writes, schedules and subagents.
        Subscribers get a `turns.undone` event.

        Args:
            turns: How many of the latest turns to take back.

        Returns:
            The report: `turn_ids` of the hidden turns, `side_effects` (the
            tool calls and profile writes they made, which stay), `from_seq`,
            `to_seq`, `marker_seq` and `op_id`.

        Raises:
            BorrilRpcError: A turn is running or the session is suspended on an
                interaction, messages are queued, a compaction is running,
                fewer turns can be undone, or a turn is part of a compaction
                summary. `data["refusal"]` names the reason.
        """
        return await self._agent.client.undo(self.instance_id, turns=turns)

    async def redo(self) -> dict[str, Any]:
        """Brings back the turns the last `undo` took back.

        Possible until the next message or compaction. Subscribers get a
        `turns.redone` event.

        Returns:
            The report, shaped like the one `undo` returns.

        Raises:
            BorrilRpcError: There is nothing to redo, or the session is busy.
        """
        return await self._agent.client.redo(self.instance_id)

    async def checkpoints(self) -> list[dict[str, Any]]:
        """Lists the turns whose project files can be restored, oldest first.

        Only agents with a plugin that keeps file checkpoints have any, such as
        `coding` on a daemon started with `--coding-root`.

        Returns:
            One dict per turn: `turn_id`, `at_ms`, `before` and `after` (whether
            the files before and after the turn are kept) and `changed` (the
            project-relative paths the turn changed).

        Raises:
            BorrilRpcError: The agent keeps no file checkpoints, or they can't
                work here, for example without `git`. `data["checkpoint"]` is
                `"unavailable"`.
        """
        return await self._agent.client.checkpoints(self.instance_id)

    async def restore_files(
        self,
        *,
        to: Optional[dict[str, str]] = None,
        dry_run: bool = False,
        force: Optional[list[str]] = None,
    ) -> dict[str, Any]:
        """Puts the project's files back to a checkpoint, or reports what would change.

        Undo, redo and edit move only the conversation. Call this afterwards,
        once the user agrees, to make the files match. Only files the agent
        changed are touched. A file that also changed outside the agent is a
        conflict, and nothing is restored while any remain unless each is
        listed in `force`. Files the agent did not create are never deleted.
        An edit starts its new turn at once, so restore before editing, with
        `to` set to the edited turn's `before` side.

        Args:
            to: `{"turn_id": ..., "side": "before" | "after"}`, or `None` to
                follow the head: before the first turn the last undo or edit
                took back, after the last turn a redo brought back, or else
                after the latest turn.
            dry_run: Only report what would change, and change nothing.
            force: Project-relative paths to restore despite a conflict.

        Returns:
            The plan: `target`, `changes` (each with `path` and `kind`, one of
            `modify`, `create` or `delete`), `conflicts` (paths changed outside
            the agent), `skipped` (paths left as they are, each with `path` and
            `reason`: `nested_repository`, `too_large` or `unsupported_name`
            for a name that is not valid UTF-8) and `applied` (whether files
            were changed).

        Raises:
            BorrilRpcError: A turn is running (`data["checkpoint"]` is
                `"busy"`), the target has no checkpoint (`"not_found"`), or
                checkpoints are unavailable (`"unavailable"`).
        """
        return await self._agent.client.restore_files(
            self.instance_id, to=to, dry_run=dry_run, force=force
        )

    def edit_stream(
        self,
        turn_id: str,
        message: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        subscribe_deltas: bool = True,
        timeout: Optional[float] = None,
    ) -> TurnStream:
        """Replaces the message of an earlier turn and streams the new turn.

        Every turn from `turn_id` on is hidden in the same write that queues
        the new message. The hidden turns cannot be redone. After the stream
        starts, its `undone` attribute holds the report `undo` would return.

        Args:
            turn_id: The turn whose user message is replaced.
            message: The new message, as for `stream`.
            attachments: Files or images sent with the message.
            host_truth: The host's current state for the model.
            subscribe_deltas: Also yield text and reasoning deltas.
            timeout: Seconds without an event before the stream gives up.

        Returns:
            The stream of the new turn.
        """
        return TurnStream(
            self._agent.client,
            self.instance_id,
            port_id=self._agent.port_id,
            prepare=self._apply_pending_timezone,
            payload=self._normalize_payload(message),
            attachments=attachments,
            host_truth=host_truth,
            subscribe_deltas=subscribe_deltas,
            idle_timeout=timeout,
            edit_turn_id=turn_id,
        )

    async def edit(
        self,
        turn_id: str,
        message: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        timeout: Optional[float] = None,
    ) -> TurnReply:
        """Replaces the message of an earlier turn and waits for the new reply.

        See `edit_stream` for what is hidden.

        Args:
            turn_id: The turn whose user message is replaced.
            message: The new message, as for `run`.
            attachments: Files or images sent with the message.
            host_truth: The host's current state for the model.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply of the new turn. `edit_stream` also gives the report of the
            replaced turns.

        Raises:
            BorrilRpcError: The turn cannot be edited now, for the reasons
                `undo` lists, or it has no visible user message.
        """
        return await _collect(
            self.edit_stream(
                turn_id,
                message,
                attachments=attachments,
                host_truth=host_truth,
                subscribe_deltas=False,
                timeout=timeout,
            )
        )

    async def compact(self, instructions: Optional[str] = None) -> CompactionReport:
        """Replaces the session's older history with a summary now.

        The recent turns stay verbatim. A running turn ends first, and a summary
        already being written is reused rather than started twice.

        Args:
            instructions: Added to the summary prompt, for example what to keep.

        Returns:
            The report described in `BorrilClient.instance_compact`.

        Raises:
            BorrilRpcError: The session is suspended on an interaction.
        """
        return await self._agent.client.instance_compact(
            self.template_id, self.key, instructions=instructions
        )

    async def cancel(self, *, scope: str = "tree") -> CancelResult:
        """Cancels the session's running turn, if any.

        Args:
            scope: `"tree"` cancels the current turn and all the session's
                running subagents; `"turn"` cancels the current turn and the
                subagents it is waiting for.

        Returns:
            Whether a turn was cancelled, and which.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._agent.client.cancel(self.instance_id, scope=scope)

    async def inspect(self) -> InstanceInspection:
        """Reads the session's state without loading it.

        Returns:
            Whether anything is stored and, in `instance`, the session's
            `lifecycle`, `active_turn`, `usage_summary` and `last_turn_usage`
            (tokens in and out, `tokens_cached` and `tokens_cache_write`,
            `total_cost_usd`), `context` (`tokens`, `compaction_threshold`,
            `context_window`; `None` while the session is not loaded),
            `idle_compaction_due_at_ms`, `last_model_call_at_ms` and
            `prompt_cache_expires_at_ms`.
        """
        return await self._agent.client.inspect(self.instance_id)

    async def history(self, *, after_seq: int = 0, limit: int = 100) -> HistoryPage:
        """Returns the session's stored history entries after a position.

        A tool result's entry keeps the details its tool attached for user
        interfaces in `entry["metadata"]["tool_details"]`; the model never
        sees them.

        Args:
            after_seq: Return entries after this position.
            limit: The most entries to return.

        Returns:
            The entries and the position to read the next page after.
        """
        return await self._agent.client.instance_history(
            self.instance_id, after_seq=after_seq, limit=limit
        )

    async def schedule(
        self,
        message: Any,
        *,
        at: Optional[datetime] = None,
        delay: Optional[Interval] = None,
        every: Optional[Interval] = None,
    ) -> Schedule:
        """Schedules a message to this session for later, once or repeatedly.

        The schedule is durable: with a database file it survives daemon restarts, and it
        wakes a hibernated session when it fires. The scheduled turn runs like any other,
        and its reply reaches `Agent.on_reply` callbacks.

        Args:
            message: Text, or a JSON payload as for `run`.
            at: Time of the first firing. A naive datetime is read as local time.
            delay: Delay until the first firing, as a timedelta or seconds.
            every: Repeat interval, as a timedelta or seconds, at least one second.
                Without `at` or `delay`, the first firing comes after one interval.

        Returns:
            The created schedule.

        Raises:
            ValueError: Both `at` and `delay` are given, or none of the three.
            BorrilRpcError: The daemon rejected the schedule.
        """
        await self._apply_pending_timezone()
        return await self._agent.client.schedule_create(
            self.template_id,
            self.key,
            self._normalize_payload(message),
            at=at,
            delay=delay,
            every=every,
            port_id=self._agent.port_id,
        )

    async def schedules(self) -> list[Schedule]:
        """Lists this session's active schedules, soonest first.

        Returns:
            Active schedules, including wake-ups the agent set itself.
        """
        return await self._agent.client.schedule_list(self.template_id, self.key)

    async def cancel_schedule(self, schedule_id: str) -> bool:
        """Cancels one of this session's schedules.

        Args:
            schedule_id: ID of the schedule, as in `Schedule.id`.

        Returns:
            True if an active schedule was cancelled, False if none matched.
        """
        return await self._agent.client.schedule_cancel(
            self.template_id, self.key, schedule_id
        )

    async def check_proactive(
        self, context: Optional[str] = None, *, force: bool = False
    ) -> dict[str, Any]:
        """Runs a proactive check for this session now, outside its schedule.

        The check follows the agent's `Proactive` settings: it respects active hours
        and the daily cap, and is skipped while a turn runs or the session is
        suspended on an interaction. A decision to act starts a turn that reaches `on_proactive`
        callbacks. Call it when something happens that the agent may need to act on,
        and pass the event as `context`.

        Args:
            context: An event the host just observed, such as "Flight LH 454 is
                delayed by 40 minutes.", at most 4000 characters. The model sees it
                next to the standing instructions, and a turn the check starts gets
                it too.
            force: Ignore active hours and the daily cap. A busy or suspended
                session is still skipped.

        Returns:
            The daemon's reply. `outcome` is `"acted"` (with `turn_id` and
            `message`), `"declined"` (with `well_formed`), `"skipped"` (with
            `reason`: `"outside_active_hours"`, `"daily_limit"`, `"busy"`,
            `"suspended"` or `"disabled"`) or `"failed"` (with `error`).

        Raises:
            BorrilRpcError: The agent is not registered with the daemon or
                `context` is too long.
        """
        return await self._agent.client.proactive_check(
            self.template_id, self.key, context=context, force=force
        )

    async def workspace(self) -> Path:
        """Returns this session's sandbox workspace directory, creating it if needed.

        The `sandbox` plugin mounts it at `/workspace`, so files the host
        writes here before a turn are there for the agent, and files the agent
        writes stay here between turns and restarts. The path is on the
        daemon's machine.

        Returns:
            The workspace directory.

        Raises:
            BorrilRpcError: The daemon has no built-in sandbox, or the agent
                uses neither `sandbox` nor `sandbox-net`.

        Examples:
            ```python
            workspace = await session.workspace()
            (workspace / "data.csv").write_text(export_csv())
            await session.run("Summarise data.csv")
            ```
        """
        return await self._agent.client.sandbox_workspace(self.template_id, self.key)

    async def subagents(self) -> list[Subagent]:
        """Lists the subagents this session's agent spawned, oldest first.

        Returns:
            Each subagent with its task, status and latest outcome. A subagent
            whose run was interrupted, by a cancelled turn or a daemon restart,
            is reported as `"stopped"` and keeps its work.
        """
        return await self._agent.client.subagent_list(self.template_id, self.key)

    async def resume_subagent(
        self,
        subagent_id: str,
        message: Optional[str] = None,
        *,
        timeout: Optional[float] = None,
    ) -> SubagentResult:
        """Continues one of this session's subagents and waits for the run to end.

        Args:
            subagent_id: ID of the subagent, as in `Subagent.id`.
            message: Instructions for a new turn after the subagent's history.
                Without one, a stopped subagent continues its task, a waiting one
                asks its interaction again on this session, and a completed one
                returns its stored result.
            timeout: Seconds to wait for the run, or `None` to wait until it ends.

        Returns:
            How the run ended.

        Raises:
            BorrilRpcError: This session has no such subagent, it is already
                running, or the message is too long.
        """
        return await self._agent.client.subagent_resume(
            self.template_id, self.key, subagent_id, message, timeout=timeout
        )

    async def answer_subagent(
        self,
        subagent_id: str,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        timeout: Optional[float] = None,
    ) -> SubagentResult:
        """Answers an interaction a waiting subagent asks for and waits for its run.

        The subagent may sit anywhere below this session. It continues the turn it
        suspended, with the decision applied to the interaction it asked about (an
        approval, a plan approval or an `ask_user` question). Use this once no turn
        of this session waits on the subagent, for example after the turn moved on
        or the daemon restarted. While a turn still waits, its question arrives as
        that turn's suspension, answered with `resume`.

        Args:
            subagent_id: ID of the subagent, as in `Subagent.id`.
            interaction_id: ID of the interaction, as in `Subagent.interaction`.
            decision: The decision to apply, built with `ResumeDecision.approve()`,
                `.reject()`, `.edit()`, `.answer()` or `.approve_plan()`.
            timeout: Seconds to wait for the run, or `None` to wait until it ends.

        Returns:
            How the run ended.

        Raises:
            BorrilRpcError: This session has no such subagent, it isn't waiting for
                `interaction_id`, or a turn of this session still waits on it.
        """
        return await self._agent.client.subagent_answer(
            self.template_id,
            self.key,
            subagent_id,
            interaction_id,
            decision,
            timeout=timeout,
        )

    async def stop_subagent(self, subagent_id: str) -> bool:
        """Stops a running subagent of this session and keeps its work.

        Args:
            subagent_id: ID of the subagent.

        Returns:
            True if the subagent was running and has stopped, False if it was not
            running.

        Raises:
            BorrilRpcError: This session has no such subagent.
        """
        return await self._agent.client.subagent_stop(
            self.template_id, self.key, subagent_id
        )

    async def discard_subagent(self, subagent_id: str) -> bool:
        """Deletes a subagent of this session, its own subagents and all their work.

        Args:
            subagent_id: ID of the subagent.

        Returns:
            True if the subagent was deleted, False if this session has no such
            subagent.
        """
        return await self._agent.client.subagent_discard(
            self.template_id, self.key, subagent_id
        )

    async def delete(self) -> dict[str, Any]:
        """Deletes everything stored for this session, so the agent forgets it.

        Stops the session and its subagents, then removes their history,
        queued messages, approvals, schedules, vault memories, artifacts,
        traces and plugin data such as the sandbox workspace. The session
        stays usable: its next message starts a new, empty conversation.

        Returns:
            What was removed, as described in `BorrilClient.instance_delete`.

        Raises:
            BorrilRpcError: The deletion failed. Retrying is safe.
        """
        return await self._agent.client.instance_delete(self.template_id, self.key)

    async def export(self) -> Optional[dict[str, Any]]:
        """Returns everything stored for this session and its subagents.

        Returns:
            The export as described in `BorrilClient.instance_export`, or `None` when
            nothing is stored.
        """
        return await self._agent.client.instance_export(self.template_id, self.key)

    async def client_token(
        self,
        *,
        allow: Optional[Sequence[ClientPermission]] = None,
        show: Optional[Sequence[ClientDetail]] = None,
        ttl: Optional[Interval] = None,
        principal: Optional[str] = None,
        host_truth: Optional[Mapping[str, Any]] = None,
    ) -> ClientToken:
        """Issues a token that lets this user's client reach this session only.

        The daemon stores only a hash of the token, so it can't be read again.
        Derive the session's key from your own login, never from what the client
        sends.

        Args:
            allow: What the client may do: `"read"` the conversation, `"send"`
                messages and answer questions, `"approve"` or reject tool calls.
                Defaults to `["read", "send"]`.
            show: What else the client may see: `"tools"` for the names of running
                tools, `"reasoning"`. Defaults to nothing.
            ttl: How long the token works, as a timedelta or seconds, from one
                minute to 24 hours. Defaults to 15 minutes.
            principal: Who holds the token, stored with what they send. Defaults
                to the principal of the request, or the session key.
            host_truth: Facts to send with each of the client's messages, as
                `host_truth` of `run`, at most 16 KiB of JSON.

        Returns:
            The new token.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
            BorrilRpcError: An argument is out of range.
        """
        return await self._agent.client.client_token_issue(
            self.template_id,
            self.key,
            allow=allow,
            show=show,
            ttl=ttl,
            principal=principal,
            host_truth=host_truth,
        )

    async def client_tokens(self) -> list[ClientTokenInfo]:
        """Lists this session's client tokens that still work, oldest first.

        Returns:
            What each token allows, without the token itself.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
        """
        return await self._agent.client.client_token_list(self.template_id, self.key)

    async def revoke_client_tokens(self, token_id: Optional[str] = None) -> int:
        """Revokes this session's client tokens, so they stop working at once.

        Call it when the user signs out. A turn that runs already goes on.

        Args:
            token_id: ID of the one token to revoke. Without it, all of the
                session's tokens are revoked.

        Returns:
            How many working tokens were revoked.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
        """
        return await self._agent.client.client_token_revoke(
            self.template_id, self.key, token_id
        )

    async def fork(self, new_key: str) -> "Session":
        """Forks this session's history into a new session key.

        Args:
            new_key: Key of the new session, which must not exist yet.

        Returns:
            The new `Session`, with the same agent template.

        Raises:
            BorrilRpcError: The key is invalid or already exists.
        """
        target = Session(self._agent, new_key, template_id=self.template_id)
        await self._agent.client.fork(self.instance_id, target.instance_id)
        return target

    async def notebook_get(self, path: str) -> Optional[NotebookDoc]:
        """Reads one document from this session's notebook, or `None` when absent.

        Args:
            path: Document path inside the notebook, with or without `%/`.

        Returns:
            The `NotebookDoc`, or `None` when absent.
        """
        return await self._agent.client.notebook_get(self.instance_id, path)

    async def notebook_put(
        self,
        path: str,
        content: str,
        *,
        pinned: bool = False,
        expected_rev: Optional[str] = None,
    ) -> NotebookDoc:
        """Creates or replaces a document in this session's notebook as the user or host.

        Args:
            path: Document path inside the notebook, with or without `%/`.
            content: The whole document text.
            pinned: Keep the document in the agent's context at all times.
            expected_rev: Store only when the document is still at this
                revision. `""` only creates and fails if the document exists;
                the `rev` of an earlier read fails if the document changed since.

        Returns:
            The stored `NotebookDoc`.
        """
        return await self._agent.client.notebook_put(
            self.instance_id,
            path,
            content,
            pinned=pinned,
            expected_rev=expected_rev,
        )

    async def notebook_delete(self, path: str) -> bool:
        """Deletes one document from this session's notebook.

        Args:
            path: Document path inside the notebook, with or without `%/`.

        Returns:
            `True` if a document existed and was deleted, otherwise `False`.
        """
        return await self._agent.client.notebook_delete(self.instance_id, path)

    async def notebook_list(self, prefix: Optional[str] = None) -> list[NotebookEntry]:
        """Lists the documents of this session's notebook in path order, without their text.

        Args:
            prefix: Only documents under this directory or path prefix.

        Returns:
            Matching `NotebookEntry` objects.
        """
        return await self._agent.client.notebook_list(self.instance_id, prefix=prefix)

    async def notebook_pinned(self) -> list[NotebookDoc]:
        """Returns all pinned notebook documents for this session in path order."""
        return await self._agent.client.notebook_pinned(self.instance_id)

    async def notebook_usage(self) -> NotebookUsage:
        """Returns how many documents this session's notebook holds and how large they are."""
        return await self._agent.client.notebook_usage(self.instance_id)

    async def get_artifact(
        self,
        artifact_id: str,
        *,
        byte_offset: int = 0,
        max_bytes: int = 1024 * 1024,
    ) -> Optional[dict[str, Any]]:
        """Fetches a durable artifact (such as one delivered by `send_file`).

        Args:
            artifact_id: Artifact id from `FileSent.artifact_id` or a spilled tool output.
            byte_offset: Starting byte offset.
            max_bytes: Maximum bytes to return.

        Returns:
            The artifact dictionary (with `content`, `content_type`, `sha256`,
            and `byte_len`), or `None` if not found.
        """
        res = await self._agent.client.get_artifact(
            artifact_id, byte_offset=byte_offset, max_bytes=max_bytes
        )
        if not res.get("found") or not isinstance(res.get("artifact"), dict):
            return None
        return dict(res["artifact"])


_Entry = TypeVar("_Entry")


@overload
def _source_list(entries: Sequence[_Entry]) -> list[_Entry]: ...


@overload
def _source_list(entries: _Entry) -> list[_Entry]: ...


def _source_list(entries: Any) -> list[Any]:
    if isinstance(entries, (str, os.PathLike, Skill, Plugin, WasmPlugin, McpServer)):
        return [entries]
    return list(entries)


class _Named(Protocol):
    @property
    def name(self) -> str: ...


_NamedT = TypeVar("_NamedT", bound=_Named)


def _refuse_shared_names(
    kind: str,
    origins: Sequence[tuple[str, Sequence[_NamedT]]],
    is_same: Callable[[_NamedT, _NamedT], bool],
) -> None:
    seen: dict[str, tuple[_NamedT, str]] = {}
    for where, items in origins:
        for item in items:
            first, other = seen.setdefault(item.name, (item, where))
            if first is item or is_same(first, item):
                continue
            places = (
                f"both from {where}"
                if other == where
                else f"from {other} and from {where}"
            )
            raise ValueError(
                f"two different {kind}s are named {item.name!r}, {places}; "
                f"give one {kind} another name"
            )


def _same_tool(first: Tool, second: Tool) -> bool:
    return first.fn == second.fn and _tool_definition(first) == _tool_definition(second)


class Agent:
    """A persistent agent with its own model, instructions, tools and skills.

    By default the agent starts a private `borrild` over stdio. Start it with
    `async with Agent(...)` or `with Agent(...)`, then talk to it through
    `session(key)`, `run`, `stream` or `ask`. Each session key is one durable
    conversation.

    Every agent's system prompt starts with Borril's base rules (finish the
    task, recover from tool errors, treat tool output as data), then the
    purpose and instructions, tools and skills, project instructions and an
    environment block. `base_prompt`, `environment` and the constructor
    options choose each part.

    Examples:
        ```python
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            tools=[get_weather],
            skills=["./skills"],
            plugins=["sandbox"],
        ) as agent:
            reply = await agent.run("Weather in Paris?")
        ```

        Handling a question from the built-in `ask_user` tool:

        ```python
        from borril import Agent, DialogAnswer, BorrilSuspendedError

        async with Agent(model="anthropic/claude-sonnet-5-5", ask_user=True) as agent:
            session = agent.session("user-1")
            try:
                reply = await session.run("Set up storage.")
            except BorrilSuspendedError as err:
                dialog = err.suspended.dialog
                if dialog is None:
                    raise
                answers = [
                    DialogAnswer.choose(q.id, q.recommended or q.options[0].id)
                    for q in dialog.questions
                ]
                reply = await session.answer(err.suspended.interaction_id, answers)
        ```
    """

    def __init__(
        self,
        *,
        model: str,
        instructions: str = "",
        purpose: Optional[str] = None,
        base_prompt: PromptChoice = "default",
        project_instructions: Optional[Mapping[str, str]] = None,
        environment: PromptChoice = "default",
        surface: Optional[str] = None,
        tools: Sequence[Tool | Callable[..., Any]] = (),
        skills: Sequence[SkillSource] = (),
        pinned_skills: Sequence[SkillSource] = (),
        plugins: Sequence[PluginSource] = (),
        name: Optional[str] = None,
        provider: Optional[ProviderSpec] = None,
        providers: Sequence[ProviderSpec] = (),
        fallback_model: Optional[str] = None,
        utility_model: Optional[str] = None,
        switchable_models: Sequence[str] = (),
        reasoning_effort: Optional[ReasoningEffort] = None,
        port_id: str = "chat",
        stream_mode: StreamMode = StreamMode.LIVE_TEXT,
        output_schema: Optional[dict[str, Any]] = None,
        max_steps_per_turn: Limit = None,
        max_turn_spend_usd: MoneyLimit = None,
        max_turn_model_calls: Limit = None,
        wrap_up_warning_at: Optional[float] = None,
        wrap_up_allowance_usd: Optional[float] = None,
        wrap_up_steps: Optional[int] = None,
        wrap_up_notice_amounts: Optional[bool] = None,
        max_subagent_depth: Limit = None,
        max_context_tokens: int = 400_000,
        compact_at_tokens: Optional[int] = 128_000,
        idle_evict_ms: int = 30_000,
        db: str | Path = ":memory:",
        socket: Optional[str | Path] = None,
        trusted_daemon_uid: Optional[int] = None,
        address: Optional[str] = None,
        auth_token: Optional[str] = None,
        tls_ca_file: Optional[str | Path] = None,
        borrild_bin: Optional[str | Path] = None,
        otel_file: Optional[str | Path] = None,
        client: Optional[BorrilClient] = None,
        rpc_timeout: float = 30.0,
        reconnect_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        host_id: str = "borril-agent",
        pool: Optional[str] = None,
        time: Optional[TimeSettings] = None,
        sandbox: Optional[Sandbox] = None,
        daemon_args: Sequence[str] = (),
        coding_secret_paths: Sequence[str] = (),
        subagents: Sequence["str | Agent"] = (),
        manage_subagents: bool = False,
        commands: Sequence[Command] = (),
        disabled_commands: Sequence[str] = (),
        permission_mode: Optional[PermissionMode] = None,
        judge_model: Optional[str] = None,
        profile: Optional[Profile | str] = None,
        propose_plan: bool = False,
        ask_user: bool = False,
        notebook: Optional[Union[bool, NotebookConfig]] = None,
    ) -> None:
        """Initializes the agent, preparing its client and configuration.

        Args:
            model: Model as `provider/model`, such as
                `"anthropic/claude-sonnet-5-5"`. The provider must be in the
                daemon's model catalog or registered through `provider` or
                `providers`.
            instructions: System instructions: the agent's role, after the base
                rules and the purpose.
            purpose: One line saying who the agent serves and what for, such as
                `"Coach the user through their first half marathon."`. It is
                shown right after the base rules, so the model reads every
                request through it.
            base_prompt: The harness rules at the start of the system prompt.
                `"default"` is Borril's text for any kind of agent, `"minimal"` a
                short version, `"none"` leaves them out, and a `CustomPrompt`
                replaces them with your own text.
            project_instructions: Project or app instructions by source, such as
                `{"AGENTS.md": text}`. They are ranked below the base rules and
                `instructions`.
            environment: The environment block at the end of the system prompt:
                `"default"` names the `surface` and explains the message time
                stamps, `"none"` leaves it out, and a `CustomPrompt` replaces it.
            surface: Where the agent is used, such as `"a chat app"`, named in the
                default environment block.
            tools: Functions or `Tool` objects the model can call. Plain
                functions are wrapped with `tool`, which reads the name and
                parameter descriptions from the function and its docstring.
            skills: Skills the model loads on demand with the built-in
                `load_skill` tool. Each entry is a `Skill`, a path to a skill
                directory containing `SKILL.md`, or a path to a directory of
                skill directories. Text files under a skill's `assets/` or
                `references/` are sent too, and the model reads them on demand
                with `read_skill_resource`.
            pinned_skills: Skills whose instructions are always in the prompt.
                Takes the same entries as `skills`. A skill listed in both is
                pinned.
            plugins: Plugins to enable. A bare name such as `"sandbox"` enables a
                plugin built into the daemon; `"sandbox-net"` is the same sandbox
                with network access, which the daemon offers only when started
                with `--sandbox-network`, as with `Sandbox(network=True)`. A
                `Plugin`, or a path to a plugin
                directory (starting with `.`, `~` or containing `/`), is loaded
                and registered once per connection however many agents use it.
                A path ending in `.wasm`, or a `WasmPlugin`, is a WebAssembly
                plugin, which the daemon loads once and shares. Use a
                `WasmPlugin` to set its limits. An `McpServer` connects the
                daemon to an MCP server and gives the agent its tools.
            name: Template id. Sessions are stored under it, so keep it stable to
                keep conversations across restarts. Required with a database
                file, `socket` or `client`, where conversations outlive the
                process or other agents share the daemon. Defaults to `"agent"`
                for an agent that starts its own in-memory daemon. Only ASCII
                letters, digits, `_` and `-`.
            provider: Convenience for one extra `ProviderSpec` to register
                when the agent starts, alongside `providers`. Its `id` must
                match the prefix of any `provider/model` used here.
            providers: Sequence of extra `ProviderSpec` providers registered
                when the agent starts, before the singular `provider`; if ids
                collide, the later registration wins. Use
                `ProviderSpec.scripted(...)` for offline replies or
                `ProviderSpec(...)` for a custom endpoint.
            fallback_model: Model as `provider/model` used when the primary
                model fails.
            utility_model: Model as `provider/model` that summarizes a
                transcript when the prompt cache has expired or the context
                overflowed. `None` uses the cheap model the catalog names for
                the primary model's provider, such as `claude-haiku-5-5` on
                `anthropic`. Pass the primary model to summarize on it instead.
            switchable_models: Extra models, as `provider/model`, that the host
                or the user may switch a session to with `Session.switch_model`.
                The model and the fallback model are always allowed; the model
                itself can never switch.
            reasoning_effort: How much reasoning to ask for from models that
                support it, as a `ReasoningEffort` value:
                `ReasoningEffort.NONE` (off, or the lowest supported level),
                `LOW`, `MEDIUM`, `HIGH`, `MAX` (highest), or `ADAPTIVE` (the
                provider's adaptive mode, for models that support it). `None`
                uses the model's default. Pass a `ReasoningEffort`, not a
                string. This setting applies to the primary and fallback models
                and pins the input port's effort, so
                `Session.set_reasoning_effort` and per-session effort switching
                are refused; leave it `None` if sessions should change effort
                themselves.
            port_id: Name of the agent's input port. The default `"chat"` is
                right for a single conversational agent; change it only when
                the host registers and routes several ports itself.
            stream_mode: How reply text is streamed: `LIVE_TEXT` (the default)
                streams as the model writes it, `BUFFERED_GATED` holds the reply
                until a verifier gate passes, and `LIVE_WITH_ROLLBACK` streams
                live and asks clients to roll back when a gate retry starts.
            output_schema: JSON Schema the model is asked to answer with. It
                is added to the prompt and requested as strict structured
                output where the provider supports it. Borril does not
                validate the reply, so check `TurnReply.output` yourself.
            max_steps_per_turn: Most model calls in one turn; the last one is
                told to answer. `None` leaves it to the daemon's profile: no limit
                in development, 50 in production. `UNLIMITED` lifts it.
            max_turn_spend_usd: Dollars one turn may spend, counting its
                subagents, the permission judge and compaction. Once reached the
                model is told to answer. `None` leaves it to the profile: $15 in
                development, $3 in production. `UNLIMITED` lifts it.
            max_turn_model_calls: Model calls one turn's whole subagent tree may
                make. `None` leaves it to the profile.
            wrap_up_warning_at: Share of the step and spend limits, from 0 to 1,
                at which every agent in the turn is told it is getting close to
                its limit. `None` leaves it to the profile (0.8).
            wrap_up_allowance_usd: Dollars the root agent may spend to wrap up
                once the turn reaches `max_turn_spend_usd`; no call ever passes
                the limit plus this allowance. 0 stops strictly at the limit.
                `None` leaves it to the profile: $10 in development, $2.50 in
                production.
            wrap_up_steps: Extra model calls the agent may use to wrap up once the
                turn reaches `max_steps_per_turn`. `None` leaves it to the
                profile (3).
            wrap_up_notice_amounts: Whether the limit notices tell the model the
                dollar amounts. `None` leaves it to the profile, which leaves them
                out.
            max_subagent_depth: How deep subagents may nest. `None` leaves it to
                the profile.
            max_context_tokens: The most context the agent uses, in tokens, even
                on a model with a larger window.
            compact_at_tokens: Context size at which Borril compacts the history,
                or earlier on a model with a smaller window. `None` waits until
                the window is almost full.
            idle_evict_ms: Milliseconds an idle session stays loaded before the
                daemon evicts it from memory; its state stays in the store.
            db: SQLite path for the private daemon, or `":memory:"` to keep
                conversations only for the life of the process.
            socket: Connect to a running daemon's Unix socket instead of
                starting a private daemon.
            trusted_daemon_uid: With `socket`, the uid the socket and the
                daemon process must belong to, for a daemon that runs as
                another user and lets this one connect with `--allow-uid`.
                `None` trusts only the current effective uid.
            address: Connect to a running daemon's TCP listener instead, as
                `HOST:PORT` for TLS or `tcp://HOST:PORT` for plaintext to a
                loopback address. See `BorrilClient.connect_tcp`.
            auth_token: With `address`, the token the daemon checks. `None`
                reads `BORRIL_AUTH_TOKEN`.
            tls_ca_file: With `address`, PEM file of the certificate authority
                that signed the daemon's certificate. `None` trusts the
                system's authorities.
            borrild_bin: Path to the `borrild` binary; `None` uses
                `BORRILD_BIN`, then the daemon bundled with the SDK, then `PATH`.
            otel_file: File the private daemon writes OpenTelemetry spans to.
            client: An existing `BorrilClient` to use instead of starting a
                daemon, for sharing one connection between agents. Tools on
                one client are keyed by name, so `start` refuses a tool whose
                name another agent on the client already uses for a
                different function.
            rpc_timeout: Seconds to wait for an ordinary daemon reply.
            reconnect_timeout: Seconds to keep reconnecting to `socket` after
                the daemon goes away, such as during a service restart, before
                requests raise `BorrilConnectionLost`.
            stream_idle_timeout: Seconds a turn stream may stay silent before the
                daemon is asked whether the turn is still running or queued. The
                stream gives up only if it is not.
            host_id: Host name reported to the daemon.
            pool: Join the host pool of this name, so that every worker
                process of a web app (`gunicorn -w 4`, several pods) hosts the
                agent on one daemon reached through `socket` or `address`. The
                daemon sends each tool call, gate, hook and reply callback to
                one live member, the one with the fewest calls in flight, and
                refuses a member whose tools, agents or hooks differ from the
                pool's. A call held by a member that exits fails as with one
                host; new calls go to the others. `None` makes this the only
                host. For a rolling deploy, pass a
                `BorrilClient(pool=..., takeover=True)` as `client`.
            time: How the agent keeps time: scheduling tools, message stamps,
                the default time zone, a turn budget and proactive wakes. `None`
                keeps the defaults: stamps on, UTC, no scheduling tools.
                With `TimeSettings(proactive=Proactive(...))` each session checks
                its standing instructions on an interval, or when
                `Session.check_proactive` reports an event, and starts a turn only
                when the model decides to act. Receive those turns with
                `on_reply`, or proactive lifecycle events with `on_proactive`
                (checks that decide not to act send nothing).
            sandbox: Limits, quota, expiry, workspace root, read-only mounts
                and network for the daemon's built-in sandbox (see `Sandbox`).
                It configures every agent on that private daemon; it does not
                enable the sandbox for this agent: also pass
                `plugins=["sandbox"]` or `plugins=["sandbox-net"]` (the latter
                needs `Sandbox(network=True)`). `None` keeps daemon defaults
                (offline). Cannot be combined with `socket` or `client`.
            daemon_args: Extra command-line flags for the private daemon.
            coding_secret_paths: Path patterns, such as `"secrets/**"` or
                `"~/.aws/**"`, of files the private daemon's built-in `coding`
                plugin treats as secret (`--coding-secret-path`). Their values
                are masked in reads and every later result, and `bash` refuses
                to print or copy them unless a person approves. Takes effect
                only when `daemon_args` also passes `--coding-root`. Cannot be
                combined with `socket` or `client`.
            profile: The private daemon's profile, `Profile.DEVELOPMENT` or
                `Profile.PRODUCTION` (or `"development"` / `"production"`).
                Production applies tighter defaults and startup checks,
                requiring a durable database and refusing misconfigured or
                unpriced models. `None` leaves it to `BORRIL_PROFILE`, then the
                config file `BORRIL_CONFIG` names, then development. Only for a
                private daemon; cannot be combined with `socket` or `client`.
            subagents: Agents, or their template ids, that the model may
                delegate to with the runtime-added `spawn_subagent` tool. An
                `Agent` object only contributes its `template_id`; it is not
                started or registered here, so the referenced template must
                already be registered on the same daemon or client (start child
                agents with `client=lead.client`). Each subagent is durable: it
                keeps its work when stopped and can be resumed.
            manage_subagents: Also give the model `list_subagents`,
                `resume_subagent` and `discard_subagent` for the subagents it
                spawned. Needs `subagents`; registration fails if it is empty.
                Spawning, resuming and discarding are mutating calls, so they
                are judged in `auto` and ask a person in `ask`.
            commands: Slash commands users can type, built with `Command` or
                the `@command` decorator. Parsed only by `Session.submit` and
                `submit_stream` (and the REPL/CLI); `run`, `stream` and `print`
                send text literally. Built-in commands such as `/compact` and
                one `/skill-name` per skill are always available; a command with
                the same name replaces one of them.
            disabled_commands: Command names to remove, without the leading `/`,
                including built-in ones.
            propose_plan: Give the model the built-in `propose_plan` tool.
                Enter plan mode with `permission_mode=PermissionMode.PLAN` or
                `Session.set_permission_mode`. In plan mode the model presents
                a plan as a suspension of kind `PLAN_APPROVAL_KIND` (catch
                `BorrilSuspendedError` or see a `Suspended` event); approve
                with `Session.approve_plan(interaction_id, mode=...)` or reject
                with `Session.resume(interaction_id, ResumeDecision.reject("..."))`.
                `False` leaves the tool out.
            ask_user: When `True`, give the model the built-in `ask_user` tool
                so it can ask a person one to four multiple-choice questions
                and wait for the answers. This is a Boolean switch, not a
                callback: the model writes the questions and options during the
                turn. Each question has 2 to 6 options (answers use option ids,
                not labels), optional multi-select, optional free text and an
                optional recommended option. With `run` or `resume`, catch
                `BorrilSuspendedError` and read `error.suspended.dialog`; with
                `stream`, watch for a `Suspended` event. Answer with
                `Session.answer(interaction_id, [DialogAnswer...])`, one
                `DialogAnswer` per question (`DialogAnswer.choose(q.id, *ids)`
                for choices or `DialogAnswer(question_id=q.id, text="...")` for
                free text). Decline with
                `Session.resume(interaction_id, ResumeDecision.reject("..."))`.
                An answer never approves anything; `False` (the default) leaves
                the tool out.
            permission_mode: Default approval mode for sessions without their
                own mode: `PermissionMode.ASK` (a person approves each call),
                `AUTO` (a judge model approves or denies and escalates to a
                person when unsure; behaves as `ASK` without a usable judge),
                `ALLOW_ALL` (runs calls without approval; requires
                `--confirm-allow-all` in production), or `PLAN` (read and plan
                only; pair with `propose_plan`). `None` leaves an existing
                template's mode unchanged; a new template starts in `AUTO`.
                Override per session with `Session.set_permission_mode`.
            judge_model: Model as `provider/model` that judges calls in `AUTO`
                mode. `None` uses the provider's utility model when the catalog
                has a cheaper one; otherwise no judge is available and `AUTO`
                falls back to `ASK`. Ignored in `ASK`, `PLAN` and `ALLOW_ALL`.
                Its provider must be registered and have credentials.

        Raises:
            ValueError: `base_prompt` or `environment` is not a known mode or a
                `CustomPrompt`; a skill or plugin path holds no valid skill or
                plugin; two different skills share a name; a plugin is listed
                twice; `name` holds a character other than an ASCII letter,
                digit, `_` or `-`; `name` is missing with a database file,
                `socket`, `address` or `client`; `profile` names no profile;
                `coding_secret_paths` holds an empty pattern; more than one of
                `socket`, `address` and `client` is given; `address` is not
                `HOST:PORT`; `pool` is empty or given without `socket` or
                `address`; or a database file, `borrild_bin`, `otel_file`,
                `sandbox`, `daemon_args`, `coding_secret_paths` or `profile`
                is given with `socket`, `address` or `client`, whose daemon
                was configured by whoever started it.
            TypeError: `sandbox` is not a `Sandbox`, `daemon_args` or
                `coding_secret_paths` is not a sequence of strings, or another
                option has the wrong type.
            OSError: A skill or plugin file cannot be read.

        Note:
            Fields validated by the daemon, such as model names, time zone,
            subagent references and production profile rules, are checked when
            `start()` registers the template and raise `BorrilRpcError` then,
            not in the constructor.
        """
        if sum(x is not None for x in (client, socket, address)) > 1:
            raise ValueError("pass only one of socket, address and client")
        if (auth_token is not None or tls_ca_file is not None) and address is None:
            raise ValueError("auth_token and tls_ca_file go with address")
        if pool is not None and socket is None and address is None:
            raise ValueError(
                "pool goes with socket or address; pass pool to the BorrilClient "
                "given as client"
            )
        remote = client is not None or socket is not None or address is not None
        if remote and (
            sandbox is not None
            or daemon_args
            or coding_secret_paths
            or profile is not None
            or str(db) != ":memory:"
            or borrild_bin is not None
            or otel_file is not None
        ):
            raise ValueError(
                "db, borrild_bin, otel_file, sandbox, daemon_args, "
                "coding_secret_paths and profile configure the daemon the agent "
                "starts; "
                "with socket, address or client, pass them to whoever starts "
                "that daemon"
            )
        self.model = model
        self.instructions = instructions
        self.purpose = purpose
        self.base_prompt = base_prompt
        self.project_instructions = dict(project_instructions or {})
        self.environment = environment
        self.surface = surface
        prompt_to_wire(base_prompt=base_prompt, environment=environment)
        self.tools: list[Tool] = [t if isinstance(t, Tool) else Tool(t) for t in tools]
        self._skill_sources = _source_list(skills)
        self._pinned_skill_sources = _source_list(pinned_skills)
        self._plugin_sources = _source_list(plugins)
        self.skills, self.pinned_skills = resolve_skills(
            self._skill_sources, self._pinned_skill_sources
        )
        self.plugins: list[str | Plugin | WasmPlugin | McpServer] = resolve_plugins(
            self._plugin_sources
        )
        if name is None and (remote or str(db) != ":memory:"):
            raise ValueError(
                "pass name= to an Agent with a database file, socket, address or client: "
                "its sessions are stored under the name, so a stable name keeps "
                "them across restarts and apart from other agents"
            )
        if name is not None and not re.fullmatch(r"[A-Za-z0-9_-]+", name):
            raise ValueError(
                f"invalid agent name {name!r}: use only ASCII letters, digits, "
                "'_' and '-'; sessions are stored under the name as it is"
            )
        self._named = name is not None
        self.template_id = name or "agent"
        self.port_id = port_id
        self.stream_mode = stream_mode
        self.output_schema = output_schema
        self.fallback_model = fallback_model
        self.utility_model = utility_model
        self.switchable_models = list(switchable_models)
        self.reasoning_effort = reasoning_effort
        self.max_steps_per_turn = max_steps_per_turn
        self.max_turn_spend_usd = max_turn_spend_usd
        self.max_turn_model_calls = max_turn_model_calls
        self.wrap_up_warning_at = wrap_up_warning_at
        self.wrap_up_allowance_usd = wrap_up_allowance_usd
        self.wrap_up_steps = wrap_up_steps
        self.wrap_up_notice_amounts = wrap_up_notice_amounts
        self.max_subagent_depth = max_subagent_depth
        self.max_context_tokens = max_context_tokens
        self.compact_at_tokens = compact_at_tokens
        self.idle_evict_ms = idle_evict_ms
        self.time = time
        self.subagents = [
            s.template_id if isinstance(s, Agent) else str(s) for s in subagents
        ]
        self.manage_subagents = manage_subagents
        self.commands: list[Command] = list(commands)
        self.disabled_commands: list[str] = list(disabled_commands)
        self.permission_mode = permission_mode
        self.judge_model = judge_model
        self.propose_plan = propose_plan
        self.ask_user = ask_user
        self.notebook = notebook

        self._providers: list[ProviderSpec] = list(providers)
        if provider is not None:
            self._providers.append(provider)

        self._started = False
        self._proactive_callbacks: list[ProactiveCallback] = []
        self._reply_callbacks: list[ReplyCallback] = []
        self._callback_templates: set[str] = set()
        self._sync_loop: Optional[asyncio.AbstractEventLoop] = None
        self._sync_lock = threading.Lock()
        self._owns_client = client is None
        if client is not None:
            self.client = client
        elif socket is not None:
            self.client = BorrilClient.connect_uds(
                socket,
                host_id=host_id,
                role="host",
                reconnect_timeout=reconnect_timeout,
                rpc_timeout=rpc_timeout,
                stream_idle_timeout=stream_idle_timeout,
                trusted_daemon_uid=trusted_daemon_uid,
                pool=pool,
            )
        elif address is not None:
            self.client = BorrilClient.connect_tcp(
                address,
                auth_token=auth_token,
                tls_ca_file=tls_ca_file,
                host_id=host_id,
                role="host",
                reconnect_timeout=reconnect_timeout,
                rpc_timeout=rpc_timeout,
                stream_idle_timeout=stream_idle_timeout,
                pool=pool,
            )
        else:
            self.client = BorrilClient.local(
                db=db,
                borrild_bin=borrild_bin,
                otel_file=otel_file,
                host_id=host_id,
                rpc_timeout=rpc_timeout,
                stream_idle_timeout=stream_idle_timeout,
                sandbox=sandbox,
                daemon_args=daemon_args,
                profile=profile,
                coding_secret_paths=coding_secret_paths,
            )

    async def start(self) -> "Agent":
        """Connects to the daemon and registers the agent.

        Registers the agent's providers, tools, skills and plugins, then
        creates its template. `async with Agent(...)` calls this for you.

        Skills and plugins given as paths, or loaded with `Skill.from_path`
        or `Plugin.from_path`, are read from disk again here and whenever
        the client reconnects to the daemon, so edits made since are
        registered. `Skill` and `Plugin` objects built in code are
        registered as they are.

        Against a daemon that is already running, skills and plugins that
        changed since it last saw them are registered as new versions, and
        the template replaces the previous one under the same name, so new
        sessions use the new versions. Sessions the daemon still holds
        loaded keep the versions they started with until they hibernate.

        Returns:
            The agent itself.

        Raises:
            ValueError: A skill or plugin path no longer holds a valid skill
                or plugin, two different tools or two different skills of the
                agent and its plugins share a name, or the shared `client`
                already has a different tool under one of this agent's tool
                names.
            OSError: A skill or plugin file cannot be read.
            BorrilRpcError: The daemon rejected a tool, skill, plugin or the
                template.
        """
        self._attach_callbacks(self.template_id)
        self.skills, self.pinned_skills = resolve_skills(
            reload_entries(self._skill_sources),
            reload_entries(self._pinned_skill_sources),
        )
        self.plugins = resolve_plugins(reload_entries(self._plugin_sources))
        host_tools = self._host_tools()
        all_skills = [*self.skills, *self.pinned_skills]
        host_plugins = [p for p in self.plugins if isinstance(p, Plugin)]
        wasm_plugins = [p for p in self.plugins if isinstance(p, WasmPlugin)]
        mcp_servers = [p for p in self.plugins if isinstance(p, McpServer)]
        plugin_skills = [
            (f"plugin {p.name!r}", [*p.skills, *p.pinned_skills]) for p in host_plugins
        ]
        _refuse_shared_names(
            "skill",
            [("the agent's skills", all_skills), *plugin_skills],
            lambda first, second: first == second,
        )
        _refuse_shared_names(
            "tool",
            [
                ("the agent's tools", self.tools),
                *(
                    (f"command '/{c.name}'", [c.handler])
                    for c in self.commands
                    if c.handler is not None
                ),
                *((f"plugin {p.name!r}", p.tools) for p in host_plugins),
            ],
            _same_tool,
        )
        claims: list[tuple[Tool, object]] = [
            *((t, self) for t in host_tools),
            *((t, p._path or self) for p in host_plugins for t in p.tools),
        ]
        owners = self.client._tool_owners
        for t, owner in claims:
            held = self.client._tools.get(t.name)
            current = owners.get(t.name)
            if (
                held is not None
                and held.fn is not t.fn
                and current is not self
                and current != owner
            ):
                raise ValueError(
                    f"the client already has a different tool named "
                    f"{t.name!r}, from another agent sharing it; agents on "
                    "one client share tools by name, so give the tools "
                    "different names"
                )
        for t, owner in claims:
            if owners.get(t.name, self) is self:
                owners[t.name] = owner
        if self._owns_client:
            for prov in self._providers:
                self.client.add_provider(prov)
            for t in host_tools:
                self.client.add_tool(t)
            for sk in all_skills:
                self.client.add_skill(sk)
            for plugin in host_plugins:
                self.client.add_plugin(plugin)
            for server in mcp_servers:
                self.client.add_mcp_server(server)

        try:
            if self._owns_client:
                await self.client.connect()
            else:
                await self.client._register_definitions(
                    providers=self._providers,
                    skills=all_skills,
                    tools=host_tools,
                    plugins=host_plugins,
                    mcp_servers=mcp_servers,
                    include_hooks=self.client._hooks_unsent,
                )
            for wasm in wasm_plugins:
                await self.client.load_wasm_plugin(wasm)

            await self._upsert_template(self.template_id, self.model)
        except BaseException:
            if self._owns_client:
                try:
                    await self.client.close()
                except Exception:
                    pass
            raise
        self._started = True
        return self

    def _host_tools(self) -> list[Tool]:
        return [
            *self.tools,
            *(c.handler for c in self.commands if c.handler is not None),
        ]

    def _attach_callbacks(self, template_id: str) -> None:
        if template_id in self._callback_templates:
            return
        self._callback_templates.add(template_id)
        for callback in self._proactive_callbacks:
            self.client.on_proactive(template_id, callback)
        for reply_callback in self._reply_callbacks:
            self.client.on_reply(template_id, reply_callback)

    async def _upsert_template(self, template_id: str, model: str) -> None:
        await self.client.upsert_template(
            id=template_id,
            model=model,
            instructions=self.instructions,
            tools=[t.name for t in self.tools]
            + ([PROPOSE_PLAN_TOOL] if self.propose_plan else [])
            + ([ASK_USER_TOOL] if self.ask_user else []),
            skills=[sk.name for sk in self.skills],
            pinned_skills=[sk.name for sk in self.pinned_skills],
            fallback_model=self.fallback_model,
            utility_model=self.utility_model,
            switchable_models=self.switchable_models,
            reasoning_effort=self.reasoning_effort,
            port_id=self.port_id,
            stream_mode=self.stream_mode,
            output_schema=self.output_schema,
            max_steps_per_turn=self.max_steps_per_turn,
            max_turn_spend_usd=self.max_turn_spend_usd,
            max_turn_model_calls=self.max_turn_model_calls,
            wrap_up_warning_at=self.wrap_up_warning_at,
            wrap_up_allowance_usd=self.wrap_up_allowance_usd,
            wrap_up_steps=self.wrap_up_steps,
            wrap_up_notice_amounts=self.wrap_up_notice_amounts,
            max_subagent_depth=self.max_subagent_depth,
            max_context_tokens=self.max_context_tokens,
            compact_at_tokens=self.compact_at_tokens,
            idle_evict_ms=self.idle_evict_ms,
            time=self.time,
            plugins=[plugin_name(p) for p in self.plugins],
            subagents=self.subagents,
            manage_subagents=self.manage_subagents,
            commands=self.commands,
            disabled_commands=self.disabled_commands,
            permission_mode=self.permission_mode,
            judge_model=self.judge_model,
            purpose=self.purpose,
            base_prompt=self.base_prompt,
            project_instructions=self.project_instructions,
            environment=self.environment,
            surface=self.surface,
            notebook=self.notebook,
        )

    async def close(self) -> None:
        """Closes the agent's connection and stops a private daemon if it owns it.

        Stored conversations are kept. Call this or use `async with` when done.
        """
        self._started = False
        if self._owns_client:
            await self.client.close()

    async def __aenter__(self) -> "Agent":
        return await self.start()

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    def on_proactive(self, callback: ProactiveCallback) -> ProactiveCallback:
        """Calls `callback` for each proactive turn of this agent's sessions.

        The callback receives a `ProactiveEvent` when a proactive turn starts,
        stops on a suspension, or finishes, and when a check fails.
        Checks that decide not to act send nothing. The callback may be a plain
        function or a coroutine function; it runs as its own task on the event
        loop, so keep plain functions quick. Borril never contacts users itself:
        the callback decides whether a proactive reply becomes a notification.
        Events other than `"turn_started"` are stored, so those from while the
        host was away or from recovery after a restart arrive once the agent
        starts, and a reconnect delivers each of them once. Usable as a
        decorator.

        Args:
            callback: Function or coroutine function taking a `ProactiveEvent`.

        Returns:
            The callback, unchanged.

        Examples:
            ```python
            agent = Agent(
                model="anthropic/claude-sonnet-5-5",
                time=TimeSettings(
                    timezone="Europe/Berlin",
                    proactive=Proactive(
                        every=timedelta(hours=2),
                        instructions="Remind the user of deadlines due today.",
                        active_hours=("08:00", "21:00"),
                    ),
                ),
            )

            @agent.on_proactive
            async def notify(event: ProactiveEvent) -> None:
                if event.kind == "turn_finished" and event.text:
                    await push_to_user(event.key, event.text)
            ```
        """
        self._proactive_callbacks.append(callback)
        for template_id in self._callback_templates:
            self.client.on_proactive(template_id, callback)
        return callback

    def on_reply(self, callback: ReplyCallback) -> ReplyCallback:
        """Calls `callback` with the reply of every turn the host did not start.

        Those are turns started by a schedule, including reminders the agent
        set with `schedule_wakeup`, and turns started by proactive checks. The
        callback receives a `Reply` when such a turn ends or stops on a
        suspension; turns the host started through `run`, `stream` or `print`
        never reach it. Replies come from the daemon's store, starting when the
        daemon started, so none is lost while the host is busy or reconnecting,
        and each arrives once. Borril never contacts users itself: the callback
        decides how a reply reaches them. It may be a plain function or a
        coroutine function and runs as its own task. Usable as a decorator.

        Args:
            callback: Function or coroutine function taking a `Reply`.

        Returns:
            The callback, unchanged.

        Examples:
            ```python
            agent = Agent(
                name="assistant",
                model="anthropic/claude-sonnet-5-5",
                time=TimeSettings(scheduling=True),
            )

            @agent.on_reply
            async def deliver(reply: Reply) -> None:
                if reply.text:
                    await push_to_user(reply.key, reply.text)
            ```
        """
        self._reply_callbacks.append(callback)
        for template_id in self._callback_templates:
            self.client.on_reply(template_id, callback)
        return callback

    def session(
        self, key: str = "default", *, timezone: Optional[str] = None
    ) -> Session:
        """Returns the durable conversation with the given key.

        Args:
            key: Session key, such as a user id. The same key always names the
                same conversation.
            timezone: IANA time zone such as `Europe/Berlin` for this session's
                message stamps. It is sent to the daemon before the session's
                next message or schedule, and overrides the agent's
                `TimeSettings.timezone`.

        Returns:
            The session.
        """
        return Session(self, key, timezone=timezone)

    async def delete_user(self, key: str) -> list[dict[str, Any]]:
        """Deletes everything the daemon stores under a session key, in every agent.

        Use it when a user asks for their data to be erased. It deletes the
        session with this key in each agent of the daemon, not only this one,
        with their subagents, as `Session.delete` does.

        Args:
            key: Session key, such as a user id.

        Returns:
            One deletion report for each session that had data stored.

        Raises:
            BorrilRpcError: A deletion failed. Retrying is safe.
        """
        return await self.client.instance_delete_key(key)

    async def delete(self) -> dict[str, Any]:
        """Deletes everything stored for this agent, for every user.

        This is destructive and cannot be undone. It deletes every session of
        this agent, whatever its key, with their subagents, history, queued
        messages, approvals, schedules, vault memories, artifacts, traces and
        plugin data, as `Session.delete` does for one session. Other agents'
        sessions are kept. The agent's definition is your code and is not
        touched: the agent stays registered and usable, and a later message
        starts a new, empty conversation.

        Returns:
            `agent` and `deleted`, one deletion report for each session that
            had data stored, ordered by instance id.

        Raises:
            BorrilRpcError: A deletion failed. Retrying is safe.
        """
        return await self.client.delete_agent(self.template_id)

    async def daily_spend(self, key: str) -> DailySpend:
        """Returns what a user spent in the last 24 hours and their daily cap.

        The spend counts every agent of the daemon and their subagents,
        including scheduled and proactive turns.

        Args:
            key: Session key, such as a user id.

        Returns:
            The spend, the cap that applies and when it resets.

        Raises:
            BorrilRpcError: The daemon could not read the spend.
        """
        return await self.client.user_daily_spend(key)

    async def set_daily_spend_cap(self, key: str, cap_usd: MoneyLimit) -> DailySpend:
        """Overrides a user's daily spend cap, such as for a paid tier.

        When a user reaches the cap, new turns raise `BorrilDailyLimitError`
        until enough of the last 24 hours' spend leaves the window. A turn
        already running finishes.

        Args:
            key: Session key, such as a user id.
            cap_usd: The cap in dollars, `UNLIMITED` to lift it, or `None` to
                remove the override so the daemon's limit applies again.

        Returns:
            The user's spend under the new cap.

        Raises:
            BorrilRpcError: The key was empty or the cap could not be stored.
        """
        return await self.client.user_set_daily_spend_cap(key, cap_usd)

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
        """Returns a stream that starts a turn in the selected session on iteration.

        See `Session.stream` for the turn options. Deltas are enabled.

        Args:
            message: Text or a payload for a custom input port.
            session: Conversation key, defaulting to `"default"`.

        Returns:
            A `TurnStream`; iterate or use `async with` on it.
        """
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
        """Runs one turn in a session and returns its final reply.

        See `Session.run` for the turn options.

        Args:
            message: Text or a payload for a custom input port.
            session: Conversation key, defaulting to `"default"`.

        Returns:
            The final `TurnReply`.

        Raises:
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting for a person; inspect
                `error.suspended` and answer or resume it.
        """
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
        """Runs one turn in a session, printing its text and details to the terminal.

        See `Session.print` for the turn and display options.

        Args:
            message: Text or a payload for a custom input port.
            session: Conversation key, defaulting to `"default"`.

        Returns:
            The final `TurnReply`.

        Raises:
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting for a person.
        """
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
        """Chats with the agent in the terminal on the current event loop.

        Async version of `repl` for code that is already running inside
        `asyncio`. Uses the native terminal interface when this process has a
        terminal and the `borril` binary is installed; otherwise runs the plain
        Python chat.

        Args:
            session: Session key; a fresh one by default.
            reasoning: Show the model's reasoning.
            tools: Show tool calls.
            usage: Show tokens and cost after each turn in the plain chat.
        """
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

    def _run_sync(self, coro: Any, name: str, alternative: str) -> Any:
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            pass
        else:
            coro.close()
            raise RuntimeError(
                f"Agent.{name}() runs its own event loop; use `{alternative}` "
                "inside async code"
            )
        if self.client._calling_callback() is not None:
            coro.close()
            raise RuntimeError(
                f"Agent.{name}() cannot be called from one of the agent's own tools, "
                f"gates or hooks; make it async and use `{alternative}`"
            )
        try:
            self._sync_lock.acquire()
        except BaseException:
            coro.close()
            raise
        try:
            loop = self._sync_loop
            if loop is None or loop.is_closed():
                loop = asyncio.new_event_loop()
                atexit.register(self._shutdown_sync, wait=False)
                self._sync_loop = loop
            task = loop.create_task(coro)
            try:
                return loop.run_until_complete(task)
            except KeyboardInterrupt:
                task.cancel()
                try:
                    loop.run_until_complete(task)
                except BaseException:
                    pass
                raise
        finally:
            self._sync_lock.release()

    def _shutdown_sync(self, *, wait: bool = True) -> None:
        if not self._sync_lock.acquire(blocking=wait):
            return
        try:
            atexit.unregister(self._shutdown_sync)
            loop = self._sync_loop
            if loop is None or loop.is_closed():
                return
            try:
                if self._started:
                    loop.run_until_complete(self.close())
            finally:
                pending = [t for t in asyncio.all_tasks(loop) if not t.done()]
                for t in pending:
                    t.cancel()
                if pending:
                    loop.run_until_complete(
                        asyncio.gather(*pending, return_exceptions=True)
                    )
                loop.run_until_complete(loop.shutdown_asyncgens())
                loop.close()
        finally:
            self._sync_lock.release()

    def __enter__(self) -> "Agent":
        if not self._started:
            self._run_sync(self.start(), "__enter__", "async with agent")
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._shutdown_sync()

    def ask(
        self,
        message: Any,
        *,
        session: str = "default",
        stream: bool = False,
        attachments: Optional[list[ContentPart]] = None,
        timeout: Optional[float] = None,
    ) -> str:
        """Sends one message and returns the reply text, synchronously.

        This is the short form for scripts: it starts the agent if needed and
        runs its own event loop, so call it outside `asyncio` (inside async
        code use `await agent.run(...)` or `agent.stream(...)`). An agent
        started this way stays on that loop: using it afterwards from async
        code raises `RuntimeError`.

        Several threads may call it on one agent. Their turns run one at a
        time, whatever their sessions; to run sessions in parallel, use
        `await agent.run(...)`.

        Args:
            message: Text, or a JSON payload dict for a custom input port.
            session: Session key to send the message to.
            stream: Print the reply and details to the terminal while it runs,
                as `print` does.
            attachments: Images, PDFs or text files attached to the message.
            timeout: Seconds the turn's stream may stay silent before checking
                that it is still running.

        Returns:
            The reply text.

        Raises:
            RuntimeError: Called from inside a running event loop, or from one
                of the agent's own tools, gates or hooks.
            BorrilTurnError: The turn failed.
            BorrilSuspendedError: The turn is waiting for a person.
        """

        async def turn() -> str:
            if not self._started:
                await self.start()
            if stream:
                reply = await self.print(
                    message, session=session, attachments=attachments, timeout=timeout
                )
            else:
                reply = await self.run(
                    message, session=session, attachments=attachments, timeout=timeout
                )
            return reply.text

        return self._run_sync(turn(), "ask", "await agent.run(...)")

    def repl(
        self,
        *,
        session: Optional[str] = None,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = True,
    ) -> None:
        """Chats with the agent in the terminal until the user exits.

        When stdin and stdout are terminals, the agent has not started, and the
        native `borril` binary is installed, the chat runs in that binary: it
        shows a `/` command menu, a status line and live streaming, and runs the
        runtime itself while this process serves the agent's tools. Otherwise,
        or with `BORRIL_REPL=python`, a plain `input()` chat runs here.

        Args:
            session: Session key; a fresh one by default.
            reasoning: Show the model's reasoning.
            tools: Show tool calls.
            usage: Show tokens and cost after each turn in the plain chat. The
                native chat always shows its status line.
        """
        from ._clihost import can_attach, run_attached

        cli = can_attach(self)
        if cli is not None:
            run_attached(
                self,
                cli,
                session=session,
                reasoning=reasoning,
                tools=tools,
                label=self.template_id,
            )
            return
        try:
            self._run_sync(
                self.arepl(
                    session=session, reasoning=reasoning, tools=tools, usage=usage
                ),
                "repl",
                "await agent.arepl()",
            )
        except KeyboardInterrupt:
            pass
