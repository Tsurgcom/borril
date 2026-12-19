from __future__ import annotations

import unittest
from datetime import timedelta

from test_borril_uds_e2e import MockSseServer
from test_schedules import mock_agent, text_sse, tool_use_sse

from borril import BorrilRpcError, Proactive, Template, TimeSettings, tool


@tool
def lookup() -> str:
    """Look something up."""
    return "found"


def block_text(content) -> str:
    if isinstance(content, str):
        return content
    return "".join(
        b.get("text", "") if b.get("type") == "text" else str(b.get("content", ""))
        for b in content
    )


def user_texts(body: dict) -> list[str]:
    return [
        block_text(m["content"])
        for m in body["messages"]
        if m["role"] == "user"
        and not any(
            isinstance(b, dict) and b.get("type") == "tool_result"
            for b in (m["content"] if isinstance(m["content"], list) else [])
        )
    ]


def tool_result_texts(body: dict) -> list[str]:
    return [
        block_text(b["content"]) if not isinstance(b["content"], str) else b["content"]
        for m in body["messages"]
        if isinstance(m["content"], list)
        for b in m["content"]
        if b.get("type") == "tool_result"
    ]


class TestTimeSettingsWire(unittest.TestCase):
    def test_settings_serialize_to_the_time_field(self) -> None:
        settings = TimeSettings(
            scheduling=True,
            timezone="Europe/Berlin",
            turn_budget=timedelta(minutes=10),
            proactive=Proactive(
                every=timedelta(hours=2),
                instructions="Check the calendar.",
                active_hours=("08:00", "21:00"),
            ),
        )
        self.assertEqual(
            settings.to_wire(),
            {
                "scheduling": True,
                "timestamps": True,
                "timezone": "Europe/Berlin",
                "turn_budget_ms": 600_000,
                "proactive": {
                    "every_ms": 7_200_000,
                    "instructions": "Check the calendar.",
                    "max_per_day": 4,
                    "active_hours": {"start": "08:00", "end": "21:00"},
                },
            },
        )
        self.assertEqual(
            TimeSettings().to_wire(), {"scheduling": False, "timestamps": True}
        )
        self.assertEqual(
            TimeSettings(turn_budget=90).to_wire()["turn_budget_ms"], 90_000
        )
        with self.assertRaises(ValueError):
            TimeSettings(turn_budget=0).to_wire()
        with self.assertRaises(TypeError):
            Proactive(every="2h", instructions="x").to_wire()  # type: ignore[arg-type]

    def test_templates_carry_time_settings(self) -> None:
        from borril import ModelPolicy, ModelRef, Port

        template = Template(
            id="clock",
            persona="",
            model_policy=ModelPolicy(primary=ModelRef(provider="p", model="m")),
            ports=[Port(id="chat")],
            time=TimeSettings(timestamps=False),
        )
        wire = template.to_wire()
        self.assertEqual(wire["time"], {"scheduling": False, "timestamps": False})
        self.assertNotIn("scheduling", wire)


class TestTimeThroughDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_stamps_follow_session_zones_and_never_change(self) -> None:
        mock_llm = MockSseServer(
            [text_sse("One."), text_sse("Two."), text_sse("Three.")]
        )
        await mock_llm.start()
        try:
            async with mock_agent(
                mock_llm.base_url, time=TimeSettings(timezone="europe/berlin")
            ) as agent:
                session = agent.session("u1", timezone="asia/tokyo")
                await session.run("Hi")
                first = user_texts(mock_llm.seen_bodies[0])
                self.assertEqual(len(first), 1)
                self.assertTrue(first[0].startswith("[20"), first[0])
                self.assertTrue(first[0].endswith(" +09:00 Asia/Tokyo]\nHi"), first[0])

                self.assertEqual(
                    await session.set_timezone("America/New_York"), "America/New_York"
                )
                with self.assertRaises(BorrilRpcError):
                    await session.set_timezone("New York")
                await session.run("Again")
                second = user_texts(mock_llm.seen_bodies[1])
                self.assertEqual(second[0], first[0])
                self.assertTrue(
                    second[1].endswith(
                        " America/New_York · time zone or offset changed;"
                        " no action needed]\nAgain"
                    ),
                    second[1],
                )

                await agent.session("u2").run("Hallo")
                berlin = user_texts(mock_llm.seen_bodies[2])
                self.assertTrue(berlin[0].endswith(" Europe/Berlin]\nHallo"), berlin[0])

                history = await session.history()
                inputs = [
                    e["kind"]["UserInput"]["payload"]
                    for e in history.entries
                    if "UserInput" in e["kind"]
                ]
                self.assertEqual(inputs, [{"message": "Hi"}, {"message": "Again"}])
        finally:
            await mock_llm.stop()

    async def test_turn_budget_notes_reach_the_model(self) -> None:
        mock_llm = MockSseServer([tool_use_sse("lookup"), text_sse("Done.")])
        await mock_llm.start()
        try:
            async with mock_agent(
                mock_llm.base_url,
                tools=[lookup],
                time=TimeSettings(timestamps=False, turn_budget=timedelta(minutes=10)),
            ) as agent:
                reply = await agent.run("Look it up.")
                self.assertEqual(reply.text, "Done.")
                self.assertEqual(user_texts(mock_llm.seen_bodies[0]), ["Look it up."])
                results = tool_result_texts(mock_llm.seen_bodies[1])
                self.assertEqual(len(results), 1)
                self.assertRegex(
                    results[0], r"\n\n\[time: [0-9hms ]+ used, [0-9hms ]+ left\]$"
                )
        finally:
            await mock_llm.stop()

    async def test_invalid_time_settings_are_rejected(self) -> None:
        mock_llm = MockSseServer([])
        await mock_llm.start()
        try:
            for settings, expected in [
                (TimeSettings(timezone="Mars/Olympus"), "unknown time zone"),
                (
                    TimeSettings(proactive=Proactive(every=60, instructions="x")),
                    "at least 1 hour",
                ),
                (
                    TimeSettings(
                        proactive=Proactive(
                            every=timedelta(hours=2),
                            instructions="x",
                            active_hours=("8am", "9pm"),
                        )
                    ),
                    "HH:MM",
                ),
            ]:
                with self.assertRaises(BorrilRpcError) as caught:
                    async with mock_agent(mock_llm.base_url, time=settings):
                        pass
                self.assertIn(expected, caught.exception.message)
        finally:
            await mock_llm.stop()
