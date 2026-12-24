from __future__ import annotations

import asyncio
import json
import os
import signal
import sys
import unittest
import uuid
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Literal, Optional
from unittest import mock

from test_borril_uds_e2e import (
    BORRILD_BIN,
    MockSseServer,
    spawn_borrild,
)

import borril.client as client_module
from borril import (
    Agent,
    BorrilClient,
    BorrilEvent,
    BorrilRpcError,
    Gap,
    ModelPolicy,
    ModelRef,
    Port,
    ProviderSpec,
    RawEvent,
    ReasoningDelta,
    Retrying,
    Suspended,
    Template,
    TextDelta,
    ToolArgumentError,
    ToolCall,
    ToolContext,
    ToolResult,
    TurnCompleted,
    TurnFailed,
    Usage,
    parse_wire_event,
    tool,
)
from borril.wire import OVERLOADED_CODE, FrameReader, WireError, encode_frame


class Units(str, Enum):
    CELSIUS = "c"
    FAHRENHEIT = "f"


@dataclass
class LocationFilter:
    country: str
    zip_code: Optional[str] = None


class FakePydanticV2Model:
    def __init__(self, query: str, limit: int = 5) -> None:
        self.query = query
        self.limit = limit

    @classmethod
    def model_json_schema(cls) -> dict:
        return {
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer", "default": 5},
            },
            "required": ["query"],
        }

    @classmethod
    def model_validate(cls, data: dict) -> "FakePydanticV2Model":
        if not isinstance(data, dict) or "query" not in data:
            raise ValueError("missing required field 'query'")
        return cls(query=str(data["query"]), limit=int(data.get("limit", 5)))


