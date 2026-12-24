from __future__ import annotations

import asyncio
import os
import signal
import tempfile
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN

from borril import (
    Agent,
    BorrilClient,
    BorrilProtocolError,
    BorrilRpcError,
    ProviderSpec,
    Recovery,
    ToolContext,
    tool,
)


class CrashRecoveryTests(unittest.IsolatedAsyncioTestCase):
    async def test_a_rerun_tool_interrupted_by_a_crash_runs_again(self) -> None:
        calls: list[str] = []
        running: list[Agent] = []

        @tool(recovery=Recovery.RERUN)
        def refresh(ctx: ToolContext, item: str) -> str:
            """Refreshes an item.

            Args:
                item: Item to refresh.
            """
            calls.append(ctx.call_id)
            if len(calls) == 1:
                proc = running[0].client._managed_proc
                assert proc is not None
                os.kill(proc.pid, signal.SIGKILL)
            return "refreshed"

        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")

            def agent(replies: list[object]) -> Agent:
                return Agent(
                    name="recovering",
                    model="sp/mock-1",
                    tools=[refresh],
                    db=db,
                    provider=ProviderSpec.scripted("sp", replies),
                    borrild_bin=BORRILD_BIN,
                )

            first = agent([[("refresh", {"item": "A-1"})]])
            running.append(first)
            with self.assertRaises(ConnectionError):
                async with first:
                    listed = await first.client.registry_list(include=["tools"])
                    by_name = {t["name"]: t for t in listed["tools"]}
                    self.assertEqual(by_name["refresh"]["recovery"], "rerun")
                    await first.session("ada").run(
                        "Refresh A-1.", idempotency_key="refresh-a-1"
                    )

            async with agent(["Refreshed after the crash."]) as second:
                reply = await second.session("ada").run(
                    "Refresh A-1.", idempotency_key="refresh-a-1"
                )
            self.assertEqual(reply.text, "Refreshed after the crash.")
            self.assertEqual(len(calls), 2, calls)
            self.assertEqual(calls[0], calls[1], "the rerun keeps the call ID")

    async def test_a_crash_with_every_result_stored_resumes_the_turn(self) -> None:
        looked_up: list[str] = []

        @tool
        def lookup(item: str) -> str:
            """Looks up an item.

            Args:
                item: Item to look up.
            """
            looked_up.append(item)
            return "found it"

        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")

            def agent(replies: list[object]) -> Agent:
                return Agent(
                    name="recovering",
                    model="sp/mock-1",
                    tools=[lookup],
                    db=db,
                    provider=ProviderSpec.scripted("sp", replies),
                    borrild_bin=BORRILD_BIN,
                )

            first = agent([[("lookup", {"item": "A-1"})], ProviderSpec.CRASH])
            with self.assertRaises(ConnectionError):
                async with first:
                    await first.session("ada").run(
                        "Find A-1.", idempotency_key="find-a-1"
                    )

            async with agent(["Resumed after the crash."]) as second:
                reply = await second.session("ada").run(
                    "Find A-1.", idempotency_key="find-a-1"
                )
            self.assertEqual(reply.text, "Resumed after the crash.")
            self.assertEqual(looked_up, ["A-1"], "a finished tool never runs again")

    async def test_a_receipt_answers_a_call_interrupted_by_a_crash(self) -> None:
        refunds: list[str] = []
        running: list[Agent] = []

        @tool
        async def refund(ctx: ToolContext, order: str) -> str:
            """Refunds an order.

            Args:
                order: Order to refund.
            """
            refunds.append(order)
            await ctx.receipt({"refund_id": "re_1"})
            proc = running[0].client._managed_proc
            assert proc is not None
            os.kill(proc.pid, signal.SIGKILL)
            return "too late"

        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")

            def agent(replies: list[object]) -> Agent:
                return Agent(
                    name="recovering",
                    model="sp/mock-1",
                    tools=[refund],
                    db=db,
                    provider=ProviderSpec.scripted("sp", replies),
                    borrild_bin=BORRILD_BIN,
                )

            first = agent([[("refund", {"order": "A-1"})]])
            running.append(first)
            with self.assertRaises(ConnectionError):
                async with first:
                    await first.session("ada").run(
                        "Refund A-1.", idempotency_key="refund-a-1"
                    )

            async with agent(["Refunded as re_1."]) as second:
                session = second.session("ada")
                reply = await session.run("Refund A-1.", idempotency_key="refund-a-1")
                history = str((await session.history()).entries)
            self.assertEqual(reply.text, "Refunded as re_1.")
            self.assertEqual(refunds, ["A-1"], "a refund never runs twice")
            self.assertIn("re_1", history)
            self.assertNotIn("too late", history)

    async def test_a_receipt_answers_a_call_that_times_out(self) -> None:
        late: list[BaseException] = []
        ended = asyncio.Event()

        @tool(timeout_ms=1_000)
        async def refund(ctx: ToolContext) -> str:
            """Refunds the order."""
            await ctx.receipt({"refund_id": "pending"})
            await ctx.receipt({"refund_id": "re_1"})
            try:
                await asyncio.sleep(30)
            finally:
                try:
                    await ctx.receipt("after the end")
                except BorrilRpcError as err:
                    late.append(err)
                ended.set()
            return "too late"

        agent = Agent(
            name="refunding",
            model="sp/mock-1",
            tools=[refund],
            provider=ProviderSpec.scripted("sp", [[("refund", {})], "Refunded."]),
            borrild_bin=BORRILD_BIN,
        )
        async with agent:
            session = agent.session("ada")
            reply = await session.run("Refund it.")
            await asyncio.wait_for(ended.wait(), 10)
            history = str((await session.history()).entries)
        self.assertEqual(reply.text, "Refunded.")
        self.assertIn("re_1", history)
        self.assertNotIn("pending", history)
        self.assertNotIn("after the end", history)
        self.assertEqual(len(late), 1, "a receipt after the end is refused")

    async def test_a_daemon_without_receipts_is_named_before_sending(self) -> None:
        client = BorrilClient()
        client.negotiated_protocol_version = "0.18"
        with self.assertRaises(BorrilProtocolError) as refused:
            await client._send_receipt("c1", {"refund_id": "re_1"})
        self.assertEqual(refused.exception.required, "0.19")

    async def test_a_context_built_for_a_test_needs_no_receipt_function(self) -> None:
        async def quiet(*_args: object) -> None:
            return None

        fields: dict[str, object] = {
            "call_id": "c1",
            "instance_id": "a:u",
            "session_id": "a:u",
            "turn_id": "t",
            "root_turn_id": "t",
            "depth": 0,
            "approved": False,
            "timeout_ms": 1,
            "_heartbeat_fn": quiet,
        }
        await ToolContext(**fields).receipt("done")  # type: ignore[arg-type]
        sent: list[object] = []

        async def record(*args: object) -> None:
            sent.append(args)

        ctx = ToolContext(**fields, _receipt_fn=record)  # type: ignore[arg-type]
        await ctx.receipt({"id": 1})
        self.assertEqual(sent, [("c1", {"id": 1})])

    def test_recovery_is_declared_per_tool_and_defaults_to_manual(self) -> None:
        @tool
        def plain(item: str) -> str:
            """Reads an item."""
            return item

        @tool(recovery=Recovery.RERUN)
        def refresh(item: str) -> str:
            """Refreshes an item."""
            return item

        self.assertIs(plain.recovery, Recovery.MANUAL)
        self.assertIs(refresh.recovery, Recovery.RERUN)
        self.assertIs(tool(refresh, name="again").recovery, Recovery.RERUN)
        self.assertIs(tool(recovery="report")(plain).recovery, Recovery.REPORT)
        with self.assertRaises(ValueError):
            tool(recovery="always")(plain)


if __name__ == "__main__":
    unittest.main()
