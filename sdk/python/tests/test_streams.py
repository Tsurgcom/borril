from __future__ import annotations

import asyncio
import unittest
from collections import Counter

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply, tool_use

from borril import Agent, ProviderSpec, tool


@tool
def lookup(city: str) -> str:
    """Look up a city.

    Args:
        city: City name.
    """
    return f"{city} is sunny."


def mock_agent(base_url: str, **kwargs) -> Agent:
    return Agent(
        name="streams",
        model="anthropic_mock/claude-sonnet-5-5",
        tools=[lookup],
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=base_url,
            api_key="sk-mock",
        ),
        borrild_bin=BORRILD_BIN,
        **kwargs,
    )


class TestStreamsOnOneInstance(unittest.IsolatedAsyncioTestCase):
    async def test_each_stream_gets_each_event_once(self) -> None:
        mock = MockSseServer(
            [tool_use("c1", "lookup", {"city": "Paris"}), text_reply("Sunny.")]
        )
        await mock.start()
        try:
            async with mock_agent(mock.base_url) as agent:
                session = agent.session("u1")
                watched: list[str] = []
                ready = asyncio.Event()

                async def watch() -> None:
                    stream = agent.client.subscribe_stream(
                        session.instance_id, subscribe_deltas=False
                    )
                    ready.set()
                    async for ev in stream:
                        watched.append(ev.type)
                        if ev.is_terminal:
                            return

                watcher = asyncio.create_task(watch())
                await ready.wait()
                await asyncio.sleep(0.3)
                turn: list[str] = []
                async for ev in session.stream("Weather in Paris?"):
                    turn.append(type(ev).__name__)
                await asyncio.wait_for(watcher, 10)
        finally:
            await mock.stop()

        self.assertEqual(Counter(turn)["ToolCall"], 1, turn)
        self.assertEqual(Counter(turn)["ToolResult"], 1, turn)
        self.assertEqual(Counter(turn)["TurnCompleted"], 1, turn)
        self.assertEqual(Counter(watched)["tool.started"], 1, watched)
        self.assertEqual(Counter(watched)["tool.finished"], 1, watched)
        self.assertEqual(Counter(watched)["turn.completed"], 1, watched)

    async def test_a_subscription_waiting_for_turns_does_not_idle_out(self) -> None:
        mock = MockSseServer([text_reply("Later.")])
        await mock.start()
        try:
            async with mock_agent(mock.base_url, stream_idle_timeout=0.2) as agent:
                session = agent.session("u1")
                seen: list[str] = []

                async def watch() -> None:
                    async for ev in agent.client.subscribe_stream(
                        session.instance_id, subscribe_deltas=False
                    ):
                        seen.append(ev.type)
                        if ev.is_terminal:
                            return

                watcher = asyncio.create_task(watch())
                await asyncio.sleep(1.0)
                self.assertFalse(watcher.done())
                await session.run("Anything new?")
                await asyncio.wait_for(watcher, 10)
        finally:
            await mock.stop()
        self.assertIn("turn.completed", seen)


if __name__ == "__main__":
    unittest.main()