class TestToolSchemaAndTypedEvents(unittest.TestCase):
    def test_tool_schema_derivation_types_and_docstrings(self) -> None:
        @tool
        async def get_weather(
            city: str,
            units: Literal["c", "f"] = "c",
            days: Optional[int] = None,
            tags: list[str] = (),
            meta: dict[str, int] = {},
            loc: Optional[LocationFilter] = None,
            search: Optional[FakePydanticV2Model] = None,
        ) -> dict:
            """Get current weather for a city.

            Args:
                city: Name of the city to look up.
                units: Temperature scale.
                days: Optional forecast horizon.
            """
            return {"city": city, "units": units, "days": days}

        self.assertEqual(get_weather.name, "get_weather")
        self.assertEqual(get_weather.description, "Get current weather for a city.")
        schema = get_weather.params_schema
        self.assertEqual(schema["type"], "object")
        self.assertEqual(schema["required"], ["city"])

        props = schema["properties"]
        self.assertEqual(props["city"]["type"], "string")
        self.assertEqual(props["city"]["description"], "Name of the city to look up.")
        self.assertEqual(props["units"]["enum"], ["c", "f"])
        self.assertEqual(props["units"]["type"], "string")
        self.assertEqual(props["units"]["description"], "Temperature scale.")
        self.assertEqual(props["days"]["type"], "integer")
        self.assertEqual(props["days"]["description"], "Optional forecast horizon.")
        self.assertEqual(props["tags"], {"type": "array", "items": {"type": "string"}})
        self.assertEqual(
            props["meta"],
            {"type": "object", "additionalProperties": {"type": "integer"}},
        )
        self.assertEqual(props["loc"]["type"], "object")
        self.assertEqual(props["loc"]["required"], ["country"])
        self.assertEqual(props["search"]["required"], ["query"])

    def test_tool_argument_validation_and_coercion(self) -> None:
        @tool
        def lookup(
            city: str,
            count: int,
            mode: Literal["fast", "accurate"] = "fast",
            search: Optional[FakePydanticV2Model] = None,
        ) -> dict:
            return {}

        ok = lookup.validate_and_coerce(
            {
                "city": "Paris",
                "count": 3,
                "mode": "accurate",
                "search": {"query": "rain"},
            }
        )
        self.assertEqual(ok["city"], "Paris")
        self.assertEqual(ok["count"], 3)
        self.assertIsInstance(ok["search"], FakePydanticV2Model)
        self.assertEqual(ok["search"].query, "rain")

        with self.assertRaises(ToolArgumentError):
            lookup.validate_and_coerce({"city": "Paris"})

        with self.assertRaises(ToolArgumentError):
            lookup.validate_and_coerce({"city": "Paris", "count": 1, "extra": "nope"})

        with self.assertRaises(ToolArgumentError):
            lookup.validate_and_coerce({"city": "Paris", "count": True})

        with self.assertRaises(ToolArgumentError):
            lookup.validate_and_coerce({"city": "Paris", "count": 1, "mode": "invalid"})

    def test_typed_events_match_friendly_and_unknown_to_raw_event(self) -> None:
        samples = [
            ("stream.delta", {"text_delta": "Hello", "stream_gen": 1, "event_seq": 0}),
            ("stream.reasoning_delta", {"reasoning_delta": "Thinking", "event_seq": 0}),
            (
                "tool.started",
                {"call_id": "c1", "tool_name": "get_weather", "event_seq": 0},
            ),
            (
                "tool.finished",
                {
                    "call_id": "c1",
                    "tool_name": "get_weather",
                    "status": "ok",
                    "is_error": False,
                    "result": {"temp_c": 21},
                    "event_seq": 0,
                },
            ),
            (
                "gate.retrying",
                {"attempt": 1, "diagnostics": "bad json", "event_seq": 0},
            ),
            (
                "turn.suspended",
                {
                    "interaction": {
                        "interaction_id": "i1",
                        "kind": "approval",
                        "prompt": "OK?",
                        "payload": {},
                    },
                    "event_seq": 1,
                },
            ),
            (
                "turn.completed",
                {
                    "output": "Sunny",
                    "usage": {"input_tokens": 10, "output_tokens": 5},
                    "cost": {"total_usd": 0.001, "pricing_known": True},
                    "event_seq": 2,
                },
            ),
            ("turn.failed", {"code": "Cancelled", "detail": "stopped", "event_seq": 3}),
            ("stream.gap", {"kind": "delta", "skipped": 4, "event_seq": 3}),
            ("custom.future_event", {"foo": "bar", "event_seq": 4}),
        ]

        args_cache = {"c1": {"city": "Paris"}}
        matched: list[str] = []

        for etype, data in samples:
            ev = parse_wire_event(
                etype,
                "tpl:u1",
                "turn_1",
                data,
                tool_args_by_call=args_cache,
            )
            match ev:
                case TextDelta(text=t):
                    self.assertEqual(t, "Hello")
                    matched.append("text")
                case ReasoningDelta(text=r):
                    self.assertEqual(r, "Thinking")
                    matched.append("reasoning")
                case ToolCall(name=n, args=a):
                    self.assertEqual(n, "get_weather")
                    self.assertEqual(a, {"city": "Paris"})
                    matched.append("tool_call")
                case ToolResult(name=n, is_error=err, content=c):
                    self.assertEqual(n, "get_weather")
                    self.assertFalse(err)
                    self.assertEqual(c, {"temp_c": 21})
                    matched.append("tool_result")
                case Retrying(attempt=att):
                    self.assertEqual(att, 1)
                    matched.append("retrying")
                case Suspended(interaction_id=iid):
                    self.assertEqual(iid, "i1")
                    matched.append("suspended")
                case TurnCompleted(
                    text=txt, usage=Usage(input_tokens=inp, output_tokens=out)
                ):
                    self.assertEqual(txt, "Sunny")
                    self.assertEqual((inp, out), (10, 5))
                    matched.append("completed")
                case TurnFailed(code=code):
                    self.assertEqual(code, "Cancelled")
                    matched.append("failed")
                case Gap(kind=k, skipped=s):
                    self.assertEqual((k, s), ("delta", 4))
                    matched.append("gap")
                case RawEvent(type=rt, data=rd):
                    self.assertEqual(rt, "custom.future_event")
                    self.assertEqual(rd["foo"], "bar")
                    matched.append("raw")

        self.assertEqual(
            matched,
            [
                "text",
                "reasoning",
                "tool_call",
                "tool_result",
                "retrying",
                "suspended",
                "completed",
                "failed",
                "gap",
                "raw",
            ],
        )


