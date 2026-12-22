from __future__ import annotations

import json
import os
import re
import sys
from typing import Any, Optional, TextIO

from .dialogs import is_tool_approval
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

_ESCAPE_SEQUENCE = re.compile(
    r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[@-Z\\-_])"
)
_CONTROL = re.compile(
    r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u200e\u200f\u202a-\u202e\u2066-\u2069]"
)


def strip_controls(text: str) -> str:
    """Removes terminal escape sequences and control characters from text.

    Args:
        text: Text to clean before printing or displaying.

    Returns:
        The text without escape sequences or control characters.
    """
    return _CONTROL.sub("", _ESCAPE_SEQUENCE.sub("", text))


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
    if value is None:
        return ""
    text = value if isinstance(value, str) else _json(value)
    text = " ".join(strip_controls(text).split())
    if len(text) > limit:
        return text[: limit - 1] + "…"
    return text


def format_call(name: str, args: dict[str, Any], limit: int = 120) -> str:
    """Formats a tool call as a short, single-line string for display.

    Args:
        name: Name of the tool.
        args: Tool arguments to show as `key=value` pairs.
        limit: Maximum length of the returned string before truncation.

    Returns:
        The formatted call, with long arguments and output shortened by `…`
        and control characters removed.
    """
    parts = [f"{k}={_short(_json(v), 60)}" for k, v in args.items()]
    return _short(f"{name}({', '.join(parts)})", limit)


def _full_call(name: str, args: dict[str, Any]) -> str:
    parts = [f"{k}={_json(v)}" for k, v in args.items()]
    return strip_controls(f"{name}({', '.join(parts)})")


def format_usage(usage: Optional[Usage], cost: Optional[Cost]) -> str:
    """Formats token counts and cost as a one-line usage summary.

    Args:
        usage: Token counts to show, or `None` to omit them.
        cost: Cost to show when pricing is known, or `None` to omit it.

    Returns:
        The usage summary, or an empty string when there is nothing to show.
    """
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
    """Renders agent events to a text stream as a terminal-friendly transcript.

    Pass an `AgentEvent` to `handle` to show streamed reasoning and answer
    text, tool calls and results, retries, failures and suspensions. Use
    `start_turn` before each turn and `style` or `line` to print your own
    lines in the same format.
    """

    def __init__(
        self,
        out: Optional[TextIO] = None,
        *,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = False,
        color: Optional[bool] = None,
    ) -> None:
        """Creates a printer that writes to `out`.

        Args:
            out: The text stream to write to; `None` uses `sys.stdout`.
            reasoning: Show the model's streamed reasoning.
            tools: Show tool calls and their results.
            usage: Show token usage and cost after each turn.
            color: Use ANSI colors. `None` turns them off when `NO_COLOR`
                is set, on when `FORCE_COLOR` is set, and otherwise on only
                when `out` is a terminal.
        """
        self.out = out if out is not None else sys.stdout
        self.reasoning = reasoning
        self.tools = tools
        self.usage = usage
        self.color = _use_color(self.out) if color is None else color
        self._mode: Optional[str] = None
        self._at_line_start = True
        self._text_seen = False

    def style(self, text: str, *codes: str) -> str:
        """Wraps text in ANSI style codes when color output is enabled.

        Args:
            text: Text to style.
            *codes: ANSI escape sequences to apply, such as dim or bold.

        Returns:
            The styled text, or `text` unchanged when color is off or no codes
            are given.
        """
        if not self.color or not codes:
            return text
        return "".join(codes) + text + _RESET

    def write(self, text: str) -> None:
        """Writes text to the output stream without adding a newline.

        Args:
            text: Text to write; an empty string is ignored.
        """
        if not text:
            return
        self.out.write(text)
        self.out.flush()
        self._at_line_start = text.endswith("\n")

    def line(self, text: str = "") -> None:
        """Writes a complete line, finishing any partial line first.

        Args:
            text: Text for the line; omit for a blank line.
        """
        self.end_line()
        self.write(text + "\n")
        self._mode = None

    def end_line(self) -> None:
        """Ends the current line with a newline if text is still open on it."""
        if not self._at_line_start:
            self.write("\n")

    def _enter(self, mode: str) -> None:
        if self._mode != mode:
            self.end_line()
            if mode == "text" and self._mode == "reasoning":
                self.write("\n")
            self._mode = mode

    def start_turn(self) -> None:
        """Resets per-turn display state before a new turn begins."""
        self._mode = None
        self._text_seen = False

    def handle(self, event: AgentEvent) -> None:
        """Prints an agent event according to the printer's options.

        Args:
            event: The event to render. Text and reasoning deltas stream in
                place; tool calls, results, retries and terminals appear as
                lines. Events the printer does not display are ignored.
        """
        if isinstance(event, ReasoningDelta):
            text = strip_controls(event.text) if self.reasoning else ""
            if text:
                self._enter("reasoning")
                self.write(self.style(text, _DIM, _ITALIC))
                self._at_line_start = text.endswith("\n")
        elif isinstance(event, TextDelta):
            if event.text:
                self._enter("text")
                self._text_seen = True
                self.write(strip_controls(event.text))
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
                    body = self.style(_short(event.content, 160) or "failed", _RED)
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
                self.write(strip_controls(event.text))
            self.end_line()
            if self.usage:
                summary = format_usage(event.usage, event.cost)
                if summary:
                    self.line(self.style(summary, _DIM))
            self._mode = None
        elif isinstance(event, TurnFailed):
            self.line(
                self.style(
                    f"error ({event.code}): {strip_controls(str(event.detail))}", _RED
                )
            )
        elif isinstance(event, Suspended):
            self.line(self.style(f"⏸ {describe_suspension(event)}", _YELLOW))


