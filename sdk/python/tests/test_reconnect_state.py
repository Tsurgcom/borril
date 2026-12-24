from __future__ import annotations

import asyncio
import socket
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN

import borril.client as client_module
from borril import BorrilClient, ModelPricing, Plugin, tool
from borril.agent import TurnStream
from borril.client import _SubscriberSlot, _WatchSlot
from borril.types import BorrilEvent, BorrilRpcError


def _delta(text: str, seq: int) -> BorrilEvent:
    return BorrilEvent(
        type="stream.delta",
        instance_id="a:u",
        turn_id="t1",
        data={"text_delta": text, "stream_seq": seq},
    )


class TestReconnectState(unittest.IsolatedAsyncioTestCase):
    async def test_watch_only_client_attempts_reconnect(self) -> None:
        client = BorrilClient(auto_reconnect=True)
        client._reader = asyncio.StreamReader()
        client._reader.feed_eof()
        client._watches["a:u"] = [_WatchSlot(queue=asyncio.Queue())]
        reconnects = 0

        async def fake_reconnect() -> bool:
            nonlocal reconnects
            reconnects += 1
            return True

        client._reconnect_and_resubscribe = fake_reconnect  # type: ignore[method-assign]
        await client._reader_loop()
        self.assertEqual(reconnects, 1)

    async def test_idle_host_attempts_reconnect(self) -> None:
        client = BorrilClient(auto_reconnect=True)
        client.tool(_lookup)
        client.role = "host"
        client._reader = asyncio.StreamReader()
        client._reader.feed_eof()
        reconnects = 0

        async def fake_reconnect() -> bool:
            nonlocal reconnects
            reconnects += 1
            return True

        client._reconnect_and_resubscribe = fake_reconnect  # type: ignore[method-assign]
        await client._reader_loop()
        self.assertEqual(reconnects, 1)

    async def test_a_reconnect_does_not_adopt_the_requests_principal(self) -> None:
        client = BorrilClient(auto_reconnect=True)
        client._lost = True
        seen: dict[str, Any] = {}
        reading = asyncio.Event()

        async def fake_open() -> None:
            client._reader = asyncio.StreamReader()

        async def fake_handshake(*, publish: bool = True) -> dict[str, Any]:
            seen["handshake"] = client_module._PRINCIPAL.get()
            return {}

        async def fake_read(_frames: Any) -> None:
            seen["reader"] = client_module._PRINCIPAL.get()
            reading.set()
            await asyncio.Event().wait()

        client._open_transport = fake_open  # type: ignore[method-assign]
        client._handshake_and_sync = fake_handshake  # type: ignore[method-assign]
        token = client_module._PRINCIPAL.set("alice")
        try:
            with mock.patch.object(client_module.FrameReader, "read", fake_read):
                await client._restore_connection()
                await asyncio.wait_for(reading.wait(), 1)
            self.assertEqual(client_module._PRINCIPAL.get(), "alice")
        finally:
            client_module._PRINCIPAL.reset(token)
            await client.close()
        self.assertEqual(seen, {"handshake": None, "reader": None})

    async def test_resubscribe_uses_each_slot_cursor_and_options(self) -> None:
        client = BorrilClient()
        slot_a = _SubscriberSlot(
            queue=asyncio.Queue(),
            turn_id="t1",
            subscribe_deltas=False,
            until_terminal=True,
            after_seq=5,
        )
        slot_b = _SubscriberSlot(queue=asyncio.Queue())
        client._subscribe_slot("a:u", slot_a)
        client._subscribe_slot("a:u", slot_b)
        client._enqueue_subscriber_event(
            slot_b,
            BorrilEvent(
                type="turn.completed",
                instance_id="a:u",
                turn_id="t2",
                data={"event_seq": 7},
            ),
        )
        self.assertEqual(slot_a.after_seq, 5)
        self.assertEqual(slot_b.after_seq, 7)

        calls: list[tuple[str, dict[str, Any]]] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            calls.append((method, dict(params)))
            return {"subscription_id": f"sub-{len(calls)}"}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        await client._resubscribe()

        self.assertEqual([name for name, _ in calls], ["instance.subscribe"] * 2)
        self.assertEqual(
            calls[0][1],
            {
                "instance_id": "a:u",
                "after_seq": 5,
                "turn_id": "t1",
                "subscribe_deltas": False,
                "until_terminal": True,
                "stream_id": slot_a.stream_id,
            },
        )
        self.assertEqual(calls[1][1]["after_seq"], 7)
        self.assertEqual(slot_a.subscription_id, "sub-1")
        self.assertEqual(slot_b.subscription_id, "sub-2")

    async def test_a_reconnect_yields_a_fresh_snapshot_before_the_text_after_it(
        self,
    ) -> None:
        client = BorrilClient()
        client._writer = mock.Mock()
        replies = [
            {
                "subscription_id": "sub-1",
                "active_turn": {"turn_id": "t1", "text": "Hel", "stream_seq": 3},
            },
            {
                "subscription_id": "sub-2",
                "active_turn": {"turn_id": "t1", "text": "Hello, wo", "stream_seq": 2},
            },
        ]
        sent: list[dict[str, Any]] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            if method != "instance.subscribe":
                return {}
            sent.append(params)
            if len(sent) == 2:
                resumed = client._streams[params["stream_id"]]
                client._enqueue_subscriber_event(resumed, _delta("wo", 1))
                client._enqueue_subscriber_event(resumed, _delta("rld", 4))
            return replies[len(sent) - 1]

        client._rpc = fake_rpc  # type: ignore[method-assign]
        for turn_id in (None, "t1", "t2"):
            sent.clear()
            stream = client.subscribe_stream("a:u", snapshot=True, turn_id=turn_id)
            self.assertEqual((await stream.__anext__()).data, replies[0])
            ((slot,),) = client._subscribers.values()
            client._enqueue_subscriber_event(slot, _delta("Hel", 3))
            await client._resubscribe()
            again = await stream.__anext__()
            self.assertEqual(again.type, "instance.subscribed")
            self.assertEqual(again.turn_id, "t1")
            self.assertEqual(again.data, replies[1])
            if turn_id != "t2":
                self.assertEqual((await stream.__anext__()).text_delta, "rld")
            await stream.aclose()

    async def test_a_reconnect_during_a_turn_reports_a_gap(self) -> None:
        client = BorrilClient()
        client._writer = mock.Mock()
        running: Any = "t1"

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            return {"subscription_id": "sub", "active_turn_id": running}

        client._rpc = fake_rpc  # type: ignore[method-assign]

        def slot(**options: Any) -> _SubscriberSlot:
            made = _SubscriberSlot(queue=asyncio.Queue(), **options)
            client._subscribe_slot("a:u", made)
            return made

        follows_all = slot()
        follows_it = slot(turn_id="t1", until_terminal=True)
        without_text = [slot(turn_id="t2"), slot(subscribe_deltas=False)]
        await client._resubscribe()
        for hears in (follows_all, follows_it):
            gap = hears.queue.get_nowait()
            assert isinstance(gap, BorrilEvent)
            self.assertEqual((gap.type, gap.turn_id), ("stream.gap", "t1"))
            self.assertEqual(gap.data["kind"], "reconnected")
        for other in without_text:
            self.assertTrue(other.queue.empty())
        running = None
        await client._resubscribe()
        self.assertTrue(follows_all.queue.empty())

    async def test_events_of_a_failed_resubscribe_are_kept(self) -> None:
        client = BorrilClient()
        slot = _SubscriberSlot(queue=asyncio.Queue())
        client._subscribe_slot("a:u", slot)

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            client._enqueue_subscriber_event(
                slot,
                BorrilEvent(
                    type="turn.completed",
                    instance_id="a:u",
                    turn_id="t1",
                    data={"event_seq": 4},
                ),
            )
            raise ConnectionError("lost again")

        client._rpc = fake_rpc  # type: ignore[method-assign]
        with self.assertRaises(ConnectionError):
            await client._resubscribe()
        kept = slot.queue.get_nowait()
        assert isinstance(kept, BorrilEvent)
        self.assertEqual(kept.type, "turn.completed")
        self.assertEqual(slot.after_seq, 4)

    async def test_an_edited_plugin_cannot_take_the_name_of_another_tool(self) -> None:
        source = (
            "from borril import tool\n\n"
            "@tool\ndef {name}() -> str:\n    '''Say it.'''\n    return 'plugin'\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp, "extras")
            root.mkdir()
            (root / "plugin.py").write_text(source.format(name="say"))
            client = BorrilClient()
            own = client.add_tool(_lookup)
            client.add_plugin(Plugin.from_path(root))
            (root / "plugin.py").write_text(source.format(name=own.name) + "# edited\n")
            with self.assertLogs("borril", "WARNING") as logs:
                client._reload_from_disk()
            self.assertIn("a different one already has that name", logs.output[0])
            self.assertIs(client._tools[own.name], own)
            self.assertEqual([t.name for t in client._plugins["extras"].tools], ["say"])
            (root / "plugin.py").write_text(source.format(name="shout") + "# again\n\n")
            client._reload_from_disk()
            self.assertEqual(
                [t.name for t in client._plugins["extras"].tools], ["shout"]
            )

    async def test_resubscribe_ends_only_the_slot_whose_cursor_expired(
        self,
    ) -> None:
        client = BorrilClient()
        gone = _SubscriberSlot(queue=asyncio.Queue(), after_seq=1)
        kept = _SubscriberSlot(queue=asyncio.Queue(), after_seq=2)
        client._subscribe_slot("a:gone", gone)
        client._subscribe_slot("a:kept", kept)

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            if params["instance_id"] == "a:gone":
                raise client_module.rpc_error(-32016, "cursor expired")
            return {"subscription_id": "sub-kept"}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        await client._resubscribe()

        self.assertNotIn("a:gone", client._subscribers)
        self.assertNotIn(gone.stream_id, client._streams)
        closed = gone.queue.get_nowait()
        assert isinstance(closed, client_module._StreamClosed)
        self.assertIsInstance(closed.error, BorrilRpcError)
        assert isinstance(closed.error, BorrilRpcError)
        self.assertEqual(closed.error.code, -32016)
        self.assertEqual(kept.subscription_id, "sub-kept")

    async def test_a_cursor_that_expires_mid_stream_ends_the_slot(self) -> None:
        client = BorrilClient()
        slot = _SubscriberSlot(
            queue=asyncio.Queue(), after_seq=4, subscription_id="sub-1"
        )
        client._subscribe_slot("a:u", slot)
        client._enqueue_subscriber_event(
            slot,
            BorrilEvent(
                type="stream.gap",
                instance_id="a:u",
                turn_id="",
                data={"kind": "events", "skipped": 0, "event_seq": 4},
            ),
        )
        self.assertNotIn("a:u", client._subscribers)
        self.assertIsNone(slot.subscription_id)
        closed = slot.queue.get_nowait()
        assert isinstance(closed, client_module._StreamClosed)
        assert isinstance(closed.error, BorrilRpcError)
        self.assertEqual(closed.error.code, -32016)
        self.assertEqual(closed.error.data, {"after_seq": 4})
        self.assertTrue(slot.queue.empty())

    async def test_resubscribe_fails_on_other_errors(self) -> None:
        client = BorrilClient()
        client._subscribe_slot("a:u", _SubscriberSlot(queue=asyncio.Queue()))

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            raise BorrilRpcError(-32603, "internal")

        client._rpc = fake_rpc  # type: ignore[method-assign]
        with self.assertRaises(BorrilRpcError):
            await client._resubscribe()
        self.assertIn("a:u", client._subscribers)

    async def test_full_queue_keeps_durable_events_and_reports_skipped_deltas(
        self,
    ) -> None:
        client = BorrilClient()
        slot = _SubscriberSlot(queue=asyncio.Queue(), limit=16)
        client._subscribe_slot("a:u", slot)
        for seq in range(1, 31):
            client._enqueue_subscriber_event(
                slot,
                BorrilEvent(
                    type="tool.finished",
                    instance_id="a:u",
                    turn_id="t1",
                    data={"event_seq": seq},
                ),
            )
        for _ in range(3):
            client._enqueue_subscriber_event(
                slot,
                BorrilEvent(
                    type="stream.delta", instance_id="a:u", turn_id="t1", data={}
                ),
            )
        while slot.queue.qsize() > 1:
            slot.queue.get_nowait()
        client._enqueue_subscriber_event(
            slot,
            BorrilEvent(
                type="turn.completed",
                instance_id="a:u",
                turn_id="t1",
                data={"event_seq": 31},
            ),
        )
        client._fail_pending_and_close_subscribers(ConnectionError("closed"))
        types = []
        while not slot.queue.empty():
            item = slot.queue.get_nowait()
            types.append(item.type if isinstance(item, BorrilEvent) else "closed")
        self.assertEqual(
            types, ["tool.finished", "stream.gap", "turn.completed", "closed"]
        )

    async def test_full_queue_never_drops_durable_events(self) -> None:
        client = BorrilClient()
        slot = _SubscriberSlot(queue=asyncio.Queue(), limit=16)
        client._subscribe_slot("a:u", slot)
        for seq in range(1, 31):
            client._enqueue_subscriber_event(
                slot,
                BorrilEvent(
                    type="tool.finished",
                    instance_id="a:u",
                    turn_id="t1",
                    data={"event_seq": seq},
                ),
            )
        seqs = []
        while not slot.queue.empty():
            item = slot.queue.get_nowait()
            assert isinstance(item, BorrilEvent)
            seqs.append(item.event_seq)
        self.assertEqual(seqs, list(range(1, 31)))

    async def test_new_event_log_resets_cursors(self) -> None:
        client = BorrilClient()
        slot = _SubscriberSlot(queue=asyncio.Queue(), after_seq=9)
        client._subscribe_slot("a:u", slot)
        client._event_log = "log-1"
        client._proactive_cursors["tpl"] = 3
        client._adopt_event_log("log-1")
        self.assertEqual(slot.after_seq, 9)
        client._adopt_event_log("log-2")
        self.assertEqual(slot.after_seq, 0)
        self.assertEqual(client._proactive_cursors, {})

    async def test_subscribe_stream_unsubscribes_reconnected_subscription(
        self,
    ) -> None:
        client = BorrilClient()
        client._writer = object()  # type: ignore[assignment]
        calls: list[tuple[str, dict[str, Any]]] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            calls.append((method, dict(params)))
            if method == "instance.subscribe":
                return {"subscription_id": "sub-old"}
            return {"ok": True}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        stream = client.subscribe_stream("a:u", until_terminal=True)
        pending = asyncio.create_task(stream.__anext__())
        while not client._subscribers.get("a:u"):
            await asyncio.sleep(0)
        slot = client._subscribers["a:u"][0]
        while slot.subscription_id != "sub-old":
            await asyncio.sleep(0)
        slot.subscription_id = "sub-new"
        client._enqueue_subscriber_event(
            slot,
            BorrilEvent(
                type="turn.completed",
                instance_id="a:u",
                turn_id="t1",
                data={"event_seq": 1},
            ),
        )
        event = await pending
        self.assertEqual(event.type, "turn.completed")
        await stream.aclose()
        self.assertIn(
            ("instance.unsubscribe", {"subscription_id": "sub-new"}),
            calls,
        )
        self.assertNotIn(
            ("instance.unsubscribe", {"subscription_id": "sub-old"}),
            calls,
        )

    async def test_resubscribe_unsubscribes_watch_closed_in_flight(self) -> None:
        client = BorrilClient()
        client._writer = object()  # type: ignore[assignment]
        watch = _WatchSlot(queue=asyncio.Queue(), watch_id="watch-old")
        client._watches["a:u"] = [watch]
        calls: list[tuple[str, dict[str, Any]]] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            calls.append((method, dict(params)))
            if method == "instance.watch":
                client._watches["a:u"].remove(watch)
            return {"watch_id": "watch-new"}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        await client._resubscribe()
        self.assertEqual(
            calls,
            [
                ("instance.watch", {"instance_id": "a:u"}),
                ("instance.unsubscribe", {"subscription_id": "watch-new"}),
            ],
        )
        self.assertEqual(watch.watch_id, "watch-old")

    async def test_dispatch_stream_unsubscribes_reconnected_subscription(
        self,
    ) -> None:
        client = BorrilClient()
        client._writer = object()  # type: ignore[assignment]
        calls: list[tuple[str, dict[str, Any]]] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            calls.append((method, dict(params)))
            if method == "instance.dispatch":
                return {"turn_id": "t1"}
            return {"ok": True}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        stream = client.dispatch_stream("a:u", "chat", {"message": "hi"})
        pending = asyncio.create_task(stream.__anext__())
        while not client._subscribers.get("a:u"):
            await asyncio.sleep(0)
        slot = client._subscribers["a:u"][0]
        while slot.turn_id != "t1":
            await asyncio.sleep(0)
        slot.subscription_id = "sub-resubscribed"
        client._enqueue_subscriber_event(
            slot,
            BorrilEvent(
                type="turn.completed",
                instance_id="a:u",
                turn_id="t1",
                data={"event_seq": 1},
            ),
        )
        event = await pending
        self.assertEqual(event.type, "turn.completed")
        await stream.aclose()
        self.assertIn(
            ("instance.unsubscribe", {"subscription_id": "sub-resubscribed"}),
            calls,
        )


if __name__ == "__main__":
    unittest.main()


def _lookup(path: str) -> str:
    """Look up a path.

    Args:
        path: Path to look up.
    """
    return path


class TestRegistrationCache(unittest.IsolatedAsyncioTestCase):
    async def test_registration_lost_to_a_dropped_connection_is_kept_for_reconnect(
        self,
    ) -> None:
        client = BorrilClient()

        async def dropped(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            raise ConnectionError("connection lost")

        client._rpc = dropped  # type: ignore[method-assign]
        with self.assertRaises(ConnectionError):
            await client.register_tool(tool(_lookup))
        with self.assertRaises(ConnectionError):
            await client.register_pricing("m", ModelPricing(1.0, 0.1, 1.25, 5.0))
        self.assertIn("_lookup", client._tools)
        self.assertIn("m", client._pricing)

        plugin = Plugin("lookups", tools=[_lookup])
        with self.assertRaises(ConnectionError):
            await client.register_plugin(plugin)
        self.assertIn("lookups", client._plugins)

    async def test_registration_the_daemon_rejects_is_not_replayed(self) -> None:
        client = BorrilClient()

        async def rejected(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            raise BorrilRpcError(-32602, "invalid")

        client._rpc = rejected  # type: ignore[method-assign]
        with self.assertRaises(BorrilRpcError):
            await client.register_tool(tool(_lookup))
        with self.assertRaises(BorrilRpcError):
            await client.register_pricing("m", ModelPricing(1.0, 0.1, 1.25, 5.0))
        self.assertNotIn("_lookup", client._tools)
        self.assertNotIn("m", client._pricing)

        with self.assertRaises(BorrilRpcError):
            await client.register_plugin(Plugin("lookups", tools=[_lookup]))
        self.assertNotIn("lookups", client._plugins)


class TestTurnStreamCancelsOnlyItsTurn(unittest.IsolatedAsyncioTestCase):
    def _client(self, calls: list[tuple[str, dict[str, Any]]]) -> BorrilClient:
        client = BorrilClient()
        client._writer = object()  # type: ignore[assignment]

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            calls.append((method, dict(params)))
            if method == "instance.dispatch":
                return {"turn_id": "t-queued"}
            return {"cancelled": True}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        return client

    async def test_closing_a_queued_stream_cancels_its_own_turn(self) -> None:
        calls: list[tuple[str, dict[str, Any]]] = []
        stream = TurnStream(
            self._client(calls), "a:u", port_id="chat", payload={"message": "hi"}
        )
        with self.assertRaises(asyncio.TimeoutError):
            await asyncio.wait_for(stream.__anext__(), 0.05)
        await stream.aclose()
        await asyncio.sleep(0)
        cancels = [params for name, params in calls if name == "instance.cancel"]
        self.assertEqual(
            cancels, [{"instance_id": "a:u", "scope": "tree", "turn_id": "t-queued"}]
        )

    async def test_cancel_before_the_first_event_never_starts_the_turn(self) -> None:
        calls: list[tuple[str, dict[str, Any]]] = []
        stream = TurnStream(
            self._client(calls), "a:u", port_id="chat", payload={"message": "hi"}
        )
        await stream.cancel()
        self.assertEqual([event async for event in stream], [])
        self.assertEqual(calls, [])

    async def test_aclose_after_start_cancels_its_own_turn(self) -> None:
        calls: list[tuple[str, dict[str, Any]]] = []
        stream = TurnStream(
            self._client(calls), "a:u", port_id="chat", payload={"message": "hi"}
        )
        await stream._ensure_started()
        await stream.aclose()
        cancels = [params for name, params in calls if name == "instance.cancel"]
        self.assertEqual(
            cancels, [{"instance_id": "a:u", "scope": "tree", "turn_id": "t-queued"}]
        )

    def _slow_start(
        self, calls: list[tuple[str, dict[str, Any]]]
    ) -> tuple[TurnStream, asyncio.Event, asyncio.Event]:
        client = self._client(calls)
        rpc = client._rpc
        sent, answer = asyncio.Event(), asyncio.Event()

        async def slow_rpc(method: str, params: dict[str, Any], **kwargs: Any) -> Any:
            reply = await rpc(method, params, **kwargs)
            if method == "instance.dispatch":
                sent.set()
                await answer.wait()
            return reply

        client._rpc = slow_rpc  # type: ignore[method-assign]
        stream = TurnStream(client, "a:u", port_id="chat", payload={"message": "hi"})
        return stream, sent, answer

    async def test_a_task_cancelled_while_its_turn_starts_cancels_the_turn(
        self,
    ) -> None:
        calls: list[tuple[str, dict[str, Any]]] = []
        stream, sent, answer = self._slow_start(calls)
        task = asyncio.ensure_future(stream.__anext__())
        await sent.wait()
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 5)
        answer.set()
        for _ in range(10):
            await asyncio.sleep(0)
        cancels = [params for name, params in calls if name == "instance.cancel"]
        self.assertEqual(
            cancels, [{"instance_id": "a:u", "scope": "tree", "turn_id": "t-queued"}]
        )

    async def test_cancel_and_aclose_while_the_turn_starts_cancel_the_turn(
        self,
    ) -> None:
        for method, scope in (("cancel", "turn"), ("aclose", "tree")):
            with self.subTest(method):
                calls: list[tuple[str, dict[str, Any]]] = []
                stream, sent, answer = self._slow_start(calls)
                task = asyncio.ensure_future(stream._ensure_started())
                await sent.wait()
                if method == "cancel":
                    await stream.cancel(scope="turn")
                else:
                    await stream.aclose()
                answer.set()
                await asyncio.wait_for(task, 5)
                cancels = [p for name, p in calls if name == "instance.cancel"]
                self.assertEqual(
                    cancels,
                    [{"instance_id": "a:u", "scope": scope, "turn_id": "t-queued"}],
                )
                if method == "aclose":
                    self.assertEqual([event async for event in stream], [])


class TestStartingAPrivateDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_simultaneous_connects_share_one_daemon(self) -> None:
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        spawned: list[asyncio.subprocess.Process] = []
        spawn = asyncio.create_subprocess_exec

        async def counting(*args: Any, **kwargs: Any) -> asyncio.subprocess.Process:
            spawned.append(await spawn(*args, **kwargs))
            return spawned[-1]

        with mock.patch.object(asyncio, "create_subprocess_exec", counting):
            first, second = await asyncio.gather(client.connect(), client.connect())
        self.assertEqual(first["conn_id"], second["conn_id"])
        self.assertEqual(len(spawned), 1)
        await client.close()
        self.assertIsNotNone(spawned[0].returncode)

    async def test_a_socket_left_by_a_killed_daemon_does_not_block_a_new_one(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = str(Path(directory) / "d.sock")
            with socket.socket(socket.AF_UNIX) as stale:
                stale.bind(path)
            client = BorrilClient.local(borrild_bin=BORRILD_BIN, socket=path)
            await client.connect()
            await client.close()


class TestClientBoundToAnotherLoop(unittest.TestCase):
    def test_request_from_another_loop_fails_at_once(self) -> None:
        client = BorrilClient(rpc_timeout=30.0)
        client._writer = object()  # type: ignore[assignment]
        other = asyncio.new_event_loop()
        reader_task = other.create_task(asyncio.sleep(3600))
        client._reader_task = reader_task

        async def request() -> None:
            await asyncio.wait_for(
                client._rpc("instance.inspect", {"instance_id": "a:u"}), 1.0
            )

        try:
            with self.assertRaises(RuntimeError) as raised:
                asyncio.run(request())
            self.assertIn("another event loop", str(raised.exception))
            self.assertEqual(client._pending, {})
        finally:
            reader_task.cancel()
            try:
                other.run_until_complete(reader_task)
            except asyncio.CancelledError:
                pass
            other.close()


class TestTimeoutsAreBuiltinTimeoutError(unittest.IsolatedAsyncioTestCase):
    async def test_idle_stream_raises_builtin_timeout_error(self) -> None:
        client = BorrilClient()
        queue: asyncio.Queue[Any] = asyncio.Queue()
        with self.assertRaises(TimeoutError) as raised:
            await client._queue_get(queue, 0.01)
        self.assertIs(type(raised.exception), TimeoutError)
        self.assertIn("0.01", str(raised.exception))

    async def test_rpc_without_reply_raises_builtin_timeout_error(self) -> None:
        client = BorrilClient(rpc_timeout=0.01)
        client._writer = object()  # type: ignore[assignment]

        async def fake_write_frame(*_args: Any) -> None:
            return None

        with mock.patch.object(client_module, "write_frame", fake_write_frame):
            with self.assertRaises(TimeoutError) as raised:
                await client._rpc("instance.inspect", {"instance_id": "a:u"})
        self.assertIs(type(raised.exception), TimeoutError)
        self.assertIn("instance.inspect", str(raised.exception))
        self.assertEqual(client._pending, {})


class TestIdleStreamCheck(unittest.IsolatedAsyncioTestCase):
    def _suspended_client(self, queued: int) -> BorrilClient:
        client = BorrilClient()

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            if method == "instance.inspect":
                return {
                    "found": True,
                    "instance": {
                        "instance_id": "a:u",
                        "lifecycle": "suspended",
                        "latest_event_seq": 3,
                        "suspended_interaction": {"interaction_id": "i1"},
                        "mailbox_queued": queued,
                    },
                }
            return {
                "events": [
                    {"type": "turn.suspended", "event_seq": 3, "turn_id": "t-held"}
                ],
                "latest_seq": 3,
            }

        client._rpc = fake_rpc  # type: ignore[method-assign]
        return client

    async def test_a_turn_queued_behind_a_suspension_is_in_progress(self) -> None:
        client = self._suspended_client(queued=1)
        self.assertTrue(await client._turn_in_progress("a:u", "t-queued"))

    async def test_the_suspended_turn_itself_is_not_in_progress(self) -> None:
        client = self._suspended_client(queued=1)
        self.assertFalse(await client._turn_in_progress("a:u", "t-held"))
        self.assertFalse(await client._turn_in_progress("a:u"))

    async def test_nothing_queued_behind_a_suspension_is_not_in_progress(
        self,
    ) -> None:
        client = self._suspended_client(queued=0)
        self.assertFalse(await client._turn_in_progress("a:u", "t-queued"))

    async def test_a_turn_that_ends_during_the_check_still_delivers(self) -> None:
        for delay in (0.0, 0.05):
            with self.subTest(delay=delay):
                client = BorrilClient()
                queue: asyncio.Queue[Any] = asyncio.Queue()

                async def ended(*_args: Any) -> bool:
                    asyncio.get_running_loop().call_later(
                        delay, queue.put_nowait, "the last event"
                    )
                    return False

                client._turn_in_progress = ended  # type: ignore[method-assign]
                item = await client._next_stream_item(queue, "a:u", 0.2, "t1")
                self.assertEqual(item, "the last event")