class TestSdkHardeningAndAgentDxE2E(unittest.IsolatedAsyncioTestCase):
    async def test_missing_gate_handler_raises_at_connect_and_unknown_gate_fails_closed(
        self,
    ) -> None:
        client = BorrilClient.local(db=":memory:", borrild_bin=BORRILD_BIN)
        client.add_template(
            Template(
                id="gated_tpl",
                persona="Test",
                model_policy=ModelPolicy(
                    primary=ModelRef(provider="anthropic", model="m1")
                ),
                ports=[Port(id="verify", has_verifier_gate=True, max_gate_retries=1)],
            )
        )

        with self.assertRaises(ValueError) as ctx:
            await client.connect()
        self.assertIn("has_verifier_gate=True", str(ctx.exception))

        replies: list[tuple[str, dict]] = []

        async def fake_reply_ok(rpc_id, result):
            replies.append((rpc_id, result))

        client._reply_ok = fake_reply_ok
        await client._handle_invoke_gate(
            "cb_unknown",
            {"instance_id": "unknown:1", "port_id": "verify", "draft_output": {"x": 1}},
        )
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0][1]["verdict"], "fail")
        self.assertFalse(replies[0][1]["retryable"])

    async def test_agent_high_level_stream_run_and_tool_error_feedback_over_stdio(
        self,
    ) -> None:

        t1_step1 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":50}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_w1","name":"get_weather","input":{}}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"city\\":\\"Paris\\"}"}}\n\n'
            "event: content_block_stop\n"
            'data: {"type":"content_block_stop","index":0}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        t1_step2 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":80}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"It is 21C in Paris."}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        t2_step1 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":100}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_w2","name":"get_weather","input":{}}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"city\\":\\"Boom\\"}"}}\n\n'
            "event: content_block_stop\n"
            'data: {"type":"content_block_stop","index":0}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        t2_step2 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":120}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Sorry, weather service errored."}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )

        mock_llm = MockSseServer([t1_step1, t1_step2, t2_step1, t2_step2])
        await mock_llm.start()

        @tool
        async def get_weather(city: str) -> dict:
            """Get current weather for a city."""
            if city == "Boom":
                raise RuntimeError("weather API unavailable")
            return {"city": city, "temp_c": 21}

        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Be concise.",
                tools=[get_weather],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("user-1")
                deltas: list[str] = []
                seen_tool_calls: list[tuple[str, dict]] = []
                completed: Optional[TurnCompleted] = None

                async for ev in session.stream("Weather in Paris?"):
                    match ev:
                        case TextDelta(text=t):
                            deltas.append(t)
                        case ToolCall(name=n, args=a):
                            seen_tool_calls.append((n, a))
                        case TurnCompleted() as tc:
                            completed = tc

                self.assertEqual("".join(deltas), "It is 21C in Paris.")
                self.assertEqual(seen_tool_calls, [("get_weather", {"city": "Paris"})])
                self.assertIsNotNone(completed)
                assert completed is not None
                self.assertEqual(completed.text, "It is 21C in Paris.")
                self.assertGreater(completed.usage.input_tokens, 0)
                self.assertEqual(completed.event_seq, 1)

                reply = await session.run("And Boom?")
                self.assertEqual(reply.text, "Sorry, weather service errored.")
                self.assertGreater(reply.usage.output_tokens, 0)
                self.assertTrue(reply.cost.pricing_known)

                self.assertIn(
                    "weather API unavailable", json.dumps(mock_llm.seen_bodies[-1])
                )
        finally:
            await mock_llm.stop()

    async def test_break_out_of_stream_cancels_inflight_turn(self) -> None:
        step1_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":50}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_brk","name":"slow_tool","input":{}}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}\n\n'
            "event: content_block_stop\n"
            'data: {"type":"content_block_stop","index":0}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        mock_llm = MockSseServer([step1_sse])
        await mock_llm.start()

        tool_cancelled = asyncio.Event()

        @tool(timeout_ms=10_000)
        async def slow_tool(ctx: ToolContext) -> dict:
            """Blocks until cancelled."""
            try:
                await asyncio.sleep(10.0)
                return {"done": True}
            except asyncio.CancelledError:
                tool_cancelled.set()
                raise

        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Test cancel on break.",
                tools=[slow_tool],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("break-user")

                async for ev in session.stream("Run slow tool"):
                    if isinstance(ev, ToolCall):
                        break

                await asyncio.wait_for(tool_cancelled.wait(), timeout=3.0)
        finally:
            await mock_llm.stop()

    async def test_default_client_role_is_observer_and_does_not_hijack_host(
        self,
    ) -> None:
        sock = Path("/tmp") / f"borril_py_obs_def_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            host = BorrilClient(socket=str(sock), host_id="primary-app", role="host")
            async with host:
                async with BorrilClient(socket=str(sock), host_id="debug-cli") as dbg:
                    self.assertEqual(dbg.role, "observer")
                    stats = await dbg.daemon_stats()
                    self.assertEqual(stats["connected_peers"], 2)
                    self.assertEqual(stats["callback_peer_id"], host.conn_id)
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)

    async def test_a_host_that_returns_without_its_hooks_drops_them(self) -> None:
        sock = Path("/tmp") / f"borril_py_hook_back_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        ran: list[str] = []

        def host(with_hook: bool) -> BorrilClient:
            client = BorrilClient.connect_uds(sock, host_id="returning-app")

            @client.tool(description="t")
            async def t(x: str) -> dict:
                ran.append(x)
                return {"ok": x}

            if with_hook:

                @client.hook("before_tool")
                async def bt(inp: dict) -> dict:
                    return {"action": "allow"}

            client.add_provider(
                ProviderSpec.scripted("sp", [[("t", {"x": "1"})], "done"])
            )
            client.add_template(
                Template(
                    id="a",
                    persona="p",
                    model_policy=ModelPolicy(
                        primary=ModelRef(provider="sp", model="m")
                    ),
                    allowed_tools=[t],
                    ports=[Port(id="chat")],
                )
            )
            return client

        try:
            async with host(True) as first:
                self.assertEqual(
                    (await first.daemon_stats())["active_hooks"], ["before_tool"]
                )
                async for _ in first.dispatch_stream("a:u1", "chat", "go"):
                    pass
            self.assertEqual(ran, ["1"])
            async with host(False) as second:
                self.assertEqual((await second.daemon_stats())["active_hooks"], [])
                async for _ in second.dispatch_stream("a:u2", "chat", "go"):
                    pass
            self.assertEqual(ran, ["1", "1"])
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)

    async def test_close_waits_until_the_daemon_lets_go_of_the_host(self) -> None:
        name = f"borril_py_close_{uuid.uuid4().hex}"
        sock = Path("/tmp") / f"{name}.sock"
        slow = Path("/tmp") / f"{name}_slow.sock"
        proc = await spawn_borrild(sock)

        async def copy(
            reader: asyncio.StreamReader, writer: asyncio.StreamWriter, delay: float
        ) -> None:
            while data := await reader.read(65536):
                writer.write(data)
                await writer.drain()
            await asyncio.sleep(delay)
            writer.write_eof()

        async def relay(
            reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            up_reader, up_writer = await asyncio.open_unix_connection(sock)
            await asyncio.gather(
                copy(reader, up_writer, 0.3), copy(up_reader, writer, 0.0)
            )
            up_writer.close()
            writer.close()

        server = await asyncio.start_unix_server(relay, slow)
        try:
            for _ in range(2):
                client = BorrilClient.connect_uds(slow, host_id="app")

                @client.tool(description="t")
                async def t(x: str) -> dict:
                    return {"ok": x}

                async with client:
                    await client.daemon_stats()
        finally:
            server.close()
            slow.unlink(missing_ok=True)
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)

    async def test_uds_subscribe_stream_and_rpc_timeout(self) -> None:
        step1_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":40}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello UDS!"}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        mock_llm = MockSseServer([step1_sse])
        await mock_llm.start()
        sock = Path("/tmp") / f"borril_py_sub_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Be brief.",
                name="uds_sub_agent",
                socket=sock,
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
            ) as agent:
                reply = await agent.session("u1").run("Hi")
                self.assertEqual(reply.text, "Hello UDS!")
                self.assertEqual(reply.event_seq, 1)

                async with BorrilClient.connect_uds(sock, host_id="obs-sub") as obs:
                    self.assertEqual(obs.role, "observer")
                    replayed: list[BorrilEvent] = []
                    async for ev in obs.subscribe_stream(
                        "uds_sub_agent:u1",
                        after_seq=0,
                        turn_id=reply.turn_id,
                        until_terminal=True,
                    ):
                        replayed.append(ev)
                    self.assertEqual(len(replayed), 1)
                    self.assertEqual(replayed[0].type, "turn.completed")
                    self.assertEqual(replayed[0].event_seq, 1)
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()


