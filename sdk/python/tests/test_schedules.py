from __future__ import annotations

import asyncio
import unittest
from datetime import datetime, timedelta, timezone

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import (
    Agent,
    BorrilRpcError,
    BorrilSuspendedError,
    EventRecord,
    ProviderSpec,
    Schedule,
    TimeSettings,
    tool,
)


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


def tool_use_sse(name: str) -> str:
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":40}}}\n\n'
        "event: content_block_start\n"
        f'data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"toolu_1","name":"{name}","input":{{}}}}}}\n\n'
        "event: content_block_delta\n"
        'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


@tool(approval=True)
def deploy() -> str:
    """Deploy the current build."""
    return "deployed"


async def inspect_instance(agent: Agent, instance_id: str) -> dict:
    state = (await agent.client.inspect(instance_id)).instance
    return state.raw if state is not None else {}


async def scheduled_turn_seen_by_subscriber(
    agent: Agent, session, message: str
) -> tuple[str, str]:
    inst = await inspect_instance(agent, session.instance_id)
    after = int(inst.get("latest_event_seq") or 0)
    seen: list[str] = []

    async def watch() -> str:
        async for ev in agent.client.subscribe_stream(
            session.instance_id,
            after_seq=after,
            subscribe_deltas=False,
            until_terminal=True,
            idle_timeout=10.0,
        ):
            seen.append(ev.type)
            if ev.is_terminal:
                return ev.turn_id
        raise AssertionError("subscription ended without a terminal event")

    watcher = asyncio.create_task(watch())
    await asyncio.sleep(0.2)
    schedule = await session.schedule(message, delay=0.05)
    turn_id = await asyncio.wait_for(watcher, timeout=10.0)
    return turn_id, schedule.id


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


async def wait_for_finished_turn(agent: Agent, instance_id: str) -> EventRecord:
    for _ in range(200):
        page = await agent.client.events_since(instance_id, after_seq=0, limit=100)
        for rec in page.events:
            if rec.type in ("turn.completed", "turn.failed", "turn.gate_failed"):
                return rec
        await asyncio.sleep(0.05)
    raise AssertionError(f"no scheduled turn finished on {instance_id}")


class TestSchedules(unittest.IsolatedAsyncioTestCase):
    async def test_session_schedules_create_list_cancel_and_fire(self) -> None:
        mock_llm = MockSseServer([text_sse("Followed up.")])
        await mock_llm.start()
        try:
            async with mock_agent(
                mock_llm.base_url, time=TimeSettings(scheduling=True)
            ) as agent:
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
                self.assertEqual(rec.type, "turn.completed")
                self.assertEqual(await session.schedules(), [])

                history = await session.history()
                inputs = [
                    e["kind"]["UserInput"]["payload"]
                    for e in history.entries
                    if "UserInput" in e["kind"]
                ]
                self.assertEqual(inputs, [{"message": "Follow up now."}])
                self.assertTrue(rec.turn_id.endswith(f"{soon.id}_1"))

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

    async def test_host_subscription_sees_scheduled_turns_resident_and_hibernated(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [text_sse("Hello."), text_sse("First check."), text_sse("Second check.")]
        )
        await mock_llm.start()
        try:
            async with mock_agent(mock_llm.base_url, idle_evict_ms=2_500) as agent:
                session = agent.session("watched")
                await session.run("Hello.")
                self.assertTrue(
                    (await inspect_instance(agent, session.instance_id))["resident"]
                )

                turn_id, schedule_id = await scheduled_turn_seen_by_subscriber(
                    agent, session, "Check while awake."
                )
                self.assertTrue(turn_id.endswith(f"{schedule_id}_1"))

                for _ in range(200):
                    inst = await inspect_instance(agent, session.instance_id)
                    if not inst.get("resident"):
                        break
                    await asyncio.sleep(0.05)
                self.assertEqual(inst.get("lifecycle"), "hibernated")

                turn_id, schedule_id = await scheduled_turn_seen_by_subscriber(
                    agent, session, "Check after hibernating."
                )
                self.assertTrue(turn_id.endswith(f"{schedule_id}_1"))
        finally:
            await mock_llm.stop()

    async def test_stream_still_times_out_behind_a_suspended_turn(self) -> None:
        mock_llm = MockSseServer([tool_use_sse("deploy"), text_sse("Done.")])
        await mock_llm.start()
        try:
            async with mock_agent(mock_llm.base_url, tools=[deploy]) as agent:
                session = agent.session("gated")
                with self.assertRaises(BorrilSuspendedError):
                    await session.run("Deploy it.")
                loop = asyncio.get_running_loop()
                started = loop.time()
                try:
                    reply = await asyncio.wait_for(
                        session.run("Anything else?", timeout=0.5), timeout=15.0
                    )
                except asyncio.TimeoutError:
                    reply = None
                self.assertLess(loop.time() - started, 10.0)
                if reply is not None:
                    self.assertEqual(reply.text, "Done.")
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
