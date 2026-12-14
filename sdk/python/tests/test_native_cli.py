from __future__ import annotations

import asyncio
import json
import os
import pty
import select
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, REPO_ROOT, MockSseServer
from test_tools_and_skills import text_reply, tool_use

from borril._clihost import find_cli_bin, handshake


def _cli_bin() -> Path | None:
    candidates = [BORRILD_BIN.parent / "borril"]
    target = os.environ.get("CARGO_TARGET_DIR")
    if target:
        candidates.append(Path(target) / "debug" / "borril")
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


CLI_BIN = _cli_bin()

AGENT_FILE = """
from borril import Agent, Command, ProviderSpec, command, tool

@tool
def lookup(city: str) -> str:
    \"\"\"Look up a city.

    Args:
        city: City name.
    \"\"\"
    print("tool output goes to stderr")
    return f"{{city}} is sunny."

@command
def shout(text: str) -> str:
    \"\"\"Repeat the text in capitals.

    Args:
        text: What to repeat.
    \"\"\"
    return text.upper()

@tool
def slow(seconds: float) -> str:
    \"\"\"Wait a while.

    Args:
        seconds: How long.
    \"\"\"
    import time

    time.sleep(seconds)
    return "waited"

@tool(approval=True)
def wipe(target: str) -> str:
    \"\"\"Delete something.

    Args:
        target: What to delete.
    \"\"\"
    return f"wiped {{target}}"

print("printed while loading")

agent = Agent(
    model="anthropic_mock/claude-sonnet-5-5",
    tools=[lookup, slow, wipe],
    commands=[Command.prompt("terse", "Answer in one word."), shout],
    provider=ProviderSpec(
        id="anthropic_mock", kind="anthropic", base_url={base_url!r}, api_key="sk-mock"
    ),
)
{tail}
"""