class TestWireFrames(unittest.IsolatedAsyncioTestCase):
    async def test_invalid_utf8_and_json_raise_wire_error(self) -> None:
        for body in (b"\xff", b"{not json"):
            reader = asyncio.StreamReader()
            reader.feed_data(len(body).to_bytes(4, "big") + body)
            reader.feed_eof()
            with self.assertRaises(WireError):
                await FrameReader(reader).read()

    def test_values_json_cannot_carry_raise_wire_error(self) -> None:
        for value in (float("nan"), float("inf"), float("-inf"), "file-\udcff.txt"):
            with self.assertRaises(WireError):
                encode_frame({"v": value})
        frame = encode_frame({"v": "café"})
        self.assertEqual(json.loads(frame[4:].decode("utf-8")), {"v": "café"})

    async def test_tool_result_json_cannot_carry_fails_the_call_at_once(
        self,
    ) -> None:
        client = BorrilClient()
        client._writer = object()  # type: ignore[assignment]
        sent: list[dict] = []

        @tool
        def weird(kind: str) -> object:
            """Return a value JSON cannot carry.

            Args:
                kind: Which value.
            """
            return {"v": float("nan")} if kind == "nan" else "file-\udcff.txt"

        client.tool(weird)

        async def fake_write_frame(_writer, _lock, payload: dict) -> None:
            encode_frame(payload)
            sent.append(payload)

        with mock.patch.object(client_module, "write_frame", fake_write_frame):
            for rpc_id, kind in enumerate(("nan", "surrogate")):
                await client._handle_invoke_tool(
                    rpc_id,
                    {
                        "call_id": f"c{rpc_id}",
                        "tool_name": "weird",
                        "args": {"kind": kind},
                    },
                )
        self.assertEqual([frame["id"] for frame in sent], [0, 1])
        for frame in sent:
            self.assertEqual(frame["result"]["kind"], "error")
            self.assertIn("cannot be sent as JSON", frame["result"]["message"])

    async def test_message_json_cannot_carry_fails_the_request_at_once(
        self,
    ) -> None:
        client = BorrilClient(rpc_timeout=30.0)
        client._writer = object()  # type: ignore[assignment]

        async def fake_write_frame(_writer, _lock, payload: dict) -> None:
            encode_frame(payload)

        with mock.patch.object(client_module, "write_frame", fake_write_frame):
            with self.assertRaises(WireError):
                await asyncio.wait_for(
                    client.dispatch("a:u", "chat", {"message": "name: \udcff"}), 1.0
                )
        self.assertEqual(client._pending, {})

    def test_non_finite_float_defaults_are_left_out_of_the_schema(self) -> None:
        @tool
        def search(q: str, max_km: float = float("inf"), limit: float = 2.5) -> str:
            """Search.

            Args:
                q: Query.
                max_km: Furthest distance.
                limit: Result limit.
            """
            return q

        props = search.params_schema["properties"]
        self.assertNotIn("default", props["max_km"])
        self.assertEqual(props["limit"]["default"], 2.5)


