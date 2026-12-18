from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_plugins import mock_provider, tool_results
from test_tools_and_skills import text_reply, tool_use

from borril import Agent, PermissionMode

MODEL = "anthropic_mock/claude-sonnet-4-5"


def result_text(body: dict, call_id: str) -> str:
    content: Any = tool_results(body)[call_id]
    if isinstance(content, list):
        content = "".join(block.get("text", "") for block in content)
    if content.startswith("<untrusted_data "):
        content = content[
            content.index(">\n") + 2 : content.rindex("\n</untrusted_data>")
        ]
    return str(content)


class TestCodingPlugin(unittest.IsolatedAsyncioTestCase):
    async def test_the_daemon_offers_coding_tools_on_the_root_it_was_given(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as project:
            (Path(project) / "notes.txt").write_text("from the project\n")
            mock_llm = MockSseServer(
                [
                    tool_use("toolu_r", "read", {"path": "notes.txt"}),
                    text_reply("ok"),
                ]
            )
            await mock_llm.start()
            try:
                async with Agent(
                    model=MODEL,
                    plugins=["coding"],
                    provider=mock_provider(mock_llm),
                    borrild_bin=BORRILD_BIN,
                    daemon_args=["--coding-root", project, "--no-sandbox"],
                ) as agent:
                    await agent.run("Read the notes.")
                read = result_text(mock_llm.seen_bodies[-1], "toolu_r")
                self.assertEqual(
                    read, "path: notes.txt (lines 1-1 of 1)\n1\tfrom the project"
                )
            finally:
                await mock_llm.stop()

    async def test_restore_files_follows_undo_with_a_dry_run_first(self) -> None:
        with (
            tempfile.TemporaryDirectory() as project,
            tempfile.TemporaryDirectory() as store,
        ):
            notes = Path(project) / "notes.txt"
            notes.write_text("before\n")
            mock_llm = MockSseServer(
                [
                    tool_use(
                        "toolu_w",
                        "write",
                        {"path": "notes.txt", "content": "after\n"},
                    ),
                    text_reply("ok"),
                ]
            )
            await mock_llm.start()
            try:
                async with Agent(
                    model=MODEL,
                    plugins=["coding"],
                    provider=mock_provider(mock_llm),
                    permission_mode=PermissionMode.ALLOW_ALL,
                    borrild_bin=BORRILD_BIN,
                    daemon_args=[
                        "--coding-root",
                        project,
                        "--coding-checkpoints",
                        store,
                        "--no-sandbox",
                    ],
                ) as agent:
                    await agent.run("Change the notes.")
                    session = agent.session()
                    self.assertEqual(notes.read_text(), "after\n")
                    listed = await session.checkpoints()
                    self.assertEqual(listed[0]["changed"], ["notes.txt"])
                    report = await session.undo()
                    plan = await session.restore_files(dry_run=True)
                    self.assertEqual(
                        plan["target"],
                        {"turn_id": report["turn_ids"][0], "side": "before"},
                    )
                    self.assertEqual(
                        plan["changes"], [{"path": "notes.txt", "kind": "modify"}]
                    )
                    self.assertEqual(plan["conflicts"], [])
                    self.assertFalse(plan["applied"])
                    self.assertEqual(notes.read_text(), "after\n")
                    done = await session.restore_files()
                    self.assertTrue(done["applied"])
                    self.assertEqual(notes.read_text(), "before\n")
            finally:
                await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
