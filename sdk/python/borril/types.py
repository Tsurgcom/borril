from __future__ import annotations

import base64
import mimetypes
import uuid
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Awaitable, Callable, Optional, Sequence, TypedDict

from .dialogs import (
    CONFIRMATION_REQUIRED_CODE,
    Confirmation,
    Dialog,
    DialogAnswer,
)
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


class Concurrency(str, Enum):
    READ_ONLY_PARALLEL = "read_only_parallel"
    EXCLUSIVE = "exclusive"

    @staticmethod
    def resource_keyed(key: str) -> dict[str, str]:
        return {"resource_keyed": key}


class Trust(str, Enum):
    TRUSTED = "trusted"
    UNTRUSTED_EXTERNAL = "untrusted_external"


class Permission(str, Enum):
    """When a tool's calls need someone's approval before they run.

    Calls that need approval are decided by the session's `PermissionMode`.
    A tool that writes memory must use `ASK_IF_MUTATING` or `ASK` with an
    exclusive or resource-keyed concurrency, so its writes are judged too.

    Attributes:
        ALLOW: Runs without approval in every mode but plan, where a
            mutating call is still refused.
        ASK_IF_MUTATING: Needs approval when the tool is not read-only. The
            default.
        ASK: Needs approval for every call. In auto mode a person answers,
            never the judge.
    """

    ALLOW = "allow"
    ASK_IF_MUTATING = "ask_if_mutating"
    ASK = "ask"


PROPOSE_PLAN_TOOL = "propose_plan"
"""Name of the built-in tool the model presents its plan with in plan mode."""

PLAN_APPROVAL_KIND = "plan_approval"
"""The `kind` of a suspension asking a person to approve a plan. Its payload
holds the `plan` text."""


class PermissionMode(str, Enum):
    """Who approves a session's calls that need approval. Only the host sets it.

    Attributes:
        ASK: A person approves each call.
        AUTO: A judge model approves or denies each call and asks a person
            when unsure. Without a judge model it behaves as `ASK`.
        ALLOW_ALL: Every call runs without approval.
        PLAN: The agent reads and plans without changing anything. Calls
            that would change files or other state are refused, and the
            model can only propose its plan for a person to approve.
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


class InstanceInspection(TypedDict, total=False):
    """A session's state as `Session.inspect` reports it.

    Attributes:
        lifecycle: `"active"`, `"suspended"` and so on.
        resident: Whether the session is loaded.
        active_turn: The running turn, with its `phase`, or `None`. Its
            `spend` dict says where the turn stands against its spending
            limit, across its subagents: `spent_microdollars`,
            `reserved_microdollars` for calls still running,
            `cap_microdollars`, `allowance_microdollars`,
            `ceiling_microdollars` and `wrapping_up`.
        usage_summary: Usage of every model call so far.
        last_turn_usage: Usage of the latest turn that called a model.
        context: Context size, or `None` while the session is not loaded.
        idle_compaction_due_at_ms: When an idle compaction is due, if armed.
        last_model_call_at_ms: When the last model request started.
        prompt_cache_expires_at_ms: When the prompt cache of that request expires.
    """

    instance_id: str
    template_id: str
    lifecycle: str
    resident: bool
    checkpoint_seq: int
    active_turn: Optional[dict[str, Any]]
    suspended_interaction: Optional[dict[str, Any]]
    usage_summary: UsageSummary
    last_turn_usage: Optional[UsageSummary]
    context: Optional[ContextUsage]
    idle_compaction_due_at_ms: Optional[int]
    last_model_call_at_ms: Optional[int]
    prompt_cache_expires_at_ms: Optional[int]


class CompactionReport(TypedDict, total=False):
    """How a requested compaction ended.

    Attributes:
        status: `"compacted"`, `"nothing_to_compact"` or `"failed"`.
        joined: Whether it waited for a summary that was already running.
        checkpoint_seq: The history position the summary covers.
        detail: Why it failed.
    """

    status: str
    joined: bool
    checkpoint_seq: int
    detail: str


class OnSteerPolicy(str, Enum):
    CANCEL = "Cancel"
    KEEP = "Keep"


class BorrilRpcError(RuntimeError):
    def __init__(self, code: int, message: str, data: Any = None) -> None:
        super().__init__(f"Borril RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


DAILY_SPEND_LIMIT_CODE = -32007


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
            start; otherwise None.
    """

    key: str
    spent_usd: float
    cap_usd: MoneyLimit
    cap_source: str
    limit_reached: bool
    resets_in: Optional[float]

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "DailySpend":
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
    def __init__(self, failed: TurnFailed) -> None:
        super().__init__(f"Turn failed ({failed.code}): {failed.detail}")
        self.failed = failed
        self.code = failed.code
        self.detail = failed.detail
        self.turn_id = failed.turn_id