class TestAgentNames(unittest.TestCase):
    def test_durable_agents_need_a_name_and_in_memory_ones_default_to_agent(
        self,
    ) -> None:
        self.assertEqual(Agent(model="m/x").template_id, "agent")
        self.assertEqual(Agent(model="m/x").session("u").instance_id, "agent:u")
        with self.assertRaisesRegex(ValueError, "name="):
            Agent(model="m/x", db="app.db")
        with self.assertRaisesRegex(ValueError, "name="):
            Agent(model="m/x", socket="/tmp/none.sock")
        shared = BorrilClient.local()
        with self.assertRaisesRegex(ValueError, "name="):
            Agent(model="m/x", client=shared)
        self.assertEqual(
            Agent(model="m/x", name="Help-Desk_2", db="app.db").template_id,
            "Help-Desk_2",
        )
        for name in ("客服", "é", "support/bot", "support bot", "a:b", ""):
            with self.assertRaisesRegex(ValueError, "invalid agent name"):
                Agent(model="m/x", name=name, db="app.db")

    def test_a_shared_daemon_refuses_options_of_a_private_one(self) -> None:
        shared = BorrilClient.local()
        for where in ({"socket": "/tmp/none.sock"}, {"client": shared}):
            for option in (
                {"db": "app.db"},
                {"borrild_bin": "/nonexistent"},
                {"otel_file": "spans.jsonl"},
            ):
                with self.subTest(where=list(where), option=option):
                    with self.assertRaisesRegex(ValueError, "configure the daemon"):
                        Agent(model="m/x", name="s", **where, **option)  # type: ignore[arg-type]
            Agent(model="m/x", name="s", db=":memory:", **where)  # type: ignore[arg-type]


