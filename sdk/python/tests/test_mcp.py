from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_plugins import mock_provider, tool_results, tool_uses
from test_tools_and_skills import text_reply

from borril import Agent, BorrilRpcError, McpServer

FIXTURE = (
    Path(__file__).resolve().parents[3]
    / "crates"
    / "borril-runtime"
    / "tests"
    / "fixtures"
    / "mcp_stdio_server.py"
)


def fixture_server(**kwargs) -> McpServer:
    return McpServer(
        "fixture",
        command=sys.executable,
        args=[str(FIXTURE), "normal"],
        tools={"echo": "read"},
        **kwargs,
    )


class TestMcpServerDefinition(unittest.TestCase):
    def test_wire_form_and_validation(self) -> None:
        server = McpServer(
            "docs",
            url="https://mcp.example.com/mcp",
            headers={"Authorization": "Bearer t"},
            tools={"search": "read", "publish": "ask"},
            timeout=2.5,
        )
        self.assertEqual(server.plugin_name, "mcp-docs")
        self.assertEqual(
            server.to_wire(),
            {
                "id": "docs",
                "transport": "http",
                "tools": {"search": "read", "publish": "ask"},
                "trust": "untrusted_external",
                "url": "https://mcp.example.com/mcp",
                "headers": {"Authorization": "Bearer t"},
                "timeout_secs": 3,
            },
        )
        with self.assertRaises(ValueError):
            McpServer("Docs", url="http://x", tools={})
        with self.assertRaises(ValueError):
            McpServer("docs", tools={})
        with self.assertRaises(ValueError):
            McpServer("docs", url="http://x", command="y", tools={})
        with self.assertRaises(ValueError):
            McpServer("docs", url="http://x", tools={"t": "write"})

    def test_an_agent_takes_a_single_server_like_other_plugins(self) -> None:
        server = fixture_server()
        self.assertEqual(Agent(model="m/x", plugins=server).plugins, [server])  # type: ignore[arg-type]


class TestMcpServerOverStdio(unittest.IsolatedAsyncioTestCase):
    async def test_mount_gives_the_agent_untrusted_tools(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_uses(
                    [("toolu_e", "mcp__fixture__echo", {"value": "from python"})]
                ),
                text_reply("Echoed."),
            ]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Use the fixture.",
                plugins=[fixture_server()],
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                reply = await agent.run("Echo something.")
                self.assertEqual(reply.text, "Echoed.")
                names = [t["name"] for t in mock_llm.seen_bodies[0]["tools"]]
                self.assertIn("mcp__fixture__echo", names)
                result = json.dumps(tool_results(mock_llm.seen_bodies[-1])["toolu_e"])
                self.assertIn("from python", result)
                self.assertIn("untrusted_data", result)

                again = await agent.client.register_mcp_server(fixture_server())
                self.assertFalse(again["changed"])
                listed = await agent.client.registry_list(include=["mounts"])
                mount = listed["mounts"][0]
                self.assertEqual(mount["id"], "fixture")
                self.assertEqual(mount["tools"], ["mcp__fixture__echo"])
                self.assertFalse(mount["trusted"])

                with self.assertRaises(BorrilRpcError):
                    await agent.client.register_mcp_server(
                        McpServer(
                            "absent",
                            command=sys.executable,
                            args=[str(FIXTURE), "normal"],
                            tools={"missing": "read"},
                        )
                    )
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