class BorrilSuspendedError(RuntimeError):
    def __init__(self, suspended: Suspended) -> None:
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
    NONE = "none"
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    MAX = "max"
    ADAPTIVE = "adaptive"


@dataclass(frozen=True)
class ContentPart:
    type: str
    text: Optional[str] = None
    media_type: Optional[str] = None
    data_or_url: Optional[str] = None
    filename: Optional[str] = None

    @classmethod
    def from_text(cls, text: str) -> "ContentPart":
        return cls(type="text", text=text)

    @classmethod
    def image_url(cls, url: str, media_type: str = "image/png") -> "ContentPart":
        return cls(type="image", media_type=media_type, data_or_url=url)

    @classmethod
    def image_file(
        cls, path: str | Path, media_type: Optional[str] = None
    ) -> "ContentPart":
        p = Path(path)
        mt = media_type or mimetypes.guess_type(str(p))[0] or "image/png"
        b64 = base64.b64encode(p.read_bytes()).decode("ascii")
        return cls(type="image", media_type=mt, data_or_url=b64)

    @classmethod
    def pdf_file(cls, path: str | Path) -> "ContentPart":
        p = Path(path)
        b64 = base64.b64encode(p.read_bytes()).decode("ascii")
        return cls(
            type="document",
            media_type="application/pdf",
            data_or_url=b64,
            filename=p.name,
        )

    def to_wire(self) -> dict[str, Any]:
        if self.type == "text":
            return {"type": "text", "text": self.text or ""}
        if self.type == "image":
            return {
                "type": "image",
                "media_type": self.media_type or "image/png",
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
    provider: str
    model: str
    reasoning_effort: Optional[ReasoningEffort] = None

    def to_wire(self) -> dict[str, Any]:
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
            ``claude-haiku-5-5`` on ``anthropic``. Pass the primary model to
            summarize on it instead.
        fallback: The model a turn switches to when the primary fails.
    """

    primary: ModelRef
    utility: Optional[ModelRef] = None
    fallback: Optional[ModelRef] = None

    def to_wire(self) -> dict[str, Any]:
        out: dict[str, Any] = {"primary": self.primary.to_wire()}
        if self.utility is not None:
            out["utility"] = self.utility.to_wire()
        if self.fallback is not None:
            out["fallback"] = self.fallback.to_wire()
        return out


@dataclass(frozen=True)
class ModelPricing:
    input_per_mtok_usd: float
    cached_read_per_mtok_usd: float
    cache_write_per_mtok_usd: float
    output_per_mtok_usd: float
    reasoning_per_mtok_usd: Optional[float] = None

    def to_wire(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "input_per_mtok_usd": self.input_per_mtok_usd,
            "cached_read_per_mtok_usd": self.cached_read_per_mtok_usd,
            "cache_write_per_mtok_usd": self.cache_write_per_mtok_usd,
            "output_per_mtok_usd": self.output_per_mtok_usd,
        }
        if self.reasoning_per_mtok_usd is not None:
            out["reasoning_per_mtok_usd"] = self.reasoning_per_mtok_usd
        return out


@dataclass(frozen=True)
class ProviderSpec:
    id: str
    kind: str
    base_url: Optional[str] = None
    api_key: Optional[str] = None
    api_key_env: Optional[str] = None
    max_tokens: Optional[int] = None
    extra_headers: list[tuple[str, str]] = field(default_factory=list)
    extra_body: dict[str, Any] = field(default_factory=dict)
    pricing: dict[str, ModelPricing] = field(default_factory=dict)
    replies: list[dict[str, Any]] = field(default_factory=list)

    @classmethod
    def scripted(
        cls,
        id: str,
        replies: Sequence[str | Sequence[tuple[str, dict[str, Any]]]],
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
                text, and a list of `(tool_name, args)` pairs calls those tools.

        Returns:
            The provider, to pass as `Agent(provider=...)`.

        Examples:
            ```python
            offline = ProviderSpec.scripted(
                "anthropic",
                [[("get_weather", {"city": "Paris"})], "Paris is sunny."],
            )
            agent = Agent(model="anthropic/claude-sonnet-5-5", provider=offline)
            ```
        """
        wire: list[dict[str, Any]] = []
        for reply in replies:
            if isinstance(reply, str):
                wire.append({"text": reply})
            else:
                calls = [{"name": name, "args": dict(args)} for name, args in reply]
                if not calls:
                    raise ValueError("a scripted reply needs text or tool calls")
                wire.append({"tool_calls": calls})
        return cls(id=id, kind="scripted", replies=wire)

    def to_wire(self) -> dict[str, Any]:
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
    id: str
    stream_mode: StreamMode = StreamMode.LIVE_TEXT
    output_schema: Any = None
    has_verifier_gate: bool = False
    max_gate_retries: int = 0
    reasoning_effort: Optional[ReasoningEffort] = None

    def to_wire(self) -> dict[str, Any]:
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
            limit. `None` leaves it to the profile: $2 in development, $0.50
            in production.
        wrap_up_steps: Extra model calls the agent may use to wrap up once the
            turn reaches its step limit. `None` leaves it to the profile (3).
        wrap_up_notice_amounts: Whether the limit notices tell the model the
            dollar amounts. `None` leaves it to the profile, which leaves them
            out.
        max_model_retries: Retries after a transient model error.
        max_context_tokens: The most context the agent uses, even on larger models.
        idle_evict_ms: Idle time before the agent hibernates.
        compact_reserve_tokens: Room kept free below the context limit. A turn
            compacts before any model call that would go past it.
        compact_keep_recent_tokens: Recent history kept verbatim when compacting.
        compaction_enabled: Whether the context is compacted at all.
        compact_ahead_percent: How far below the compaction threshold, as a
            percentage of the context window, a finished turn starts summarizing
            in the background while the prompt cache is still warm. 0 turns
            background compaction off.
        idle_compaction_min_tokens: Smallest context, in estimated tokens, that an idle
            agent summarizes shortly before the prompt cache expires. None turns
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
    max_context_tokens: int = 128_000
    idle_evict_ms: int = 30_000
    compact_reserve_tokens: int = 16_384
    compact_keep_recent_tokens: int = 20_000
    compaction_enabled: bool = True
    compact_ahead_percent: int = 10
    idle_compaction_min_tokens: Optional[int] = 100_000

    def to_wire(self) -> dict[str, Any]:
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
            "compact_reserve_tokens": self.compact_reserve_tokens,
            "compact_keep_recent_tokens": self.compact_keep_recent_tokens,
            "compaction_enabled": self.compaction_enabled,
            "idle_evict_ms": self.idle_evict_ms,
            "compact_ahead_percent": self.compact_ahead_percent,
            "idle_compaction_min_tokens": self.idle_compaction_min_tokens,
        }