def describe_suspension(event: Suspended) -> str:
    """Returns a short human-readable prompt for a suspended turn.

    Args:
        event: The suspension to describe, including its kind, prompt and
            payload.

    Returns:
        Text such as an approval question, the prompt, or a generic note that
        the interaction awaits a decision.
    """
    payload = event.payload if isinstance(event.payload, dict) else {}
    tool_name = payload.get("tool") or payload.get("tool_name")
    args = payload.get("args")
    call = _full_call(str(tool_name), args if isinstance(args, dict) else {})
    if tool_name and is_tool_approval(event.kind):
        return f"Allow {call}?"
    if tool_name and event.prompt:
        return f"{strip_controls(event.prompt)}\n  {call}"
    if event.prompt:
        return strip_controls(event.prompt)
    if tool_name:
        return f"approval needed to run {call}"
    if event.payload not in (None, {}):
        return f"{event.kind}: {_short(event.payload, 160)}"
    return f"{event.kind or 'interaction'} awaiting a decision"


def _user_text(payload: Any) -> str:
    if isinstance(payload, dict) and set(payload) == {"message"}:
        return strip_controls(str(payload["message"]))
    if isinstance(payload, str):
        return strip_controls(payload)
    return strip_controls(_json(payload))


def print_history(printer: TerminalPrinter, entries: list[dict[str, Any]]) -> None:
    """Prints stored session history entries through a terminal printer.

    Renders user messages, assistant text and tool calls, tool results and
    system notices, marking interrupted turns and separating turns with a
    blank line.

    Args:
        printer: Printer whose style and line methods format the output.
        entries: History entries as returned by `Session.history`, in order.
    """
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
            printer.line(strip_controls(str(body.get("text") or "")) + suffix)
        elif tag == "AssistantToolCalls":
            if body.get("text"):
                printer.line(strip_controls(str(body["text"])))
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
                    + printer.style(_short(body.get("content"), 160) or "failed", _RED)
                )
            else:
                printer.line(
                    printer.style("  ← ", _GREEN)
                    + printer.style(_short(body.get("content"), 160), _DIM)
                )
        elif tag == "SystemNotice":
            printer.line(
                printer.style(f"· {strip_controls(str(body.get('text', '')))}", _DIM)
            )
