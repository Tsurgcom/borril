from __future__ import annotations

import json
import os
import sys
from typing import Any, Optional, TextIO

from .events import (
    AgentEvent,
    Cost,
    ReasoningDelta,
    Retrying,
    Suspended,
    TextDelta,
    ToolCall,
    ToolResult,
    TurnCompleted,
    TurnFailed,
    Usage,
)

_RESET = "\033[0m"
_DIM = "\033[2m"
_ITALIC = "\033[3m"
_RED = "\033[31m"
_GREEN = "\033[32m"
_YELLOW = "\033[33m"
_CYAN = "\033[36m"
_BOLD = "\033[1m"


def _use_color(out: TextIO) -> bool:
    if os.environ.get("NO_COLOR"):
        return False
    if os.environ.get("FORCE_COLOR"):
        return True
    isatty = getattr(out, "isatty", None)
    return bool(isatty and isatty())


def _json(value: Any) -> str:
    try:
        return json.dumps(value, ensure_ascii=False, default=str)
    except Exception:
        return str(value)


def _short(value: Any, limit: int) -> str:
    text = value if isinstance(value, str) else _json(value)
    text = " ".join(text.split())
    if len(text) > limit:
        return text[: limit - 1] + "…"
    return text


def format_call(name: str, args: dict[str, Any], limit: int = 120) -> str:
    parts = [f"{k}={_short(_json(v), 60)}" for k, v in args.items()]
    return _short(f"{name}({', '.join(parts)})", limit)


def format_usage(usage: Optional[Usage], cost: Optional[Cost]) -> str:
    bits: list[str] = []
    if usage is not None:
        bits.append(f"{usage.input_tokens:,} in")
        if usage.cached_read_tokens:
            bits.append(f"{usage.cached_read_tokens:,} cached")
        bits.append(f"{usage.output_tokens:,} out")
        if usage.reasoning_tokens:
            bits.append(f"{usage.reasoning_tokens:,} reasoning")
    if cost is not None and cost.pricing_known:
        bits.append(f"${cost.total_usd:.4f}")
    return " · ".join(bits)


class TerminalPrinter:
    def __init__(
        self,
        out: Optional[TextIO] = None,
        *,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = False,
        color: Optional[bool] = None,
    ) -> None:
        self.out = out if out is not None else sys.stdout
        self.reasoning = reasoning
        self.tools = tools
        self.usage = usage
        self.color = _use_color(self.out) if color is None else color
        self._mode: Optional[str] = None
        self._at_line_start = True
        self._text_seen = False

    def style(self, text: str, *codes: str) -> str:
        if not self.color or not codes:
            return text
        return "".join(codes) + text + _RESET

    def write(self, text: str) -> None:
        if not text:
            return
        self.out.write(text)
        self.out.flush()
        self._at_line_start = text.endswith("\n")

    def line(self, text: str = "") -> None:
        self.end_line()
        self.write(text + "\n")
        self._mode = None

    def end_line(self) -> None:
        if not self._at_line_start:
            self.write("\n")

    def _enter(self, mode: str) -> None:
        if self._mode != mode:
            self.end_line()
            if mode == "text" and self._mode == "reasoning":
                self.write("\n")
            self._mode = mode

    def start_turn(self) -> None:
        self._mode = None
        self._text_seen = False

    def handle(self, event: AgentEvent) -> None:
        if isinstance(event, ReasoningDelta):
            if self.reasoning and event.text:
                self._enter("reasoning")
                self.write(self.style(event.text, _DIM, _ITALIC))
        elif isinstance(event, TextDelta):
            if event.text:
                self._enter("text")
                self._text_seen = True
                self.write(event.text)
        elif isinstance(event, ToolCall):
            if self.tools:
                self.line(
                    self.style("→ ", _CYAN)
                    + self.style(format_call(event.name, event.args), _BOLD)
                )
        elif isinstance(event, ToolResult):
            if self.tools:
                if event.is_error:
                    mark = self.style("  ✗ ", _RED)
                    body = self.style(_short(event.content, 160), _RED)
                else:
                    mark = self.style("  ← ", _GREEN)
                    body = self.style(_short(event.content, 160), _DIM)
                self.line(mark + body)
        elif isinstance(event, Retrying):
            reason = event.reason or "retry"
            detail = f": {_short(event.diagnostics, 120)}" if event.diagnostics else ""
            self.line(
                self.style(
                    f"↻ retrying ({reason}, attempt {event.attempt}){detail}", _DIM
                )
            )
        elif isinstance(event, TurnCompleted):
            if not self._text_seen and event.text:
                self._enter("text")
                self.write(event.text)
            self.end_line()
            if self.usage:
                summary = format_usage(event.usage, event.cost)
                if summary:
                    self.line(self.style(summary, _DIM))
            self._mode = None
        elif isinstance(event, TurnFailed):
            self.line(self.style(f"error ({event.code}): {event.detail}", _RED))
        elif isinstance(event, Suspended):
            self.line(self.style(f"⏸ {describe_suspension(event)}", _YELLOW))