class Pty:
    def __init__(self, argv: list[str], env: dict[str, str], cwd: str) -> None:
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execvpe(argv[0], argv, env)
        self.buffer = b""

    def _read(self, timeout: float) -> None:
        ready, _, _ = select.select([self.fd], [], [], timeout)
        if ready:
            try:
                chunk = os.read(self.fd, 65536)
            except OSError:
                chunk = b""
            self.buffer += chunk

    async def expect(self, needle: str, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        encoded = needle.encode()
        while encoded not in self.buffer:
            if time.monotonic() > deadline:
                raise AssertionError(
                    f"{needle!r} not seen; tail: {self.buffer[-2000:]!r}"
                )
            await asyncio.to_thread(self._read, 0.05)

    def send(self, text: str) -> None:
        os.write(self.fd, text.encode())

    def text(self) -> str:
        return self.buffer.decode("utf-8", "replace")

    def wait(self, timeout: float = 10.0) -> int:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
            self._read(0.05)
        os.kill(self.pid, signal.SIGKILL)
        os.waitpid(self.pid, 0)
        raise AssertionError(f"did not exit; tail: {self.buffer[-2000:]!r}")


def _env() -> dict[str, str]:
    env = dict(os.environ)
    env["BORRILD_BIN"] = str(BORRILD_BIN)
    env["BORRIL_PYTHON"] = sys.executable
    env["PYTHONPATH"] = str(REPO_ROOT / "sdk" / "python")
    env["TERM"] = "xterm"
    env.pop("NO_COLOR", None)
    if CLI_BIN is not None:
        env["BORRIL_CLI_BIN"] = str(CLI_BIN)
    return env


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestNativeRepl(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.mock = MockSseServer(
            [
                tool_use("c1", "lookup", {"city": "Paris"}),
                text_reply("Sunny in Paris."),
                text_reply("Brief."),
            ]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.dir.cleanup()

    def write_agent(self, tail: str = "") -> Path:
        path = Path(self.dir.name) / "agent.py"
        path.write_text(
            textwrap.dedent(AGENT_FILE).format(base_url=self.mock.base_url, tail=tail)
        )
        return path

    async def chat(self, term: Pty) -> None:
        await term.expect("session repl-")
        term.send("/")
        await term.expect("/compact")
        term.send("sh")
        await term.expect("Repeat the text in capitals")
        term.send("\x1b")
        term.send("\x15")
        term.send("weather in Paris?\r")
        await term.expect("Sunny in Paris.")
        await term.expect("session $")
        self.assertIn("lookup", term.text())
        self.assertIn("tool output goes to stderr", term.text())
        term.send("/terse why\r")
        await term.expect("Brief.")
        self.assertIn("Answer in one word.", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/shout hello there\r")
        await term.expect("HELLO THERE")
        term.send("/sessions\r")
        await term.expect("entries")
        term.send("\x04")
        self.assertEqual(term.wait(), 0)

    async def test_borril_repl_runs_a_python_agent_with_tools_and_commands(
        self,
    ) -> None:
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("loading agent.py")
        await self.chat(term)
        self.assertIn("printed while loading", term.text())

    async def test_agent_repl_hands_over_to_the_native_interface(self) -> None:
        path = self.write_agent("agent.repl()\n")
        term = Pty([sys.executable, str(path)], _env(), self.dir.name)
        await self.chat(term)

    async def test_typing_while_busy_steers_or_queues_and_approvals_ask(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "slow", {"seconds": 2}),
            text_reply("Done waiting."),
            text_reply("Queued answer."),
            tool_use("c2", "wipe", {"target": "cache"}),
            text_reply("Wiped."),
        ]
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("session repl-")
        term.send("wait for it\r")
        await term.expect("slow")
        term.send("also check Rome\r")
        await term.expect("↳ also check Rome")
        term.send(">> what next?\r")
        await term.expect("Done waiting.")
        await term.expect("Queued answer.")
        bodies = [json.dumps(b) for b in self.mock.seen_bodies]
        self.assertIn("also check Rome", bodies[1])
        self.assertNotIn("what next?", bodies[1])
        self.assertIn("what next?", bodies[2])
        term.send("clean up\r")
        await term.expect("approve?")
        await term.expect("wipe")
        term.send("y\r")
        await term.expect("Wiped.")
        term.send("/new\r")
        await term.expect("→ session repl-")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_broken_file_is_reported_and_exits(self) -> None:
        path = Path(self.dir.name) / "broken.py"
        path.write_text("raise ValueError('nope')\n")
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("nope")
        self.assertEqual(term.wait(), 1)


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestNativeRun(unittest.IsolatedAsyncioTestCase):
    async def test_run_prints_the_reply_and_reports_json(self) -> None:
        mock = MockSseServer([text_reply("Hello from the agent.")])
        await mock.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "agent.py"
                path.write_text(
                    textwrap.dedent(AGENT_FILE).format(base_url=mock.base_url, tail="")
                )
                proc = await asyncio.to_thread(
                    subprocess.run,
                    [str(CLI_BIN), "run", str(path), "hi", "--json"],
                    env=_env(),
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
        finally:
            await mock.stop()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual(report["status"], "completed")
        self.assertEqual(report["text"], "Hello from the agent.")
        self.assertEqual(report["session"], "default")


class TestHandover(unittest.TestCase):
    def test_the_lookup_never_returns_the_python_script(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "borril"
            script.write_text("#!/usr/bin/env python3\n")
            script.chmod(0o755)
            env = {"PATH": tmp, "BORRILD_BIN": str(Path(tmp) / "borrild")}
            old = {k: os.environ.get(k) for k in [*env, "BORRIL_CLI_BIN"]}
            os.environ.update(env)
            os.environ.pop("BORRIL_CLI_BIN", None)
            try:
                self.assertIsNone(find_cli_bin())
            finally:
                for k, v in old.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

    def test_an_agent_on_a_running_daemon_cannot_hand_over(self) -> None:
        from borril import Agent

        agent = Agent(model="a/b", name="x", socket="/tmp/none.sock")
        self.assertIn("error", handshake(agent, None))


if __name__ == "__main__":
    unittest.main()
