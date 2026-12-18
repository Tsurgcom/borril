from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_plugins import bwrap_works, mock_provider, tool_results
from test_tools_and_skills import text_reply, tool_use

from borril import Agent, BorrilClient, BorrilRpcError, PermissionMode, Sandbox

MODEL = "anthropic_mock/claude-sonnet-4-5"
PROBE = "ulimit -St; ulimit -n; grep -c : /proc/net/dev"
RESULT_HEADER_KEYS = {
    "id",
    "status",
    "exit_code",
    "signal",
    "timed_out",
    "cancelled",
    "sandboxed",
    "running_secs",
}


def bash_output(body: dict, call_id: str) -> list[str]:
    content: Any = tool_results(body)[call_id]
    if isinstance(content, list):
        content = "".join(block.get("text", "") for block in content)
    if content.startswith("<untrusted_data "):
        content = content[
            content.index(">\n") + 2 : content.rindex("\n</untrusted_data>")
        ]
    lines = str(content).split("\n")
    if lines and lines[0].split(":", 1)[0] in RESULT_HEADER_KEYS:
        lines = lines[1:]
    return "\n".join(lines).split()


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
        for bad in ["relative/dir", "/", "/tmp", "/tmp/../etc", "/proc/1", "/dev"]:
            with self.assertRaises(ValueError, msg=bad):
                Sandbox(read_only_paths=[bad])
        with self.assertRaises(TypeError):
            Sandbox(read_only_paths="/opt")  # type: ignore[arg-type]
        self.assertEqual(
            Sandbox(read_only_paths=["/opt/a", Path("/tmp/b")]).to_args(),
            ["--sandbox-read-only", "/opt/a", "--sandbox-read-only", "/tmp/b"],
        )
        with self.assertRaises(TypeError):
            BorrilClient.local(sandbox={"network": True}, borrild_bin=BORRILD_BIN)  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            BorrilClient.local(daemon_args="--sandbox-network", borrild_bin=BORRILD_BIN)

    def test_agents_on_another_daemon_cannot_set_its_sandbox(self) -> None:
        with self.assertRaises(ValueError):
            Agent(
                name="a99",
                model=MODEL,
                socket="/tmp/x.sock",
                sandbox=Sandbox(network=True),
            )
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        with self.assertRaises(ValueError):
            Agent(
                name="a102",
                model=MODEL,
                client=client,
                daemon_args=["--sandbox-network"],
            )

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

    async def test_only_sandboxed_agents_have_a_workspace(self) -> None:
        mock_llm = MockSseServer([])
        await mock_llm.start()
        try:
            async with Agent(
                model=MODEL,
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                with self.assertRaises(BorrilRpcError) as raised:
                    await agent.session("alice").workspace()
                self.assertIn("sandbox plugin", raised.exception.message)
                with self.assertRaises(BorrilRpcError) as raised:
                    await agent.client.sandbox_workspace("missing", "alice")
                self.assertIn("unknown template", raised.exception.message)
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

    async def test_hosts_seed_the_workspace_and_mount_read_only_paths(self) -> None:
        with tempfile.TemporaryDirectory() as project:
            (Path(project) / "notes.txt").write_text("from the project\n")
            command = f"cat seed.txt {project}/notes.txt; touch {project}/x 2>&1"
            mock_llm = MockSseServer(
                [tool_use("toolu_r", "bash", {"command": command}), text_reply("ok")]
            )
            await mock_llm.start()
            try:
                async with Agent(
                    name="seeded",
                    model=MODEL,
                    plugins=["sandbox"],
                    provider=mock_provider(mock_llm),
                    borrild_bin=BORRILD_BIN,
                    sandbox=Sandbox(read_only_paths=[project]),
                ) as agent:
                    session = agent.session("alice")
                    workspace = await session.workspace()
                    self.assertTrue(workspace.is_dir())
                    self.assertEqual(workspace, await session.workspace())
                    self.assertNotEqual(
                        workspace, await agent.session("bob").workspace()
                    )
                    (workspace / "seed.txt").write_text("seeded by the host\n")
                    await session.run("Read them.")
                output = " ".join(bash_output(mock_llm.seen_bodies[-1], "toolu_r"))
                self.assertIn("seeded by the host", output)
                self.assertIn("from the project", output)
                self.assertIn("Read-only", output)
                self.assertFalse((Path(project) / "x").exists())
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
                permission_mode=PermissionMode.ALLOW_ALL,
            ) as online:
                await online.run("Probe.")
                async with Agent(
                    name="a216",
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
