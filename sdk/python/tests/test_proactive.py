from __future__ import annotations

import asyncio
import json
import signal
import tempfile
import unittest
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer, spawn_borrild

from borril import (
    Agent,
    BorrilRpcError,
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
                    self.assertEqual(check["max_tokens"], 512)
                    self.assertIn("cache_control", json.dumps(check))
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

    async def test_event_checks_carry_context_and_force_past_the_limits(
        self,
    ) -> None:
        hour = datetime.now(timezone.utc).hour
        closed = (f"{(hour + 2) % 24:02d}:00", f"{(hour + 3) % 24:02d}:00")
        mock_llm = MockSseServer(
            [
                text_sse('{"act": true, "message": "Warn them about the delay."}'),
                text_sse("Your flight is 40 minutes late."),
                text_sse('{"act": true, "message": "Tell them it landed."}'),
                text_sse("Your flight has landed."),
                text_sse('{"act": true, "message": "Tell them the gate."}'),
                text_sse("Your flight leaves from gate B12."),
            ]
        )
        await mock_llm.start()

        def on_demand_agent(**limits) -> Agent:
            return Agent(
                model="anthropic_mock/claude-sonnet-5-5",
                instructions="You are a helpful assistant.",
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
                time=TimeSettings(
                    proactive=Proactive(
                        instructions="Tell the user about delays to their trips.",
                        max_per_day=1,
                        **limits,
                    ),
                ),
            )

        try:
            async with on_demand_agent(active_hours=closed) as agent:
                events: list[ProactiveEvent] = []
                agent.on_proactive(events.append)
                session = agent.session("pia")
                event = "Flight LH 454 is delayed by 40 minutes."

                skipped = await session.check_proactive(event)
                self.assertEqual(skipped["outcome"], "skipped")
                self.assertEqual(skipped["reason"], "outside_active_hours")
                self.assertEqual(mock_llm.seen_bodies, [])

                acted = await session.check_proactive(event, force=True)
                self.assertEqual(acted["outcome"], "acted")
                finished = await wait_for(events, "turn_finished")
                self.assertEqual(finished.text, "Your flight is 40 minutes late.")
                cold_check = mock_llm.seen_bodies[0]
                self.assertEqual(cold_check["max_tokens"], 512)
                self.assertNotIn("cache_control", json.dumps(cold_check))
                self.assertIn("cache_control", json.dumps(mock_llm.seen_bodies[1]))
                check = json.dumps(cold_check["messages"][-1])
                self.assertIn(event, check)
                self.assertIn("Tell the user about delays to their trips.", check)
                turn = json.dumps(mock_llm.seen_bodies[1]["messages"][-1])
                self.assertIn(event, turn)
                self.assertIn("Warn them about the delay.", turn)

                with self.assertRaises(BorrilRpcError):
                    await session.check_proactive("x" * 4001, force=True)

            async with on_demand_agent() as agent:
                events = []
                agent.on_proactive(events.append)
                session = agent.session("pia")
                first = await session.check_proactive("LH 454 landed.")
                self.assertEqual(first["outcome"], "acted")
                await wait_for(events, "turn_finished")
                capped = await session.check_proactive("Gate B12 assigned.")
                self.assertEqual(capped["outcome"], "skipped")
                self.assertEqual(capped["reason"], "daily_limit")
                events.clear()
                forced = await session.check_proactive("Gate B12 assigned.", force=True)
                self.assertEqual(forced["outcome"], "acted")
                finished = await wait_for(events, "turn_finished")
                self.assertEqual(finished.text, "Your flight leaves from gate B12.")
                self.assertEqual(len(mock_llm.seen_bodies), 6)
        finally:
            await mock_llm.stop()

    def test_on_demand_settings_leave_out_the_interval(self) -> None:
        wire = Proactive(instructions="Watch for delays.").to_wire()
        self.assertNotIn("every_ms", wire)
        self.assertEqual(wire["instructions"], "Watch for delays.")
        with self.assertRaises(TypeError):
            Proactive(timedelta(hours=2), "Watch for delays.").to_wire()


class TestProactiveReconnect(unittest.IsolatedAsyncioTestCase):
    async def test_a_reconnect_delivers_each_stored_event_once(self) -> None:
        revoked = (401, "Unauthorized", '{"error":{"message":"key revoked"}}')
        mock_llm = MockSseServer([revoked, revoked])
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_pro_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            agent = Agent(
                model="anthropic_mock/claude-sonnet-5-5",
                name="nudger",
                socket=sock,
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                time=TimeSettings(proactive=Proactive(instructions="Check in.")),
            )
            async with agent:
                client = agent.client
                session = agent.session("ana")
                failed = await session.check_proactive()
                self.assertEqual(failed["outcome"], "failed")
                for _ in range(200):
                    if client._unclaimed_proactive.get(agent.template_id):
                        break
                    await asyncio.sleep(0.025)
                self.assertTrue(client._unclaimed_proactive.get(agent.template_id))
                events: list[ProactiveEvent] = []
                agent.on_proactive(events.append)
                first = await wait_for(events, "check_failed")
                self.assertEqual(first.key, "ana")
                self.assertIn("key revoked", first.error or "")
                self.assertIsNotNone(first.cursor)

                old_conn = client.conn_id
                assert client._writer is not None
                client._writer.transport.abort()

                async def reconnected() -> None:
                    while client.conn_id == old_conn:
                        await asyncio.sleep(0.02)

                await asyncio.wait_for(reconnected(), timeout=10)
                again = await session.check_proactive()
                self.assertEqual(again["outcome"], "failed")
                for _ in range(200):
                    if len(events) >= 2:
                        break
                    await asyncio.sleep(0.025)
                await asyncio.sleep(0.2)
                self.assertEqual([e.kind for e in events], ["check_failed"] * 2)
                assert first.cursor is not None and events[1].cursor is not None
                self.assertGreater(events[1].cursor, first.cursor)

                client._dispatch_proactive("proactive.check_failed", first.data)
                await asyncio.sleep(0.05)
                self.assertEqual(len(events), 2)
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()

    async def test_a_daemon_with_a_new_store_resets_the_cursors(self) -> None:
        revoked = (401, "Unauthorized", '{"error":{"message":"key revoked"}}')
        mock_llm = MockSseServer([revoked, revoked, revoked])
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_pro_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            agent = Agent(
                model="anthropic_mock/claude-sonnet-5-5",
                name="restarted",
                socket=sock,
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                time=TimeSettings(proactive=Proactive(instructions="Check in.")),
            )
            events: list[ProactiveEvent] = []
            agent.on_proactive(events.append)
            async with agent:
                client = agent.client
                session = agent.session("ana")
                for _ in range(2):
                    self.assertEqual(
                        (await session.check_proactive())["outcome"], "failed"
                    )
                for _ in range(200):
                    if len(events) >= 2:
                        break
                    await asyncio.sleep(0.025)
                self.assertEqual([e.kind for e in events], ["check_failed"] * 2)
                old_log = events[1].data["event_log"]

                old_boot = client.daemon_boot_id
                client.max_reconnect_attempts = 30
                proc.send_signal(signal.SIGTERM)
                await asyncio.wait_for(proc.wait(), timeout=5.0)
                proc = await spawn_borrild(sock)

                async def reconnected() -> None:
                    while client.daemon_boot_id == old_boot:
                        await asyncio.sleep(0.02)

                await asyncio.wait_for(reconnected(), timeout=10)
                again = await session.check_proactive()
                self.assertEqual(again["outcome"], "failed")
                fresh = None
                for _ in range(200):
                    if len(events) >= 3:
                        fresh = events[2]
                        break
                    await asyncio.sleep(0.025)
                assert fresh is not None, "the new store's event was dropped"
                assert fresh.cursor is not None and events[1].cursor is not None
                self.assertLessEqual(fresh.cursor, events[1].cursor)
                self.assertNotEqual(fresh.data["event_log"], old_log)
                self.assertEqual(fresh.data["check_id"], again["check_id"])
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