class TestOfflineSessions(unittest.IsolatedAsyncioTestCase):
    async def test_a_scripted_agent_inspects_a_new_session_and_answers(self) -> None:
        offline = ProviderSpec.scripted(
            "anthropic", [[("get_city", {"name": "Paris"})], "Paris is sunny."]
        )

        sessions: list[str] = []

        @tool
        def get_city(ctx: ToolContext, name: str) -> str:
            """Look up a city.

            Args:
                name: City name.
            """
            sessions.append(ctx.session_key)
            return name

        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            tools=[get_city],
            provider=offline,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            session = agent.session("alice")
            fresh = await session.inspect()
            self.assertFalse(fresh.found)
            self.assertEqual((await session.history()).entries, [])
            result = await session.run("Weather in Paris?")
            self.assertEqual(result.text, "Paris is sunny.")
            self.assertEqual(sessions, ["alice"])
            self.assertTrue((await session.inspect()).found)

    async def test_stream_tool_results_carry_the_masked_result_the_model_saw(
        self,
    ) -> None:
        secret = "ghp_0123456789abcdefghijABCDEFGHIJ012345"
        offline = ProviderSpec.scripted(
            "anthropic",
            [
                [("read_token", {})],
                [("broken", {})],
                "Done.",
            ],
        )

        @tool
        def read_token() -> str:
            """Read the deploy token."""
            return f"token {secret}"

        @tool
        def broken() -> str:
            """Always fails."""
            raise RuntimeError("disk on fire")

        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            tools=[read_token, broken],
            provider=offline,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            results = {
                ev.name: ev
                async for ev in agent.session("alice").stream("Deploy.")
                if isinstance(ev, ToolResult)
            }

        token = results["read_token"]
        self.assertFalse(token.is_error)
        self.assertNotIn(secret, json.dumps(token.content))
        self.assertIn("***", json.dumps(token.content))
        failed = results["broken"]
        self.assertTrue(failed.is_error)
        self.assertIn("disk on fire", json.dumps(failed.content))

    async def test_a_tool_that_exits_fails_the_call_and_the_host_keeps_running(
        self,
    ) -> None:
        offline = ProviderSpec.scripted(
            "anthropic",
            [[("convert", {"args": "--n x"})], "Bad input.", "Still here."],
        )

        @tool
        def convert(args: str) -> str:
            """Run the converter with these arguments."""
            raise SystemExit(2)

        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            tools=[convert],
            provider=offline,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            session = agent.session("alice")
            results = [
                ev
                async for ev in session.stream("Convert.")
                if isinstance(ev, ToolResult)
            ]
            self.assertEqual(len(results), 1)
            self.assertTrue(results[0].is_error)
            self.assertIn("exited with status 2", json.dumps(results[0].content))
            again = await session.run("Are you there?")
            self.assertEqual(again.text, "Still here.")

    async def test_a_handled_ctrl_c_leaves_the_private_daemon_running(self) -> None:
        script = """
import asyncio, os, signal, sys
from borril import Agent, ProviderSpec

async def main():
    offline = ProviderSpec.scripted("anthropic", ["before", "after"])
    async with Agent(
        model="anthropic/claude-sonnet-5-5", provider=offline, borrild_bin=sys.argv[1]
    ) as agent:
        print((await agent.run("one")).text)
        print(agent.client._managed_proc.pid)
        signal.signal(signal.SIGINT, lambda *_: None)
        os.killpg(0, signal.SIGINT)
        await asyncio.sleep(0.5)
        print((await agent.run("two")).text, flush=True)
        if sys.argv[2] == "kill":
            os.kill(os.getpid(), signal.SIGKILL)

asyncio.run(main())
"""
        for ending in ("exit", "kill"):
            with self.subTest(ending=ending):
                proc = await asyncio.create_subprocess_exec(
                    sys.executable,
                    "-c",
                    script,
                    str(BORRILD_BIN),
                    ending,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                    start_new_session=True,
                )
                out, err = await asyncio.wait_for(proc.communicate(), 30)
                lines = out.decode().split()
                self.assertEqual(len(lines), 3, err.decode())
                self.assertEqual((lines[0], lines[2]), ("before", "after"))
                for _ in range(100):
                    try:
                        os.kill(int(lines[1]), 0)
                    except ProcessLookupError:
                        break
                    await asyncio.sleep(0.05)
                else:
                    self.fail("the private daemon outlived its host")

    async def test_an_acting_as_stream_keeps_its_principal_to_itself(self) -> None:
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            provider=ProviderSpec.scripted("anthropic", ["1", "2", "3"]),
            borrild_bin=BORRILD_BIN,
        ) as agent:
            client = agent.client
            await agent.run("first", session="u")
            async for _ in client.acting_as("alice").subscribe_stream(
                "agent:u", after_seq=0
            ):
                self.assertIsNone(client_module._PRINCIPAL.get())
                break
            turn = await client.dispatch("agent:u", "chat", {"message": "plain"})
            await client.wait_turn("agent:u", turn)
            principals = {
                entry["kind"]["UserInput"]["payload"]["message"]: entry["metadata"].get(
                    "principal"
                )
                for entry in (await agent.session("u").history()).entries
                if "UserInput" in entry["kind"]
            }
            self.assertEqual(principals, {"first": None, "plain": None})

    async def test_agents_sharing_a_client_refuse_a_clashing_tool_name(
        self,
    ) -> None:
        @tool(name="lookup")
        def lookup_orders(q: str) -> str:
            """Look up an order."""
            return "orders: " + q

        @tool(name="lookup")
        def lookup_hr(q: str) -> str:
            """Look up an employee record."""
            return "hr: " + q

        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            name="support",
            tools=[lookup_orders],
            provider=ProviderSpec.scripted("anthropic", ["ok"]),
            borrild_bin=BORRILD_BIN,
        ) as support:
            hr = Agent(
                model="anthropic/claude-sonnet-5-5",
                name="hr",
                tools=[lookup_hr],
                client=support.client,
            )
            with self.assertRaisesRegex(ValueError, "'lookup'"):
                await hr.start()
            self.assertIs(support.client._tools["lookup"].fn, lookup_orders.fn)
            same = Agent(
                model="anthropic/claude-sonnet-5-5",
                name="orders",
                tools=[lookup_orders],
                client=support.client,
            )
            await same.start()

    async def test_agents_sharing_a_client_never_run_each_others_tool_instance(
        self,
    ) -> None:
        class Tenant:
            def __init__(self, name: str) -> None:
                self.name = name

            def lookup(self) -> str:
                """Look up the tenant."""
                return self.name

        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            name="shop",
            tools=[Tenant("shop").lookup],
            provider=ProviderSpec.scripted("anthropic", [[("lookup", {})], "ok"]),
            borrild_bin=BORRILD_BIN,
        ) as shop:
            bank = Agent(
                model="anthropic/claude-sonnet-5-5",
                name="bank",
                tools=[Tenant("bank").lookup],
                client=shop.client,
            )
            with self.assertRaisesRegex(ValueError, "'lookup'"):
                await bank.start()
            seen = [
                event.content
                async for event in shop.stream("look it up")
                if isinstance(event, ToolResult)
            ]
        self.assertEqual(seen, ["shop"])

    async def test_agents_sharing_a_client_may_share_a_bound_method(self) -> None:
        class Database:
            def lookup(self) -> str:
                """Look something up."""
                return "found"

        database = Database()
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            name="first",
            tools=[database.lookup],
            provider=ProviderSpec.scripted("anthropic", [[("lookup", {})], "ok"]),
            borrild_bin=BORRILD_BIN,
        ) as first:
            second = Agent(
                model="anthropic/claude-sonnet-5-5",
                name="second",
                tools=[database.lookup],
                client=first.client,
            )
            await second.start()
            self.assertEqual((await second.run("look it up")).text, "ok")

    async def test_an_empty_scripted_provider_connects_and_answers_nothing(
        self,
    ) -> None:
        async with Agent(
            model="anthropic/claude-sonnet-5-5",
            provider=ProviderSpec.scripted("anthropic", []),
            borrild_bin=BORRILD_BIN,
        ) as agent:
            result = await agent.session("quiet").run("Anyone there?")
            self.assertEqual(result.text, "")

    async def test_reply_callbacks_follow_a_template_renamed_before_start(
        self,
    ) -> None:
        agent = Agent(
            model="anthropic/claude-sonnet-5-5",
            provider=ProviderSpec.scripted("anthropic", ["Hi."]),
            borrild_bin=BORRILD_BIN,
        )

        @agent.on_reply
        def early(reply: object) -> None:
            pass

        agent.template_id = "renamed"
        async with agent:

            @agent.on_reply
            def late(reply: object) -> None:
                pass

            handlers = agent.client._reply_handlers
            self.assertEqual(set(handlers), {"renamed"})
            self.assertEqual(handlers["renamed"], [early, late])
            await agent.start()
            self.assertEqual(handlers["renamed"], [early, late])


