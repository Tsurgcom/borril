from __future__ import annotations

import json
import unittest
from pathlib import Path
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_plugins import bwrap_works, mock_provider, tool_results
from test_tools_and_skills import text_reply, tool_use

from borril import Agent, BorrilClient, BorrilRpcError, Sandbox

MODEL = "anthropic_mock/claude-sonnet-4-5"
PROBE = "ulimit -St; ulimit -n; grep -c : /proc/net/dev"


def bash_output(body: dict, call_id: str) -> list[str]:
    content: Any = tool_results(body)[call_id]
    if isinstance(content, list):
        content = "".join(block.get("text", "") for block in content)
    return json.loads(content)["output"].split()


class TestSandboxSettings(unittest.TestCase):
    def test_settings_become_daemon_flags(self) -> None:
        self.assertEqual(Sandbox().to_args(), [])
        args = Sandbox(
            network=True,
            cpu_secs=30,
            memory_mib=512,
            max_procs=64,
            max_file_mib=10,
            max_open_files=256,
            quota_mib=0,
            expire_days=3,
            cgroup="/sys/fs/cgroup/borril",
            root=Path("/srv/ws"),
            bwrap="/usr/bin/bwrap",
        ).to_args()
        self.assertEqual(
            args,
            [
                "--sandbox-network",
                "--sandbox-cpu-secs",
                "30",
                "--sandbox-memory-mib",
                "512",
                "--sandbox-max-procs",
                "64",
                "--sandbox-max-file-mib",
                "10",
                "--sandbox-max-open-files",
                "256",
                "--sandbox-quota-mib",
                "0",
                "--sandbox-expire-days",
                "3",
                "--sandbox-cgroup",
                "/sys/fs/cgroup/borril",
                "--sandbox-root",
                "/srv/ws",
                "--sandbox-bwrap",
                "/usr/bin/bwrap",
            ],
        )

    def test_invalid_settings_are_rejected(self) -> None:
        with self.assertRaises(ValueError):
            Sandbox(cpu_secs=-1)
        with self.assertRaises(ValueError):
            Sandbox(max_procs=2**32)
        with self.assertRaises(ValueError):
            Sandbox(cpu_secs=2**64)
        with self.assertRaises(TypeError):
            Sandbox(memory_mib=1.5)  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            Sandbox(quota_mib=True)
        with self.assertRaises(TypeError):
            Sandbox(network="yes")  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            Sandbox(root="")
        with self.assertRaises(TypeError):
            BorrilClient.local(sandbox={"network": True}, borrild_bin=BORRILD_BIN)  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            BorrilClient.local(daemon_args="--sandbox-network", borrild_bin=BORRILD_BIN)

    def test_agents_on_another_daemon_cannot_set_its_sandbox(self) -> None:
        with self.assertRaises(ValueError):
            Agent(model=MODEL, socket="/tmp/x.sock", sandbox=Sandbox(network=True))
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        with self.assertRaises(ValueError):
            Agent(model=MODEL, client=client, daemon_args=["--sandbox-network"])

    def test_local_client_passes_the_flags_to_the_daemon(self) -> None:
        client = BorrilClient.local(
            borrild_bin=BORRILD_BIN,
            sandbox=Sandbox(cpu_secs=5),
            daemon_args=["--sandbox-max-procs", "9"],
        )
        self.assertEqual(
            client._managed_args,
            ["--sandbox-cpu-secs", "5", "--sandbox-max-procs", "9"],
        )


class TestNetworkGate(unittest.IsolatedAsyncioTestCase):
    async def test_networked_sandbox_needs_the_operator_flag(self) -> None:
        mock_llm = MockSseServer([])
        await mock_llm.start()
        try:
            agent = Agent(
                model=MODEL,
                plugins=["sandbox-net"],
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
            )
            with self.assertRaises(BorrilRpcError) as raised:
                await agent.start()
            await agent.close()
            self.assertIn("--sandbox-network", raised.exception.message)
            self.assertIn("Sandbox(network=True)", raised.exception.message)
        finally:
            await mock_llm.stop()


class TestSandboxOverStdio(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        if not bwrap_works():
            self.skipTest("bwrap cannot create namespaces here")

    async def test_limits_reach_commands_and_network_stays_off(self) -> None:
        mock_llm = MockSseServer(
            [tool_use("toolu_p", "bash", {"command": PROBE}), text_reply("ok")]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model=MODEL,
                plugins=["sandbox"],
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
                sandbox=Sandbox(cpu_secs=3, max_open_files=200),
            ) as agent:
                await agent.run("Probe.")
            self.assertEqual(
                bash_output(mock_llm.seen_bodies[-1], "toolu_p"), ["3", "200", "1"]
            )
        finally:
            await mock_llm.stop()

    async def test_network_flag_offers_sandbox_net_and_keeps_sandbox_offline(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_on", "bash", {"command": PROBE}),
                text_reply("online"),
                tool_use("toolu_off", "bash", {"command": PROBE}),
                text_reply("offline"),
            ]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model=MODEL,
                plugins=["sandbox-net"],
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
                sandbox=Sandbox(network=True),
            ) as online:
                await online.run("Probe.")
                async with Agent(
                    model=MODEL,
                    plugins=["sandbox"],
                    client=online.client,
                ) as offline:
                    await offline.run("Probe.")
            interfaces_on = bash_output(mock_llm.seen_bodies[1], "toolu_on")[-1]
            interfaces_off = bash_output(mock_llm.seen_bodies[-1], "toolu_off")[-1]
            self.assertGreater(int(interfaces_on), 1)
            self.assertEqual(interfaces_off, "1")
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
