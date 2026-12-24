from __future__ import annotations

import base64
import mimetypes
import uuid
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import (
    Any,
    Awaitable,
    Callable,
    ClassVar,
    Mapping,
    Optional,
    Sequence,
    TypedDict,
    Union,
    cast,
)

from .dialogs import (
    CONFIRMATION_REQUIRED_CODE,
    Confirmation,
    Dialog,
    DialogAnswer,
)
from .dialogs import PLAN_APPROVAL_KIND as PLAN_APPROVAL_KIND
from .events import Suspended, ToolResult, TurnFailed
from .limits import (
    UNLIMITED,
    Limit,
    MoneyLimit,
    limit_to_wire,
    usd_to_wire,
    wrap_up_to_wire,
)
from .prompts import PromptChoice, prompt_to_wire
from .skills import Skill
from .timekeeping import TimeSettings
from .wire import DAILY_SPEND_LIMIT_CODE


class Concurrency(str, Enum):
    """How a tool call may run alongside other calls at the same time.

    Attributes:
        READ_ONLY_PARALLEL: May run alongside other read-only calls. This is
            the default for tools.
        EXCLUSIVE: Runs alone, with no other call running concurrently.
    """

    READ_ONLY_PARALLEL = "read_only_parallel"
    EXCLUSIVE = "exclusive"

    @staticmethod
    def resource_keyed(key: str) -> dict[str, str]:
        """Returns a concurrency value that serialises calls sharing `key`.

        Calls with the same key run one at a time; calls with different keys
        may run alongside each other.

        Args:
            key: The resource name to lock, such as a file path or user id.

        Returns:
            A wire concurrency value to pass as a tool's `concurrency`.
        """
        return {"resource_keyed": key}


class Trust(str, Enum):
    """How the model should treat the results of a tool's calls.

    Attributes:
        TRUSTED: Results are ordinary tool output from the application.
        UNTRUSTED_EXTERNAL: Results carry outside content, such as web pages
            or subagent replies. The model sees them marked as untrusted data
            and the permission judge never sees them; reading them never
            changes a later permission decision.
    """

    TRUSTED = "trusted"
    UNTRUSTED_EXTERNAL = "untrusted_external"


class Permission(str, Enum):
    """When a tool's calls need someone's approval before they run.

    Calls that need approval are decided by the session's `PermissionMode`.
    A tool that writes memory must be declared mutating with an `EXCLUSIVE`
    or `resource_keyed` concurrency and use `ASK_IF_MUTATING` or `ASK`, so its
    writes are reviewed too; the daemon refuses a memory write from a call
    that was not reviewed or allowed.

    Attributes:
        ALLOW: Runs without approval in every mode but plan, where a
            mutating call is still refused. Checks that always ask, such as
            sending a recorded secret off the machine, still ask a person.
        ASK_IF_MUTATING: Needs approval when the tool is not read-only. The
            default.
        ASK: Needs approval for every call except in `PermissionMode.ALLOW_ALL`.
            In auto mode a person answers, never the judge.
    """

    ALLOW = "allow"
    ASK_IF_MUTATING = "ask_if_mutating"
    ASK = "ask"


class Recovery(str, Enum):
    """What a restart does with a tool call it interrupted before the result was stored.

    A crash or restart can stop a turn after a call started and before its
    result was stored, so nobody knows whether the call took effect. Only the
    tool's author can say whether running it again is safe, so a tool that
    declares nothing is `MANUAL`, read-only tools included. A call whose
    result was stored never runs again: the turn resumes with its next model
    call.

    Attributes:
        MANUAL: The turn ends with `RecoveryRequired`, so the host or a person
            decides. The default.
        RERUN: The call runs again with the same `ToolContext.call_id`, after
            the usual permission checks. Declare it only for a tool whose
            repeated calls have no further effect, such as one that dedupes
            on the call ID; MCP calls this `idempotentHint`.
        REPORT: The model gets an error result saying the call was
            interrupted and may have taken effect, and the turn goes on. For
            unattended runs where the model can check the outcome itself.
    """

    MANUAL = "manual"
    RERUN = "rerun"
    REPORT = "report"


PROPOSE_PLAN_TOOL = "propose_plan"
"""Name of the built-in tool the model presents its plan with in plan mode."""


class PermissionMode(str, Enum):
    """Who approves a session's calls that need approval. Only the host sets it.

    Attributes:
        ASK: A person approves each call that needs approval.
        AUTO: A judge model approves or denies each call that needs approval
            and asks a person when unsure. Without a judge model it behaves
            as `ASK`.
        ALLOW_ALL: Runs calls without a person or the judge. Checks that
            always ask, such as sending a recorded secret off the machine,
            still ask a person.
        PLAN: The agent reads, searches and proposes without changing
            anything. Calls that would change files or other state are
            refused unless the tool declares that it keeps plan mode's
            promise itself, and the model can only propose its plan for a
            person to approve.
    """

    ASK = "ask"
    AUTO = "auto"
    ALLOW_ALL = "allow_all"
    PLAN = "plan"


class RuleScope(str, Enum):
    """Where a permission rule applies.

    Attributes:
        CONVERSATION: One session, until the daemon stops or the session is
            deleted.
        DEVELOPER: Every session in the daemon, after the session's own
            rules. The config file's `[permissions]` table starts it. Held
            in memory, never stored.
    """

    CONVERSATION = "conversation"
    DEVELOPER = "developer"


@dataclass(frozen=True)
class ScopedRule:
    """A permission rule in effect, with the scope it comes from.

    Attributes:
        scope: Where the rule applies.
        rule: The rule in canonical form, such as `bash(git status*)=allow`.
    """

    scope: RuleScope
    rule: str


class StreamMode(str, Enum):
    """How a port streams reply text to the host.

    Attributes:
        LIVE_TEXT: Streams text deltas live as the model writes them.
        BUFFERED_GATED: Holds the draft reply until the port's verifier gate
            passes, then commits it as one piece.
        LIVE_WITH_ROLLBACK: Streams live and emits a stream reset when the
            verifier gate rejects a draft and starts a retry.
    """

    LIVE_TEXT = "LiveText"
    BUFFERED_GATED = "BufferedGated"
    LIVE_WITH_ROLLBACK = "LiveWithRollback"


class ContextUsage(TypedDict):
    """How full a session's context is.

    Attributes:
        tokens: Estimated input tokens of the next model call.
        compaction_threshold: Size at which a turn compacts before calling the model.
        context_window: The model's context window.
    """

    tokens: int
    compaction_threshold: int
    context_window: int


class UsageSummary(TypedDict, total=False):
    """Token use and cost of model calls.

    Attributes:
        total_calls: Number of model calls.
        tokens_in: Input tokens, cached ones included.
        tokens_cached: Input tokens read from the prompt cache.
        tokens_cache_write: Input tokens written to the prompt cache.
        tokens_out: Output tokens.
        tokens_reasoning: Reasoning tokens.
        cache_hit_rate: `tokens_cached / tokens_in`.
        total_cost_usd: Cost in US dollars.
    """

    total_calls: int
    tokens_in: int
    tokens_cached: int
    tokens_cache_write: int
    tokens_out: int
    tokens_reasoning: int
    cache_hit_rate: float
    avg_latency_ms: float
    cost_microdollars: int
    total_cost_usd: float


def _optional_int(value: Any) -> Optional[int]:
    return None if value is None else int(value)


@dataclass(frozen=True)
class InstanceState:
    """One stored session's state, as `inspect` and `list_instances` report it.

    Attributes:
        instance_id: The session, as `template_id:key`.
        template_id: The agent it runs.
        lifecycle: `"active"`, `"suspended"` and so on.
        resident: Whether the session is loaded.
        checkpoint_seq: The history position its latest summary covers.
        latest_event_seq: The newest durable event position, `0` when none.
        active_turn: The running turn, with its `phase`, or `None`. Its
            `spend` dict says where the turn stands against its spending
            limit, across its subagents: `spent_microdollars`,
            `reserved_microdollars` for calls still running,
            `cap_microdollars`, `allowance_microdollars`,
            `ceiling_microdollars` and `wrapping_up`.
        suspended_interaction: The interaction the session waits on, with its
            `interaction_id`, `kind`, `prompt` and `payload`, or `None`.
        usage_summary: Usage of every model call so far.
        chat_usage: Usage since the conversation was last cleared.
        last_turn_usage: Usage of the latest turn that called a model.
        last_turn_id: The turn `last_turn_usage` belongs to.
        context: Context size, or `None` while the session is not loaded.
        idle_compaction_due_at_ms: When an idle compaction is due, if armed.
        last_model_call_at_ms: When the last model request started.
        prompt_cache_expires_at_ms: When the prompt cache of that request expires, or
            `None` when the session now uses another model than that request did.
        raw: Every field the daemon sent, including ones not named here.
    """

    instance_id: str
    template_id: str
    lifecycle: str
    resident: bool
    checkpoint_seq: int
    latest_event_seq: int
    active_turn: Optional[dict[str, Any]]
    suspended_interaction: Optional[dict[str, Any]]
    usage_summary: Optional[UsageSummary]
    chat_usage: Optional[UsageSummary]
    last_turn_usage: Optional[UsageSummary]
    last_turn_id: Optional[str]
    context: Optional[ContextUsage]
    idle_compaction_due_at_ms: Optional[int]
    last_model_call_at_ms: Optional[int]
    prompt_cache_expires_at_ms: Optional[int]
    raw: dict[str, Any] = field(default_factory=dict, repr=False)

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "InstanceState":
        """Builds the state from the daemon's instance object.

        Args:
            raw: One instance object from `instance.inspect` or `instance.list`.

        Returns:
            The parsed state.
        """
        return cls(
            instance_id=str(raw.get("instance_id") or ""),
            template_id=str(raw.get("template_id") or ""),
            lifecycle=str(raw.get("lifecycle") or ""),
            resident=bool(raw.get("resident")),
            checkpoint_seq=int(raw.get("checkpoint_seq") or 0),
            latest_event_seq=int(raw.get("latest_event_seq") or 0),
            active_turn=raw.get("active_turn"),
            suspended_interaction=raw.get("suspended_interaction"),
            usage_summary=raw.get("usage_summary"),
            chat_usage=raw.get("chat_usage"),
            last_turn_usage=raw.get("last_turn_usage"),
            last_turn_id=raw.get("last_turn_id"),
            context=raw.get("context"),
            idle_compaction_due_at_ms=_optional_int(
                raw.get("idle_compaction_due_at_ms")
            ),
            last_model_call_at_ms=_optional_int(raw.get("last_model_call_at_ms")),
            prompt_cache_expires_at_ms=_optional_int(
                raw.get("prompt_cache_expires_at_ms")
            ),
            raw=dict(raw),
        )


