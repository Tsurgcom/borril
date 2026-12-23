from __future__ import annotations

import asyncio
import contextlib
import gc
import io
import json
import subprocess
import sys
import tempfile
import textwrap
import threading
import unittest
import weakref
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Optional

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import (
    Agent,
    Cost,
    ProviderSpec,
    ReasoningDelta,
    Repl,
    ResumeDecision,
    Suspended,
    TerminalPrinter,
    TextDelta,
    ToolCall,
    ToolResult,
    TurnCompleted,
    TurnFailed,
    Usage,
    tool,
)
from borril._clihost import _find_agent, _UsageError
from borril.terminal import strip_controls


def _anthropic_tool_use(call_id: str, name: str, args: dict) -> str:
    partial = json.dumps(json.dumps(args))
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":40}}}\n\n'
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":'
        f'{{"type":"tool_use","id":"{call_id}","name":"{name}","input":{{}}}}}}\n\n'
        "event: content_block_delta\n"
        'data: {"type":"content_block_delta","index":0,"delta":'
        f'{{"type":"input_json_delta","partial_json":{partial}}}}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def _anthropic_text(text: str) -> str:
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":70}}}\n\n'
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        'data: {"type":"content_block_delta","index":0,"delta":'
        f'{{"type":"text_delta","text":{json.dumps(text)}}}}}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def _mock_agent(base_url: str, tools: list, **kwargs: Any) -> Agent:
    return Agent(
        model="anthropic_mock/claude-sonnet-4-5",
        **kwargs,
        instructions="Be concise.",
        tools=tools,
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=base_url,
            api_key="sk-mock",
        ),
        borrild_bin=BORRILD_BIN,
    )


class _ThreadedMock:
    def __init__(self, responses: list[str]) -> None:
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)
        self.thread.start()
        self.server = MockSseServer(responses)
        self._call(self.server.start())

    def _call(self, coro):
        return asyncio.run_coroutine_threadsafe(coro, self.loop).result(10)

    def stop(self) -> None:
        self._call(self.server.stop())
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join(5)
        self.loop.close()


