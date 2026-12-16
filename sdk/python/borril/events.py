from __future__ import annotations

import json
from dataclasses import dataclass, field
from typing import Any, Optional, Union


@dataclass(frozen=True)
class Usage:
    input_tokens: int = 0
    cached_read_tokens: int = 0
    cache_write_tokens: int = 0
    output_tokens: int = 0
    reasoning_tokens: int = 0

    @classmethod
    def from_wire(cls, raw: Optional[dict[str, Any]]) -> "Usage":
        if not isinstance(raw, dict):
            return cls()
        return cls(
            input_tokens=int(raw.get("input_tokens", 0) or 0),
            cached_read_tokens=int(raw.get("cached_read_tokens", 0) or 0),
            cache_write_tokens=int(raw.get("cache_write_tokens", 0) or 0),
            output_tokens=int(raw.get("output_tokens", 0) or 0),
            reasoning_tokens=int(raw.get("reasoning_tokens", 0) or 0),
        )


@dataclass(frozen=True)
class Cost:
    total_usd: float = 0.0
    input_usd: float = 0.0
    cached_read_usd: float = 0.0
    cache_write_usd: float = 0.0
    output_usd: float = 0.0
    cache_savings_usd: float = 0.0
    pricing_known: bool = False
    raw: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_wire(cls, raw: Optional[dict[str, Any]]) -> "Cost":
        if not isinstance(raw, dict):
            return cls()
        return cls(
            total_usd=float(raw.get("total_usd", 0.0) or 0.0),
            input_usd=float(raw.get("input_usd", 0.0) or 0.0),
            cached_read_usd=float(raw.get("cached_read_usd", 0.0) or 0.0),
            cache_write_usd=float(raw.get("cache_write_usd", 0.0) or 0.0),
            output_usd=float(raw.get("output_usd", 0.0) or 0.0),
            cache_savings_usd=float(raw.get("cache_savings_usd", 0.0) or 0.0),
            pricing_known=bool(raw.get("pricing_known", False)),
            raw=dict(raw),
        )


@dataclass(frozen=True)
class TextDelta:
    text: str
    turn_id: str = ""
    instance_id: str = ""
    stream_gen: int = 0
    event_seq: int = 0


@dataclass(frozen=True)
class ReasoningDelta:
    text: str
    turn_id: str = ""
    instance_id: str = ""
    stream_gen: int = 0
    event_seq: int = 0


@dataclass(frozen=True)
class ToolCall:
    name: str
    args: dict[str, Any] = field(default_factory=dict)
    call_id: str = ""
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


@dataclass(frozen=True)
class ToolResult:
    content: Any = None
    profile_patch: Optional[dict[str, Any]] = None
    name: str = ""
    call_id: str = ""
    is_error: bool = False
    status: str = "ok"
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0

    @property
    def output(self) -> Any:
        return self.content

    def to_wire(self) -> dict[str, Any]:
        out: dict[str, Any] = {"kind": "ok", "content": self.content}
        if self.profile_patch is not None:
            out["profile_patch"] = self.profile_patch
        return out


@dataclass(frozen=True)
class ToolJudged:
    """The judge model decided a call that needed approval in auto mode.

    Attributes:
        name: Name of the judged tool.
        call_id: ID of the judged call.
        verdict: `"approve"`, `"deny"` or `"escalate"`. An escalated call
            asks a person when the host started the turn, and fails otherwise.
        reason: The judge's reason, written by a model: show it, never act on it.
    """

    name: str
    call_id: str
    verdict: str
    reason: str = ""
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


@dataclass(frozen=True)
class Retrying:
    attempt: int
    reason: str = ""
    delay_ms: Optional[int] = None
    diagnostics: str = ""
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


@dataclass(frozen=True)
class Suspended:
    interaction_id: str
    kind: str
    prompt: str = ""
    payload: Any = None
    interaction: dict[str, Any] = field(default_factory=dict)
    usage: Optional[Usage] = None
    cost: Optional[Cost] = None
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


@dataclass(frozen=True)
class TurnCompleted:
    """A turn ended with an answer.

    Attributes:
        text: The answer as text.
        output: The answer as the model gave it.
        usage: Tokens the turn used.
        cost: What the turn cost.
        turn_id: The turn.
        instance_id: The agent instance.
        event_seq: Position in the instance's event stream.
        budget_exhausted: Whether the turn ran out of its spending limit, so
            Borril ended it with a short closing message instead of the
            model's answer. The user can continue in the next message.
    """

    text: str
    output: Any = None
    usage: Usage = field(default_factory=Usage)
    cost: Cost = field(default_factory=Cost)
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0
    budget_exhausted: bool = False


@dataclass(frozen=True)
class TurnFailed:
    code: str
    detail: str
    reason: str = ""
    usage: Optional[Usage] = None
    cost: Optional[Cost] = None
    last_draft: Any = None
    diagnostics: str = ""
    resume_from_seq: Optional[int] = None
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


@dataclass(frozen=True)
class Gap:
    kind: str
    skipped: int = 0
    event_seq: int = 0
    turn_id: str = ""
    instance_id: str = ""


@dataclass(frozen=True)
class RawEvent:
    type: str
    data: dict[str, Any] = field(default_factory=dict)
    turn_id: str = ""
    instance_id: str = ""
    event_seq: int = 0


AgentEvent = Union[
    TextDelta,
    ReasoningDelta,
    ToolCall,
    ToolResult,
    ToolJudged,
    Retrying,
    Suspended,
    TurnCompleted,
    TurnFailed,
    Gap,
    RawEvent,
]


