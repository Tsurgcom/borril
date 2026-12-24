from __future__ import annotations

import asyncio
import contextlib
import importlib
import inspect
import json
import os
import re
import signal
import sys
import threading
import uuid
from typing import TYPE_CHECKING, Any, Callable, Iterator, Optional, TextIO

from .dialogs import (
    REJECT_OPTION,
    Dialog,
    DialogAnswer,
    DialogQuestion,
    is_tool_approval,
)
from .events import Cost, Suspended, TurnReply, Usage
from .terminal import (
    _BOLD,
    _CYAN,
    _DIM,
    _YELLOW,
    TerminalPrinter,
    format_usage,
    print_history,
    strip_controls,
)
from .types import (
    BorrilRpcError,
    BorrilSuspendedError,
    BorrilTurnError,
    ReasoningEffort,
    ResumeDecision,
)
from .wire import ALREADY_ANSWERED_CODE, INTERACTION_NOT_PENDING_CODE

if TYPE_CHECKING:
    from .agent import Agent, Session, TurnStream

_HELP = """\
/new              start a fresh session
/session [key]    show the current session, or switch to <key>
/model [name]     list the allowed models, or switch to one keeping history
/history [n]      show the conversation so far, or its last n entries
/undo [n]         take back the last n turns (1 by default); tool effects stay
/redo             bring back what the last /undo took back
/reasoning        toggle reasoning output
/tools            toggle tool call output
/usage            show tokens and cost for this REPL
/help             show this help
/exit             quit (or Ctrl-D)

End a line with \\ to continue on the next line.
Ctrl-C interrupts a running turn."""


@contextlib.contextmanager
def _sigint(handler: Callable[..., Any]) -> Iterator[None]:
    if threading.current_thread() is not threading.main_thread():
        yield
        return
    previous = signal.signal(signal.SIGINT, handler)
    try:
        yield
    finally:
        signal.signal(signal.SIGINT, previous)


def _terminal(input_fn: Callable[[str], str]) -> Optional[tuple[int, bool]]:
    if input_fn is not input or not inspect.isbuiltin(input):
        return None
    try:
        fd = sys.stdin.fileno()
        if not os.isatty(fd):
            return None
        edits_lines = (
            sys.modules.get("readline") is not None
            and fd == 0
            and sys.stdout.fileno() == 1
            and sys.stdout.isatty()
        )
    except (AttributeError, OSError, ValueError):
        return None
    return fd, edits_lines


@contextlib.contextmanager
def _unbuffered_keys(fd: int) -> Iterator[None]:
    import termios

    saved = termios.tcgetattr(fd)
    mode = termios.tcgetattr(fd)
    mode[3] &= ~(termios.ICANON | termios.ECHO)
    mode[6][termios.VMIN] = 1
    mode[6][termios.VTIME] = 0
    termios.tcsetattr(fd, termios.TCSANOW, mode)
    try:
        yield
    finally:
        with contextlib.suppress(termios.error):
            termios.tcsetattr(fd, termios.TCSANOW, saved)


def _add_usage(total: Usage, extra: Optional[Usage]) -> Usage:
    if extra is None:
        return total
    return Usage(
        input_tokens=total.input_tokens + extra.input_tokens,
        cached_read_tokens=total.cached_read_tokens + extra.cached_read_tokens,
        cache_write_tokens=total.cache_write_tokens + extra.cache_write_tokens,
        output_tokens=total.output_tokens + extra.output_tokens,
        reasoning_tokens=total.reasoning_tokens + extra.reasoning_tokens,
        cache_write_1h_tokens=total.cache_write_1h_tokens + extra.cache_write_1h_tokens,
    )


def _add_cost(total: Cost, extra: Optional[Cost]) -> Cost:
    if extra is None:
        return total
    return Cost(
        total_usd=total.total_usd + extra.total_usd,
        input_usd=total.input_usd + extra.input_usd,
        cached_read_usd=total.cached_read_usd + extra.cached_read_usd,
        cache_write_usd=total.cache_write_usd + extra.cache_write_usd,
        output_usd=total.output_usd + extra.output_usd,
        cache_savings_usd=total.cache_savings_usd + extra.cache_savings_usd,
        pricing_known=total.pricing_known or extra.pricing_known,
    )


