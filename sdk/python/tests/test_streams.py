from __future__ import annotations

import asyncio
import gc
import json
import unittest
from collections import Counter
from datetime import timedelta

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply, tool_use

from borril import (
    Agent,
    BorrilClient,
    BorrilConnectionLost,
    BorrilRpcError,
    Command,
    Proactive,
    ProviderSpec,
    Reply,
    TimeSettings,
    TurnStream,
    command,
    tool,
)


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


class TestReplies(unittest.IsolatedAsyncioTestCase):
    async def test_replies_of_turns_the_host_did_not_start_reach_on_reply(
        self,
    ) -> None:
        mock = MockSseServer(
            [
                text_reply("Hi."),
                text_reply("Time to call Sam."),
                text_reply('{"act": true, "message": "Remind them of the report."}'),
                text_reply("Your report is due."),
            ]
        )
        await mock.start()
        try:
            agent = mock_agent(
                mock.base_url,
                time=TimeSettings(
                    scheduling=True,
                    proactive=Proactive(
                        every=timedelta(hours=2), instructions="Remind of deadlines."
                    ),
                ),
            )
            replies: list[Reply] = []
            agent.on_reply(replies.append)

            async def wait_for(count: int) -> None:
                for _ in range(400):
                    if len(replies) >= count:
                        return
                    await asyncio.sleep(0.025)
                raise AssertionError(f"only {replies}")

            async with agent:
                session = agent.session("ana")
                await session.run("Hello")
                await session.schedule("Remind me to call Sam.", delay=0.05)
                await wait_for(1)
                acted = await session.check_proactive()
                self.assertEqual(acted["outcome"], "acted")
                await wait_for(2)
                await asyncio.sleep(0.3)
        finally:
            await mock.stop()

        self.assertEqual(len(replies), 2, replies)
        scheduled, proactive = replies
        self.assertEqual(scheduled.source, "schedule")
        self.assertEqual(scheduled.key, "ana")
        self.assertEqual(scheduled.outcome, "completed")
        self.assertEqual(scheduled.text, "Time to call Sam.")
        self.assertEqual(proactive.source, "proactive")
        self.assertEqual(proactive.turn_id, acted["turn_id"])
        self.assertEqual(proactive.text, "Your report is due.")


class TestCompactAndInspect(unittest.IsolatedAsyncioTestCase):
    async def test_compact_inspect_and_an_idle_steer(self) -> None:
        mock = MockSseServer(
            [text_reply("One."), text_reply("Two."), text_reply("Summary.")]
        )
        await mock.start()
        try:
            async with mock_agent(mock.base_url) as agent:
                session = agent.session("u1")
                await session.run("first " * 25_000)
                steer = await session.steer("late")
                self.assertFalse(steer["applied"])
                await session.run("second " * 15_000)
                info = (await session.inspect()).instance
                assert info is not None and info.context is not None
                assert info.last_turn_usage is not None
                self.assertGreater(info.context["tokens"], 0)
                self.assertGreater(info.context["compaction_threshold"], 0)
                assert info.prompt_cache_expires_at_ms is not None
                assert info.last_model_call_at_ms is not None
                self.assertGreater(
                    info.prompt_cache_expires_at_ms, info.last_model_call_at_ms
                )
                self.assertEqual(info.last_turn_usage["tokens_out"], 5)
                self.assertIsNotNone(info.last_turn_id)
                self.assertEqual(info.chat_usage, info.usage_summary)
                report = await session.compact("keep the numbers")
                self.assertEqual(report["status"], "compacted")
                self.assertFalse(report["joined"])
                after = (await session.inspect()).instance
                assert after is not None
                self.assertEqual(after.checkpoint_seq, report["checkpoint_seq"])
                self.assertGreater(after.checkpoint_seq, info.checkpoint_seq)
        finally:
            await mock.stop()
        self.assertIn("keep the numbers", json.dumps(mock.seen_bodies[-1]))


@command(arg_hint="<text>")
def shout(text: str) -> str:
    """Repeat the text in capitals.

    The result keeps its spaces.

    Args:
        text: What to repeat.
    """
    return text.upper()


class TestSlashCommands(unittest.IsolatedAsyncioTestCase):
    async def test_list_submit_and_invoke(self) -> None:
        mock = MockSseServer([text_reply("Ok."), text_reply("Plain.")])
        await mock.start()
        try:
            async with mock_agent(
                mock.base_url,
                commands=[Command.prompt("terse", "Answer in one word."), shout],
                disabled_commands=["export"],
            ) as agent:
                session = agent.session("u1")
                listed = {c["name"]: c for c in await session.commands()}
                self.assertIn("compact", listed)
                self.assertNotIn("export", listed)
                self.assertEqual(listed["shout"]["kind"], "handler")
                self.assertEqual(
                    listed["shout"]["description"], "Repeat the text in capitals."
                )
                self.assertEqual(listed["shout"]["source"], "host")
                self.assertEqual(listed["shout"]["arg_hint"], "<text>")
                self.assertIn("text", listed["shout"]["args_schema"]["properties"])
                self.assertEqual(listed["terse"]["kind"], "prompt")

                reply = await session.submit("/terse what is up")
                self.assertEqual(reply.text, "Ok.")
                body = json.dumps(mock.seen_bodies[-1])
                self.assertIn("Answer in one word.", body)
                self.assertIn("what is up", body)
                self.assertNotIn("/terse", body)

                shouted = await session.submit("/shout hello there")
                self.assertEqual(shouted["kind"], "handler")
                self.assertIn("HELLO THERE", json.dumps(shouted["result"]))
                direct = await session.command("shout", {"text": "again"})
                self.assertIn("AGAIN", json.dumps(direct["result"]))

                with self.assertRaises(BorrilRpcError):
                    await session.submit("/nope now")
                compacted = await session.submit("/compact")
                self.assertEqual(compacted["kind"], "session")
                stream = session.submit_stream("/shout once more")
                self.assertEqual([event async for event in stream], [])
                assert stream.command is not None
                self.assertIn("ONCE MORE", json.dumps(stream.command["result"]))

                await session.run("/terse taken literally")
                self.assertIn(
                    "/terse taken literally", json.dumps(mock.seen_bodies[-1])
                )
                self.assertEqual(len(mock.seen_bodies), 2)
                tools = json.dumps(mock.seen_bodies[-1].get("tools", []))
                self.assertNotIn("command__shout", tools)
        finally:
            await mock.stop()


