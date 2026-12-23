from __future__ import annotations

import os
import signal
import tempfile
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN

from borril import Agent, ProviderSpec, Recovery, ToolContext, tool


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