def describe_suspension(event: Suspended) -> str:
    payload = event.payload if isinstance(event.payload, dict) else {}
    tool_name = payload.get("tool") or payload.get("tool_name")
    args = payload.get("args")
    call = format_call(str(tool_name), args if isinstance(args, dict) else {})
    if tool_name and event.kind == "tool_approval":
        return f"Allow {call}?"
    if event.prompt:
        return event.prompt
    if tool_name:
        return f"approval needed to run {call}"
    if event.payload not in (None, {}):
        return f"{event.kind}: {_short(event.payload, 160)}"
    return f"{event.kind or 'interaction'} awaiting a decision"


def _user_text(payload: Any) -> str:
    if isinstance(payload, dict) and set(payload) == {"message"}:
        return str(payload["message"])
    if isinstance(payload, str):
        return payload
    return _json(payload)


def print_history(printer: TerminalPrinter, entries: list[dict[str, Any]]) -> None:
    last_turn: Optional[str] = None
    for entry in entries:
        kind = entry.get("kind")
        if not isinstance(kind, dict) or len(kind) != 1:
            continue
        ((tag, body),) = kind.items()
        body = body if isinstance(body, dict) else {}
        turn_id = entry.get("turn_id")
        if last_turn is not None and turn_id != last_turn and tag == "UserInput":
            printer.line()
        last_turn = turn_id
        meta = entry.get("metadata")
        interrupted = isinstance(meta, dict) and meta.get("interrupted")
        suffix = printer.style(" (interrupted)", _DIM) if interrupted else ""
        if tag == "UserInput":
            printer.line(
                printer.style("> ", _BOLD, _CYAN) + _user_text(body.get("payload"))
            )
        elif tag == "AssistantText":
            printer.line(str(body.get("text") or "") + suffix)
        elif tag == "AssistantToolCalls":
            if body.get("text"):
                printer.line(str(body["text"]))
            for call in body.get("calls") or []:
                if not isinstance(call, dict):
                    continue
                args = call.get("args")
                printer.line(
                    printer.style("→ ", _CYAN)
                    + printer.style(
                        format_call(
                            str(call.get("tool_name", "")),
                            args if isinstance(args, dict) else {},
                        ),
                        _BOLD,
                    )
                    + suffix
                )
        elif tag == "ToolResult":
            if body.get("is_error"):
                printer.line(
                    printer.style("  ✗ ", _RED)
                    + printer.style(_short(body.get("content"), 160), _RED)
                )
            else:
                printer.line(
                    printer.style("  ← ", _GREEN)
                    + printer.style(_short(body.get("content"), 160), _DIM)
                )
        elif tag == "SystemNotice":
            printer.line(printer.style(f"· {body.get('text', '')}", _DIM))
