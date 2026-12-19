from __future__ import annotations

import asyncio
import json
import unittest

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply

from borril import (
    TOOL_DETAIL_TYPES,
    Agent,
    CallUsage,
    Compaction,
    ContentPart,
    ProviderSpec,
    Retrying,
    ToolArgsDelta,
    ToolCall,
    ToolContext,
    ToolProgress,
    ToolResult,
    parse_wire_event,
    tool,
)

DIFF = {"type": "diff", "path": "a.rs", "diff": "-DETAILS_MARKER\n+new\n"}


@tool
def edit(path: str) -> ToolResult:
    """Edit a file.

    Args:
        path: File to edit.
    """
    return ToolResult(content=f"edited {path}", details=DIFF)


def streamed_tool_use(call_id: str, name: str, chunks: list[str]) -> str:
    deltas = "".join(
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{json.dumps(chunk)}}}}}\n\n'
        for chunk in chunks
    )
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":20}}}\n\n'
        "event: content_block_start\n"
        f'data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{call_id}","name":"{name}","input":{{}}}}}}\n\n'
        f"{deltas}"
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


class TestClientEventsOverTheWire(unittest.IsolatedAsyncioTestCase):
    async def test_args_stream_details_arrive_and_usage_reports_context(self) -> None:
        mock = MockSseServer(
            [
                streamed_tool_use("c1", "edit", ['{"path": ', '"a.rs"}']),
                text_reply("Done."),
            ]
        )
        await mock.start()
        try:
            async with Agent(
                name="coder",
                model="anthropic_mock/claude-sonnet-5-5",
                tools=[edit],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("u1")
                events = [ev async for ev in session.stream("Edit a.rs")]
                history = await session.history()
        finally:
            await mock.stop()

        deltas = [ev for ev in events if isinstance(ev, ToolArgsDelta)]
        self.assertEqual("".join(d.delta for d in deltas), '{"path": "a.rs"}')
        self.assertTrue(all(d.call_id == "c1" and d.name == "edit" for d in deltas))
        call_pos = next(i for i, ev in enumerate(events) if isinstance(ev, ToolCall))
        self.assertLess(events.index(deltas[-1]), call_pos)

        result = next(ev for ev in events if isinstance(ev, ToolResult))
        self.assertEqual(result.details, DIFF)
        self.assertIn(result.details["type"], TOOL_DETAIL_TYPES)

        usage = [ev for ev in events if isinstance(ev, CallUsage)]
        self.assertEqual(len(usage), 2, [type(ev).__name__ for ev in events])
        self.assertEqual(usage[0].provider, "anthropic_mock")
        self.assertEqual(usage[0].usage.input_tokens, 20)
        self.assertEqual(usage[0].context["tokens"], 25)
        self.assertGreater(usage[0].context["context_window"], 0)
        self.assertIn("spent_microdollars", usage[0].turn_spend)

        stored = [
            e
            for e in history.entries
            if e["kind"].get("ToolResult", {}).get("call_id") == "c1"
        ]
        self.assertEqual(stored[0]["metadata"]["tool_details"], DIFF)
        self.assertNotIn("DETAILS_MARKER", json.dumps(mock.seen_bodies))

    async def test_heartbeat_text_from_a_host_tool_is_tool_progress(self) -> None:
        @tool
        async def build(ctx: ToolContext, target: str) -> str:
            """Build a target.

            Args:
                target: What to build.
            """
            await ctx.heartbeat("compiling 3 of 7")
            await asyncio.sleep(0.05)
            return f"built {target}"

        mock = MockSseServer(
            [
                streamed_tool_use("c1", "build", ['{"target": "app"}']),
                text_reply("Built."),
            ]
        )
        await mock.start()
        try:
            async with Agent(
                name="builder",
                model="anthropic_mock/claude-sonnet-5-5",
                tools=[build],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                events = [ev async for ev in agent.session("u1").stream("Build it")]
        finally:
            await mock.stop()

        progress = [ev for ev in events if isinstance(ev, ToolProgress)]
        self.assertEqual(
            [(p.call_id, p.name, p.message) for p in progress],
            [("c1", "build", "compiling 3 of 7")],
        )

    async def test_python_host_tools_return_multimodal_attachments_to_provider(
        self,
    ) -> None:
        @tool
        def render_report() -> ToolResult:
            """Render a screenshot and PDF report."""
            return ToolResult(
                content={"status": "rendered"},
                attachments=[
                    ContentPart.image_bytes(b"\x89PNG\r\n\x1a\n", "image/png"),
                    ContentPart.document_bytes(
                        b"%PDF-1.7", "application/pdf", filename="report.pdf"
                    ),
                ],
            )

        @tool
        def capture_frame() -> ContentPart:
            """Capture one image frame directly."""
            return ContentPart.image_bytes(b"\x89PNG\r\n\x1a\n", "image/png")

        mock = MockSseServer(
            [
                streamed_tool_use("c_rep", "render_report", ["{}"]),
                streamed_tool_use("c_frm", "capture_frame", ["{}"]),
                text_reply("Looks good."),
            ]
        )
        await mock.start()
        try:
            async with Agent(
                name="media_agent",
                model="anthropic_mock/claude-sonnet-5-5",
                tools=[render_report, capture_frame],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("u1")
                reply = await session.run("Inspect the report and frame.")
        finally:
            await mock.stop()

        self.assertEqual(reply.text, "Looks good.")
        second_body = mock.seen_bodies[1]
        tool_result_1 = second_body["messages"][-1]["content"][0]
        self.assertEqual(tool_result_1["type"], "tool_result")
        kinds_1 = [b["type"] for b in tool_result_1["content"]]
        self.assertEqual(kinds_1, ["text", "image", "document"])

        third_body = mock.seen_bodies[2]
        tool_result_2 = third_body["messages"][-1]["content"][0]
        self.assertEqual(tool_result_2["type"], "tool_result")
        kinds_2 = [b["type"] for b in tool_result_2["content"]]
        self.assertEqual(kinds_2, ["text", "image"])


class TestParseNewEvents(unittest.TestCase):
    def test_progress_compaction_and_retry_notifications_parse(self) -> None:
        progress = parse_wire_event(
            "tool.progress",
            "a:u",
            "t1",
            {"call_id": "c", "tool_name": "bash", "message": "50%", "data": None},
        )
        self.assertEqual(
            progress,
            ToolProgress(
                name="bash", call_id="c", message="50%", turn_id="t1", instance_id="a:u"
            ),
        )
        failed = parse_wire_event(
            "compaction.failed", "a:u", "", {"reason": "manual", "detail": "no model"}
        )
        self.assertIsInstance(failed, Compaction)
        self.assertEqual(
            (failed.phase, failed.reason, failed.detail),
            ("failed", "manual", "no model"),
        )
        finished = parse_wire_event(
            "compaction.finished",
            "a:u",
            "t1",
            {"reason": "threshold", "degraded": True, "summary_chars": 40},
        )
        self.assertEqual(
            (finished.phase, finished.degraded, finished.summary_chars),
            ("finished", True, 40),
        )
        retry = parse_wire_event(
            "turn.retrying",
            "a:u",
            "t1",
            {"attempt": 2, "delay_ms": 500, "reason": "rate limited"},
        )
        self.assertEqual(
            retry,
            Retrying(
                attempt=2,
                reason="rate limited",
                delay_ms=500,
                turn_id="t1",
                instance_id="a:u",
            ),
        )

    def test_tool_results_carry_details_to_the_wire_only_when_set(self) -> None:
        self.assertNotIn("details", ToolResult(content="x").to_wire())
        self.assertEqual(
            ToolResult(content="x", details=DIFF).to_wire()["details"], DIFF
        )

    def test_content_part_multimedia_factories_and_tool_result_attachments(
        self,
    ) -> None:
        img = ContentPart.image_bytes(b"\x89PNG\r\n\x1a\n", "image/png")
        doc = ContentPart.document_bytes(
            b"%PDF-1.7", "application/pdf", filename="spec.pdf"
        )
        aud = ContentPart.audio_bytes(b"RIFF", "audio/wav")
        self.assertEqual(img.to_wire()["type"], "image")
        self.assertEqual(doc.to_wire()["type"], "document")
        self.assertEqual(doc.to_wire()["filename"], "spec.pdf")
        self.assertEqual(aud.to_wire()["type"], "audio")
        self.assertEqual(aud.to_wire()["media_type"], "audio/wav")

        self.assertNotIn("attachments", ToolResult(content="x").to_wire())
        wired = ToolResult(content={"ok": True}, attachments=[img, doc, aud]).to_wire()
        self.assertEqual(len(wired["attachments"]), 3)
        self.assertEqual(wired["attachments"][0]["type"], "image")
        self.assertEqual(wired["attachments"][1]["type"], "document")
        self.assertEqual(wired["attachments"][2]["type"], "audio")


if __name__ == "__main__":
    unittest.main()
