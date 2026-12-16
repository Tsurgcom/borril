from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_plugins import mock_provider, tool_results
from test_tools_and_skills import text_reply, tool_use

from borril import Agent

MODEL = "anthropic_mock/claude-sonnet-4-5"


def result_json(body: dict, call_id: str) -> dict:
    content: Any = tool_results(body)[call_id]
    if isinstance(content, list):
        content = "".join(block.get("text", "") for block in content)
    if content.startswith("<untrusted_data "):
        content = content[
            content.index(">\n") + 2 : content.rindex("\n</untrusted_data>")
        ]
    return json.loads(content)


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
                read = result_json(mock_llm.seen_bodies[-1], "toolu_r")
                self.assertEqual(read["content"], "     1\tfrom the project\n")
            finally:
                await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