@dataclass(frozen=True)
class Blocked:
    """Why a session's stored messages can't run.

    They stay stored, and run once the reason is gone.

    Attributes:
        reason: `"agent_not_registered"`, `"tools_missing"`, `"gate_missing"`
            or `"load_failed"`.
        missing: The names of what is missing: the agent, tools or ports.
        detail: The reason in words.
    """

    reason: str
    missing: tuple[str, ...]
    detail: str

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "Blocked":
        """Builds the reason from the daemon's `blocked` object.

        Args:
            raw: The object.

        Returns:
            The parsed reason.
        """
        return cls(
            reason=str(raw.get("reason") or ""),
            missing=tuple(str(name) for name in raw.get("missing") or ()),
            detail=str(raw.get("detail") or ""),
        )


@dataclass(frozen=True)
class InstanceInspection:
    """A session's state as `inspect` reports it, read without loading it.

    Attributes:
        found: Whether the session has run. A session whose first message is
            still stored has `pending_messages` but isn't found.
        instance: The session's state, or `None` when it has none.
        active_subagents: Subagents of the session running now.
        raw: The daemon's reply as it was sent.
        pending_messages: Messages stored and not finished, the one a running
            turn answers included.
        blocked: Why the stored messages can't run, or `None` when nothing
            keeps them from running.
    """

    found: bool
    instance: Optional[InstanceState]
    active_subagents: int
    raw: dict[str, Any] = field(default_factory=dict, repr=False)
    pending_messages: int = 0
    blocked: Optional[Blocked] = None

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "InstanceInspection":
        """Builds the inspection from the daemon's `instance.inspect` reply.

        Args:
            raw: The reply.

        Returns:
            The parsed inspection.
        """
        instance = raw.get("instance")
        blocked = raw.get("blocked")
        return cls(
            found=bool(raw.get("found")),
            instance=InstanceState.from_wire(instance) if instance else None,
            active_subagents=int(raw.get("active_subagents") or 0),
            raw=dict(raw),
            pending_messages=int(raw.get("pending_messages") or 0),
            blocked=Blocked.from_wire(blocked) if blocked else None,
        )


@dataclass(frozen=True)
class EventRecord:
    """One stored event of a session, as `events_since` and `wait_turn` return it.

    It shares its `type` and fields with the matching event notification, so
    one parser reads both.

    Attributes:
        type: The notification name, such as `"turn.completed"` or
            `"interaction.answered"`.
        event_seq: The event's durable position; page after it.
        turn_id: The turn it belongs to.
        durable: Always `True` for a stored event.
        created_at_ms: When it was stored, if the daemon said.
        data: The notification's fields, less `instance_id`, `event_seq` and
            `stream_seq`.
    """

    type: str
    event_seq: int
    turn_id: str
    durable: bool
    created_at_ms: Optional[int]
    data: dict[str, Any]

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "EventRecord":
        """Builds the record from one entry of an `instance.events_since` reply.

        Args:
            raw: The record.

        Returns:
            The parsed record.
        """
        return cls(
            type=str(raw.get("type") or ""),
            event_seq=int(raw.get("event_seq") or 0),
            turn_id=str(raw.get("turn_id") or ""),
            durable=raw.get("durable", True) is True,
            created_at_ms=_optional_int(raw.get("created_at_ms")),
            data=dict(raw.get("data") or {}),
        )

    @property
    def ends_turn(self) -> bool:
        """Whether this event ends or suspends its turn."""
        return self.type in (
            "turn.completed",
            "turn.failed",
            "turn.gate_failed",
            "turn.suspended",
        )


@dataclass(frozen=True)
class EventPage:
    """A page of a session's stored events, as `events_since` returns it.

    Attributes:
        events: The events after the cursor, oldest first.
        latest_seq: The newest stored position, whatever cursor was asked for.
        oldest_seq: The oldest position still stored, or `latest_seq + 1`
            when none is.
    """

    events: list[EventRecord]
    latest_seq: int
    oldest_seq: int

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "EventPage":
        """Builds the page from an `instance.events_since` reply.

        Args:
            raw: The reply.

        Returns:
            The parsed page.
        """
        latest = int(raw.get("latest_seq") or 0)
        return cls(
            events=[EventRecord.from_wire(r) for r in raw.get("events") or []],
            latest_seq=latest,
            oldest_seq=int(raw.get("oldest_seq") or latest + 1),
        )

    @property
    def next_cursor(self) -> Optional[int]:
        """The cursor to read the next page after, or `None` for an empty page."""
        return self.events[-1].event_seq if self.events else None


@dataclass(frozen=True)
class HistoryPage:
    """A page of a session's stored history, as `instance_history` returns it.

    Attributes:
        entries: History entries in order, each with its `seq`, `kind` and,
            for a message or result a request named someone for, `principal`.
        latest_seq: The position to read the next page after.
    """

    entries: list[dict[str, Any]]
    latest_seq: int

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "HistoryPage":
        """Builds the page from an `instance.history` reply.

        Args:
            raw: The reply.

        Returns:
            The parsed page.
        """
        return cls(
            entries=list(raw.get("entries") or []),
            latest_seq=int(raw.get("latest_seq") or 0),
        )


@dataclass(frozen=True)
class ResumeResult:
    """What answering a suspended interaction started.

    Attributes:
        turn_id: The resumed turn.
        replayed: Whether this was a retry of the answer that already won,
            matched by its idempotency key.
    """

    turn_id: str
    replayed: bool

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "ResumeResult":
        """Builds the result from an `instance.resume` reply.

        Args:
            raw: The reply.

        Returns:
            The parsed result.
        """
        return cls(
            turn_id=str(raw.get("turn_id") or ""),
            replayed=bool(raw.get("replayed")),
        )


@dataclass(frozen=True)
class CancelResult:
    """What a cancel stopped.

    Attributes:
        cancelled: Whether a turn was cancelled.
        turn_id: The cancelled turn, or `None` when nothing was or the turn
            was suspended without an id.
    """

    cancelled: bool
    turn_id: Optional[str]

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "CancelResult":
        """Builds the result from an `instance.cancel` reply.

        Args:
            raw: The reply.

        Returns:
            The parsed result.
        """
        turn_id = raw.get("turn_id")
        return cls(
            cancelled=bool(raw.get("cancelled")),
            turn_id=None if turn_id is None else str(turn_id),
        )


@dataclass(frozen=True)
class WatchEvent:
    """One event `watch` yields: the runtime's rich event for terminals.

    Attributes:
        type: The event type, such as `"message_delta"`, `"user_message"` or
            `"interaction_answered"`.
        turn_id: The turn it belongs to, or `None` for an event of no turn.
        data: Every field of the event, `type` included.
    """

    type: str
    turn_id: Optional[str]
    data: dict[str, Any]

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "WatchEvent":
        """Builds the event from the `event` of an `agent.event` notification.

        Args:
            raw: The event object.

        Returns:
            The parsed event.
        """
        turn_id = raw.get("turn_id")
        return cls(
            type=str(raw.get("type") or ""),
            turn_id=None if turn_id is None else str(turn_id),
            data=dict(raw),
        )


class CompactionReport(TypedDict, total=False):
    """How a requested compaction ended.

    Attributes:
        status: `"compacted"`, `"nothing_to_compact"` or `"failed"`.
        joined: Whether it waited for a summary that was already running.
        checkpoint_seq: The history position the last summary covers. It stays the
            same when replacing old tool results was enough.
        detail: Why it failed.
    """

    status: str
    joined: bool
    checkpoint_seq: int
    detail: str


class OnSteerPolicy(str, Enum):
    """What happens to a suspended turn when a new steering message arrives.

    Attributes:
        KEEP: Keeps the turn suspended and leaves the interaction waiting.
        CANCEL: Cancels the suspended turn when a steering message arrives.
    """

    CANCEL = "Cancel"
    KEEP = "Keep"


class BorrilConnectionLost(ConnectionError):
    """The daemon connection dropped and could not be restored.

    Raised by a request when `auto_reconnect` is off, or when it is on and
    every reconnect attempt failed within `reconnect_timeout` or the request's
    own timeout ended first; the request was then not sent. A request that was
    already sent when the connection dropped also raises it; whether the
    daemon applied that request is unknown.

    A private daemon that stops is not started again: every request raises
    this until `Agent.start` is called once more.
    """


