from __future__ import annotations

import asyncio
import tempfile
import unittest
from dataclasses import dataclass
from datetime import date, datetime, timezone
from decimal import Decimal
from enum import Enum
from pathlib import Path
from typing import Any, Awaitable, Callable, Optional
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN

from borril import BorrilClient, BorrilConnectionLost, ToolResult
from borril.types import BorrilEvent
from borril.wire import MAX_FRAME_BYTES, FrameReader, WireError, encode_frame

Handler = Callable[["Peer", dict[str, Any]], Awaitable[Any]]


def notification(method: str, **params: Any) -> bytes:
    return encode_frame({"jsonrpc": "2.0", "method": method, "params": params})


def turn_frames(params: dict[str, Any], deltas: int) -> bytes:
    route = {
        "instance_id": params["instance_id"],
        "turn_id": "t1",
        "stream_id": params["stream_id"],
    }
    frames = [
        notification("stream.delta", text_delta=str(i), stream_seq=i, **route)
        for i in range(deltas)
    ]
    frames.append(notification("turn.completed", output="done", event_seq=1, **route))
    return b"".join(frames)


class Peer:
    def __init__(self, path: str, handler: Optional[Handler] = None) -> None:
        self.path = path
        self.handler = handler
        self.requests: list[dict[str, Any]] = []
        self.replies: list[dict[str, Any]] = []
        self.replied = asyncio.Event()
        self.writer: Optional[asyncio.StreamWriter] = None
        self._server: Optional[asyncio.AbstractServer] = None

    async def start(self) -> None:
        Path(self.path).unlink(missing_ok=True)
        self._server = await asyncio.start_unix_server(self._serve, self.path)

    async def stop(self) -> None:
        if self._server is not None:
            self._server.close()
            self._server = None
        if self.writer is not None:
            self.writer.close()

    def methods(self) -> list[str]:
        return [request["method"] for request in self.requests]

    async def _serve(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        self.writer = writer
        frames = FrameReader(reader)
        try:
            while (msg := await frames.read()) is not None:
                if "method" not in msg:
                    self.replies.append(msg)
                    self.replied.set()
                    continue
                self.requests.append(msg)
                result: Any = {"protocol_version": "0.19", "ok": True}
                if self.handler is not None:
                    result = await self.handler(self, msg) or result
                if isinstance(result, bytes):
                    writer.write(result)
                else:
                    writer.write(self.reply(msg, result))
        except (WireError, OSError):
            pass
        finally:
            writer.close()

    @staticmethod
    def reply(msg: dict[str, Any], result: Any) -> bytes:
        return encode_frame({"jsonrpc": "2.0", "id": msg["id"], "result": result})


class TestFrameReader(unittest.IsolatedAsyncioTestCase):
    async def test_frames_arrive_whole_however_the_stream_splits_them(self) -> None:
        payloads = [{"n": 1, "t": "é"}, {"n": 2}, {"n": 3, "t": "x" * 40}]
        data = b"".join(encode_frame(payload) for payload in payloads)
        for size in range(1, len(data) + 1):
            stream = asyncio.StreamReader()
            frames = FrameReader(stream)

            async def feed() -> None:
                for start in range(0, len(data), size):
                    stream.feed_data(data[start : start + size])
                    await asyncio.sleep(0)
                stream.feed_eof()

            feeding = asyncio.ensure_future(feed())
            self.assertEqual([await frames.read() for _ in payloads], payloads)
            self.assertIsNone(await frames.read())
            await feeding

    async def test_a_stream_that_ends_inside_a_frame_is_an_error(self) -> None:
        frame = encode_frame({"n": 1})
        for cut, part in ((2, "length header"), (4, "body"), (len(frame) - 1, "body")):
            stream = asyncio.StreamReader()
            stream.feed_data(frame + frame[:cut])
            stream.feed_eof()
            frames = FrameReader(stream)
            self.assertEqual(await frames.read(), {"n": 1})
            with self.assertRaisesRegex(WireError, part):
                await frames.read()

    async def test_impossible_lengths_are_refused(self) -> None:
        for length in (0, MAX_FRAME_BYTES + 1):
            stream = asyncio.StreamReader()
            stream.feed_data(length.to_bytes(4, "big"))
            with self.assertRaises(WireError):
                await FrameReader(stream).read()

    async def test_only_a_started_frame_times_out(self) -> None:
        stream = asyncio.StreamReader()
        frames = FrameReader(stream, body_timeout=0.02)
        with self.assertRaises(asyncio.TimeoutError):
            await asyncio.wait_for(frames.read(), 0.1)
        stream.feed_data(encode_frame({"n": 1})[:3])
        with self.assertRaisesRegex(WireError, "timed out"):
            await frames.read()

    async def test_cancelling_a_read_inside_a_frame_cancels_it(self) -> None:
        stream = asyncio.StreamReader()
        stream.feed_data(encode_frame({"n": 1})[:6])
        reading = asyncio.ensure_future(FrameReader(stream).read())
        await asyncio.sleep(0.01)
        reading.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await reading


class TransportCase(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.peer = Peer(str(Path(directory.name) / "d.sock"))
        await self.peer.start()
        self.addAsyncCleanup(self.peer.stop)

    async def connect(self, **options: Any) -> BorrilClient:
        client = BorrilClient(self.peer.path, **options)
        self.addAsyncCleanup(client.close)
        await client.connect()
        return client


class TestStreaming(TransportCase):
    async def stream(self, client: BorrilClient, pause: bool) -> list[BorrilEvent]:
        events = []
        async for event in client.dispatch_stream("a:u", "chat", "hi"):
            events.append(event)
            if pause:
                await asyncio.sleep(0)
        return events

    async def test_a_burst_reaches_an_attentive_consumer_whole(self) -> None:
        async def handler(peer: Peer, msg: dict[str, Any]) -> Any:
            if msg["method"] == "instance.dispatch":
                return peer.reply(msg, {"turn_id": "t1"}) + turn_frames(
                    msg["params"], 5000
                )
            return None

        self.peer.handler = handler
        client = await self.connect(role="client", stream_queue_size=16)
        for pause in (False, True):
            events = await self.stream(client, pause)
            self.assertEqual(
                [event.text_delta for event in events[:-1]],
                [str(i) for i in range(5000)],
            )
            self.assertEqual(events[-1].type, "turn.completed")

    async def test_a_slow_consumer_does_not_hold_up_requests(self) -> None:
        async def handler(peer: Peer, msg: dict[str, Any]) -> Any:
            if msg["method"] == "instance.dispatch":
                return peer.reply(msg, {"turn_id": "t1"}) + turn_frames(
                    msg["params"], 5000
                )
            return None

        self.peer.handler = handler
        client = await self.connect(role="client")
        stream = client.dispatch_stream("a:u", "chat", "hi")
        self.assertEqual((await stream.__anext__()).text_delta, "0")
        await asyncio.wait_for(client._rpc("daemon.stats", {}), 5)
        rest = [event async for event in stream]
        gaps = [event for event in rest if event.type == "stream.gap"]
        self.assertEqual(len(gaps), 1)
        self.assertEqual(rest[-1].type, "turn.completed")
        self.assertEqual(gaps[0].data["skipped"] + len(rest) - 2, 4999)


class TestHostCallbacks(TransportCase):
    async def test_a_call_cancelled_as_it_arrives_is_still_answered(self) -> None:
        client = await self.connect(role="host")

        @client.tool
        async def wait() -> str:
            """Wait."""
            await asyncio.sleep(30)
            return "late"

        assert self.peer.writer is not None
        self.peer.writer.write(
            encode_frame(
                {
                    "jsonrpc": "2.0",
                    "id": "cb1",
                    "method": "host.invoke_tool",
                    "params": {"call_id": "c1", "tool_name": "wait", "args": {}},
                }
            )
            + notification("host.cancel_tool", call_id="c1", rpc_id="cb1")
        )
        await asyncio.wait_for(self.peer.replied.wait(), 5)
        self.assertEqual(
            self.peer.replies[0]["result"],
            {"kind": "error", "message": "Cancelled by host"},
        )
        self.assertEqual(client._active_tools, {})

    async def test_a_cancelled_tool_can_await_its_cleanup(self) -> None:
        client = await self.connect(role="host")
        cleaned: list[str] = []

        @client.tool
        async def wait() -> str:
            """Wait."""
            try:
                await asyncio.sleep(30)
            finally:
                await asyncio.sleep(0.05)
                cleaned.append("done")
            return "late"

        assert self.peer.writer is not None
        self.peer.writer.write(
            encode_frame(
                {
                    "jsonrpc": "2.0",
                    "id": "cb1",
                    "method": "host.invoke_tool",
                    "params": {"call_id": "c1", "tool_name": "wait", "args": {}},
                }
            )
            + notification("host.cancel", rpc_id="cb1")
            + notification("host.cancel_tool", call_id="c1", rpc_id="cb1")
        )
        await asyncio.wait_for(self.peer.replied.wait(), 5)
        self.assertEqual(cleaned, ["done"])
        self.assertEqual(
            self.peer.replies[0]["result"],
            {"kind": "error", "message": "Cancelled by host"},
        )

    async def test_a_callback_that_raises_stop_iteration_fails(self) -> None:
        client = await self.connect(role="host")

        @client.gate("a", "chat")
        def empty_gate(_ctx: Any, _draft: Any) -> Any:
            return next(iter([]))

        @client.hook("before_tool")
        def empty_hook(_input: Any) -> Any:
            return next(iter([]))

        await asyncio.wait_for(
            client._handle_invoke_gate(1, {"instance_id": "a:u", "port_id": "chat"}), 5
        )
        await asyncio.wait_for(
            client._handle_invoke_hook(2, {"hook": "before_tool", "input": {}}), 5
        )
        while len(self.peer.replies) < 2:
            await asyncio.sleep(0.001)
        gate, hook = self.peer.replies
        self.assertEqual(gate["result"]["verdict"], "fail")
        self.assertIn("StopIteration", gate["result"]["diagnostics"])
        self.assertIn("StopIteration", hook["error"]["message"])

    async def test_a_callback_may_close_its_own_client(self) -> None:
        def invoke(method: str, **params: Any) -> bytes:
            return encode_frame(
                {"jsonrpc": "2.0", "id": method, "method": method, "params": params}
            )

        tool_call = {"call_id": "c1", "args": {}}
        frames = {
            "tool": invoke("host.invoke_tool", tool_name="quit", **tool_call),
            "blocking tool": invoke(
                "host.invoke_tool", tool_name="quit_blocking", **tool_call
            ),
            "gate": invoke("host.invoke_gate", instance_id="a:u", port_id="chat"),
            "hook": invoke("host.invoke_hook", hook="before_tool", input={}),
            "reply callback": b"",
        }
        for kind, frame in frames.items():
            with self.subTest(kind):
                client = BorrilClient(self.peer.path, role="host")
                self.addAsyncCleanup(client.close)
                loop = asyncio.get_running_loop()
                closed = asyncio.Event()
                waiting = asyncio.Event()
                cancelled = asyncio.Event()

                async def quit(*_args: Any) -> None:
                    await asyncio.wait_for(client.close(), 5)
                    await asyncio.sleep(0)
                    closed.set()

                def quit_blocking() -> None:
                    asyncio.run_coroutine_threadsafe(quit(), loop).result(5)

                async def wait() -> None:
                    waiting.set()
                    try:
                        await asyncio.sleep(30)
                    finally:
                        cancelled.set()

                client.tool(quit, description="Quit.", params_schema={})
                client.tool(quit_blocking, description="Quit.")
                client.tool(wait, description="Wait.")
                client.gate("a", "chat")(quit)
                client.hook("before_tool")(quit)
                await client.connect()
                assert self.peer.writer is not None
                self.peer.writer.write(
                    encode_frame(
                        {
                            "jsonrpc": "2.0",
                            "id": "other",
                            "method": "host.invoke_tool",
                            "params": {
                                "call_id": "c0",
                                "tool_name": "wait",
                                "args": {},
                            },
                        }
                    )
                )
                await asyncio.wait_for(waiting.wait(), 5)
                if frame:
                    self.peer.writer.write(frame)
                else:
                    client._start_proactive_callback(quit, mock.Mock())
                await asyncio.wait_for(closed.wait(), 5)
                self.assertTrue(cancelled.is_set())
                self.assertIsNone(client._writer)
                await asyncio.wait_for(client.close(), 5)
                await client.connect()
                await asyncio.wait_for(client._rpc("daemon.stats", {}), 5)
                await asyncio.wait_for(client.close(), 5)

    async def test_results_with_a_json_form_are_returned(self) -> None:
        class Status(Enum):
            SHIPPED = "shipped"

        @dataclass
        class Line:
            sku: str
            price: Decimal

        @dataclass
        class Order:
            status: Status
            placed: date
            updated: datetime
            lines: list[Line]
            tags: set[str]

        class Model:
            def model_dump(self, **options: Any) -> dict[str, Any]:
                assert options == {"mode": "json", "by_alias": True}
                return {"orderId": 7}

        class OldModel:
            parse_obj = None

            def json(self, *, by_alias: bool) -> str:
                assert by_alias
                return '{"orderId":8}'

        order = Order(
            Status.SHIPPED,
            date(2026, 1, 2),
            datetime(2026, 1, 2, 3, 4, tzinfo=timezone.utc),
            [Line("FF-1002", Decimal("9.50"))],
            {"plant"},
        )
        order_json = {
            "status": "shipped",
            "placed": "2026-01-02",
            "updated": "2026-01-02T03:04:00+00:00",
            "lines": [{"sku": "FF-1002", "price": "9.50"}],
            "tags": ["plant"],
        }
        results = {
            "order": (order, order_json),
            "nested": ([{"o": order}], [{"o": order_json}]),
            "model": (Model(), {"orderId": 7}),
            "old_model": (OldModel(), {"orderId": 8}),
            "wrapped": (ToolResult({"at": order.placed}), {"at": "2026-01-02"}),
        }
        client = await self.connect(role="host")
        for index, (name, (value, expected)) in enumerate(results.items()):
            with self.subTest(name):
                client.tool(lambda value=value: value, name=name, params_schema={})
                await client._handle_invoke_tool(
                    index, {"call_id": name, "tool_name": name, "args": {}}
                )
                while len(self.peer.replies) <= index:
                    await asyncio.sleep(0.001)
                result = self.peer.replies[index]["result"]
                self.assertEqual(result["kind"], "ok")
                self.assertEqual(result["content"], expected)

    async def test_a_result_that_cannot_be_returned_says_the_tool_ran(self) -> None:
        client = await self.connect(role="host")
        for index, value in enumerate(
            (object(), Decimal, float("nan"), {date(2026, 1, 2): 1})
        ):
            with self.subTest(repr(value)):
                name = f"odd_{index}"
                client.tool(lambda value=value: value, name=name, params_schema={})
                await client._handle_invoke_tool(
                    index, {"call_id": name, "tool_name": name, "args": {}}
                )
                while len(self.peer.replies) <= index:
                    await asyncio.sleep(0.001)
                result = self.peer.replies[index]["result"]
                self.assertEqual(result["kind"], "error")
                self.assertIn(
                    f"tool '{name}' ran, but its result could not be returned: ",
                    result["message"],
                )

        def failing() -> None:
            raise ValueError("no such order")

        client.tool(failing, description="Fail.")
        await client._handle_invoke_tool(
            9, {"call_id": "f", "tool_name": "failing", "args": {}}
        )
        while len(self.peer.replies) < 5:
            await asyncio.sleep(0.001)
        self.assertEqual(
            self.peer.replies[4]["result"],
            {"kind": "error", "message": "no such order"},
        )

    async def test_many_calls_drop_only_the_oldest_cached_arguments(self) -> None:
        client = BorrilClient()
        for i in range(600):
            client._cache_tool_args(f"c{i}", None, {"i": i})
        self.assertLess(len(client._tool_args_cache), 520)
        self.assertNotIn("c0", client._tool_args_cache)
        for i in range(100, 600):
            self.assertEqual(client._tool_args_cache[f"c{i}"], {"i": i})


class TestReconnecting(TransportCase):
    async def lose_connection(self, client: BorrilClient) -> None:
        await self.peer.stop()
        while client._writer is not None and not client._lost:
            await asyncio.sleep(0.001)
        self.peer.requests.clear()

    async def test_requests_wait_for_a_host_that_is_reconnecting(self) -> None:
        client = await self.connect(role="host", auto_reconnect=True)
        await self.lose_connection(client)
        requests = [
            asyncio.ensure_future(client._rpc("daemon.stats", {})) for _ in range(3)
        ]
        await asyncio.sleep(0.1)
        self.assertFalse(any(request.done() for request in requests))
        await self.peer.start()
        for reply in await asyncio.wait_for(asyncio.gather(*requests), 10):
            self.assertTrue(reply["ok"])
        self.assertEqual(self.peer.methods().count("host.hello"), 1)

    async def test_requests_queued_when_the_connection_drops_are_sent_later(
        self,
    ) -> None:
        async def hang_up(peer: Peer, msg: dict[str, Any]) -> Any:
            if msg["method"] == "daemon.stats":
                assert peer.writer is not None
                peer.handler = None
                peer.writer.close()
            return None

        client = await self.connect(role="host", auto_reconnect=True)
        client._set_max_inflight(1)
        self.peer.handler = hang_up
        sent, *queued = await asyncio.wait_for(
            asyncio.gather(
                *(client._rpc("daemon.stats", {}) for _ in range(3)),
                return_exceptions=True,
            ),
            10,
        )
        self.assertIsInstance(sent, BorrilConnectionLost)
        self.assertEqual([reply["ok"] for reply in queued], [True, True])

    async def test_a_request_waits_no_longer_than_its_timeout(self) -> None:
        for role in ("client", "host"):
            with self.subTest(role=role):
                client = await self.connect(role=role, auto_reconnect=True)
                await self.lose_connection(client)
                with self.assertRaisesRegex(
                    BorrilConnectionLost,
                    "daemon.stats was not sent: borrild did not come back "
                    "within 0.1 seconds",
                ):
                    await asyncio.wait_for(
                        client._rpc("daemon.stats", {}, timeout=0.1), 1
                    )
                await self.peer.start()
                reply = await asyncio.wait_for(client._rpc("daemon.stats", {}), 10)
                self.assertTrue(reply["ok"])
                self.assertEqual(self.peer.methods().count("daemon.stats"), 1)
                await client.close()

    async def test_waiting_requests_fail_together_when_the_host_gives_up(self) -> None:
        client = await self.connect(
            role="host", auto_reconnect=True, max_reconnect_attempts=2
        )
        await self.lose_connection(client)
        results = await asyncio.wait_for(
            asyncio.gather(
                *(client._rpc("daemon.stats", {}) for _ in range(20)),
                return_exceptions=True,
            ),
            1.5,
        )
        self.assertEqual(
            {type(result) for result in results}, {BorrilConnectionLost}, results
        )

    async def test_cancelling_the_request_that_reconnects_fails_no_other(self) -> None:
        client = await self.connect(role="client", auto_reconnect=True)
        await self.peer.stop()
        while not client._lost:
            await asyncio.sleep(0.001)
        first = asyncio.ensure_future(client._rpc("daemon.stats", {}))
        await asyncio.sleep(0.01)
        second = asyncio.ensure_future(client._rpc("daemon.stats", {}))
        await asyncio.sleep(0.01)
        first.cancel()
        await self.peer.start()
        reply = await asyncio.wait_for(second, 10)
        self.assertTrue(reply["ok"])
        self.assertTrue(first.cancelled())

    async def test_a_reconnect_repeats_the_hook_registration(self) -> None:
        client = BorrilClient(self.peer.path, role="host", auto_reconnect=True)
        self.addAsyncCleanup(client.close)
        client.hook("before_tool", on_error="deny")(lambda call: {"action": "allow"})
        client.hook("on_yield")(lambda answer: None)
        await client.connect()

        def registrations() -> list[dict[str, Any]]:
            return [
                request["params"]
                for request in self.peer.requests
                if request["method"] == "registry.register_hooks"
            ]

        async def reconnect() -> None:
            await self.lose_connection(client)
            await self.peer.start()
            await asyncio.wait_for(client.daemon_stats(), 10)

        await client.register_hooks(
            ["before_tool"],
            timeout_ms=60_000,
            hook_timeouts_ms={"before_tool": 5_000},
            on_error={"before_tool": "allow"},
        )
        chosen = {
            "hooks": ["before_tool"],
            "timeout_ms": 60_000,
            "hook_timeouts_ms": {"before_tool": 5_000},
            "on_error": {"before_tool": "allow"},
        }
        self.assertEqual(registrations()[-1], chosen)
        await reconnect()
        self.assertEqual(registrations(), [chosen])
        client.hook("after_tool")(lambda call: None)
        client.hook("before_tool", on_error="deny")(lambda call: {"action": "allow"})
        await reconnect()
        self.assertEqual(
            registrations(),
            [
                {
                    **chosen,
                    "hooks": ["before_tool", "after_tool"],
                    "on_error": {"before_tool": "deny"},
                }
            ],
        )

    async def test_a_turn_started_while_reconnecting_streams_once(self) -> None:
        async def handler(peer: Peer, msg: dict[str, Any]) -> Any:
            if msg["method"] == "instance.dispatch":
                return peer.reply(msg, {"turn_id": "t1"}) + turn_frames(
                    msg["params"], 3
                )
            return None

        self.peer.handler = handler
        client = await self.connect(role="host", auto_reconnect=True)
        await self.lose_connection(client)

        async def turn() -> list[str]:
            return [
                event.type async for event in client.dispatch_stream("a:u", "chat", "")
            ]

        streaming = asyncio.ensure_future(turn())
        await asyncio.sleep(0.02)
        await self.peer.start()
        self.assertEqual(
            await asyncio.wait_for(streaming, 10),
            ["stream.delta"] * 3 + ["turn.completed"],
        )
        self.assertNotIn("instance.subscribe", self.peer.methods())

    async def test_a_connection_lost_as_it_is_restored_is_restored_again(self) -> None:
        client = await self.connect(role="host", auto_reconnect=True)
        await self.lose_connection(client)
        resubscribe = client._resubscribe
        attempts = 0

        async def lose_the_first() -> None:
            nonlocal attempts
            attempts += 1
            await resubscribe()
            if attempts == 1:
                assert self.peer.writer is not None and client._reader_task is not None
                self.peer.writer.close()
                await asyncio.wait({client._reader_task})

        client._resubscribe = lose_the_first  # type: ignore[method-assign]
        await self.peer.start()
        reply = await asyncio.wait_for(client._rpc("daemon.stats", {}), 10)
        self.assertTrue(reply["ok"])
        self.assertEqual(attempts, 2)


class TestAbandonedConnect(TransportCase):
    async def test_a_cancelled_connect_stops_its_private_daemon(self) -> None:
        start = asyncio.create_subprocess_exec
        started: list[asyncio.subprocess.Process] = []

        async def record(*args: Any, **options: Any) -> asyncio.subprocess.Process:
            process = await start(*args, **options)
            started.append(process)
            return process

        with mock.patch.object(asyncio, "create_subprocess_exec", record):
            for delay in (0.0, 0.005, 0.01, 0.02, 0.04, 0.08):
                with self.subTest(delay=delay):
                    client = BorrilClient.local(borrild_bin=BORRILD_BIN)
                    connecting = asyncio.ensure_future(client.connect())
                    await asyncio.sleep(delay)
                    connecting.cancel()
                    await asyncio.wait({connecting})
                    if not connecting.cancelled():
                        await client.close()
                    self.assertIsNone(client._managed_proc)
                    self.assertIsNone(client._writer)
                    self.assertIsNone(client._reader_task)
        self.assertTrue(started)
        for process in started:
            self.assertIsNotNone(process.returncode)

    async def test_a_connect_cancelled_in_its_handshake_leaves_no_connection(
        self,
    ) -> None:
        greeted = asyncio.Event()

        async def stall(peer: Peer, msg: dict[str, Any]) -> Any:
            greeted.set()
            await asyncio.sleep(0.2)
            return None

        self.peer.handler = stall
        client = BorrilClient(self.peer.path, role="client")
        self.addAsyncCleanup(client.close)
        connecting = asyncio.ensure_future(client.connect())
        await asyncio.wait_for(greeted.wait(), 5)
        connecting.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await connecting
        self.assertIsNone(client._writer)
        self.assertIsNone(client._reader_task)

    async def test_close_ends_a_connect_that_is_still_opening(self) -> None:
        client = BorrilClient(self.peer.path, role="client")
        open_transport = client._open_transport
        opening = asyncio.Event()

        async def slow() -> None:
            opening.set()
            await asyncio.sleep(0.05)
            await open_transport()

        client._open_transport = slow  # type: ignore[method-assign]
        connecting = asyncio.ensure_future(client.connect())
        await opening.wait()
        await client.close()
        with self.assertRaisesRegex(ConnectionError, "closed"):
            await connecting
        self.assertIsNone(client._writer)
        self.assertEqual(self.peer.methods(), [])


class TestClosingWhileReconnecting(TransportCase):
    async def assert_stays_closed(self, client: BorrilClient) -> None:
        self.peer.requests.clear()
        await asyncio.sleep(0.4)
        self.assertEqual(self.peer.methods(), [])
        self.assertIsNone(client._writer)
        self.assertIsNone(client._reconnect_task)

    async def drop(self, client: BorrilClient) -> None:
        assert self.peer.writer is not None and client._reader_task is not None
        lost = client._reader_task
        self.peer.writer.close()
        while not client._lost and client._reconnect_task is None:
            await asyncio.wait({lost}, timeout=0.001)

    async def test_close_ends_a_reconnect_that_a_request_started(self) -> None:
        client = await self.connect(role="client", auto_reconnect=True)
        await self.drop(client)
        request = asyncio.ensure_future(client.daemon_stats())
        await asyncio.sleep(0.01)
        self.assertIsNotNone(client._reconnect_task)
        await client.close()
        with self.assertRaises(ConnectionError):
            await asyncio.wait_for(request, 1)
        await self.assert_stays_closed(client)

    async def test_close_ends_a_hosts_reconnect_between_attempts(self) -> None:
        refused = asyncio.Event()

        async def refuse(peer: Peer, msg: dict[str, Any]) -> Any:
            if msg["method"] == "host.hello":
                assert peer.writer is not None
                peer.writer.close()
                refused.set()
            return None

        client = await self.connect(role="host", auto_reconnect=True)
        self.peer.handler = refuse
        await self.drop(client)
        await asyncio.wait_for(refused.wait(), 5)
        self.peer.handler = None
        while client._writer is not None:
            await asyncio.sleep(0.001)
        await client.close()
        await self.assert_stays_closed(client)

    async def test_close_ends_a_reconnect_during_its_handshake(self) -> None:
        greeted = asyncio.Event()

        async def stall(peer: Peer, msg: dict[str, Any]) -> Any:
            greeted.set()
            await asyncio.sleep(0.2)
            return None

        for role in ("client", "host"):
            with self.subTest(role=role):
                self.peer.handler = None
                greeted.clear()
                client = await self.connect(role=role, auto_reconnect=True)
                self.peer.handler = stall
                await self.drop(client)
                request = asyncio.ensure_future(client.daemon_stats())
                await asyncio.wait_for(greeted.wait(), 5)
                await client.close()
                with self.assertRaises(ConnectionError):
                    await asyncio.wait_for(request, 1)
                await self.assert_stays_closed(client)

    async def test_connect_replaces_a_reconnect_that_is_waiting(self) -> None:
        client = await self.connect(role="host", auto_reconnect=True)
        await self.drop(client)
        self.peer.requests.clear()
        await client.connect()
        await asyncio.sleep(0.3)
        self.assertEqual(self.peer.methods().count("host.hello"), 1)
        self.assertTrue((await client.daemon_stats())["ok"])

    async def test_close_works_at_every_step_of_a_starting_reconnect(self) -> None:
        for steps in range(8):
            with self.subTest(steps=steps):
                client = await self.connect(role="host", auto_reconnect=True)
                assert self.peer.writer is not None
                self.peer.writer.close()
                while client._reconnect_task is None:
                    await asyncio.sleep(0)
                for _ in range(steps):
                    await asyncio.sleep(0)
                await client.close()
                self.assertIsNone(client._writer)

    async def test_close_works_after_a_cancelled_close(self) -> None:
        for steps in range(20):
            with self.subTest(steps=steps):
                client = await self.connect(role="client")
                closing = asyncio.ensure_future(client.close())
                for _ in range(steps):
                    await asyncio.sleep(0)
                closing.cancel()
                await asyncio.wait({closing})
                await client.close()
                self.assertIsNone(client._writer)


if __name__ == "__main__":
    unittest.main()