@dataclass(frozen=True)
class TurnReply:
    """The answer to one turn, as `Agent.send` returns it.

    Attributes:
        text: The answer as text.
        output: The answer as the model gave it.
        usage: Tokens the turn used.
        cost: What the turn cost.
        turn_id: The turn.
        instance_id: The agent instance.
        event_seq: Position in the instance's event stream.
        budget_exhausted: Whether the turn ran out of its spending limit and
            ended with Borril's closing message.
    """

    text: str
    output: Any
    usage: Usage
    cost: Cost
    turn_id: str
    instance_id: str
    event_seq: int = 0
    budget_exhausted: bool = False


def _output_to_text(output: Any) -> str:
    if output is None:
        return ""
    if isinstance(output, str):
        return output
    try:
        return json.dumps(output)
    except Exception:
        return str(output)


def parse_wire_event(
    event_type: str,
    instance_id: str,
    turn_id: str,
    data: dict[str, Any],
    *,
    tool_args_by_call: Optional[dict[str, dict[str, Any]]] = None,
    tool_results_by_call: Optional[dict[str, Any]] = None,
) -> AgentEvent:

    event_seq = int(data.get("event_seq", 0) or 0)

    if event_type == "stream.delta":
        return TextDelta(
            text=str(data.get("text_delta", "")),
            turn_id=turn_id,
            instance_id=instance_id,
            stream_gen=int(data.get("stream_gen", 0) or 0),
            event_seq=event_seq,
        )

    if event_type == "stream.reasoning_delta":
        text = data.get("reasoning_delta")
        if text is None:
            text = data.get("text_delta", "")
        return ReasoningDelta(
            text=str(text),
            turn_id=turn_id,
            instance_id=instance_id,
            stream_gen=int(data.get("stream_gen", 0) or 0),
            event_seq=event_seq,
        )

    if event_type == "tool.started":
        call_id = str(data.get("call_id", ""))
        args = data.get("args")
        if not isinstance(args, dict) and tool_args_by_call is not None:
            args = tool_args_by_call.get(call_id)
        return ToolCall(
            name=str(data.get("tool_name", "")),
            args=dict(args) if isinstance(args, dict) else {},
            call_id=call_id,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "tool.finished":
        call_id = str(data.get("call_id", ""))
        status = str(data.get("status", "ok"))
        is_error = bool(data.get("is_error", status == "error"))
        content = data.get("result")
        if content is None and tool_results_by_call is not None:
            content = tool_results_by_call.get(call_id)
        return ToolResult(
            content=content,
            name=str(data.get("tool_name", "")),
            call_id=call_id,
            is_error=is_error,
            status=status,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "tool.judged":
        return ToolJudged(
            name=str(data.get("tool_name", "")),
            call_id=str(data.get("call_id", "")),
            verdict=str(data.get("verdict", "")),
            reason=str(data.get("reason", "")),
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "gate.retrying":
        diag = str(data.get("diagnostics", ""))
        return Retrying(
            attempt=int(data.get("attempt", 1) or 1),
            reason="gate_failed",
            diagnostics=diag,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "turn.retrying":
        delay_raw = data.get("delay_ms")
        return Retrying(
            attempt=int(data.get("attempt", 1) or 1),
            reason=str(data.get("reason", "")),
            delay_ms=int(delay_raw) if delay_raw is not None else None,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "turn.suspended":
        inter = data.get("interaction")
        inter_dict = dict(inter) if isinstance(inter, dict) else {}
        return Suspended(
            interaction_id=str(inter_dict.get("interaction_id", "")),
            kind=str(inter_dict.get("kind", "")),
            prompt=str(inter_dict.get("prompt", "")),
            payload=inter_dict.get("payload"),
            interaction=inter_dict,
            usage=Usage.from_wire(data.get("usage")) if data.get("usage") else None,
            cost=Cost.from_wire(data.get("cost")) if data.get("cost") else None,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "turn.completed":
        output = data.get("output")
        return TurnCompleted(
            text=_output_to_text(output),
            output=output,
            usage=Usage.from_wire(data.get("usage")),
            cost=Cost.from_wire(data.get("cost")),
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
            budget_exhausted=data.get("stop") == "budget_exhausted",
        )

    if event_type == "turn.failed":
        code = str(data.get("code", "Failed"))
        reason = str(data.get("reason") or code)
        detail = str(data.get("detail") or reason)
        resume_seq = data.get("resume_from_seq")
        return TurnFailed(
            code=code,
            detail=detail,
            reason=reason,
            usage=Usage.from_wire(data.get("usage")) if data.get("usage") else None,
            cost=Cost.from_wire(data.get("cost")) if data.get("cost") else None,
            resume_from_seq=int(resume_seq) if resume_seq is not None else None,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "turn.gate_failed":
        diag = str(data.get("diagnostics", ""))
        return TurnFailed(
            code="GateFailed",
            detail=diag or "verifier gate failed",
            reason="gate_failed",
            usage=Usage.from_wire(data.get("usage")) if data.get("usage") else None,
            cost=Cost.from_wire(data.get("cost")) if data.get("cost") else None,
            last_draft=data.get("last_draft"),
            diagnostics=diag,
            turn_id=turn_id,
            instance_id=instance_id,
            event_seq=event_seq,
        )

    if event_type == "stream.gap":
        return Gap(
            kind=str(data.get("kind", "unknown")),
            skipped=int(data.get("skipped", 0) or 0),
            event_seq=event_seq,
            turn_id=turn_id,
            instance_id=instance_id,
        )

    return RawEvent(
        type=event_type,
        data=dict(data),
        turn_id=turn_id,
        instance_id=instance_id,
        event_seq=event_seq,
    )
