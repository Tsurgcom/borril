from __future__ import annotations

import io
import json
import tempfile
import textwrap
import unittest
from pathlib import Path
from typing import Optional

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import (
    Agent,
    Cost,
    ProviderSpec,
    ReasoningDelta,
    Repl,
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
from borril.__main__ import _load_agent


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


def _mock_agent(base_url: str, tools: list) -> Agent:
    return Agent(
        model="anthropic_mock/claude-sonnet-4-5",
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
            '⏸ approval needed to run delete_file(path="/tmp/x")\n',
        )

    def test_color_wraps_styles_only_when_enabled(self) -> None:
        plain = TerminalPrinter(io.StringIO(), color=False)
        colored = TerminalPrinter(io.StringIO(), color=True)
        self.assertEqual(plain.style("x", "\033[2m"), "x")
        self.assertEqual(colored.style("x", "\033[2m"), "\033[2mx\033[0m")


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

            self.assertEqual(_load_agent(str(one)).model, "m/x")
            self.assertEqual(_load_agent(f"{two}:b").model, "m/b")
            with self.assertRaisesRegex(SystemExit, "several agents"):
                _load_agent(str(two))
            with self.assertRaisesRegex(SystemExit, "no module-level Agent"):
                _load_agent(str(none))
            with self.assertRaisesRegex(SystemExit, "is not an Agent"):
                _load_agent(f"{none}:x")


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


if __name__ == "__main__":
    unittest.main()
