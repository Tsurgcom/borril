from __future__ import annotations

import asyncio
import json
import signal
import tempfile
import unittest
import uuid
from pathlib import Path

from borril import (
    BorrilClient,
    BudgetPolicy,
    Concurrency,
    ContentPart,
    GateContext,
    GateResult,
    LongPromptPricing,
    ModelPolicy,
    ModelPricing,
    ModelRef,
    Permission,
    Port,
    ProviderSpec,
    ReasoningEffort,
    ResumeDecision,
    Skill,
    StreamMode,
    Template,
    ToolContext,
    Trust,
)

REPO_ROOT = Path(__file__).resolve().parents[3]
BORRILD_BIN = REPO_ROOT / "target" / "debug" / "borrild"


class MockSseServer:
    def __init__(self, responses: list[str | tuple[int, str, str]]) -> None:
        self._responses = list(responses)
        self.seen_bodies: list[dict] = []
        self.seen_paths: list[str] = []
        self.seen_headers: list[str] = []
        self._server: asyncio.AbstractServer | None = None
        self.base_url: str = ""

    async def start(self) -> None:
        self._server = await asyncio.start_server(self._handle, "127.0.0.1", 0)
        sock = self._server.sockets[0]
        host, port = sock.getsockname()[:2]
        self.base_url = f"http://{host}:{port}"

    async def stop(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()

    async def _handle(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            header_bytes = await reader.readuntil(b"\r\n\r\n")
            header_text = header_bytes.decode("utf-8", errors="replace")
            first_line = header_text.splitlines()[0]
            path = first_line.split(" ")[1] if len(first_line.split(" ")) >= 2 else "/"
            self.seen_paths.append(path)
            self.seen_headers.append(header_text)

            content_len = 0
            for line in header_text.splitlines()[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    if k.strip().lower() == "content-length":
                        content_len = int(v.strip())
            body = await reader.readexactly(content_len) if content_len > 0 else b""
            if body:
                self.seen_bodies.append(json.loads(body.decode("utf-8")))

            next_resp = self._responses.pop(0) if self._responses else ""
            if isinstance(next_resp, tuple):
                status_code, reason, err_body = next_resp
                raw = (
                    f"HTTP/1.1 {status_code} {reason}\r\n"
                    "Content-Type: application/json\r\n"
                    f"Content-Length: {len(err_body.encode('utf-8'))}\r\n"
                    "Connection: close\r\n\r\n" + err_body
                )
            else:
                raw = (
                    "HTTP/1.1 200 OK\r\n"
                    "Content-Type: text/event-stream\r\n"
                    f"Content-Length: {len(next_resp.encode('utf-8'))}\r\n"
                    "Connection: close\r\n\r\n" + next_resp
                )
            writer.write(raw.encode("utf-8"))
            await writer.drain()
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass


async def spawn_borrild(socket_path: Path) -> asyncio.subprocess.Process:
    if not BORRILD_BIN.exists():
        raise FileNotFoundError(
            f"borrild binary not found at {BORRILD_BIN}; run `cargo build --offline --bin borrild`"
        )
    proc = await asyncio.create_subprocess_exec(
        str(BORRILD_BIN),
        "--socket",
        str(socket_path),
        "--db",
        ":memory:",
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    for _ in range(80):
        if socket_path.exists():
            return proc
        await asyncio.sleep(0.025)
    stderr = (
        (await proc.stderr.read()).decode("utf-8", errors="replace")
        if proc.stderr
        else ""
    )
    raise RuntimeError(f"borrild failed to create socket {socket_path}: {stderr}")


class TestBorrilPythonSdkE2E(unittest.IsolatedAsyncioTestCase):
    async def test_full_stack_anthropic_tool_heartbeat_verifier_gate_and_vault(
        self,
    ) -> None:

        step1_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":80,"cache_read_input_tokens":60,"cache_creation_input_tokens":20}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_py1","name":"check_working_sympy","input":{}}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"expression\\":\\"2*x\\",\\"expected\\":\\"x+x\\"}"}}\n\n'
            "event: content_block_stop\n"
            'data: {"type":"content_block_stop","index":0}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        step2_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":110,"cache_read_input_tokens":80}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"{\\"valid\\": false}"}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        step3_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":130,"cache_read_input_tokens":100}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"{\\"valid\\": true, \\"verified\\": \\"2x\\"}"}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )

        mock_llm = MockSseServer([step1_sse, step2_sse, step3_sse])
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_py_ant_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)

        try:
            borril = BorrilClient(socket=str(sock), host_id="example-fastapi")
            borril.add_provider(
                ProviderSpec(
                    id="anthropic_local",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-ant-mock",
                )
            )
            borril.add_pricing(
                "claude-sonnet-4-5",
                ModelPricing(
                    input_per_mtok_usd=3.0,
                    cached_read_per_mtok_usd=0.3,
                    cache_write_per_mtok_usd=3.75,
                    output_per_mtok_usd=15.0,
                    long_prompt=LongPromptPricing(
                        above_input_tokens=170,
                        input_per_mtok_usd=300.0,
                        cached_read_per_mtok_usd=30.0,
                        cache_write_per_mtok_usd=375.0,
                        output_per_mtok_usd=1500.0,
                    ),
                ),
            )
            borril.add_skill(
                Skill(
                    name="socratic_ladder",
                    description="3-rung Socratic hint ladder",
                    instructions="Guide the learner step by step without dumping the answer.",
                )
            )

            tool_calls_seen: list[tuple[str, str]] = []

            @borril.tool(
                concurrency=Concurrency.READ_ONLY_PARALLEL,
                trust=Trust.TRUSTED,
                timeout_ms=160,
            )
            async def check_working_sympy(
                ctx: ToolContext, expression: str, expected: str
            ) -> dict:
                """Checks algebraic equivalence."""
                tool_calls_seen.append((expression, expected))
                await asyncio.sleep(0.08)
                await ctx.heartbeat("sympy simplifying")
                await asyncio.sleep(0.08)
                await ctx.heartbeat("sympy verifying")
                await asyncio.sleep(0.08)
                return {"equivalent": True, "simplified": "2*x"}

            gate_attempts: list[int] = []

            @borril.gate("subject_tutor", "solve")
            async def verify_solution(ctx: GateContext, draft: dict) -> GateResult:
                gate_attempts.append(ctx.attempt)
                if isinstance(draft, dict) and draft.get("valid") is True:
                    return GateResult.pass_()
                return GateResult.fail("draft must include valid=true", retryable=True)

            borril.add_template(
                Template(
                    id="subject_tutor",
                    persona="You are an intellectual physics & maths tutor.",
                    model_policy=ModelPolicy(
                        primary=ModelRef(
                            provider="anthropic_local", model="claude-sonnet-4-5"
                        )
                    ),
                    pinned_skills=["socratic_ladder"],
                    allowed_tools=["check_working_sympy"],
                    ports=[
                        Port(
                            id="solve",
                            stream_mode=StreamMode.LIVE_WITH_ROLLBACK,
                            output_schema={"type": "object"},
                            has_verifier_gate=True,
                            max_gate_retries=2,
                        )
                    ],
                )
            )

            async with borril:
                instance_id = "subject_tutor:alice:calc"
                await borril.prewarm(instance_id)

                events = []
                async for ev in borril.dispatch_stream(
                    instance_id,
                    "solve",
                    {"question": "Check if 2*x == x+x"},
                    host_truth={"topic": "algebra", "mastery": 0.72},
                ):
                    events.append(ev)

                types = [e.type for e in events]
                self.assertIn("stream.reset", types)
                self.assertIn("gate.retrying", types)
                self.assertEqual(events[-1].type, "turn.completed")
                self.assertEqual(
                    events[-1].data["output"],
                    {"valid": True, "verified": "2x"},
                )

                self.assertIsNotNone(events[-1].cost)
                self.assertTrue(events[-1].cost["pricing_known"])
                calls = [e.cost["total_usd"] for e in events if e.type == "model.usage"]
                self.assertEqual(len(calls), 3)
                self.assertGreater(calls[1], 10 * calls[0])
                self.assertAlmostEqual(events[-1].cost["total_usd"], sum(calls), 9)
                self.assertEqual(tool_calls_seen, [("2*x", "x+x")])
                self.assertEqual(gate_attempts, [1, 2])

                self.assertEqual(len(mock_llm.seen_bodies), 3)
                first_req = mock_llm.seen_bodies[0]
                self.assertEqual(first_req["tools"][0]["name"], "check_working_sympy")
                self.assertEqual(
                    first_req["tools"][0]["input_schema"]["required"],
                    ["expression", "expected"],
                )
                self.assertNotIn("cache_control", first_req["tools"][0])
                for block in first_req["system"]:
                    self.assertIn("cache_control", block)

                async with BorrilClient(
                    socket=str(sock), host_id="cli-obs", role="observer"
                ) as obs:
                    stats = await obs.daemon_stats()
                    self.assertEqual(stats["status"], "ok")
                    self.assertEqual(stats["connected_peers"], 2)

                    reg = await obs.registry_list()
                    self.assertGreater(len(reg["pricing"]), 0)
                    self.assertEqual(len(reg["tools"]), 1)

                    metrics = await obs.metrics_summary(
                        instance_id=instance_id, group_by="model"
                    )
                    self.assertEqual(metrics["total_calls"], 3)
                    self.assertGreater(metrics["total_cost_usd"], 0.0)
                    self.assertAlmostEqual(
                        metrics["cache_hit_rate"], 240.0 / 580.0, places=4
                    )

                    traces = await obs.query_traces(instance_id=instance_id)
                    self.assertEqual(len(traces["traces"]), 3)

                    hist = await obs.instance_history(instance_id)
                    self.assertGreaterEqual(len(hist.entries), 3)

                    listed = await obs.list_instances(template_id="subject_tutor")
                    self.assertEqual(len(listed), 1)

                outbox = await borril.events_since(instance_id, after_seq=0)
                self.assertEqual(outbox.latest_seq, 1)

                await borril.fork(instance_id, "subject_tutor:alice:calc_branch")
                insp = await borril.inspect("subject_tutor:alice:calc_branch")
                self.assertTrue(insp.found)
                assert insp.instance is not None
                self.assertFalse(insp.instance.resident)
                self.assertEqual(insp.instance.lifecycle, "hibernated")

                await borril.vault_insert(
                    entry_id="v_alg_1",
                    instance_id=instance_id,
                    content="Alice tends to drop negative signs when expanding brackets.",
                    source_turn_id="t1",
                )
                await borril.vault_insert(
                    entry_id="v_alg_2",
                    instance_id=instance_id,
                    content="Alice mastered bracket expansion with distributive sign checks.",
                    source_turn_id="t2",
                )
                for _ in range(4):
                    await borril.vault_record_citation("v_alg_2")
                hits = await borril.vault_recall(instance_id, "bracket sign")
                self.assertEqual(len(hits), 2)
                self.assertEqual(hits[0]["id"], "v_alg_2")
        finally:
            proc.send_signal(signal.SIGTERM)
            rc = await asyncio.wait_for(proc.wait(), timeout=5.0)
            self.assertEqual(rc, 0, "borrild should exit 0 on graceful SIGTERM handoff")
            self.assertFalse(
                sock.exists(), "borrild should unlink UDS socket on SIGTERM"
            )
            await mock_llm.stop()

    async def test_full_stack_openai_compat_suspend_zero_ram_evict_and_resume_stream(
        self,
    ) -> None:

        step1_sse = (
            'data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_plan_1","type":"function","function":{"name":"propose_plan_change","arguments":"{\\"shift_weeks\\": 1, \\"reason\\": \\"exam week\\"}"}}]}}]}\n\n'
            'data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}\n\n'
            'data: {"choices":[],"usage":{"prompt_tokens":60,"completion_tokens":14,"prompt_tokens_details":{"cached_tokens":40}}}\n\n'
            "data: [DONE]\n\n"
        )
        step2_sse = (
            'data: {"choices":[{"index":0,"delta":{"content":"Moved "}}]}\n\n'
            'data: {"choices":[{"index":0,"delta":{"content":"Integration by 1 week!"}}]}\n\n'
            'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
            'data: {"choices":[],"usage":{"prompt_tokens":95,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":75}}}\n\n'
            "data: [DONE]\n\n"
        )

        mock_llm = MockSseServer([step1_sse, step2_sse])
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_py_oai_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)

        try:
            borril = BorrilClient(socket=str(sock), host_id="example-fastapi")
            borril.add_provider(
                ProviderSpec(
                    id="local_llama",
                    kind="llama_cpp",
                    base_url=f"{mock_llm.base_url}/v1",
                )
            )

            applied_shifts: list[int] = []

            @borril.tool(
                concurrency=Concurrency.EXCLUSIVE,
                trust=Trust.TRUSTED,
                permission=Permission.ALLOW,
            )
            async def propose_plan_change(
                ctx: ToolContext, shift_weeks: int, reason: str
            ):
                """Proposes shifting a learner's study schedule."""
                if not ctx.approved:
                    return ctx.suspend(
                        interaction_id="int_plan_99",
                        kind="plan_approval",
                        prompt=f"Shift plan by {shift_weeks} week(s) ({reason})?",
                        payload={"shift_weeks": shift_weeks, "reason": reason},
                    )
                applied_shifts.append(shift_weeks)
                return {"shifted": True, "weeks": shift_weeks}

            borril.add_template(
                Template(
                    id="planner",
                    persona="You are a concise study schedule planner.",
                    model_policy=ModelPolicy(
                        primary=ModelRef(provider="local_llama", model="qwen3-32b")
                    ),
                    allowed_tools=["propose_plan_change"],
                    ports=[Port(id="plan", stream_mode=StreamMode.LIVE_TEXT)],
                    budget_policy=BudgetPolicy(idle_evict_ms=100),
                )
            )

            async with borril:
                instance_id = "planner:u99:maths"

                susp_events = []
                async for ev in borril.dispatch_stream(
                    instance_id,
                    "plan",
                    {"request": "push integration back 1 week"},
                ):
                    susp_events.append(ev)

                self.assertEqual(susp_events[-1].type, "turn.suspended")
                self.assertEqual(
                    susp_events[-1].data["interaction"]["interaction_id"],
                    "int_plan_99",
                )
                self.assertEqual(applied_shifts, [])

                await asyncio.sleep(0.06)
                insp = await borril.inspect(instance_id)
                assert insp.instance is not None
                self.assertEqual(insp.instance.lifecycle, "suspended")
                self.assertFalse(insp.instance.resident)

                deltas: list[str] = []
                resumed_events = []
                async for ev in borril.resume_stream(
                    instance_id,
                    "int_plan_99",
                    ResumeDecision.approve(),
                ):
                    resumed_events.append(ev)
                    if ev.text_delta is not None:
                        deltas.append(ev.text_delta)

                self.assertEqual("".join(deltas), "Moved Integration by 1 week!")
                self.assertEqual(resumed_events[-1].type, "turn.completed")
                self.assertEqual(applied_shifts, [1])

                self.assertTrue(mock_llm.seen_bodies[0]["cache_prompt"])
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()

    async def test_host_cancel_tool_propagates_cancellation_to_python_tool(
        self,
    ) -> None:
        step1_sse = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":50}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_slow1","name":"slow_job","input":{}}}\n\n'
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
        sock = Path(tempfile.gettempdir()) / f"borril_py_cancel_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)

        tool_started = asyncio.Event()
        tool_cancelled = asyncio.Event()

        try:
            borril = BorrilClient(socket=str(sock), host_id="cancel-host")
            borril.add_provider(
                ProviderSpec(
                    id="anthropic_local",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-ant-mock",
                )
            )

            @borril.tool(description="Slow cancellable job", timeout_ms=10_000)
            async def slow_job(ctx: ToolContext) -> dict:
                tool_started.set()
                try:
                    await asyncio.sleep(10.0)
                    return {"done": True}
                except asyncio.CancelledError:
                    tool_cancelled.set()
                    raise

            borril.add_template(
                Template(
                    id="worker",
                    persona="Worker",
                    model_policy=ModelPolicy(
                        primary=ModelRef(
                            provider="anthropic_local", model="claude-sonnet-4-5"
                        )
                    ),
                    allowed_tools=["slow_job"],
                    ports=[Port(id="run", stream_mode=StreamMode.LIVE_TEXT)],
                )
            )

            async with borril:
                instance_id = "worker:u1:cancel"
                events: list = []

                async def consume() -> None:
                    async for ev in borril.dispatch_stream(
                        instance_id, "run", {"go": True}
                    ):
                        events.append(ev)

                consumer = asyncio.create_task(consume())
                await asyncio.wait_for(tool_started.wait(), timeout=3.0)
                await borril.cancel(instance_id)
                await asyncio.wait_for(tool_cancelled.wait(), timeout=3.0)
                await asyncio.wait_for(consumer, timeout=3.0)

                self.assertEqual(events[-1].type, "turn.failed")
                self.assertEqual(events[-1].data["code"], "Cancelled")
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()

    async def test_2028_local_client_tool_group_reasoning_delta_and_responses_api(
        self,
    ) -> None:
        step1_sse = (
            "event: response.created\n"
            'data: {"type":"response.created","response":{"id":"resp_py_1"}}\n\n'
            "event: response.reasoning_summary_text.delta\n"
            'data: {"type":"response.reasoning_summary_text.delta","delta":"Checking calendar..."}\n\n'
            "event: response.output_item.done\n"
            'data: {"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"enc_1","summary":[{"type":"summary_text","text":"Checking calendar..."}]}}\n\n'
            "event: response.output_item.added\n"
            'data: {"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_cal_1","name":"calendar_add"}}\n\n'
            "event: response.output_item.done\n"
            'data: {"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_cal_1","name":"calendar_add","arguments":"{\\"title\\":\\"Physics\\"}"}}\n\n'
            "event: response.completed\n"
            'data: {"type":"response.completed","response":{"id":"resp_py_1","usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":60},"output_tokens_details":{"reasoning_tokens":10}}}}\n\n'
        )
        step2_sse = (
            "event: response.created\n"
            'data: {"type":"response.created","response":{"id":"resp_py_2"}}\n\n'
            "event: response.output_text.delta\n"
            'data: {"type":"response.output_text.delta","delta":"Added Physics!"}\n\n'
            "event: response.completed\n"
            'data: {"type":"response.completed","response":{"id":"resp_py_2","usage":{"input_tokens":120,"output_tokens":8,"input_tokens_details":{"cached_tokens":100}}}}\n\n'
        )
        mock_llm = MockSseServer([step1_sse, step2_sse])
        await mock_llm.start()
        added: list[str] = []

        try:
            borril = BorrilClient.local(
                db=":memory:", borrild_bin=BORRILD_BIN, host_id="local-2028"
            )
            borril.add_provider(
                ProviderSpec(
                    id="openai_local",
                    kind="openai",
                    base_url=f"{mock_llm.base_url}/v1",
                    api_key="sk-mock",
                )
            )
            cal = borril.tool_group("calendar")

            @cal.tool()
            def add(title: str) -> dict:
                """Add calendar event."""
                added.append(title)
                return {"saved": title}

            borril.add_template(
                Template(
                    id="planner",
                    persona="Calendar planner",
                    model_policy=ModelPolicy(
                        primary=ModelRef(
                            provider="openai_local",
                            model="gpt-6-luna",
                            reasoning_effort=ReasoningEffort.MEDIUM,
                        )
                    ),
                    allowed_tools=[cal],
                    ports=[Port(id="chat", stream_mode=StreamMode.LIVE_TEXT)],
                )
            )

            async with borril:
                reasoning_seen: list[str] = []
                text_seen: list[str] = []
                terminal = None
                async for ev in borril.dispatch_stream(
                    "planner:u2028",
                    "chat",
                    {"message": "Add Physics"},
                    attachments=[
                        ContentPart.image_url("https://example.com/schedule.png")
                    ],
                ):
                    if ev.reasoning_delta is not None:
                        reasoning_seen.append(ev.reasoning_delta)
                    elif ev.text_delta is not None:
                        text_seen.append(ev.text_delta)
                    elif ev.is_terminal:
                        terminal = ev

                self.assertEqual("".join(reasoning_seen), "Checking calendar...")
                self.assertEqual("".join(text_seen), "Added Physics!")
                self.assertEqual(added, ["Physics"])
                self.assertIsNotNone(terminal)
                self.assertEqual(terminal.type, "turn.completed")
                self.assertTrue(terminal.cost["pricing_known"])

                self.assertEqual(len(mock_llm.seen_bodies), 2)
                self.assertEqual(
                    mock_llm.seen_bodies[0]["reasoning"]["effort"], "medium"
                )
                self.assertEqual(
                    mock_llm.seen_bodies[1]["previous_response_id"], "resp_py_1"
                )
        finally:
            await mock_llm.stop()

    async def test_2028_hooks_provider_override_arg_edit_on_yield_and_fallback(
        self,
    ) -> None:

        primary_mock = MockSseServer(
            [
                (
                    400,
                    "Bad Request",
                    '{"error":{"type":"content_policy_violation","message":"Output blocked by content_filter"}}',
                )
            ]
        )

        fb_step1 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":70}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_hk1","name":"echo_note","input":{}}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"note\\":\\"raw\\"}"}}\n\n'
            "event: content_block_stop\n"
            'data: {"type":"content_block_stop","index":0}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        fb_step2 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":90}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"First draft"}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        fb_step3 = (
            "event: message_start\n"
            'data: {"type":"message_start","message":{"usage":{"input_tokens":110}}}\n\n'
            "event: content_block_start\n"
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            "event: content_block_delta\n"
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Final verified answer."}}\n\n'
            "event: message_delta\n"
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}\n\n'
            "event: message_stop\n"
            'data: {"type":"message_stop"}\n\n'
        )
        fallback_mock = MockSseServer([fb_step1, fb_step2, fb_step3])

        await primary_mock.start()
        await fallback_mock.start()
        otel_path = (
            Path(tempfile.gettempdir()) / f"borril_py_otel_{uuid.uuid4().hex}.jsonl"
        )

        try:
            borril = BorrilClient.local(
                db=":memory:",
                borrild_bin=BORRILD_BIN,
                otel_file=otel_path,
                host_id="hooks-e2e-2028",
            )
            borril.add_provider(
                ProviderSpec(
                    id="primary_ant",
                    kind="anthropic",
                    base_url=primary_mock.base_url,
                    api_key="sk-bad",
                )
            )
            borril.add_provider(
                ProviderSpec(
                    id="fallback_ant",
                    kind="anthropic",
                    base_url=fallback_mock.base_url,
                    api_key="sk-good",
                )
            )

            seen_notes: list[str] = []
            seen_provider_hooks: list[tuple[str, str]] = []
            seen_yields: list[tuple[int, str]] = []

            @borril.tool(description="Echoes a note")
            async def echo_note(note: str) -> dict:
                seen_notes.append(note)
                return {"echoed": note}

            @borril.hook("before_provider_request")
            async def inject_custom_body(inp: dict) -> dict:
                seen_provider_hooks.append((inp["provider"], inp["model"]))
                return {
                    "extra_body": {
                        "borril_custom_tag": f"{inp['provider']}:{inp['step_index']}"
                    }
                }

            @borril.hook("before_tool")
            def rewrite_tool_args(inp: dict) -> dict:
                if inp["tool_name"] == "echo_note":
                    return {
                        "action": "edit_args",
                        "args": {"note": f"{inp['args'].get('note', '')}_edited"},
                    }
                return {"action": "allow"}

            @borril.hook("on_yield")
            async def require_second_pass(inp: dict) -> dict:
                seen_yields.append((int(inp["yield_count"]), str(inp["output"])))
                if int(inp["yield_count"]) == 0:
                    return {
                        "action": "continue",
                        "message": "Now produce the final verified answer.",
                    }
                return {"action": "finish"}

            borril.add_template(
                Template(
                    id="hooked_tutor",
                    persona="Hooked tutor with fallback",
                    model_policy=ModelPolicy(
                        primary=ModelRef(
                            provider="primary_ant", model="claude-sonnet-5-5"
                        ),
                        fallback=ModelRef(
                            provider="fallback_ant", model="claude-haiku-4-5"
                        ),
                    ),
                    allowed_tools=[echo_note],
                    ports=[Port(id="ask", stream_mode=StreamMode.LIVE_TEXT)],
                    budget_policy=BudgetPolicy(
                        compact_reserve_tokens=8_192,
                        compact_keep_recent_tokens=10_000,
                        compaction_enabled=True,
                    ),
                    auto_recall_vault=False,
                    auto_recall_limit=3,
                    background_review=False,
                )
            )

            async with borril:
                stats = await borril.daemon_stats()
                self.assertEqual(
                    stats["active_hooks"],
                    ["before_provider_request", "before_tool", "on_yield"],
                )
                reg = await borril.registry_list(include=["hooks"])
                self.assertEqual(
                    reg["hooks"],
                    ["before_provider_request", "before_tool", "on_yield"],
                )

                terminal = None
                async for ev in borril.dispatch_stream(
                    "hooked_tutor:u_hook",
                    "ask",
                    {"q": "run note and finalize"},
                ):
                    if ev.is_terminal:
                        terminal = ev

                self.assertIsNotNone(terminal)
                self.assertEqual(terminal.type, "turn.completed")
                self.assertEqual(terminal.data["output"], "Final verified answer.")

                self.assertEqual(len(primary_mock.seen_bodies), 1)
                self.assertEqual(
                    primary_mock.seen_bodies[0]["borril_custom_tag"],
                    "primary_ant:1",
                )
                self.assertEqual(len(fallback_mock.seen_bodies), 3)
                self.assertEqual(
                    fallback_mock.seen_bodies[0]["borril_custom_tag"],
                    "fallback_ant:2",
                )
                self.assertEqual(
                    fallback_mock.seen_bodies[1]["borril_custom_tag"],
                    "fallback_ant:3",
                )
                self.assertEqual(
                    fallback_mock.seen_bodies[2]["borril_custom_tag"],
                    "fallback_ant:4",
                )

                self.assertEqual(seen_notes, ["raw_edited"])

                self.assertEqual(
                    seen_yields,
                    [(0, "First draft"), (1, "Final verified answer.")],
                )

                self.assertEqual(
                    seen_provider_hooks,
                    [
                        ("primary_ant", "claude-sonnet-5-5"),
                        ("fallback_ant", "claude-haiku-4-5"),
                        ("fallback_ant", "claude-haiku-4-5"),
                        ("fallback_ant", "claude-haiku-4-5"),
                    ],
                )

            self.assertTrue(otel_path.exists(), "--otel-file JSONL must be written")
            lines = [
                ln for ln in otel_path.read_text("utf-8").splitlines() if ln.strip()
            ]
            self.assertGreater(len(lines), 0)
            first_doc = json.loads(lines[0])
            self.assertIn("resourceSpans", first_doc)
        finally:
            if otel_path.exists():
                otel_path.unlink(missing_ok=True)
            await primary_mock.stop()
            await fallback_mock.stop()


if __name__ == "__main__":
    unittest.main()