class BorrilProtocolError(RuntimeError):
    """The connected daemon speaks a protocol too old for a feature.

    Raised before anything is sent, so nothing was done. Upgrade `borrild`
    or leave the feature out.

    Attributes:
        feature: What needs the newer protocol, such as `"utility_model"`.
        required: The protocol version the feature needs.
        negotiated: The version this connection negotiated.
    """

    def __init__(self, feature: str, required: str, negotiated: str) -> None:
        """Creates the error.

        Args:
            feature: What needs the newer protocol.
            required: The protocol version the feature needs.
            negotiated: The version this connection negotiated.
        """
        super().__init__(
            f"{feature} needs borrild protocol {required}; "
            f"this connection negotiated {negotiated}"
        )
        self.feature = feature
        self.required = required
        self.negotiated = negotiated


class BorrilRpcError(RuntimeError):
    """An error reply from the daemon.

    Attributes:
        code: JSON-RPC error code.
        message: Human-readable error message.
        data: Structured error data, or `None`.
    """

    def __init__(self, code: int, message: str, data: Any = None) -> None:
        """Creates the error for a daemon reply; `rpc_error` picks the subclass.

        Args:
            code: JSON-RPC error code.
            message: Human-readable error message from the daemon.
            data: The reply's structured `data`, or `None`.
        """
        super().__init__(f"Borril RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


class BorrilDailyLimitError(BorrilRpcError):
    """A user reached their daily spend cap, so the daemon refused a new turn.

    The message is ready to show, such as "daily limit reached for user
    'alice': spent $5.20 of $5 in the last 24 hours, resets in 3h 12m".

    Attributes:
        key: The user, a session key, counted across all agents.
        spent_usd: Spent in the last 24 hours, in dollars.
        cap_usd: The user's daily cap, in dollars.
        resets_in: Seconds until a new turn can start.
    """

    def __init__(self, message: str, data: dict[str, Any]) -> None:
        """Creates the error from the daemon's reply.

        Args:
            message: The ready-to-show message from the daemon.
            data: The reply's `data`, with `key`, `spent_microdollars`,
                `cap_microdollars` and `resets_in_ms`.
        """
        super().__init__(DAILY_SPEND_LIMIT_CODE, message, data)
        self.key: str = data.get("key", "")
        self.spent_usd: float = data.get("spent_microdollars", 0) / 1_000_000
        self.cap_usd: float = data.get("cap_microdollars", 0) / 1_000_000
        self.resets_in: float = data.get("resets_in_ms", 0) / 1000

    def __str__(self) -> str:
        return self.message


class BorrilConfirmationRequired(BorrilRpcError):
    """A command waits for a person to confirm it; nothing was done.

    Show `dialog`, then repeat the same command with the confirmation the
    person gave, such as `confirm=error.confirm()`. A switch of a
    conversation whose context reaches `switch_confirm_context_tokens` to
    another model raises it, because the new model re-reads the context
    uncached.

    Attributes:
        dialog: What to ask, with the cost and the threshold in its body.
        confirm_option: The option that lets the command go ahead.
    """

    def __init__(self, message: str, data: dict[str, Any]) -> None:
        """Creates the error from the daemon's reply.

        Args:
            message: Human-readable message from the daemon.
            data: The reply's `data`, with the `dialog` to show and the
                `confirm_option` that lets the command go ahead.
        """
        super().__init__(CONFIRMATION_REQUIRED_CODE, message, data)
        self.dialog: Dialog = Dialog.from_wire(data.get("dialog") or {})
        self.confirm_option: str = str(data.get("confirm_option", ""))

    def confirm(self, option: Optional[str] = None) -> Confirmation:
        """Returns the confirmation to repeat the command with.

        Args:
            option: The option the person chose; `None` goes ahead.

        Returns:
            The confirmation naming this dialog and the option.
        """
        return Confirmation(
            dialog_id=self.dialog.id,
            option=self.confirm_option if option is None else option,
        )

    def __str__(self) -> str:
        return self.message


def rpc_error(code: int, message: str, data: Any = None) -> BorrilRpcError:
    """Builds the exception for an error reply from the daemon.

    Args:
        code: JSON-RPC error code.
        message: Human-readable error message.
        data: Structured error data, or `None`.

    Returns:
        A `BorrilDailyLimitError`, `BorrilConfirmationRequired` or
        `BorrilRpcError` matching `code`.
    """
    if code == DAILY_SPEND_LIMIT_CODE and isinstance(data, dict):
        return BorrilDailyLimitError(message, data)
    if code == CONFIRMATION_REQUIRED_CODE and isinstance(data, dict):
        return BorrilConfirmationRequired(message, data)
    return BorrilRpcError(code, message, data)


@dataclass
class DailySpend:
    """One user's model spend over the last 24 hours, against their daily cap.

    Attributes:
        key: The user, a session key, counted across all agents and subagents.
        spent_usd: Spent in the last 24 hours, in dollars.
        cap_usd: The cap in dollars, or `UNLIMITED`.
        cap_source: Where the cap came from: "host" for a per-user override,
            otherwise "built-in", "config file" or "flag".
        limit_reached: Whether new turns are refused for the user.
        resets_in: When the limit is reached, seconds until new turns can
            start; otherwise `None`.
    """

    key: str
    spent_usd: float
    cap_usd: MoneyLimit
    cap_source: str
    limit_reached: bool
    resets_in: Optional[float]

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "DailySpend":
        """Builds a `DailySpend` from the daemon's wire dictionary.

        Args:
            raw: The spend object from the daemon.

        Returns:
            The parsed spend.
        """
        cap = raw.get("cap_microdollars")
        resets = raw.get("resets_in_ms")
        return cls(
            key=raw["key"],
            spent_usd=raw.get("spent_microdollars", 0) / 1_000_000,
            cap_usd=UNLIMITED if cap in (None, "unlimited") else cap / 1_000_000,
            cap_source=raw.get("cap_source", ""),
            limit_reached=bool(raw.get("limit_reached")),
            resets_in=None if resets is None else resets / 1000,
        )


class BorrilTurnError(RuntimeError):
    """A turn failed.

    Attributes:
        failed: The `TurnFailed` event with the failure details.
        code: Stable failure code.
        detail: Human-readable failure detail.
        turn_id: The failed turn.
    """

    def __init__(self, failed: TurnFailed) -> None:
        """Creates the error for a failed turn.

        Args:
            failed: The `TurnFailed` event that ended the turn.
        """
        super().__init__(f"Turn failed ({failed.code}): {failed.detail}")
        self.failed = failed
        self.code = failed.code
        self.detail = failed.detail
        self.turn_id = failed.turn_id


class BorrilSuspendedError(RuntimeError):
    """A turn suspended waiting for a person or host to answer an interaction.

    For an `ask_user` question, display `suspended.dialog` and answer with
    `Session.answer(interaction_id, [DialogAnswer...])`. Tool and plan
    approvals use the same exception.

    Attributes:
        suspended: The `Suspended` event, including its `dialog` property.
        interaction_id: The interaction to pass to `Session.answer` or `resume`.
        kind: Interaction kind, such as `"ask_user"` or `"tool_approval"`.
        prompt: Human-readable prompt.
        payload: Structured interaction payload from the daemon.
        turn_id: The suspended turn.
    """

    def __init__(self, suspended: Suspended) -> None:
        """Creates the error for a suspended turn.

        Args:
            suspended: The `Suspended` event the turn stopped on.
        """
        super().__init__(
            f"Turn suspended on interaction '{suspended.interaction_id}' ({suspended.kind}): {suspended.prompt}"
        )
        self.suspended = suspended
        self.interaction_id = suspended.interaction_id
        self.kind = suspended.kind
        self.prompt = suspended.prompt
        self.payload = suspended.payload
        self.turn_id = suspended.turn_id


class ReasoningEffort(str, Enum):
    """How much reasoning a model should do on a call.

    Provider adapters translate these values to the levels a model supports.
    `NONE` asks for reasoning off, or the lowest supported level on models that
    cannot turn it off. `ADAPTIVE` selects a provider's adaptive thinking mode
    and maps to medium where adaptive thinking is unsupported. `MAX` requests
    the highest level the model lists, and a level the model does not list
    moves to the nearest one it does.

    Attributes:
        NONE: No reasoning, or the lowest reasoning level the model supports.
        LOW: Low reasoning effort.
        MEDIUM: Medium reasoning effort.
        HIGH: High reasoning effort.
        MAX: Highest reasoning effort.
        ADAPTIVE: Let the provider adapt the effort; maps to medium where
            unsupported.
    """

    NONE = "none"
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    MAX = "max"
    ADAPTIVE = "adaptive"


@dataclass(frozen=True)
class ContentPart:
    """One text, image, document or audio part of a user message or tool result.

    Usually built with the factory classmethods rather than directly.

    Attributes:
        type: Part kind: `"text"`, `"image"`, `"document"` or `"audio"`.
        text: The text for a `"text"` part.
        media_type: MIME type for an image, document or audio part, such as
            `"image/png"`, `"application/pdf"` or `"audio/wav"`.
        data_or_url: For an image, document or audio part, a URL or
            base64-encoded data.
        filename: Optional file name for a document part, kept on the wire.
    """

    type: str
    text: Optional[str] = None
    media_type: Optional[str] = None
    data_or_url: Optional[str] = None
    filename: Optional[str] = None

    @classmethod
    def from_text(cls, text: str) -> "ContentPart":
        """Returns a text part for a message or tool result.

        Args:
            text: The text to include.

        Returns:
            A text `ContentPart`.
        """
        return cls(type="text", text=text)

    @classmethod
    def image_url(cls, url: str, media_type: str = "image/png") -> "ContentPart":
        """Returns an image part pointing at a URL.

        Args:
            url: URL of the image.
            media_type: MIME type of the image. Defaults to `"image/png"`.

        Returns:
            An image `ContentPart`.
        """
        return cls(type="image", media_type=media_type, data_or_url=url)

    @classmethod
    def image_file(
        cls, path: str | Path, media_type: Optional[str] = None
    ) -> "ContentPart":
        """Returns an image part that embeds a local file as base64 data.

        Args:
            path: Path to the image file to read.
            media_type: MIME type of the image. When `None`, guessed from the
                file extension, falling back to `"image/png"`.

        Returns:
            An image `ContentPart` holding the file's base64 bytes.
        """
        p = Path(path)
        mt = media_type or mimetypes.guess_type(str(p))[0] or "image/png"
        b64 = base64.b64encode(p.read_bytes()).decode("ascii")
        return cls(type="image", media_type=mt, data_or_url=b64)

    @classmethod
    def image_bytes(cls, data: bytes, media_type: str = "image/png") -> "ContentPart":
        """Returns an image part that embeds in-memory bytes as base64 data.

        Args:
            data: Raw encoded image bytes (such as PNG, JPEG, GIF or WebP).
            media_type: MIME type of the image. Defaults to `"image/png"`.

        Returns:
            An image `ContentPart` holding the base64-encoded bytes.
        """
        b64 = base64.b64encode(data).decode("ascii")
        return cls(type="image", media_type=media_type, data_or_url=b64)

    @classmethod
    def pdf_file(cls, path: str | Path) -> "ContentPart":
        """Returns a PDF document part that embeds a local file as base64 data.

        Args:
            path: Path to the PDF file to read. Its file name is kept as the
                part's `filename`.

        Returns:
            A document `ContentPart` with media type `"application/pdf"`.
        """
        return cls.document_file(path, media_type="application/pdf")

    @classmethod
    def document_file(
        cls,
        path: str | Path,
        media_type: Optional[str] = None,
        filename: Optional[str] = None,
    ) -> "ContentPart":
        """Returns a document part that embeds a local file as base64 data.

        Args:
            path: Path to the document file to read.
            media_type: MIME type of the document. When `None`, guessed from
                the file extension, falling back to `"application/pdf"`.
            filename: Optional file name to send on the wire. Defaults to the
                file's basename.

        Returns:
            A document `ContentPart` holding the file's base64 bytes.
        """
        p = Path(path)
        mt = media_type or mimetypes.guess_type(str(p))[0] or "application/pdf"
        b64 = base64.b64encode(p.read_bytes()).decode("ascii")
        return cls(
            type="document",
            media_type=mt,
            data_or_url=b64,
            filename=filename if filename is not None else p.name,
        )

    @classmethod
    def document_bytes(
        cls,
        data: bytes,
        media_type: str = "application/pdf",
        filename: Optional[str] = None,
    ) -> "ContentPart":
        """Returns a document part that embeds in-memory bytes as base64 data.

        Args:
            data: Raw document bytes.
            media_type: MIME type of the document. Defaults to `"application/pdf"`.
            filename: Optional file name to send on the wire.

        Returns:
            A document `ContentPart` holding the base64-encoded bytes.
        """
        b64 = base64.b64encode(data).decode("ascii")
        return cls(
            type="document",
            media_type=media_type,
            data_or_url=b64,
            filename=filename,
        )

    @classmethod
    def audio_file(
        cls, path: str | Path, media_type: Optional[str] = None
    ) -> "ContentPart":
        """Returns an audio part that embeds a local file as base64 data.

        Args:
            path: Path to the audio file to read.
            media_type: MIME type of the audio clip. When `None`, guessed from
                the file extension, falling back to `"audio/wav"`.

        Returns:
            An audio `ContentPart` holding the file's base64 bytes.
        """
        p = Path(path)
        mt = media_type or mimetypes.guess_type(str(p))[0] or "audio/wav"
        b64 = base64.b64encode(p.read_bytes()).decode("ascii")
        return cls(type="audio", media_type=mt, data_or_url=b64)

    @classmethod
    def audio_bytes(cls, data: bytes, media_type: str = "audio/wav") -> "ContentPart":
        """Returns an audio part that embeds in-memory bytes as base64 data.

        Args:
            data: Raw audio bytes (such as WAV, MP3, OGG, FLAC, MP4 or WebM).
            media_type: MIME type of the audio clip. Defaults to `"audio/wav"`.

        Returns:
            An audio `ContentPart` holding the base64-encoded bytes.
        """
        b64 = base64.b64encode(data).decode("ascii")
        return cls(type="audio", media_type=media_type, data_or_url=b64)

    def to_wire(self) -> dict[str, Any]:
        """Returns this part as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with the part's type and fields, filling in default
            media types and empty text or data when unset.
        """
        if self.type == "text":
            return {"type": "text", "text": self.text or ""}
        if self.type == "image":
            return {
                "type": "image",
                "media_type": self.media_type or "image/png",
                "data_or_url": self.data_or_url or "",
            }
        if self.type == "audio":
            return {
                "type": "audio",
                "media_type": self.media_type or "audio/wav",
                "data_or_url": self.data_or_url or "",
            }
        out: dict[str, Any] = {
            "type": "document",
            "media_type": self.media_type or "application/pdf",
            "data_or_url": self.data_or_url or "",
        }
        if self.filename is not None:
            out["filename"] = self.filename
        return out


@dataclass(frozen=True)
class ModelRef:
    """A provider, model and optional reasoning effort.

    Attributes:
        provider: Provider id, the part before the `/` in `"provider/model"`,
            such as `"anthropic"`.
        model: Model name within the provider, such as `"claude-sonnet-5-5"`.
        reasoning_effort: Reasoning effort to request from this model, or
            `None` to use the model's default.
    """

    provider: str
    model: str
    reasoning_effort: Optional[ReasoningEffort] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns this model reference as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with `provider` and `model`, plus `reasoning_effort`
            when set.
        """
        out: dict[str, Any] = {"provider": self.provider, "model": self.model}
        if self.reasoning_effort is not None:
            out["reasoning_effort"] = self.reasoning_effort.value
        return out


@dataclass(frozen=True)
class ModelPolicy:
    """Chooses the models an agent runs on.

    Attributes:
        primary: The model that serves every turn.
        utility: The model that summarizes a transcript when the prompt cache has
            expired or the context overflowed. When omitted, the daemon uses the
            cheap model its catalog names for the primary's provider, such as
            `claude-haiku-5-5` on `anthropic`. Pass the primary model to
            summarize on it instead.
        fallback: The model a turn switches to when the primary fails.
    """

    primary: ModelRef
    utility: Optional[ModelRef] = None
    fallback: Optional[ModelRef] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns this model policy as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with `primary`, plus `utility` and `fallback` when
            set.
        """
        out: dict[str, Any] = {"primary": self.primary.to_wire()}
        if self.utility is not None:
            out["utility"] = self.utility.to_wire()
        if self.fallback is not None:
            out["fallback"] = self.fallback.to_wire()
        return out


@dataclass(frozen=True)
class LongPromptPricing:
    """A model's prices for a request with a long prompt.

    They apply to the whole request, in US dollars per million tokens.

    Attributes:
        above_input_tokens: The largest prompt, cached tokens included, that
            still costs the normal prices.
        input_per_mtok_usd: Price per million uncached input tokens.
        output_per_mtok_usd: Price per million output tokens.
        cached_read_per_mtok_usd: Price per million input tokens read from the
            prompt cache; `None` bills them as other input.
        cache_write_per_mtok_usd: Price per million input tokens written to
            the prompt cache; `None` bills them as other input.
        cache_write_1h_per_mtok_usd: Price per million input tokens the
            provider keeps in its cache for an hour; `None` bills them as other
            cache writes.
    """

    above_input_tokens: int
    input_per_mtok_usd: float
    output_per_mtok_usd: float
    cached_read_per_mtok_usd: Optional[float] = None
    cache_write_per_mtok_usd: Optional[float] = None
    cache_write_1h_per_mtok_usd: Optional[float] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns these prices as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with the size and the prices that are set.
        """
        prices = {
            "above_input_tokens": self.above_input_tokens,
            "input_per_mtok_usd": self.input_per_mtok_usd,
            "output_per_mtok_usd": self.output_per_mtok_usd,
            "cached_read_per_mtok_usd": self.cached_read_per_mtok_usd,
            "cache_write_per_mtok_usd": self.cache_write_per_mtok_usd,
            "cache_write_1h_per_mtok_usd": self.cache_write_1h_per_mtok_usd,
        }
        return {key: value for key, value in prices.items() if value is not None}


@dataclass(frozen=True)
class ModelPricing:
    """A model's prices in US dollars per million tokens.

    Attributes:
        input_per_mtok_usd: Price per million uncached input tokens.
        cached_read_per_mtok_usd: Price per million input tokens read from the
            prompt cache.
        cache_write_per_mtok_usd: Price per million input tokens written to
            the prompt cache.
        output_per_mtok_usd: Price per million output tokens.
        reasoning_per_mtok_usd: Price per million reasoning tokens when billed
            above the output rate; `None` bills them at the output rate.
        cache_write_1h_per_mtok_usd: Price per million input tokens the
            provider keeps in its cache for an hour; `None` bills them as other
            cache writes.
        long_prompt: The prices of a request with a long prompt; `None` when
            they are the same.
    """

    input_per_mtok_usd: float
    cached_read_per_mtok_usd: float
    cache_write_per_mtok_usd: float
    output_per_mtok_usd: float
    reasoning_per_mtok_usd: Optional[float] = None
    cache_write_1h_per_mtok_usd: Optional[float] = None
    long_prompt: Optional[LongPromptPricing] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns these prices as the wire dictionary sent to the daemon.

        Returns:
            A dictionary of per-million-token USD prices. An optional price is
            included only when set.
        """
        out: dict[str, Any] = {
            "input_per_mtok_usd": self.input_per_mtok_usd,
            "cached_read_per_mtok_usd": self.cached_read_per_mtok_usd,
            "cache_write_per_mtok_usd": self.cache_write_per_mtok_usd,
            "output_per_mtok_usd": self.output_per_mtok_usd,
        }
        if self.reasoning_per_mtok_usd is not None:
            out["reasoning_per_mtok_usd"] = self.reasoning_per_mtok_usd
        if self.cache_write_1h_per_mtok_usd is not None:
            out["cache_write_1h_per_mtok_usd"] = self.cache_write_1h_per_mtok_usd
        if self.long_prompt is not None:
            out["long_prompt"] = self.long_prompt.to_wire()
        return out


class _ScriptedCrash:
    def __repr__(self) -> str:
        return "ProviderSpec.CRASH"


@dataclass(frozen=True)
class ProviderSpec:
    """A model provider the daemon registers and uses for model calls.

    Pass it to `Agent(provider=...)`, `Agent(providers=...)`, or
    `BorrilClient.register_provider`. For offline replies, build one with
    `ProviderSpec.scripted`.

    Attributes:
        id: Provider id, the part before the `/` in `"provider/model"`, such
            as `"anthropic"` or `"local"`.
        kind: Adapter to use: `"anthropic"`, `"openai"`,
            `"openai_responses"`, `"openai_chat"`, `"gemini"`, `"deepseek"`,
            `"openrouter"`, `"llama_cpp"`, `"ollama"`, `"openai_compat"`, or
            `"scripted"`.
        base_url: Base URL of the provider API. Required for `openai_compat`;
            optional overrides exist for the built-in adapters, and
            `llama_cpp` and `ollama` have local defaults.
        api_key: Literal API key sent to the provider. Mutually exclusive with
            `api_key_env`; required for Anthropic and OpenAI adapters unless
            `api_key_env` is set.
        api_key_env: Name of an environment variable the daemon reads the API
            key from. The variable must be in the daemon's allowed provider
            env allowlist; `None` uses `api_key` instead.
        max_tokens: Maximum output tokens requested per model call, or `None`
            for the adapter's or model catalog's default.
        extra_headers: Extra HTTP headers, as `(name, value)` pairs, added to
            every request.
        extra_body: Extra JSON fields merged into every request body, for
            every kind except `scripted`.
        pricing: Map of model name or prefix pattern to `ModelPricing`,
            registered when the provider is registered. Patterns match
            case-insensitively against `provider:model` or `model`.
        replies: Raw scripted replies when `kind="scripted"`: each entry is
            `{"text": "..."}`, `{"tool_calls": [{"name": ..., "args": {...}}]}`
            or `{"crash": true}`. Prefer `ProviderSpec.scripted` to build these.
        CRASH: A scripted reply that kills the daemon process at that model
            call, to test how a turn recovers from a crash.
    """

    CRASH: ClassVar[object] = _ScriptedCrash()

    id: str
    kind: str
    base_url: Optional[str] = None
    api_key: Optional[str] = field(default=None, repr=False)
    api_key_env: Optional[str] = None
    max_tokens: Optional[int] = None
    extra_headers: list[tuple[str, str]] = field(default_factory=list, repr=False)
    extra_body: dict[str, Any] = field(default_factory=dict)
    pricing: dict[str, ModelPricing] = field(default_factory=dict)
    replies: list[dict[str, Any]] = field(default_factory=list)

    @classmethod
    def scripted(
        cls,
        id: str,
        replies: Sequence[str | Sequence[tuple[str, dict[str, Any]]] | object],
    ) -> "ProviderSpec":
        """Returns a provider that plays back fixed model replies, with no network.

        Use it to run an agent offline, in a demo or a test: everything but the
        model is real, so tools run, turns are stored and streams carry the
        usual events. Each model call takes the next reply; once they run out,
        the model answers with nothing.

        Args:
            id: Provider id, the part of the agent's model before the `/`.
                Use the real provider's id, such as `"anthropic"`, to keep the
                agent's model unchanged.
            replies: One entry per model call: a string answers with that
                text, a list of `(tool_name, args)` pairs calls those tools,
                and `ProviderSpec.CRASH` kills the daemon process there, as a
                crash would, with every earlier reply's tool results stored.

        Returns:
            The provider, to pass as `Agent(provider=...)`.

        Raises:
            ValueError: A reply calls no tools.

        Examples:
            ```python
            offline = ProviderSpec.scripted(
                "anthropic",
                [[("get_weather", {"city": "Paris"})], "Paris is sunny."],
            )
            agent = Agent(model="anthropic/claude-sonnet-5-5", provider=offline)

            crashes = ProviderSpec.scripted(
                "anthropic", [[("get_weather", {"city": "Paris"})], ProviderSpec.CRASH]
            )
            ```
        """
        wire: list[dict[str, Any]] = []
        for reply in replies:
            if reply is ProviderSpec.CRASH:
                wire.append({"crash": True})
            elif isinstance(reply, str):
                wire.append({"text": reply})
            else:
                pairs = cast("Sequence[tuple[str, dict[str, Any]]]", reply)
                calls = [{"name": name, "args": dict(args)} for name, args in pairs]
                if not calls:
                    raise ValueError("a scripted reply needs text or tool calls")
                wire.append({"tool_calls": calls})
        return cls(id=id, kind="scripted", replies=wire)

    def to_wire(self) -> dict[str, Any]:
        """Returns this provider spec as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with `id` and `kind`, plus every set option and
            non-empty collection, with pricing converted to wire form.
        """
        out: dict[str, Any] = {"id": self.id, "kind": self.kind}
        if self.replies:
            out["replies"] = self.replies
        if self.base_url is not None:
            out["base_url"] = self.base_url
        if self.api_key is not None:
            out["api_key"] = self.api_key
        if self.api_key_env is not None:
            out["api_key_env"] = self.api_key_env
        if self.max_tokens is not None:
            out["max_tokens"] = self.max_tokens
        if self.extra_headers:
            out["extra_headers"] = [[k, v] for k, v in self.extra_headers]
        if self.extra_body:
            out["extra_body"] = self.extra_body
        if self.pricing:
            out["pricing"] = {k: v.to_wire() for k, v in self.pricing.items()}
        return out


def _extract_json_schema(schema: Any) -> Optional[dict[str, Any]]:
    if schema is None:
        return None
    if isinstance(schema, dict):
        return schema

    if hasattr(schema, "model_json_schema") and callable(schema.model_json_schema):
        return schema.model_json_schema()
    if hasattr(schema, "schema") and callable(schema.schema):
        return schema.schema()
    raise TypeError(f"Unsupported schema object: {schema!r}")


@dataclass(frozen=True)
class Port:
    """An input port of an agent template and how its replies are handled.

    Attributes:
        id: Port name, such as `"chat"` or `"solve"`. Must match the template
            port id used when routing messages and registering gates.
        stream_mode: How reply text is streamed to the host.
        output_schema: JSON Schema the model is asked to answer with, as a
            dict or a Pydantic-style model exposing `model_json_schema` or
            `schema`, or `None` for unstructured text. It is added to the
            prompt and requested as strict structured output where the
            provider supports it. Borril does not validate the reply, so check
            `TurnReply.output` yourself.
        has_verifier_gate: Whether a host gate handler checks each draft reply
            before it becomes final. Requires a `@gate(template_id, port_id)`
            handler when the template is registered.
        max_gate_retries: How many extra model attempts are allowed after a
            retryable gate failure.
        reasoning_effort: Reasoning effort override for calls on this port, or
            `None` to use the primary model's effort.
    """

    id: str
    stream_mode: StreamMode = StreamMode.LIVE_TEXT
    output_schema: Any = None
    has_verifier_gate: bool = False
    max_gate_retries: int = 0
    reasoning_effort: Optional[ReasoningEffort] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns this port as the wire dictionary sent to the daemon.

        Returns:
            A dictionary with the port id, extracted JSON Schema, stream mode,
            gate settings and optional reasoning effort.
        """
        out: dict[str, Any] = {
            "id": self.id,
            "output_schema": _extract_json_schema(self.output_schema),
            "stream_mode": self.stream_mode.value,
            "has_verifier_gate": self.has_verifier_gate,
            "max_gate_retries": self.max_gate_retries,
        }
        if self.reasoning_effort is not None:
            out["reasoning_effort"] = self.reasoning_effort.value
        return out


@dataclass(frozen=True)
class BudgetPolicy:
    """Limits how much one agent's turns may spend and how its context is compacted.

    Attributes:
        max_steps_per_turn: Model calls allowed in one turn. The last one must
            answer. `None` leaves it to the daemon's profile; `UNLIMITED` lifts it.
        max_turn_spend_usd: Dollars one turn may spend across its subagents,
            the permission judge and compaction. `None` leaves it to the
            profile; `UNLIMITED` lifts it.
        max_turn_model_calls: Model calls allowed across one turn's whole
            subagent tree. `None` leaves it to the profile.
        wrap_up_warning_at: Share of the step and spend limits, from 0 to 1,
            at which every agent in the turn is told the turn is getting close
            to its limit. `None` leaves it to the profile (0.8).
        wrap_up_allowance_usd: Dollars the root agent may spend to wrap up
            once the turn reaches its spend limit. 0 stops strictly at the
            limit. `None` leaves it to the profile: $10 in development, $2.50
            in production.
        wrap_up_steps: Extra model calls the agent may use to wrap up once the
            turn reaches its step limit. `None` leaves it to the profile (3).
        wrap_up_notice_amounts: Whether the limit notices tell the model the
            dollar amounts. `None` leaves it to the profile, which leaves them
            out.
        max_model_retries: Retries after a transient model error.
        max_context_tokens: The most context the agent uses, even on larger models.
        compact_at_tokens: Context size at which the agent compacts, when that
            comes before the end of the window. `None` compacts only when the
            window, less `compact_reserve_tokens`, is full.
        idle_evict_ms: Idle time before the agent hibernates.
        compact_reserve_tokens: Room kept free below the context limit. A turn
            compacts before any model call that would go past it.
        compact_keep_recent_tokens: Recent history kept verbatim when compacting.
        compaction_enabled: Whether the context is compacted at all.
        compact_ahead_percent: How far below the compaction threshold a finished
            turn starts summarizing in the background while the prompt cache is
            still warm, as a percentage of `compact_at_tokens` or of the context
            window if that is smaller. 0 turns background compaction off.
        idle_compaction_min_tokens: Smallest context, in estimated tokens, that an idle
            agent summarizes shortly before the prompt cache expires. `None` turns
            idle compaction off.
    """

    max_steps_per_turn: Limit = None
    max_turn_spend_usd: MoneyLimit = None
    max_turn_model_calls: Limit = None
    wrap_up_warning_at: Optional[float] = None
    wrap_up_allowance_usd: Optional[float] = None
    wrap_up_steps: Optional[int] = None
    wrap_up_notice_amounts: Optional[bool] = None
    max_model_retries: int = 3
    max_context_tokens: int = 400_000
    compact_at_tokens: Optional[int] = 128_000
    idle_evict_ms: int = 30_000
    compact_reserve_tokens: int = 16_384
    compact_keep_recent_tokens: int = 20_000
    compaction_enabled: bool = True
    compact_ahead_percent: int = 10
    idle_compaction_min_tokens: Optional[int] = 100_000

    def to_wire(self) -> dict[str, Any]:
        """Returns these limits and settings as the daemon's wire dictionary."""
        wrap_up = wrap_up_to_wire(
            self.wrap_up_warning_at,
            self.wrap_up_allowance_usd,
            self.wrap_up_steps,
            self.wrap_up_notice_amounts,
        )
        return {
            **wrap_up,
            "max_steps_per_turn": limit_to_wire(
                "max_steps_per_turn", self.max_steps_per_turn, minimum=1
            ),
            "max_turn_spend_microdollars": usd_to_wire(
                "max_turn_spend_usd", self.max_turn_spend_usd
            ),
            "max_turn_model_calls": limit_to_wire(
                "max_turn_model_calls", self.max_turn_model_calls, minimum=1
            ),
            "max_model_retries": self.max_model_retries,
            "max_context_tokens": self.max_context_tokens,
            "compact_at_tokens": self.compact_at_tokens,
            "compact_reserve_tokens": self.compact_reserve_tokens,
            "compact_keep_recent_tokens": self.compact_keep_recent_tokens,
            "compaction_enabled": self.compaction_enabled,
            "idle_evict_ms": self.idle_evict_ms,
            "compact_ahead_percent": self.compact_ahead_percent,
            "idle_compaction_min_tokens": self.idle_compaction_min_tokens,
        }


@dataclass(frozen=True)
class CoreProfileSlot:
    """One named slot in an agent's core profile.

    Attributes:
        name: Slot name, unique within the schema.
        max_entries: Most entries the slot may hold.
        max_entry_chars: Character limit for each entry.
    """

    name: str
    max_entries: int = 8
    max_entry_chars: int = 240

    def to_wire(self) -> dict[str, Any]:
        """Returns this slot as the daemon's wire dictionary."""
        return {
            "name": self.name,
            "max_entries": self.max_entries,
            "max_entry_chars": self.max_entry_chars,
        }


@dataclass(frozen=True)
class CoreProfileSchema:
    """The layout and limits of an agent's core profile.

    Attributes:
        max_total_chars: Total character budget across all slots.
        slots: Named slots the profile may fill.
    """

    max_total_chars: int = 3200
    slots: list[CoreProfileSlot] = field(default_factory=list)

    def to_wire(self) -> dict[str, Any]:
        """Returns this schema as the daemon's wire dictionary."""
        return {
            "max_total_chars": self.max_total_chars,
            "slots": [s.to_wire() for s in self.slots],
        }


@dataclass(frozen=True)
class NotebookConfig:
    """Limits and options for an agent's per-session store-backed notebook.

    Attributes:
        max_file_bytes: Maximum UTF-8 byte length of one notebook document.
        max_total_bytes: Maximum combined bytes across all documents of one session.
        max_files: Maximum number of documents in one session's notebook.
        max_pinned_bytes: Maximum combined bytes of pinned documents, which stay
            in the agent's context.
        route_uploads_over_bytes: When set, inbound UTF-8 text uploads of at
            least this many bytes are saved under `%/uploads/...` and replaced
            with a compact pointer. `None` disables upload routing.
        expand_macros: When `True`, `%name` tokens in incoming user messages
            expand matching notebook documents with provenance tracking.
        send_file: When `True`, exposes the `send_file` tool so the model can
            deliver files as durable turn artifacts.
    """

    max_file_bytes: Optional[int] = None
    max_total_bytes: Optional[int] = None
    max_files: Optional[int] = None
    max_pinned_bytes: Optional[int] = None
    route_uploads_over_bytes: Optional[int] = None
    expand_macros: Optional[bool] = None
    send_file: Optional[bool] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns this notebook config as the wire dictionary sent to the daemon."""
        out: dict[str, Any] = {}
        if self.max_file_bytes is not None:
            out["max_file_bytes"] = self.max_file_bytes
        if self.max_total_bytes is not None:
            out["max_total_bytes"] = self.max_total_bytes
        if self.max_files is not None:
            out["max_files"] = self.max_files
        if self.max_pinned_bytes is not None:
            out["max_pinned_bytes"] = self.max_pinned_bytes
        if self.route_uploads_over_bytes is not None:
            out["route_uploads_over_bytes"] = self.route_uploads_over_bytes
        if self.expand_macros is not None:
            out["expand_macros"] = self.expand_macros
        if self.send_file is not None:
            out["send_file"] = self.send_file
        return out


@dataclass(frozen=True)
class NotebookDoc:
    """One UTF-8 text document stored in a session's notebook.

    Attributes:
        instance_id: Canonical instance id that owns the document.
        path: Normalized relative path inside the notebook.
        content: Full UTF-8 document text.
        byte_len: UTF-8 byte length of `content`.
        rev: 8-character lowercase hex revision token.
        pinned: Whether the document stays in the agent's context at all times.
        last_writer: Provenance of the latest write: `"user"` or `"model"`.
        created_at_ms: Creation time in epoch milliseconds.
        updated_at_ms: Last modification time in epoch milliseconds.
    """

    instance_id: str
    path: str
    content: str
    byte_len: int
    rev: str
    pinned: bool
    last_writer: str
    created_at_ms: int
    updated_at_ms: int

    @classmethod
    def from_wire(cls, raw: Mapping[str, Any]) -> "NotebookDoc":
        """Builds a `NotebookDoc` from the daemon's wire dictionary."""
        return cls(
            instance_id=str(raw["instance_id"]),
            path=str(raw["path"]),
            content=str(raw["content"]),
            byte_len=int(raw["byte_len"]),
            rev=str(raw["rev"]),
            pinned=bool(raw["pinned"]),
            last_writer=str(raw["last_writer"]),
            created_at_ms=int(raw["created_at_ms"]),
            updated_at_ms=int(raw["updated_at_ms"]),
        )


@dataclass(frozen=True)
class NotebookEntry:
    """Metadata for one notebook document without its body text.

    Attributes:
        path: Normalized relative path inside the notebook.
        byte_len: UTF-8 byte length of the document.
        rev: 8-character lowercase hex revision token.
        pinned: Whether the document stays in the agent's context at all times.
        last_writer: Provenance of the latest write: `"user"` or `"model"`.
        created_at_ms: Creation time in epoch milliseconds.
        updated_at_ms: Last modification time in epoch milliseconds.
    """

    path: str
    byte_len: int
    rev: str
    pinned: bool
    last_writer: str
    created_at_ms: int
    updated_at_ms: int

    @classmethod
    def from_wire(cls, raw: Mapping[str, Any]) -> "NotebookEntry":
        """Builds a `NotebookEntry` from the daemon's wire dictionary."""
        return cls(
            path=str(raw["path"]),
            byte_len=int(raw["byte_len"]),
            rev=str(raw["rev"]),
            pinned=bool(raw["pinned"]),
            last_writer=str(raw["last_writer"]),
            created_at_ms=int(raw["created_at_ms"]),
            updated_at_ms=int(raw["updated_at_ms"]),
        )


@dataclass(frozen=True)
class NotebookUsage:
    """Aggregate document count and byte usage for one session's notebook.

    Attributes:
        file_count: Number of documents stored in the session's notebook.
        total_bytes: Combined UTF-8 bytes across all documents.
    """

    file_count: int
    total_bytes: int

    @classmethod
    def from_wire(cls, raw: Mapping[str, Any]) -> "NotebookUsage":
        """Builds a `NotebookUsage` from the daemon's wire dictionary."""
        return cls(
            file_count=int(raw.get("file_count", 0)),
            total_bytes=int(raw.get("total_bytes", 0)),
        )


@dataclass(frozen=True)
class Template:
    """A low-level agent template description sent to the daemon.

    Most applications use `Agent(...)` instead of building a `Template`.

    Attributes:
        id: Template ID. Sessions are stored under it.
        persona: The agent's instructions.
        model_policy: Models the template uses.
        ports: Input ports.
        version: Version recorded with the template.
        pinned_skills: Names of skills always in the prompt.
        available_skills: Names of skills the model may load.
        allowed_tools: Tools the agent may call, as names, `Tool` objects or
            `ToolGroup`s.
        allowed_mounts: Names of MCP servers registered on the client with
            `add_mcp_server` whose tools this template offers, the same as
            listing each server's `plugin_name` in `plugins`. Registration
            fails if a name is not a registered server.
        allowed_subagents: Template IDs the model may delegate to.
        max_subagent_depth: How deep subagents may nest. `None` leaves it to
            the profile.
        manage_subagents: Give the model the tools that list, resume and
            discard its subagents.
        core_profile_schema: Slots of the agent's core profile.
        budget_policy: Turn limits and compaction settings.
        gate_timeout_ms: Milliseconds the daemon waits for a verifier gate
            handler.
        auto_recall_vault: Before each turn, search the session's memory for
            entries matching the user's message and add the matches to the
            context as untrusted reference notes.
        auto_recall_limit: Most memory entries one auto-recall adds. Values
            below 1 count as 1.
        background_review: Review each finished turn in the background and
            save the durable facts it finds to the session's memory. In
            `allow_all` every fact is saved; in `auto` only facts the judge
            approves; in `ask`, `plan`, and `auto` without a judge model,
            nothing is saved.
        time: Time settings, as `Agent(time=...)`.
        plugins: Names of plugins to enable.
        purpose: As `Agent(purpose=...)`.
        base_prompt: As `Agent(base_prompt=...)`.
        project_instructions: As `Agent(project_instructions=...)`.
        environment: As `Agent(environment=...)`.
        surface: As `Agent(surface=...)`.
    """

    id: str
    persona: str
    model_policy: ModelPolicy
    ports: list[Port]
    version: str = "0.1.0"
    pinned_skills: list[str] = field(default_factory=list)
    available_skills: list[str] = field(default_factory=list)

    allowed_tools: Optional[list[Any]] = None
    allowed_mounts: list[str] = field(default_factory=list)
    allowed_subagents: list[str] = field(default_factory=list)
    max_subagent_depth: Limit = None
    manage_subagents: bool = False
    core_profile_schema: CoreProfileSchema = field(default_factory=CoreProfileSchema)
    budget_policy: BudgetPolicy = field(default_factory=BudgetPolicy)
    gate_timeout_ms: int = 30_000
    auto_recall_vault: bool = False
    auto_recall_limit: int = 5
    background_review: bool = False
    time: Optional[TimeSettings] = None
    plugins: list[str] = field(default_factory=list)
    purpose: Optional[str] = None
    base_prompt: PromptChoice = "default"
    project_instructions: Optional[dict[str, str]] = None
    environment: PromptChoice = "default"
    surface: Optional[str] = None
    notebook: Optional[Union[bool, NotebookConfig]] = None

    def to_wire(self, resolved_tools: Optional[list[str]] = None) -> dict[str, Any]:
        """Returns this template as the wire dictionary sent to the daemon.

        Args:
            resolved_tools: Tool names to send as `allowed_tools`. When
                `None`, the template's `allowed_tools` entries are converted
                to strings.

        Returns:
            The template dictionary, with its model policy, ports, policies,
            skills and prompt fields converted to their wire forms.
        """
        wire_tools = (
            resolved_tools
            if resolved_tools is not None
            else [str(t) for t in (self.allowed_tools or [])]
        )
        wire: dict[str, Any] = {
            "id": self.id,
            "version": self.version,
            "persona": self.persona,
            "model_policy": self.model_policy.to_wire(),
            "pinned_skills": self.pinned_skills,
            "available_skills": self.available_skills,
            "allowed_tools": wire_tools,
            "allowed_mounts": self.allowed_mounts,
            "allowed_subagents": self.allowed_subagents,
            "max_subagent_depth": limit_to_wire(
                "max_subagent_depth", self.max_subagent_depth
            ),
            "core_profile_schema": self.core_profile_schema.to_wire(),
            "budget_policy": self.budget_policy.to_wire(),
            "ports": [p.to_wire() for p in self.ports],
            "gate_timeout_ms": self.gate_timeout_ms,
            "auto_recall_vault": self.auto_recall_vault,
            "auto_recall_limit": self.auto_recall_limit,
            "background_review": self.background_review,
        }
        if self.time is not None:
            wire["time"] = self.time.to_wire()
        if self.plugins:
            wire["plugins"] = list(self.plugins)
        if self.notebook is not None:
            wire["notebook"] = (
                self.notebook.to_wire()
                if isinstance(self.notebook, NotebookConfig)
                else bool(self.notebook)
            )
        if self.manage_subagents:
            wire["manage_subagents"] = True
        wire.update(
            prompt_to_wire(
                base_prompt=self.base_prompt,
                purpose=self.purpose,
                project_instructions=self.project_instructions,
                environment=self.environment,
                surface=self.surface,
            )
        )
        return wire


@dataclass(frozen=True)
class SuspendResult:
    """Returned by `ToolContext.suspend` to pause a tool for a host interaction.

    Attributes:
        interaction_id: ID for the interaction; generated when omitted.
        kind: Host-defined interaction kind.
        prompt: Human-readable prompt for the host or person.
        payload: Structured payload for the interaction.
        on_steer: Whether a steering message keeps or cancels the suspension.
    """

    interaction_id: str
    kind: str
    prompt: str
    payload: Any = field(default_factory=dict)
    on_steer: OnSteerPolicy = OnSteerPolicy.KEEP

    def to_wire(self) -> dict[str, Any]:
        """Returns this suspension as the daemon's wire dictionary."""
        return {
            "kind": "suspend",
            "interaction": {
                "interaction_id": self.interaction_id,
                "kind": self.kind,
                "prompt": self.prompt,
                "payload": self.payload,
                "on_steer": self.on_steer.value,
            },
        }


@dataclass(frozen=True)
class GateResult:
    """The verdict a verifier gate returns for a draft reply.

    Attributes:
        passed: Whether the draft is accepted.
        normalized_output: Replacement output when the gate normalized it.
        diagnostics: Why the gate rejected the draft.
        retryable: Whether a rejection allows another model attempt.
    """

    passed: bool
    normalized_output: Any = None
    diagnostics: str = ""
    retryable: bool = True

    @classmethod
    def pass_(cls, normalized_output: Any = None) -> "GateResult":
        """Returns a passing verdict, optionally with normalized output.

        Args:
            normalized_output: Replacement output, or `None` to keep the draft.

        Returns:
            A passing `GateResult`.
        """
        return cls(passed=True, normalized_output=normalized_output)

    @classmethod
    def fail(cls, diagnostics: str, *, retryable: bool = True) -> "GateResult":
        """Returns a failing verdict with feedback for the model.

        Args:
            diagnostics: Feedback explaining why the draft failed.
            retryable: Whether the daemon may retry the model call.

        Returns:
            A failing `GateResult`.
        """
        return cls(passed=False, diagnostics=diagnostics, retryable=retryable)

    def to_wire(self) -> dict[str, Any]:
        """Returns this verdict as the daemon's wire dictionary."""
        if self.passed:
            out: dict[str, Any] = {"verdict": "pass"}
            if self.normalized_output is not None:
                out["normalized_output"] = self.normalized_output
            return out
        return {
            "verdict": "fail",
            "diagnostics": self.diagnostics,
            "retryable": self.retryable,
        }


@dataclass(frozen=True)
class ResumeDecision:
    """What a host decides for a suspended turn, passed to `Session.resume`.

    Prefer the classmethods `approve`, `reject`, `edit`, `answer` and
    `approve_plan` over constructing this directly.

    Attributes:
        kind: Decision kind: `"approve"`, `"reject"`, `"edit"`, `"answer"` or
            `"approve_plan"`.
        edited_args: Replacement tool arguments for an `"edit"` decision.
        source: Who made the decision, usually `"user"`.
        reason: Rejection reason sent back to the model.
        mode: Permission mode after `approve_plan`, or `None` for the default.
        answers: Dialog answers for an `"answer"` decision.
        for_session: For an `"approve"` decision, also let the session call
            the approved tool without asking until the daemon restarts or
            the tool's definition changes. Needs protocol 0.17.
    """

    kind: str
    edited_args: Any = None
    source: str = "user"
    reason: str = ""
    mode: Optional[PermissionMode] = None
    answers: tuple[DialogAnswer, ...] = ()
    for_session: bool = False

    @classmethod
    def answer(cls, answers: Sequence[DialogAnswer]) -> "ResumeDecision":
        """Answers the dialog the turn waits on.

        An answer to an `ask_user` question becomes the call's result and
        never approves anything. A tool or plan approval takes the answer to
        its own dialog: approve, always (tool approvals) or reject.

        Args:
            answers: One answer per question of the dialog.

        Returns:
            The decision to pass to `resume`.
        """
        return cls(kind="answer", answers=tuple(answers))

    @classmethod
    def approve(cls) -> "ResumeDecision":
        """Approves the pending tool call once.

        Returns:
            The decision to pass to `Session.resume`.

        Examples:
            ```python
            await session.resume(interaction_id, ResumeDecision.approve())
            ```
        """
        return cls(kind="approve")

    @classmethod
    def approve_for_session(cls) -> "ResumeDecision":
        """Approves the pending tool call and lets the session call that tool
        again without asking.

        The daemon takes the tool from the pending approval and grants it
        only when this answer wins. The grant lives in the daemon's memory:
        it ends when the daemon restarts or the session is cleared, and a
        changed tool definition asks again. A daemon below protocol 0.17
        can't grant, so `resume` raises `BorrilProtocolError` there.

        Returns:
            The decision to pass to `Session.resume`.
        """
        return cls(kind="approve", for_session=True)

    @classmethod
    def edit(cls, edited_args: Any) -> "ResumeDecision":
        """Approves the pending tool call with edited arguments.

        Args:
            edited_args: Replacement arguments to run the tool with.

        Returns:
            The decision to pass to `Session.resume`.
        """
        return cls(kind="edit", edited_args=edited_args)

    @classmethod
    def approve_plan(cls, mode: Optional[PermissionMode] = None) -> "ResumeDecision":
        """Approves a plan the model proposed and ends plan mode.

        Args:
            mode: The mode the session continues in. `None` follows the
                template's mode, or `ask` when that is plan.

        Returns:
            The decision to pass to `resume`.
        """
        return cls(kind="approve_plan", mode=mode)

    @classmethod
    def reject(cls, reason: str, *, source: str = "user") -> "ResumeDecision":
        """Rejects the pending tool call or question with a reason.

        Args:
            reason: Explanation the model reads in the tool result.
            source: Who rejected it, usually `"user"`.

        Returns:
            The decision to pass to `Session.resume`.
        """
        return cls(kind="reject", reason=reason, source=source)

    def to_wire(self) -> dict[str, Any]:
        """Returns this decision as the daemon's wire dictionary."""
        if self.kind == "approve":
            if self.for_session:
                return {"kind": "approve", "for_session": True}
            return {"kind": "approve"}
        if self.kind == "edit":
            return {"kind": "edit", "edited_args": self.edited_args}
        if self.kind == "approve_plan":
            out: dict[str, Any] = {"kind": "approve_plan"}
            if self.mode is not None:
                out["mode"] = PermissionMode(self.mode).value
            return out
        if self.kind == "answer":
            return {"kind": "answer", "answers": [a.to_wire() for a in self.answers]}
        return {"kind": "reject", "source": self.source, "reason": self.reason}


@dataclass
class ToolContext:
    """What a tool knows about the call it is running for.

    A tool receives it through its first parameter when that parameter is named
    `ctx` or `context`; the model does not see that parameter.

    Attributes:
        call_id: ID of the tool call.
        instance_id: The instance whose model made the call, as
            `template_id:key`. For a subagent, its own instance.
        session_id: The session the call belongs to, as `template_id:key`. For
            a subagent's call, the session that started the subagent.
        turn_id: The turn that made the call.
        root_turn_id: The session turn the call is part of.
        depth: How many subagents deep the call is; 0 in the session itself.
        approved: Whether a person approved this call.
        timeout_ms: Milliseconds the call may run without a heartbeat.
    """

    call_id: str
    instance_id: str
    session_id: str
    turn_id: str
    root_turn_id: str
    depth: int
    approved: bool
    timeout_ms: int
    _heartbeat_fn: Callable[[str, Optional[str]], Awaitable[None]]
    _receipt_fn: Optional[Callable[[str, Any], Awaitable[None]]] = None

    @property
    def session_key(self) -> str:
        """The key of the session the call belongs to, as passed to `Agent.session`.

        Use it to find the user or conversation whose data a tool should use.
        """
        return self.session_id.split(":", 1)[-1]

    async def heartbeat(self, progress_text: Optional[str] = None) -> None:
        """Tells the daemon the tool is still working, resetting its timeout.

        Args:
            progress_text: Progress to show the host, if any.
        """
        await self._heartbeat_fn(self.call_id, progress_text)

    async def receipt(self, content: Any) -> None:
        """Records that the call took effect, and returns once that is durable.

        Await it right after an effect that must not happen twice, such as a
        payment, with what the model should know about it. If the call is then
        cut off, because the daemon or this process dies, the call times out or
        the user stops the turn, the model gets the receipt as the call's
        result, whatever the tool's `recovery` says. A call that returns gives
        its own result as usual, and a call that raises gives its error with
        the receipt. A second receipt replaces the first.

        A crash between the effect and the receipt still leaves the outcome
        unknown.

        Args:
            content: What the model should know, as JSON data.

        Raises:
            BorrilProtocolError: The daemon is older than protocol 0.19.
            BorrilRpcError: The call has ended or been cancelled, or the store
                refused the receipt. The effect has still happened, so return a
                result that says so.
            BorrilConnectionLost: The connection dropped before the daemon
                confirmed the receipt.

        Example:
            ```python
            async def refund(ctx: ToolContext, order: str) -> str:
                refund_id = await payments.refund(order)
                await ctx.receipt({"refund_id": refund_id})
                await email_customer(order, refund_id)
                return f"Refunded {order}."
            ```
        """
        if self._receipt_fn is not None:
            await self._receipt_fn(self.call_id, content)

    def suspend(
        self,
        *,
        kind: str,
        prompt: str = "",
        payload: Any = None,
        interaction_id: Optional[str] = None,
        on_steer: OnSteerPolicy = OnSteerPolicy.KEEP,
    ) -> SuspendResult:
        """Suspends the running tool call on a host interaction.

        The tool returns this result to pause its call until the host or a
        person responds; the turn becomes suspended like a tool approval.

        Args:
            kind: Interaction kind understood by the host.
            prompt: Human-readable prompt for the host or person.
            payload: Structured payload for the interaction.
            interaction_id: Explicit interaction id; a random id is generated
                when omitted.
            on_steer: Whether a steering message keeps or cancels the wait.

        Returns:
            The `SuspendResult` to return from the tool.
        """
        return SuspendResult(
            interaction_id=interaction_id or f"int_{uuid.uuid4().hex}",
            kind=kind,
            prompt=prompt,
            payload={} if payload is None else payload,
            on_steer=on_steer,
        )


@dataclass(frozen=True)
class GateContext:
    """Context passed to a host verifier gate handler.

    Attributes:
        gate_id: Id of the pending gate call.
        instance_id: The agent instance whose reply is being gated.
        turn_id: The turn being gated.
        port_id: Port whose verifier gate is running.
        attempt: Verification attempt number, starting at 1.
    """

    gate_id: str
    instance_id: str
    turn_id: str
    port_id: str
    attempt: int


@dataclass(frozen=True)
class BorrilEvent:
    """A low-level event notification from a subscription or turn stream.

    Durable events share their `type` and fields with the records
    `BorrilClient.events_since` returns, so one parser reads both. Live events
    have `durable` false and no `event_seq`. Higher-level users receive
    `AgentEvent` objects from `Session.stream`.

    Attributes:
        type: The notification name, such as `"turn.completed"` or
            `"stream.delta"`.
        instance_id: The agent instance, as `template_id:key`.
        turn_id: The turn the event belongs to, or `""` when it belongs to
            none.
        data: The notification's parameters as the daemon sent them,
            including `event_seq` and `durable`.
    """

    type: str
    instance_id: str
    turn_id: str
    data: dict[str, Any]

    @property
    def event_seq(self) -> Optional[int]:
        """Position of a stored event in its instance's stream.

        `None` for a live event, which is not stored and cannot be resumed
        from; `durable` in `data` says which it is.
        """
        seq = self.data.get("event_seq")
        return None if seq is None else int(seq)

    @property
    def durable(self) -> bool:
        """Whether the event is stored and replays after its `event_seq`."""
        return self.data.get("durable") is True

    @property
    def text_delta(self) -> Optional[str]:
        """The answer text delta when this is a `stream.delta` event, else `None`."""
        if self.type == "stream.delta":
            val = self.data.get("text_delta")
            return val if isinstance(val, str) else None
        return None

    @property
    def reasoning_delta(self) -> Optional[str]:
        """The reasoning delta when this is a `stream.reasoning_delta`, else `None`."""
        if self.type == "stream.reasoning_delta":
            val = self.data.get("reasoning_delta")
            return val if isinstance(val, str) else None
        return None

    @property
    def cost(self) -> Optional[dict[str, Any]]:
        """The event's cost dictionary, when it carries one."""
        val = self.data.get("cost")
        return val if isinstance(val, dict) else None

    @property
    def usage(self) -> Optional[dict[str, Any]]:
        """The event's usage dictionary, when it carries one."""
        val = self.data.get("usage")
        return val if isinstance(val, dict) else None

    @property
    def is_terminal(self) -> bool:
        """Whether this event ends a turn."""
        return self.type in (
            "turn.completed",
            "turn.suspended",
            "turn.gate_failed",
            "turn.failed",
        )


__all__ = [
    "BorrilEvent",
    "BorrilRpcError",
    "BorrilSuspendedError",
    "BorrilTurnError",
    "BudgetPolicy",
    "CancelResult",
    "Concurrency",
    "ContentPart",
    "CoreProfileSchema",
    "CoreProfileSlot",
    "EventPage",
    "EventRecord",
    "GateContext",
    "GateResult",
    "HistoryPage",
    "InstanceInspection",
    "InstanceState",
    "ModelPolicy",
    "ModelPricing",
    "ModelRef",
    "OnSteerPolicy",
    "Port",
    "ProviderSpec",
    "ReasoningEffort",
    "ResumeDecision",
    "ResumeResult",
    "Skill",
    "StreamMode",
    "SuspendResult",
    "Template",
    "ToolContext",
    "ToolResult",
    "Trust",
    "WatchEvent",
]