class Repl:
    """An interactive terminal loop that talks to an `Agent` in one session.

    `run` prints a banner, reads messages, streams each reply with
    `TerminalPrinter`, and handles slash commands such as `/model`, `/history`,
    `/undo` and `/redo`. When a turn suspends for approval, the REPL asks on
    the terminal whether to approve, reject or edit the tool arguments. It
    tracks cumulative usage, cost and turn count across the session.

    Attributes:
        agent: The agent turns are sent to.
        session: The session the REPL talks in.
        printer: The `TerminalPrinter` that renders replies.
        input_fn: Callable that takes a prompt and returns one input line;
            replace it to feed the REPL from somewhere other than stdin.
        total_usage: Token usage summed over the REPL's turns.
        total_cost: Cost summed over the REPL's turns.
        turns: How many turns the REPL has run.
    """

    def __init__(
        self,
        agent: "Agent",
        *,
        session: Optional[str] = None,
        reasoning: bool = True,
        tools: bool = True,
        usage: bool = True,
        out: Optional[TextIO] = None,
        input_fn: Callable[[str], str] = input,
    ) -> None:
        """Creates a REPL for an agent and opens its session.

        Args:
            agent: The agent to send turns to.
            session: Session key to use. Defaults to a fresh random key, so the
                REPL starts a new conversation each time.
            reasoning: Whether to stream the model's reasoning summaries.
            tools: Whether to show tool calls and their results.
            usage: Whether to show token usage and cost after each turn.
            out: Text stream to write output to. Defaults to standard output.
            input_fn: Callable that takes a prompt and returns one input line.
                Defaults to the built-in `input`.
        """
        self.agent = agent
        self.session: "Session" = agent.session(session or self._fresh_key())
        self.printer = TerminalPrinter(
            out, reasoning=reasoning, tools=tools, usage=usage
        )
        self.input_fn = input_fn
        self.total_usage = Usage()
        self.total_cost = Cost()
        self.turns = 0

    @staticmethod
    def _fresh_key() -> str:
        return f"repl-{uuid.uuid4().hex[:8]}"

    def _say(self, text: str, *codes: str) -> None:
        self.printer.line(self.printer.style(text, *codes))

    def _prompt(self, text: str) -> str:
        if not self.printer.color:
            return text
        return f"\001{_BOLD}{_CYAN}\002{text}\001\033[0m\002"

    async def _read(self, prompt: str) -> Optional[str]:
        self.printer.end_line()
        terminal = _terminal(self.input_fn)
        if terminal is not None:
            fd, edits_lines = terminal
            if not await self._typing_starts(fd, prompt, edits_lines):
                return None
            if not edits_lines:
                prompt = ""
        with _sigint(signal.default_int_handler):
            try:
                return self.input_fn(prompt)
            except EOFError:
                return None
            except KeyboardInterrupt:
                return None

    async def _typing_starts(self, fd: int, prompt: str, edits_lines: bool) -> bool:
        loop = asyncio.get_running_loop()
        typed: asyncio.Future[bool] = loop.create_future()

        def settle(value: bool) -> None:
            if not typed.done():
                typed.set_result(value)

        def interrupt(*_: Any) -> None:
            loop.call_soon_threadsafe(settle, False)

        keys = _unbuffered_keys(fd) if edits_lines else contextlib.nullcontext()
        with _sigint(interrupt), keys:
            sys.stdout.write(re.sub("\001|\002", "", prompt))
            sys.stdout.flush()
            try:
                loop.add_reader(fd, settle, True)
            except (NotImplementedError, OSError):
                settle(True)
            try:
                started = await typed
            finally:
                with contextlib.suppress(NotImplementedError):
                    loop.remove_reader(fd)
        if edits_lines and started:
            sys.stdout.write("\r")
            sys.stdout.flush()
        return started

    async def _read_message(self) -> Optional[str]:
        lines: list[str] = []
        prompt = self._prompt("> ")
        while True:
            line = await self._read(prompt)
            if line is None:
                return None
            if line.endswith("\\"):
                lines.append(line[:-1])
                prompt = self._prompt("… ")
                continue
            lines.append(line)
            return "\n".join(lines)

    def banner(self) -> None:
        """Writes the startup banner to the REPL's output.

        The banner shows the agent's model, the session key, the names of the
        agent's tools, and the keyboard shortcuts for help, interrupting and
        exiting.
        """
        tools = ", ".join(t.name for t in self.agent.tools) or "none"
        self._say(f"borril · {self.agent.model} · session {self.session.key}", _BOLD)
        self._say(f"tools: {tools}", _DIM)
        self._say("/help for commands · Ctrl-C interrupts · Ctrl-D exits", _DIM)

    async def run(self) -> None:
        """Runs the interactive loop until the user exits.

        Prints the banner, then reads messages and runs them through `send`.
        Lines starting with `/` run REPL commands instead. A line ending in
        `\\` continues on the next line. The loop ends on `/exit`, `/quit`,
        Ctrl-D or end of input. Ctrl-C during a running turn interrupts it.

        On a terminal the event loop keeps running until the user starts
        typing, so scheduled turns can call the host's tools and `on_reply`
        fires. The loop pauses from the first key until Enter, and for the
        whole prompt when the input is piped or comes from another `input_fn`.

        Raises:
            BorrilRpcError: A command's daemon request failed, such as
                fetching history.
        """
        with contextlib.suppress(ImportError):
            importlib.import_module("readline")
        self.banner()
        while True:
            message = await self._read_message()
            if message is None:
                self.printer.end_line()
                self.printer.write("\n")
                return
            text = message.strip()
            if not text:
                continue
            if text.startswith("/"):
                if not await self._command(text):
                    return
                continue
            await self.send(message)

    async def _command(self, text: str) -> bool:
        name, _, arg = text.partition(" ")
        arg = arg.strip()
        if name in ("/exit", "/quit"):
            return False
        if name == "/help":
            self._say(_HELP, _DIM)
        elif name == "/new":
            self.session = self._same_model(self._fresh_key())
            self._say(f"new session {self.session.key}", _DIM)
        elif name == "/session":
            if arg:
                self.session = self._same_model(arg)
            self._say(f"session {self.session.key}", _DIM)
        elif name == "/model":
            await self._switch_model(arg)
        elif name == "/history":
            await self._history(arg)
        elif name in ("/undo", "/redo"):
            await self._head_move(name, arg)
        elif name == "/reasoning":
            self.printer.reasoning = not self.printer.reasoning
            self._say(f"reasoning {'on' if self.printer.reasoning else 'off'}", _DIM)
        elif name == "/tools":
            self.printer.tools = not self.printer.tools
            self._say(f"tool output {'on' if self.printer.tools else 'off'}", _DIM)
        elif name == "/usage":
            summary = format_usage(self.total_usage, self.total_cost)
            self._say(f"{self.turns} turn(s) · {summary}", _DIM)
        else:
            self._say(f"unknown command {name}; try /help", _YELLOW)
        return True

    def _same_model(self, key: str) -> "Session":
        from .agent import Session

        return Session(self.agent, key, template_id=self.session.template_id)

    async def _switch_model(self, arg: str) -> None:
        words = arg.split()
        try:
            if not words:
                status = await self.session.model_status()
                self._say(f"model {_model_name(status.get('current'))}", _DIM)
                for allowed in status.get("allowed", []):
                    name = f"{allowed['provider']}/{allowed['model']}"
                    current = status.get("current") or {}
                    mark = (
                        "▸"
                        if (current.get("provider"), current.get("model"))
                        == (allowed["provider"], allowed["model"])
                        else " "
                    )
                    efforts = ", ".join(allowed.get("reasoning_efforts") or [])
                    suffix = f"  efforts: {efforts}" if efforts else ""
                    self._say(f"  {mark} {name}{suffix}", _DIM)
                if len(status.get("allowed", [])) < 2:
                    self._say(
                        "this agent allows no other models; list them in "
                        "Agent(switchable_models=[...]) to switch",
                        _DIM,
                    )
                else:
                    self._say("switch with /model NAME [effort]", _DIM)
                return
            if len(words) > 2:
                self._say("usage: /model [NAME [effort]]", _YELLOW)
                return
            if words[0] == "default":
                switch = await self.session.reset_model()
            else:
                effort: Optional[ReasoningEffort] = None
                if len(words) == 2:
                    try:
                        effort = ReasoningEffort(words[1])
                    except ValueError:
                        allowed = ", ".join(e.value for e in ReasoningEffort)
                        self._say(
                            f"unknown reasoning effort {words[1]!r}; expected one of "
                            f"{allowed}",
                            _YELLOW,
                        )
                        return
                switch = await self.session.switch_model(words[0], effort)
        except BorrilRpcError as err:
            self._say(f"cannot switch to {arg}: {err.message}", _YELLOW)
            return
        self._say(
            f"model {_model_name(switch.get('current'))} from the next turn", _DIM
        )

    async def _head_move(self, name: str, arg: str) -> None:
        if (name == "/redo" and arg) or (
            arg and not (arg.isdecimal() and int(arg) > 0)
        ):
            self._say(f"usage: {'/undo [n]' if name == '/undo' else '/redo'}", _YELLOW)
            return
        try:
            if name == "/undo":
                report = await self.session.undo(int(arg) if arg else 1)
            else:
                report = await self.session.redo()
        except BorrilRpcError as err:
            self._say(f"cannot {name[1:]}: {err.message}", _YELLOW)
            return
        turns = len(report.get("turn_ids") or [])
        verb = "undid" if name == "/undo" else "redid"
        self._say(f"{verb} {turns} turn{'' if turns == 1 else 's'}", _DIM)
        if name != "/undo":
            return
        for effect in report.get("side_effects") or []:
            if effect.get("kind") == "tool_call":
                tool = strip_controls(str(effect.get("tool_name") or "a tool"))
                failed = " (with an error)" if effect.get("is_error") else ""
                self._say(f"  {tool} ran{failed} and is not undone", _YELLOW)
            elif effect.get("kind") == "profile_patch":
                self._say("  a profile change stays in the profile", _YELLOW)
            else:
                self._say("  a side effect stays done", _YELLOW)

    async def _history(self, arg: str) -> None:
        if arg and not arg.isdecimal():
            self._say("usage: /history [n]", _YELLOW)
            return
        entries: list[dict[str, Any]] = []
        after_seq = 0
        while True:
            page = await self.session.history(after_seq=after_seq, limit=100)
            batch = [e for e in page.entries if isinstance(e, dict)]
            entries.extend(batch)
            latest = page.latest_seq or after_seq
            if len(batch) < 100 or latest <= after_seq:
                break
            after_seq = latest
        if not entries:
            self._say("no history yet", _DIM)
            return
        if arg:
            entries = entries[-int(arg) :] if int(arg) > 0 else []
        print_history(self.printer, entries)

    async def send(self, message: Any) -> Optional[TurnReply]:
        """Sends a message in the current session and streams the turn.

        If the turn suspends for a tool approval, prompts on the terminal for
        a decision; for a question or a plan approval, shows its options and
        sends the chosen answer. Resumes the turn until it finishes, fails or
        the user rejects it. When the daemon refuses an answer, prints why and
        asks again, unless the interaction was already answered or is no
        longer pending.

        Args:
            message: Message content passed to `Session.stream`, such as text.

        Returns:
            The completed turn's reply, or `None` when the turn failed,
            was interrupted, was rejected at an approval prompt, or its
            interaction was already answered elsewhere. Failed and
            interrupted turns still count toward the REPL's usage totals.

        Raises:
            Exception: Any error from streaming the turn, or from resuming it
                other than a refused answer, that is not a turn failure,
                cancellation or suspension, such as a `BorrilRpcError`.
        """
        session = self.session
        outcome = await self._turn(lambda: session.stream(message))
        while isinstance(outcome, Suspended):
            suspended = outcome
            decision = await self._decide(suspended)
            try:
                outcome = await self._turn(
                    lambda: session.resume_stream(suspended.interaction_id, decision)
                )
            except BorrilRpcError as err:
                self._say(strip_controls(err.message), _YELLOW)
                if err.code in (ALREADY_ANSWERED_CODE, INTERACTION_NOT_PENDING_CODE):
                    return None
        return outcome

    async def _turn(
        self, make_stream: Callable[[], "TurnStream"]
    ) -> TurnReply | Suspended | None:
        from .agent import _collect

        loop = asyncio.get_running_loop()
        self.printer.start_turn()
        task = asyncio.ensure_future(_collect(make_stream(), self.printer.handle))

        def interrupt(*_: Any) -> None:
            loop.call_soon_threadsafe(task.cancel)

        with _sigint(interrupt):
            await asyncio.wait({task})

        if task.cancelled():
            self._say("interrupted", _YELLOW)
            with contextlib.suppress(Exception):
                await self.session.cancel()
            return None
        exc = task.exception()
        if isinstance(exc, BorrilSuspendedError):
            return exc.suspended
        if isinstance(exc, BorrilTurnError):
            self._record(exc.failed.usage, exc.failed.cost)
            return None
        if exc is not None:
            raise exc
        reply = task.result()
        self._record(reply.usage, reply.cost)
        return reply

    def _record(self, usage: Optional[Usage], cost: Optional[Cost]) -> None:
        self.turns += 1
        self.total_usage = _add_usage(self.total_usage, usage)
        self.total_cost = _add_cost(self.total_cost, cost)

    async def _decide(self, suspended: Suspended) -> ResumeDecision:
        dialog = suspended.dialog
        if dialog is not None and not is_tool_approval(suspended.kind):
            return await self._answer_dialog(dialog)
        while True:
            answer = await self._read(
                self._prompt("approve? [y]es / [n]o / [e]dit args: ")
            )
            if answer is None:
                self._say("rejected", _YELLOW)
                return ResumeDecision.reject("interrupted by user")
            choice = answer.strip().lower()
            if choice in ("y", "yes"):
                return ResumeDecision.approve()
            if choice in ("n", "no"):
                reason = await self._read(self._prompt("reason (optional): "))
                return ResumeDecision.reject((reason or "").strip() or "denied by user")
            if choice in ("e", "edit"):
                raw = await self._read(self._prompt("new args as JSON: "))
                if raw is None:
                    continue
                try:
                    return ResumeDecision.edit(json.loads(raw))
                except json.JSONDecodeError as err:
                    self._say(f"invalid JSON: {err}", _YELLOW)
                    continue
            self._say("answer y, n or e", _DIM)

    async def _answer_dialog(self, dialog: Dialog) -> ResumeDecision:
        if dialog.body:
            self._say(strip_controls(dialog.body), _DIM)
        answers: list[DialogAnswer] = []
        for question in dialog.questions:
            answer = await self._answer_question(question)
            if answer is None:
                self._say("declined", _YELLOW)
                return ResumeDecision.reject("declined by user")
            answers.append(answer)
        return ResumeDecision.answer(answers)

    async def _answer_question(
        self, question: DialogQuestion
    ) -> Optional[DialogAnswer]:
        self._say(f"  {strip_controls(question.text)}")
        for n, option in enumerate(question.options, 1):
            line = f"    {n}. {strip_controls(option.label)}"
            if option.description:
                line += f" - {strip_controls(option.description)}"
            self._say(line)
        hint = f"choose 1-{len(question.options)}" if question.options else ""
        if question.multi_select and question.options:
            hint += ", several separated by commas"
        if question.allow_free_text:
            hint += ", or type an answer" if hint else "type an answer"
        hint += "; empty to decline: "
        while True:
            raw = await self._read(self._prompt(hint))
            if raw is None or not raw.strip():
                return None
            picks = [p.strip() for p in raw.split(",")]
            if all(
                p.isdecimal() and 1 <= int(p) <= len(question.options) for p in picks
            ):
                if len(picks) == 1 or question.multi_select:
                    chosen = [question.options[int(p) - 1].id for p in picks]
                    text = None
                    if question.allow_free_text and REJECT_OPTION in chosen:
                        reason = await self._read(self._prompt("reason (optional): "))
                        text = (reason or "").strip() or None
                    return DialogAnswer(question.id, tuple(chosen), text)
            elif question.allow_free_text:
                return DialogAnswer(question.id, text=raw.strip())
            self._say("choose one of the numbers shown", _DIM)


def _model_name(model: Any) -> str:
    if not isinstance(model, dict):
        return "unknown"
    name = f"{model.get('provider')}/{model.get('model')}"
    effort = model.get("reasoning_effort")
    return f"{name} {effort}" if effort else name
