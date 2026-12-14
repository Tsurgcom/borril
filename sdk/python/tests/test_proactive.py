from __future__ import annotations

import asyncio
import json
import unittest
from datetime import timedelta

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import (
    Agent,
    Proactive,
    ProactiveEvent,
    ProviderSpec,
    TimeSettings,
)


def text_sse(text: str) -> str:
    delta = json.dumps(
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text},
        }
    )
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":40}}}\n\n'
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        f"data: {delta}\n\n"
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def proactive_agent(base_url: str, **kwargs) -> Agent:
    return Agent(
        model="anthropic_mock/claude-sonnet-5-5",
        instructions="You are a helpful assistant.",
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=base_url,
            api_key="sk-mock",
        ),
        borrild_bin=BORRILD_BIN,
        time=TimeSettings(
            timezone="Europe/Berlin",
            proactive=Proactive(
                every=timedelta(hours=2),
                instructions="Remind the user about deadlines due today.",
            ),
        ),
        **kwargs,
    )


async def wait_for(events: list[ProactiveEvent], kind: str) -> ProactiveEvent:
    for _ in range(200):
        for ev in events:
            if ev.kind == kind:
                return ev
        await asyncio.sleep(0.025)
    raise AssertionError(f"no {kind} event in {events}")


class TestProactive(unittest.IsolatedAsyncioTestCase):
    async def test_acting_check_reaches_on_proactive_callbacks(self) -> None:
        mock_llm = MockSseServer(
            [
                text_sse("Noted: the report is due today."),
                text_sse('{"act": false}'),
                text_sse('{"act": true, "message": "Remind them the report is due."}'),
                text_sse("Reminder: your report is due today."),
                (401, "Unauthorized", '{"error":{"message":"key revoked"}}'),
            ]
        )
        await mock_llm.start()
        try:
            with self.assertLogs("borril", level="ERROR") as logs:
                async with proactive_agent(mock_llm.base_url) as agent:
                    async_events: list[ProactiveEvent] = []
                    sync_events: list[ProactiveEvent] = []

                    @agent.on_proactive
                    async def collect(event: ProactiveEvent) -> None:
                        async_events.append(event)

                    agent.on_proactive(sync_events.append)
                    agent.on_proactive(lambda _event: 1 / 0)

                    session = agent.session("ana")
                    await session.run("My report is due today.")

                    declined = await session.check_proactive()
                    self.assertEqual(declined["outcome"], "declined")
                    self.assertTrue(declined["well_formed"])
                    history = await session.history()
                    self.assertEqual(
                        sum(1 for e in history["entries"] if "UserInput" in e["kind"]),
                        1,
                    )

                    acted = await session.check_proactive()
                    self.assertEqual(acted["outcome"], "acted")
                    self.assertEqual(acted["message"], "Remind them the report is due.")
                    turn_id = acted["turn_id"]

                    started = await wait_for(async_events, "turn_started")
                    self.assertEqual(started.key, "ana")
                    self.assertEqual(started.template_id, agent.template_id)
                    self.assertEqual(started.instance_id, session.instance_id)
                    self.assertEqual(started.turn_id, turn_id)
                    finished = await wait_for(async_events, "turn_finished")
                    self.assertEqual(finished.outcome, "completed")
                    self.assertEqual(
                        finished.text, "Reminder: your report is due today."
                    )
                    self.assertTrue(finished.data["proactive"])
                    self.assertEqual(
                        (await wait_for(sync_events, "turn_finished")).turn_id, turn_id
                    )

                    check = mock_llm.seen_bodies[1]
                    last_user = json.dumps(check["messages"][-1])
                    self.assertIn("Proactive check", last_user)
                    self.assertRegex(last_user, r"\+0[12]:00 Europe/Berlin[ \]]")
                    self.assertIn(
                        "Remind the user about deadlines due today.", last_user
                    )

                    failed = await session.check_proactive()
                    self.assertEqual(failed["outcome"], "failed")
                    failure = await wait_for(async_events, "check_failed")
                    self.assertEqual(failure.key, "ana")
                    self.assertTrue(failure.error)
                    self.assertEqual(len(async_events), 3)
            self.assertEqual(len(logs.records), 3)
            self.assertIn("proactive callback failed", logs.output[0])
        finally:
            await mock_llm.stop()

    async def test_settings_reach_the_wire(self) -> None:
        wire = TimeSettings(
            timezone="Asia/Kolkata",
            proactive=Proactive(
                every=timedelta(hours=3),
                instructions="Check in.",
                active_hours=("22:00", "06:00"),
                max_per_day=2,
            ),
        ).to_wire()
        self.assertEqual(
            wire["proactive"],
            {
                "every_ms": 10_800_000,
                "instructions": "Check in.",
                "max_per_day": 2,
                "active_hours": {"start": "22:00", "end": "06:00"},
            },
        )
        self.assertEqual(wire["timezone"], "Asia/Kolkata")


if __name__ == "__main__":
    unittest.main()