class TestUndoRedoEdit(unittest.IsolatedAsyncioTestCase):
    async def test_undo_redo_and_edit_over_the_wire(self) -> None:
        mock = MockSseServer(
            [text_reply("One."), text_reply("Two."), text_reply("Edited.")]
        )
        await mock.start()
        try:
            async with mock_agent(mock.base_url) as agent:
                session = agent.session("u1")
                watched: list[tuple[str, str]] = []
                ready = asyncio.Event()

                async def watch() -> None:
                    stream = agent.client.subscribe_stream(
                        session.instance_id, subscribe_deltas=False
                    )
                    ready.set()
                    async for ev in stream:
                        if ev.type.startswith("turns."):
                            watched.append((ev.type, ev.turn_id or ""))
                        if len(watched) == 3:
                            return

                watcher = asyncio.create_task(watch())
                await ready.wait()
                first = await session.run("first question")
                second = await session.run("second question")

                undone = await session.undo()
                self.assertEqual(undone["turn_ids"], [second.turn_id])
                history = json.dumps((await session.history()).entries)
                self.assertIn("first question", history)
                self.assertNotIn("second question", history)
                redone = await session.redo()
                self.assertEqual(redone["turn_ids"], [second.turn_id])
                self.assertIn(
                    "second question", json.dumps((await session.history()).entries)
                )

                with self.assertRaises(BorrilRpcError) as refused:
                    await session.undo(5)
                self.assertEqual(
                    refused.exception.data["refusal"]["kind"], "not_enough_turns"
                )

                stream = session.edit_stream(first.turn_id, "edited question")
                async for _ in stream:
                    pass
                self.assertEqual(
                    stream.undone["turn_ids"], [first.turn_id, second.turn_id]
                )
                edited_turn_id = stream.turn_id
                history = json.dumps((await session.history()).entries)
                self.assertIn("edited question", history)
                self.assertNotIn("first question", history)
                self.assertNotIn("second question", history)
                with self.assertRaises(BorrilRpcError):
                    await session.redo()
                await asyncio.wait_for(watcher, 10)
        finally:
            await mock.stop()
        self.assertEqual(
            [kind for kind, _ in watched],
            ["turns.undone", "turns.redone", "turns.undone"],
        )
        self.assertTrue(all(op.startswith("headmove_") for _, op in watched[:2]))
        self.assertEqual(watched[2][1], edited_turn_id)
        last = json.dumps(mock.seen_bodies[-1])
        self.assertIn("edited question", last)
        self.assertNotIn("first question", last)


class TestCancelDuringAReconnect(unittest.IsolatedAsyncioTestCase):
    async def test_a_cancel_is_sent_though_the_connection_is_down(self) -> None:
        async def cancel(stream: TurnStream) -> None:
            await stream.cancel()

        async def interrupt(stream: TurnStream) -> None:
            task = asyncio.ensure_future(stream.__anext__())
            await asyncio.sleep(0)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            await asyncio.sleep(0)

        for stop in (cancel, interrupt):
            with self.subTest(stop.__name__):
                client = BorrilClient("/nonexistent.sock")
                calls: list[tuple[str, dict]] = []

                async def rpc(method: str, params: dict, **_: object) -> dict:
                    calls.append((method, params))
                    return {"turn_id": "t1", "cancelled": True}

                client._rpc = rpc  # type: ignore[method-assign]
                stream = TurnStream(client, "a:u", port_id="chat", payload={})
                await stream._ensure_started()
                self.assertIsNone(client._writer)
                await stop(stream)
                self.assertEqual(
                    [params["turn_id"] for name, params in calls if "cancel" in name],
                    ["t1"],
                )


class TestAbandonedStream(unittest.IsolatedAsyncioTestCase):
    async def test_a_cancel_that_fails_is_not_reported(self) -> None:
        client = BorrilClient("/nonexistent.sock")
        client._writer = object()  # type: ignore[assignment]
        cancels: list[dict] = []
        reported: list[dict] = []

        async def rpc(method: str, params: dict, **_: object) -> dict:
            if "cancel" in method:
                cancels.append(params)
                raise BorrilConnectionLost("borrild closed connection")
            return {"turn_id": "t1"}

        client._rpc = rpc  # type: ignore[method-assign]
        loop = asyncio.get_running_loop()
        loop.set_exception_handler(lambda _loop, context: reported.append(context))
        stream = TurnStream(client, "a:u", port_id="chat", payload={})
        await stream._ensure_started()
        del stream
        for _ in range(5):
            gc.collect()
            await asyncio.sleep(0.01)
        self.assertEqual([params["turn_id"] for params in cancels], ["t1"])
        self.assertEqual(reported, [])


if __name__ == "__main__":
    unittest.main()