@dataclass(frozen=True)
class CoreProfileSlot:
    name: str
    max_entries: int = 8
    max_entry_chars: int = 240

    def to_wire(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "max_entries": self.max_entries,
            "max_entry_chars": self.max_entry_chars,
        }


@dataclass(frozen=True)
class CoreProfileSchema:
    max_total_chars: int = 3200
    slots: list[CoreProfileSlot] = field(default_factory=list)

    def to_wire(self) -> dict[str, Any]:
        return {
            "max_total_chars": self.max_total_chars,
            "slots": [s.to_wire() for s in self.slots],
        }


@dataclass(frozen=True)
class Template:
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

    def to_wire(self, resolved_tools: Optional[list[str]] = None) -> dict[str, Any]:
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
    interaction_id: str
    kind: str
    prompt: str
    payload: Any = field(default_factory=dict)
    on_steer: OnSteerPolicy = OnSteerPolicy.KEEP

    def to_wire(self) -> dict[str, Any]:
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
    passed: bool
    normalized_output: Any = None
    diagnostics: str = ""
    retryable: bool = True

    @classmethod
    def pass_(cls, normalized_output: Any = None) -> "GateResult":
        return cls(passed=True, normalized_output=normalized_output)

    @classmethod
    def fail(cls, diagnostics: str, *, retryable: bool = True) -> "GateResult":
        return cls(passed=False, diagnostics=diagnostics, retryable=retryable)

    def to_wire(self) -> dict[str, Any]:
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
    kind: str
    edited_args: Any = None
    source: str = "user"
    reason: str = ""
    mode: Optional[PermissionMode] = None
    answers: tuple[DialogAnswer, ...] = ()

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
        return cls(kind="approve")

    @classmethod
    def edit(cls, edited_args: Any) -> "ResumeDecision":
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
        return cls(kind="reject", reason=reason, source=source)

    def to_wire(self) -> dict[str, Any]:
        if self.kind == "approve":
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

    A tool receives it by taking a parameter annotated `ToolContext`, which the
    model does not see.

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

    def suspend(
        self,
        *,
        kind: str,
        prompt: str = "",
        payload: Any = None,
        interaction_id: Optional[str] = None,
        on_steer: OnSteerPolicy = OnSteerPolicy.KEEP,
    ) -> SuspendResult:

        return SuspendResult(
            interaction_id=interaction_id or f"int_{uuid.uuid4().hex}",
            kind=kind,
            prompt=prompt,
            payload={} if payload is None else payload,
            on_steer=on_steer,
        )