class TestAskSync(unittest.TestCase):
    def test_ask_keeps_history_streams_and_closes(self) -> None:
        mock = _ThreadedMock(
            [
                _anthropic_text("Paris."),
                _anthropic_tool_use("toolu_a1", "get_weather", {"city": "Paris"}),
                _anthropic_text("Bring a jacket."),
            ]
        )

        @tool(description="Get the weather for a city.")
        def get_weather(city: str) -> dict:
            return {"city": city, "temp_c": 12}

        out = io.StringIO()
        try:
            with _mock_agent(mock.server.base_url, [get_weather]) as agent:
                self.assertEqual(agent.ask("Best picnic city?"), "Paris.")
                with contextlib.redirect_stdout(out):
                    answer = agent.ask("What to wear?", stream=True)
                self.assertTrue(agent._started)
            self.assertFalse(agent._started)
        finally:
            mock.stop()

        self.assertEqual(answer, "Bring a jacket.")
        self.assertEqual(
            out.getvalue(),
            '→ get_weather(city="Paris")\n'
            '  ← {"city": "Paris", "temp_c": 12}\n'
            "Bring a jacket.\n",
        )
        self.assertIn("Best picnic city?", json.dumps(mock.server.seen_bodies[1]))

    def test_a_closed_agent_is_not_kept_alive(self) -> None:
        with Agent(
            model="offline/m",
            provider=ProviderSpec.scripted("offline", ["Hi."]),
            borrild_bin=BORRILD_BIN,
        ) as agent:
            self.assertEqual(agent.ask("hello"), "Hi.")
        closed = weakref.ref(agent)
        del agent
        gc.collect()
        self.assertIsNone(closed())

    def test_failed_start_closes_the_daemon_without_pending_tasks(self) -> None:
        script = textwrap.dedent(
            f"""
            from borril import Agent
            agent = Agent(model="unregistered_provider/x", borrild_bin={str(BORRILD_BIN)!r})
            try:
                agent.ask("hi")
            except Exception as err:
                print("failed:", err)
            print("closed:", agent.client._managed_proc is None)
            """
        )
        sdk_root = Path(__file__).resolve().parents[1]
        result = subprocess.run(
            [sys.executable, "-c", script],
            capture_output=True,
            text=True,
            timeout=30,
            cwd=sdk_root,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("not registered", result.stdout)
        self.assertIn("closed: True", result.stdout)
        self.assertNotIn("Task was destroyed", result.stderr)

    def test_threads_take_turns(self) -> None:
        agent = Agent(
            model="offline/m",
            provider=ProviderSpec.scripted("offline", ["Hi."] * 8),
            borrild_bin=BORRILD_BIN,
        )
        with agent, ThreadPoolExecutor(8) as threads:
            replies = list(
                threads.map(lambda i: agent.ask("hello", session=f"user-{i}"), range(8))
            )
        self.assertEqual(replies, ["Hi."] * 8)
        self.assertFalse(agent._started)

    def test_a_blocking_tool_cannot_ask_its_own_agent(self) -> None:
        errors: list[str] = []

        @tool
        def nested() -> str:
            """Asks the agent that runs it."""
            try:
                return agent.ask("again", session="other")
            except RuntimeError as err:
                errors.append(str(err))
                raise

        agent = Agent(
            model="offline/m",
            provider=ProviderSpec.scripted("offline", [[("nested", {})], "Done."]),
            tools=[nested],
            borrild_bin=BORRILD_BIN,
        )
        with agent:
            self.assertEqual(agent.ask("hello"), "Done.")
        self.assertEqual(len(errors), 1)
        self.assertIn("agent's own tools", errors[0])

    def test_sync_helpers_refuse_a_running_loop(self) -> None:
        agent = Agent(model="m/x", borrild_bin=BORRILD_BIN)

        async def inside() -> None:
            with self.assertRaisesRegex(RuntimeError, "await agent.run"):
                agent.ask("hi")
            with self.assertRaisesRegex(RuntimeError, "await agent.arepl"):
                agent.repl()

        asyncio.run(inside())


class TestTerminalPrinter(unittest.TestCase):
    def test_renders_reasoning_tools_text_and_usage(self) -> None:
        out = io.StringIO()
        printer = TerminalPrinter(out, usage=True, color=False)
        printer.start_turn()
        for ev in [
            ReasoningDelta(text="Check Paris first."),
            ToolCall(name="get_weather", args={"city": "Paris"}),
            ToolResult(content={"temp_c": 18}, name="get_weather"),
            TextDelta(text="Paris is "),
            TextDelta(text="18C."),
            TurnCompleted(
                text="Paris is 18C.",
                usage=Usage(input_tokens=1200, output_tokens=30),
                cost=Cost(total_usd=0.0042, pricing_known=True),
            ),
        ]:
            printer.handle(ev)
        self.assertEqual(
            out.getvalue(),
            "Check Paris first.\n"
            '→ get_weather(city="Paris")\n'
            '  ← {"temp_c": 18}\n'
            "Paris is 18C.\n"
            "1,200 in · 30 out · $0.0042\n",
        )

    def test_hidden_reasoning_and_tools_and_buffered_text(self) -> None:
        out = io.StringIO()
        printer = TerminalPrinter(out, reasoning=False, tools=False, color=False)
        printer.start_turn()
        printer.handle(ReasoningDelta(text="secret"))
        printer.handle(ToolCall(name="t", args={}))
        printer.handle(TurnCompleted(text="final answer"))
        self.assertEqual(out.getvalue(), "final answer\n")

    def test_failures_errors_and_suspensions(self) -> None:
        out = io.StringIO()
        printer = TerminalPrinter(out, color=False)
        printer.handle(TextDelta(text="partial"))
        printer.handle(ToolResult(content="boom", name="t", is_error=True))
        printer.handle(TurnFailed(code="Cancelled", detail="stopped"))
        printer.handle(
            Suspended(
                interaction_id="i1",
                kind="tool_approval",
                payload={"tool": "delete_file", "args": {"path": "/tmp/x"}},
            )
        )
        self.assertEqual(
            out.getvalue(),
            "partial\n"
            "  ✗ boom\n"
            "error (Cancelled): stopped\n"
            '⏸ Allow delete_file(path="/tmp/x")?\n',
        )

    def test_color_wraps_styles_only_when_enabled(self) -> None:
        plain = TerminalPrinter(io.StringIO(), color=False)
        colored = TerminalPrinter(io.StringIO(), color=True)
        self.assertEqual(plain.style("x", "\033[2m"), "x")
        self.assertEqual(colored.style("x", "\033[2m"), "\033[2mx\033[0m")

    def test_color_changes_no_line_breaks_after_reasoning(self) -> None:
        shown = []
        for color in (False, True):
            out = io.StringIO()
            printer = TerminalPrinter(out, color=color)
            printer.start_turn()
            printer.handle(ReasoningDelta(text="Look it up.\n"))
            printer.handle(ToolCall(name="t", args={}))
            printer.handle(ReasoningDelta(text="Done.\n"))
            printer.handle(TextDelta(text="Yes."))
            shown.append(strip_controls(out.getvalue()))
        self.assertEqual(shown[0], "Look it up.\n→ t()\nDone.\n\nYes.")
        self.assertEqual(shown[1], shown[0])


class TestLoadAgentFromFile(unittest.TestCase):
    def test_finds_single_agent_named_agent_and_reports_problems(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            one = Path(tmp) / "one.py"
            one.write_text(
                textwrap.dedent(
                    """
                    from borril import Agent
                    bot = Agent(model="m/x")
                    if __name__ == "__main__":
                        raise SystemExit("main block must not run")
                    """
                )
            )
            two = Path(tmp) / "two.py"
            two.write_text(
                "from borril import Agent\n"
                'a = Agent(model="m/a")\n'
                'b = Agent(model="m/b")\n'
            )
            none = Path(tmp) / "none.py"
            none.write_text("x = 1\n")

            self.assertEqual(_find_agent(str(one)).agent.model, "m/x")
            self.assertEqual(_find_agent(f"{two}:b").agent.model, "m/b")
            with self.assertRaisesRegex(_UsageError, "several agents"):
                _find_agent(str(two))
            with self.assertRaisesRegex(_UsageError, "no module-level Agent"):
                _find_agent(str(none))
            with self.assertRaisesRegex(_UsageError, "is not an Agent"):
                _find_agent(f"{none}:x")

    def test_finds_agent_when_directory_contains_colon(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dated = Path(tmp) / "runs" / "2026-12-20T10:00"
            dated.mkdir(parents=True)
            single = dated / "agent.py"
            single.write_text(
                'from borril import Agent\nmy_agent = Agent(model="m/c")\n'
            )
            multi = dated / "multi.py"
            multi.write_text(
                "from borril import Agent\n"
                'first = Agent(model="m/1")\n'
                'my_agent = Agent(model="m/2")\n'
            )

            self.assertEqual(_find_agent(str(single)).agent.model, "m/c")
            self.assertEqual(_find_agent(f"{single}:my_agent").agent.model, "m/c")
            self.assertEqual(_find_agent(f"{multi}:my_agent").agent.model, "m/2")


class TestPrintAndReplE2E(unittest.IsolatedAsyncioTestCase):
    async def test_session_print_streams_tool_calls_and_text(self) -> None:
        mock_llm = MockSseServer(
            [
                _anthropic_tool_use("toolu_p1", "get_weather", {"city": "Paris"}),
                _anthropic_text("Paris is 18C."),
            ]
        )
        await mock_llm.start()

        @tool(description="Get the weather for a city.")
        async def get_weather(city: str) -> dict:
            return {"city": city, "temp_c": 18}

        out = io.StringIO()
        try:
            async with _mock_agent(mock_llm.base_url, [get_weather]) as agent:
                reply = await agent.session("u1").print(
                    "Weather in Paris?", out=out, usage=True
                )
        finally:
            await mock_llm.stop()

        self.assertEqual(reply.text, "Paris is 18C.")
        lines = out.getvalue().splitlines()
        self.assertEqual(lines[0], '→ get_weather(city="Paris")')
        self.assertEqual(lines[1], '  ← {"city": "Paris", "temp_c": 18}')
        self.assertEqual(lines[2], "Paris is 18C.")
        self.assertRegex(lines[3], r"^\d[\d,]* in · \d+ out")

    async def test_repl_approves_tool_and_runs_commands(self) -> None:
        mock_llm = MockSseServer(
            [
                _anthropic_tool_use("toolu_d1", "delete_note", {"title": "groceries"}),
                _anthropic_text("Deleted groceries."),
            ]
        )
        await mock_llm.start()

        deleted: list[str] = []

        @tool(description="Delete a note by title.", approval=True)
        async def delete_note(title: str) -> dict:
            deleted.append(title)
            return {"deleted": title}

        inputs = iter(["delete my groceries note", "y", "/usage", "/new", "/nope"])
        prompts: list[str] = []

        def fake_input(prompt: str) -> str:
            prompts.append(prompt)
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        try:
            async with _mock_agent(mock_llm.base_url, [delete_note]) as agent:
                repl = Repl(agent, session="r1", out=out, input_fn=fake_input)
                await repl.run()
        finally:
            await mock_llm.stop()

        text = out.getvalue()
        self.assertEqual(deleted, ["groceries"])
        self.assertIn("session r1", text)
        self.assertIn("tools: delete_note", text)
        self.assertIn('⏸ Allow delete_note(title="groceries")?', text)
        self.assertEqual(text.count('→ delete_note(title="groceries")'), 1)
        self.assertIn('  ← {"deleted": "groceries"}', text)
        self.assertIn("Deleted groceries.", text)
        self.assertRegex(text, r"1 turn\(s\) · 110 in · 15 out")
        self.assertIn("new session repl-", text)
        self.assertIn("unknown command /nope", text)
        self.assertTrue(any(p.startswith("approve?") for p in prompts))
        self.assertEqual(len(mock_llm.seen_bodies), 2)

    async def test_repl_undo_and_redo_report_turns_and_kept_effects(self) -> None:
        mock_llm = MockSseServer(
            [
                _anthropic_tool_use("toolu_u1", "delete_note", {"title": "milk"}),
                _anthropic_text("Deleted milk."),
                _anthropic_text("Fresh start."),
            ]
        )
        await mock_llm.start()

        @tool(description="Delete a note by title.")
        async def delete_note(title: str) -> dict:
            return {"deleted": title}

        inputs = iter(
            [
                "delete milk",
                "/undo 5",
                "/undo x",
                "/undo",
                "/redo",
                "/redo",
                "/undo",
                "hello again",
            ]
        )

        def fake_input(prompt: str) -> str:
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        try:
            async with _mock_agent(mock_llm.base_url, [delete_note]) as agent:
                repl = Repl(agent, session="u1", out=out, input_fn=fake_input)
                await repl.run()
        finally:
            await mock_llm.stop()

        text = out.getvalue()
        self.assertIn("cannot undo: asked to undo 5 turns but 1 can be undone", text)
        self.assertIn("usage: /undo [n]", text)
        self.assertEqual(text.count("undid 1 turn"), 2)
        self.assertEqual(text.count("delete_note ran and is not undone"), 2)
        self.assertIn("redid 1 turn", text)
        self.assertIn("cannot redo: nothing to redo", text)
        self.assertIn("Fresh start.", text)
        self.assertNotIn("delete milk", json.dumps(mock_llm.seen_bodies[-1]))

    async def test_repl_model_switch_keeps_history_and_shows_it(self) -> None:
        mock_llm = MockSseServer(
            [
                _anthropic_tool_use("toolu_m1", "get_weather", {"city": "Oslo"}),
                _anthropic_text("Oslo is cold."),
                _anthropic_text("Still cold, says the bigger model."),
            ]
        )
        await mock_llm.start()

        @tool(description="Get the weather for a city.")
        async def get_weather(city: str) -> dict:
            return {"city": city, "temp_c": -3}

        inputs = iter(
            [
                "/model",
                "weather in Oslo?",
                "/model nope/x",
                "/model anthropic_mock/claude-opus-4-5",
                "are you sure?",
                "/history",
                "/history 1",
                "/new",
                "/history",
            ]
        )

        def fake_input(prompt: str) -> str:
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        try:
            async with _mock_agent(
                mock_llm.base_url,
                [get_weather],
                switchable_models=["anthropic_mock/claude-opus-4-5"],
            ) as agent:
                repl = Repl(agent, session="m1", out=out, input_fn=fake_input)
                await repl.run()
                status = await agent.session("m1").model_status()
        finally:
            await mock_llm.stop()

        text = out.getvalue()
        self.assertEqual(status["current"]["model"], "claude-opus-4-5")
        self.assertTrue(status["overridden"])
        self.assertIn("model anthropic_mock/claude-sonnet-4-5\n", text)
        self.assertIn("  ▸ anthropic_mock/claude-sonnet-4-5", text)
        self.assertIn("    anthropic_mock/claude-opus-4-5", text)
        self.assertIn("cannot switch to nope/x", text)
        self.assertIn("switchable", text)
        self.assertIn("model anthropic_mock/claude-opus-4-5 from the next turn", text)
        self.assertEqual(mock_llm.seen_bodies[1]["model"], "claude-sonnet-4-5")
        self.assertEqual(mock_llm.seen_bodies[2]["model"], "claude-opus-4-5")
        self.assertIn("weather in Oslo?", json.dumps(mock_llm.seen_bodies[2]))

        history = text.split("Still cold, says the bigger model.\n", 1)[1]
        self.assertIn(
            "> weather in Oslo?\n"
            '→ get_weather(city="Oslo")\n'
            '  ← {"city": "Oslo", "temp_c": -3}\n'
            "Oslo is cold.\n"
            "\n"
            "> are you sure?\n"
            "Still cold, says the bigger model.\n"
            "Still cold, says the bigger model.\n"
            "new session repl-",
            history,
        )
        self.assertTrue(history.rstrip().endswith("no history yet"))

    async def test_repl_rejection_reaches_the_model(self) -> None:
        mock_llm = MockSseServer(
            [
                _anthropic_tool_use("toolu_d2", "delete_note", {"title": "taxes"}),
                _anthropic_text("Okay, I kept it."),
            ]
        )
        await mock_llm.start()

        deleted: list[str] = []

        @tool(description="Delete a note by title.", approval=True)
        async def delete_note(title: str) -> dict:
            deleted.append(title)
            return {"deleted": title}

        inputs = iter(["delete taxes", "n", "I still need it"])

        def fake_input(prompt: str) -> str:
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        turns: Optional[int] = None
        try:
            async with _mock_agent(mock_llm.base_url, [delete_note]) as agent:
                repl = Repl(agent, out=out, input_fn=fake_input)
                await repl.run()
                turns = repl.turns
        finally:
            await mock_llm.stop()

        self.assertEqual(deleted, [])
        self.assertEqual(turns, 1)
        self.assertIn("Okay, I kept it.", out.getvalue())
        self.assertIn("I still need it", json.dumps(mock_llm.seen_bodies[-1]))

    async def test_repl_answers_a_question_and_survives_a_refused_answer(
        self,
    ) -> None:
        question = {
            "title": "Pick",
            "questions": [
                {
                    "text": "Which colour?",
                    "options": [{"label": "Red"}, {"label": "Blue"}],
                }
            ],
        }
        inputs = iter(["hi", "9", "2"])
        prompts: list[str] = []

        def fake_input(prompt: str) -> str:
            prompts.append(prompt)
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            provider=ProviderSpec.scripted(
                "anthropic", [[("ask_user", question)], "Blue it is."]
            ),
            ask_user=True,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            repl = Repl(agent, session="q1", out=out, input_fn=fake_input)
            answer = repl._decide
            decisions = iter([ResumeDecision.approve()])

            async def decide(suspended: Suspended) -> ResumeDecision:
                return next(decisions, None) or await answer(suspended)

            repl._decide = decide  # type: ignore[method-assign]
            await repl.run()

        text = out.getvalue()
        self.assertIn("it can't be approved", text)
        self.assertIn("Which colour?", text)
        self.assertIn("2. Blue", text)
        self.assertIn("choose one of the numbers shown", text)
        self.assertIn("Blue it is.", text)
        self.assertFalse(any(p.startswith("approve?") for p in prompts))

    async def test_repl_rejects_superscript_and_circled_digits_without_crashing(
        self,
    ) -> None:
        question = {
            "title": "Pick",
            "questions": [
                {
                    "text": "Which colour?",
                    "options": [{"label": "Red"}, {"label": "Blue"}],
                }
            ],
        }
        inputs = iter(["/history ²", "/undo ²", "/redo ³", "hi", "²", "①", "2"])

        def fake_input(prompt: str) -> str:
            try:
                return next(inputs)
            except StopIteration:
                raise EOFError from None

        out = io.StringIO()
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            provider=ProviderSpec.scripted(
                "anthropic", [[("ask_user", question)], "Blue it is."]
            ),
            ask_user=True,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            repl = Repl(agent, session="sup1", out=out, input_fn=fake_input)
            await repl.run()

        text = out.getvalue()
        self.assertIn("usage: /history [n]", text)
        self.assertIn("usage: /undo [n]", text)
        self.assertIn("usage: /redo", text)
        self.assertGreaterEqual(text.count("choose one of the numbers shown"), 2)
        self.assertIn("Blue it is.", text)


if __name__ == "__main__":
    unittest.main()
