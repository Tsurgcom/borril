from __future__ import annotations

import base64
import hashlib
import mimetypes
import uuid
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Awaitable, Callable, Optional

from .events import Suspended, ToolResult, TurnFailed


class Concurrency(str, Enum):
    READ_ONLY_PARALLEL = "read_only_parallel"
    EXCLUSIVE = "exclusive"

    @staticmethod
    def resource_keyed(key: str) -> dict[str, str]:
        return {"resource_keyed": key}


class Trust(str, Enum):
    TRUSTED = "trusted"
    UNTRUSTED_EXTERNAL = "untrusted_external"


class StreamMode(str, Enum):
    LIVE_TEXT = "LiveText"
    BUFFERED_GATED = "BufferedGated"
    LIVE_WITH_ROLLBACK = "LiveWithRollback"


class OnSteerPolicy(str, Enum):
    CANCEL = "Cancel"
    KEEP = "Keep"


class BorrilRpcError(RuntimeError):
    def __init__(self, code: int, message: str, data: Any = None) -> None:
        super().__init__(f"Borril RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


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

    def to_wire(self) -> dict[str, Any]:
        out: dict[str, Any] = {"id": self.id, "kind": self.kind}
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


@dataclass(frozen=True)
class Skill:
    id: str
    summary: str
    body_md: str
    version: str = "1.0.0"

    @property
    def sha256(self) -> str:
        return hashlib.sha256(self.body_md.encode("utf-8")).hexdigest()

    def to_wire(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "version": self.version,
            "summary": self.summary,
            "body_md": self.body_md,
            "sha256": self.sha256,
        }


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
    input_schema: Any = None
    output_schema: Any = None
    has_verifier_gate: bool = False
    max_gate_retries: int = 0
    reasoning_effort: Optional[ReasoningEffort] = None

    def to_wire(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "input_schema": _extract_json_schema(self.input_schema),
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
        max_steps_per_turn: Model calls allowed in one turn. The last one must answer.
        max_model_retries: Retries after a transient model error.
        max_context_tokens: The most context the agent uses, even on larger models.
        max_turn_tokens: Reserved; the daemon does not enforce it yet.
        collapse_tools_older_than_turns: Reserved; the daemon does not use it yet.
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

    max_steps_per_turn: int = 20
    max_model_retries: int = 3
    max_context_tokens: int = 128_000
    max_turn_tokens: Optional[int] = None
    collapse_tools_older_than_turns: Optional[int] = 6
    idle_evict_ms: int = 30_000
    compact_reserve_tokens: int = 16_384
    compact_keep_recent_tokens: int = 20_000
    compaction_enabled: bool = True
    compact_ahead_percent: int = 10
    idle_compaction_min_tokens: Optional[int] = 100_000

    def to_wire(self) -> dict[str, Any]:
        return {
            "max_steps_per_turn": self.max_steps_per_turn,
            "max_model_retries": self.max_model_retries,
            "max_context_tokens": self.max_context_tokens,
            "max_turn_tokens": self.max_turn_tokens,
            "collapse_tools_older_than_turns": self.collapse_tools_older_than_turns,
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
    max_subagent_depth: int = 3
    core_profile_schema: CoreProfileSchema = field(default_factory=CoreProfileSchema)
    budget_policy: BudgetPolicy = field(default_factory=BudgetPolicy)
    gate_timeout_ms: int = 30_000
    auto_recall_vault: bool = False
    auto_recall_limit: int = 5
    background_review: bool = False

    def to_wire(self, resolved_tools: Optional[list[str]] = None) -> dict[str, Any]:
        wire_tools = (
            resolved_tools
            if resolved_tools is not None
            else [str(t) for t in (self.allowed_tools or [])]
        )
        return {
            "id": self.id,
            "version": self.version,
            "persona": self.persona,
            "model_policy": self.model_policy.to_wire(),
            "pinned_skills": self.pinned_skills,
            "available_skills": self.available_skills,
            "allowed_tools": wire_tools,
            "allowed_mounts": self.allowed_mounts,
            "allowed_subagents": self.allowed_subagents,
            "max_subagent_depth": self.max_subagent_depth,
            "core_profile_schema": self.core_profile_schema.to_wire(),
            "budget_policy": self.budget_policy.to_wire(),
            "ports": [p.to_wire() for p in self.ports],
            "gate_timeout_ms": self.gate_timeout_ms,
            "auto_recall_vault": self.auto_recall_vault,
            "auto_recall_limit": self.auto_recall_limit,
            "background_review": self.background_review,
        }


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

    @classmethod
    def approve(cls) -> "ResumeDecision":
        return cls(kind="approve")

    @classmethod
    def edit(cls, edited_args: Any) -> "ResumeDecision":
        return cls(kind="edit", edited_args=edited_args)

    @classmethod
    def reject(cls, reason: str, *, source: str = "user") -> "ResumeDecision":
        return cls(kind="reject", reason=reason, source=source)

    def to_wire(self) -> dict[str, Any]:
        if self.kind == "approve":
            return {"kind": "approve"}
        if self.kind == "edit":
            return {"kind": "edit", "edited_args": self.edited_args}
        return {"kind": "reject", "source": self.source, "reason": self.reason}


@dataclass
class ToolContext:
    call_id: str
    instance_id: str
    turn_id: str
    root_turn_id: str
    depth: int
    approved: bool
    timeout_ms: int
    _heartbeat_fn: Callable[[str, Optional[str]], Awaitable[None]]

    async def heartbeat(self, progress_text: Optional[str] = None) -> None:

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