@dataclass(frozen=True)
class GateContext:
    gate_id: str
    instance_id: str
    turn_id: str
    port_id: str
    attempt: int


@dataclass(frozen=True)
class BorrilEvent:
    type: str
    instance_id: str
    turn_id: str
    data: dict[str, Any]

    @property
    def event_seq(self) -> int:
        return int(self.data.get("event_seq", 0) or 0)

    @property
    def text_delta(self) -> Optional[str]:
        if self.type == "stream.delta":
            val = self.data.get("text_delta")
            return val if isinstance(val, str) else None
        return None

    @property
    def reasoning_delta(self) -> Optional[str]:
        if self.type == "stream.reasoning_delta":
            val = self.data.get("reasoning_delta")
            return val if isinstance(val, str) else None
        return None

    @property
    def cost(self) -> Optional[dict[str, Any]]:
        val = self.data.get("cost")
        return val if isinstance(val, dict) else None

    @property
    def usage(self) -> Optional[dict[str, Any]]:
        val = self.data.get("usage")
        return val if isinstance(val, dict) else None

    @property
    def is_terminal(self) -> bool:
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
    "Concurrency",
    "ContentPart",
    "CoreProfileSchema",
    "CoreProfileSlot",
    "GateContext",
    "GateResult",
    "ModelPolicy",
    "ModelPricing",
    "ModelRef",
    "OnSteerPolicy",
    "Port",
    "ProviderSpec",
    "ReasoningEffort",
    "ResumeDecision",
    "Skill",
    "StreamMode",
    "SuspendResult",
    "Template",
    "ToolContext",
    "ToolResult",
    "Trust",
]