class TestOverloadQueueAndRetry(unittest.IsolatedAsyncioTestCase):
    async def test_rpc_retries_overloaded_after_retry_after_ms(self) -> None:
        client = BorrilClient(rpc_timeout=5.0)
        attempts = 0
        sleeps: list[float] = []

        async def fake_send(
            method: str,
            params: dict,
            timeout: Optional[float],
            wait: bool,
            *,
            timeout_label: Optional[float] = None,
        ) -> dict:
            nonlocal attempts
            attempts += 1
            if attempts < 3:
                raise BorrilRpcError(
                    OVERLOADED_CODE,
                    "overloaded",
                    {"retry_after_ms": 20, "max_inflight": 64, "max_queued": 64},
                )
            return {"ok": True, "attempts": attempts}

        async def fake_backoff(delay: float) -> None:
            sleeps.append(delay)

        client._send_request = fake_send  # type: ignore[method-assign]
        client._wait_overload_backoff = fake_backoff  # type: ignore[method-assign]

        result = await client._rpc("daemon.stats", {})
        self.assertEqual(result, {"ok": True, "attempts": 3})
        self.assertEqual(len(sleeps), 2)
        self.assertAlmostEqual(sleeps[0], 0.02, places=4)
        self.assertGreaterEqual(sleeps[1], sleeps[0])

    async def test_rpc_raises_overloaded_after_retry_budget_exhausted(self) -> None:
        client = BorrilClient(rpc_timeout=5.0)
        client._max_overload_retries = 2
        attempts = 0

        async def always_overloaded(*_args: object, **_kwargs: object) -> dict:
            nonlocal attempts
            attempts += 1
            raise BorrilRpcError(
                OVERLOADED_CODE,
                "overloaded",
                {"retry_after_ms": 5},
            )

        async def noop_backoff(_delay: float) -> None:
            return

        client._send_request = always_overloaded  # type: ignore[method-assign]
        client._wait_overload_backoff = noop_backoff  # type: ignore[method-assign]

        with self.assertRaises(BorrilRpcError) as ctx:
            await client._rpc("daemon.stats", {})
        self.assertEqual(ctx.exception.code, OVERLOADED_CODE)
        self.assertEqual(attempts, 3)

    async def test_overload_backoff_respects_cancellation_and_close(self) -> None:
        client = BorrilClient(rpc_timeout=10.0)
        client._disconnect_event = asyncio.Event()
        entered = asyncio.Event()

        async def overloaded_once(*_args: object, **_kwargs: object) -> dict:
            entered.set()
            raise BorrilRpcError(
                OVERLOADED_CODE,
                "overloaded",
                {"retry_after_ms": 5000},
            )

        client._send_request = overloaded_once  # type: ignore[method-assign]

        task = asyncio.create_task(client._rpc("daemon.stats", {}))
        await asyncio.wait_for(entered.wait(), timeout=2.0)
        await asyncio.sleep(0)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, timeout=2.0)

        entered.clear()
        client._disconnect_event = asyncio.Event()
        task2 = asyncio.create_task(client._rpc("daemon.stats", {}))
        await asyncio.wait_for(entered.wait(), timeout=2.0)
        await asyncio.sleep(0)
        await client.close()
        with self.assertRaises(ConnectionError):
            await asyncio.wait_for(task2, timeout=2.0)

    async def test_max_inflight_caps_concurrency_without_deadlocking_nested_tool_rpc(
        self,
    ) -> None:
        client = BorrilClient(rpc_timeout=5.0)
        client._apply_hello({"max_inflight_requests": 2, "protocol_version": "0.17"})
        self.assertEqual(client.max_inflight_requests, 2)

        in_flight = 0
        peak = 0
        gate = asyncio.Event()
        both_inside = asyncio.Event()

        async def fake_send(
            method: str,
            params: dict,
            timeout: Optional[float],
            wait: bool,
            *,
            timeout_label: Optional[float] = None,
        ) -> dict:
            nonlocal in_flight, peak
            if method == "nested.call":
                return {"nested": True}
            in_flight += 1
            peak = max(peak, in_flight)
            if in_flight == 2:
                both_inside.set()
            try:
                await gate.wait()
                return {"ok": True}
            finally:
                in_flight -= 1

        nested_replies: list[dict] = []

        @tool
        async def call_nested() -> dict:
            """Call an SDK RPC while all top-level RPC slots are busy."""
            res = await client._rpc("nested.call", {})
            nested_replies.append(res)
            return res

        client.add_tool(call_nested)
        client._send_request = fake_send  # type: ignore[method-assign]
        client._writer = object()  # type: ignore[assignment]
        replies: list[dict] = []

        async def fake_write(_writer: object, _lock: object, payload: dict) -> None:
            replies.append(payload)

        with mock.patch.object(client_module, "write_frame", fake_write):
            tasks = [
                asyncio.create_task(client._rpc("instance.dispatch", {"i": i}))
                for i in range(6)
            ]
            await asyncio.wait_for(both_inside.wait(), timeout=2.0)
            await asyncio.sleep(0.01)
            self.assertEqual(peak, 2)
            await asyncio.wait_for(
                client._handle_invoke_tool(
                    99, {"call_id": "c1", "tool_name": "call_nested", "args": {}}
                ),
                timeout=2.0,
            )
            self.assertEqual(nested_replies, [{"nested": True}])
            gate.set()
            results = await asyncio.wait_for(asyncio.gather(*tasks), timeout=2.0)
        self.assertEqual(len(results), 6)
        self.assertEqual(peak, 2)

    async def test_150_concurrent_runs_with_async_tool_succeed_without_overload(
        self,
    ) -> None:
        count = 150
        tool_calls = 0

        @tool
        async def ping(n: int) -> dict:
            """Echo a ping number asynchronously.

            Args:
                n: Ping index.
            """
            nonlocal tool_calls
            tool_calls += 1
            await asyncio.sleep(0)
            return {"pong": n}

        replies: list[str | list[tuple[str, dict[str, int]]]] = []
        for i in range(count):
            replies.append([("ping", {"n": i})])
            replies.append("done")

        async with Agent(
            model="scripted/m",
            tools=[ping],
            provider=ProviderSpec.scripted("scripted", replies),
            borrild_bin=BORRILD_BIN,
        ) as agent:
            self.assertIsNotNone(agent.client.max_inflight_requests)
            results = await asyncio.gather(
                *(agent.session(f"u{i}").run("go") for i in range(count))
            )

        self.assertEqual(len(results), count)
        self.assertTrue(all(r.text == "done" for r in results))
        self.assertEqual(tool_calls, count)
