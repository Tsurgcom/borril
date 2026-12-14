from __future__ import annotations

import asyncio
import unittest
from datetime import datetime, timedelta, timezone

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import Agent, BorrilRpcError, ProviderSpec, Schedule


def text_sse(text: str) -> str:
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":40}}}\n\n'
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


class SlowMockSseServer(MockSseServer):
    def __init__(self, responses: list[str], delay: float) -> None:
        super().__init__(responses)
        self._delay = delay

    async def _handle(self, reader, writer) -> None:
        await asyncio.sleep(self._delay)
        await super()._handle(reader, writer)


def mock_agent(base_url: str, **kwargs) -> Agent:
    return Agent(
        model="anthropic_mock/claude-sonnet-5-5",
        instructions="Follow up when asked.",
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=base_url,
            api_key="sk-mock",
        ),
        borrild_bin=BORRILD_BIN,
        **kwargs,
    )


async def wait_for_finished_turn(agent: Agent, instance_id: str) -> dict:
    for _ in range(200):
        res = await agent.client.events_since(instance_id, after_seq=0, limit=100)
        for rec in res.get("events", []):
            if "TurnFinished" in (rec.get("event") or {}):
                return rec
        await asyncio.sleep(0.05)
    raise AssertionError(f"no scheduled turn finished on {instance_id}")


class TestSchedules(unittest.IsolatedAsyncioTestCase):
    async def test_session_schedules_create_list_cancel_and_fire(self) -> None:
        mock_llm = MockSseServer([text_sse("Followed up.")])
        await mock_llm.start()
        try:
            async with mock_agent(mock_llm.base_url, scheduling=True) as agent:
                session = agent.session("planner")

                hourly = await session.schedule(
                    "Send the hourly digest.", every=timedelta(hours=1)
                )
                self.assertIsInstance(hourly, Schedule)
                self.assertEqual(hourly.kind, "every")
                self.assertEqual(hourly.created_by, "host")
                self.assertEqual(hourly.interval, timedelta(hours=1))
                self.assertEqual(hourly.instance_id, session.instance_id)
                self.assertEqual(hourly.port_id, "chat")
                self.assertEqual(hourly.message, {"message": "Send the hourly digest."})

                later_at = datetime.now(timezone.utc) + timedelta(hours=2)
                later = await session.schedule("Check the export.", at=later_at)
                self.assertEqual(later.kind, "once")
                assert later.next_fire_at is not None
                self.assertLess(abs((later.next_fire_at - later_at).total_seconds()), 1)

                listed = await session.schedules()
                self.assertEqual([s.id for s in listed], [hourly.id, later.id])

                self.assertTrue(await session.cancel_schedule(later.id))
                self.assertFalse(await session.cancel_schedule(later.id))
                self.assertTrue(await session.cancel_schedule(hourly.id))
                self.assertEqual(await session.schedules(), [])

                with self.assertRaises(ValueError):
                    await session.schedule("x", at=later_at, delay=5)
                with self.assertRaises(ValueError):
                    await session.schedule("x")
                with self.assertRaises(BorrilRpcError):
                    await session.schedule("x", every=0.01)

                soon = await session.schedule("Follow up now.", delay=0.05)
                rec = await wait_for_finished_turn(agent, session.instance_id)
                self.assertIn("Completed", rec["event"]["TurnFinished"]["outcome"])
                self.assertEqual(await session.schedules(), [])

                history = await session.history()
                inputs = [
                    e["kind"]["UserInput"]["payload"]
                    for e in history["entries"]
                    if "UserInput" in e["kind"]
                ]
                self.assertEqual(inputs, [{"message": "Follow up now."}])
                self.assertTrue(rec["turn_id"].endswith(f"{soon.id}_1"))

                tools = [t["name"] for t in mock_llm.seen_bodies[0].get("tools", [])]
                for name in ("schedule_wakeup", "list_schedules", "cancel_schedule"):
                    self.assertIn(name, tools)
        finally:
            await mock_llm.stop()

    async def test_quiet_turn_outlives_the_stream_idle_timeout(self) -> None:
        mock_llm = SlowMockSseServer([text_sse("Slow but done.")], delay=1.2)
        await mock_llm.start()
        try:
            async with mock_agent(mock_llm.base_url, stream_idle_timeout=0.3) as agent:
                reply = await agent.run("Think for a while.")
                self.assertEqual(reply.text, "Slow but done.")
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
