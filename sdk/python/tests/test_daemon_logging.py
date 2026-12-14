from __future__ import annotations

import asyncio
import logging
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply, tool_use

from borril import Agent, BorrilClient, ProviderSpec

PROBE_FIXTURE = (
    Path(__file__).resolve().parents[3]
    / "crates"
    / "borril-plugins"
    / "tests"
    / "fixtures"
    / "probe.wasm"
)


class TestDaemonStderrDrain(unittest.IsolatedAsyncioTestCase):
    async def test_lines_are_logged_by_level_and_an_overlong_line_does_not_stop_the_drain(
        self,
    ) -> None:
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        stream = asyncio.StreamReader(limit=128)
        stream.feed_data(
            b'{"timestamp":"t","level":"WARN","fields":{"message":"slow","plugin":"p"},'
            b'"target":"borril_plugins::wasm"}\n'
        )
        stream.feed_data(b"x" * 1024 + b"\n")
        stream.feed_data(b"thread 'main' panicked at src/main.rs:1:1\n")
        stream.feed_data(
            b'{"level":"DEBUG","fields":{"message":"quiet"},"target":"borrild"}\n'
        )
        stream.feed_eof()
        with self.assertLogs("borril.daemon", level="DEBUG") as logs:
            await asyncio.wait_for(client._drain_stderr_loop(stream), 5)
        self.assertEqual(
            [(r.levelno, r.getMessage()) for r in logs.records],
            [
                (logging.WARNING, "borril_plugins::wasm: slow plugin=p"),
                (logging.WARNING, "thread 'main' panicked at src/main.rs:1:1"),
                (logging.DEBUG, "borrild: quiet"),
            ],
        )
        self.assertEqual(logs.records[0].borril_fields, {"plugin": "p"})
        self.assertIn("panicked", client._recent_stderr())


class TestDaemonLogsOverStdio(unittest.IsolatedAsyncioTestCase):
    async def test_a_wasm_plugin_log_line_reaches_the_borril_daemon_logger(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [
                tool_use(
                    "toolu_p",
                    "log",
                    {"text": "probe says hello", "level": "info", "times": 1},
                ),
                text_reply("Logged."),
            ]
        )
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        try:
            with self.assertLogs("borril.daemon", level="INFO") as logs:
                await client.connect()
                agent = Agent(
                    name="a72",
                    model="anthropic_mock/claude-sonnet-4-5",
                    plugins=[str(PROBE_FIXTURE)],
                    provider=ProviderSpec(
                        id="anthropic_mock",
                        kind="anthropic",
                        base_url=mock_llm.base_url,
                        api_key="sk-mock",
                    ),
                    client=client,
                )
                await agent.start()
                reply = await agent.run("Log something.")
                self.assertEqual(reply.text, "Logged.")
                for _ in range(200):
                    if any(
                        "probe says hello 0" in r.getMessage() for r in logs.records
                    ):
                        break
                    await asyncio.sleep(0.025)
            record = next(
                r for r in logs.records if "probe says hello 0" in r.getMessage()
            )
            self.assertEqual(record.levelno, logging.INFO)
            self.assertEqual(record.borril_target, "borril_plugins::wasm")
            self.assertEqual(record.borril_fields, {"plugin": "probe", "tool": "log"})
            self.assertEqual(
                record.getMessage(),
                "borril_plugins::wasm: probe says hello 0 plugin=probe tool=log",
            )
        finally:
            await client.close()
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
