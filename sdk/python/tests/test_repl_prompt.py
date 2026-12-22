from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import termios
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, REPO_ROOT
from test_native_cli import Pty

CHAT_FILE = """
import asyncio
import os
import sys
import time

if "--no-readline" in sys.argv:
    sys.modules["readline"] = None

from borril import Agent, Permission, ProviderSpec, TimeSettings, tool


@tool(permission=Permission.ALLOW)
def note(text: str) -> str:
    \"\"\"Write a note.\"\"\"
    print(f"[note {text}]", flush=True)
    return "noted"


@tool(permission=Permission.ALLOW)
async def wait() -> str:
    \"\"\"Wait for a long time.\"\"\"
    print("[waiting]", flush=True)
    await asyncio.sleep(60)
    return "waited"


@tool(permission=Permission.ASK)
def wipe(target: str) -> str:
    \"\"\"Delete something.\"\"\"
    return f"wiped {target}"


agent = Agent(
    name="chat",
    model="offline/m",
    tools=[note, wait, wipe],
    provider=ProviderSpec.scripted("offline", REPLIES),
    time=TimeSettings(scheduling=True, timestamps=False),
    permission_mode="ask",
)


@agent.on_reply
def deliver(reply):
    print(f"[reply {reply.text}]", flush=True)


async def main():
    async with agent:
        if "--schedule" in sys.argv:
            await agent.session("timer").schedule("Take a note.", delay=0.5)
        await agent.arepl(session="me", usage=False)
    print("[closed]", flush=True)


if "--sync" in sys.argv:
    agent.repl(session="me", usage=False)
    print("[closed]", flush=True)
else:
    asyncio.run(main())
"""


class TestReplPrompt(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.env = {
            **os.environ,
            "BORRILD_BIN": str(BORRILD_BIN),
            "BORRIL_REPL": "python",
            "PYTHONPATH": str(REPO_ROOT / "sdk" / "python"),
            "TERM": "xterm",
            "NO_COLOR": "1",
            "INPUTRC": "/dev/null",
        }

    def _argv(self, replies: list, *flags: str) -> list[str]:
        path = self.dir / "chat.py"
        path.write_text(f"REPLIES = {replies!r}\n{CHAT_FILE}")
        return [sys.executable, str(path), *flags]

    def _open(self, replies: list, *flags: str) -> Pty:
        term = Pty(self._argv(replies, *flags), self.env, str(self.dir))
        self.modes = termios.tcgetattr(term.fd)
        return term

    async def _prompt(self, term: Pty, after: str = "Ctrl-D exits") -> None:
        await term.expect("> ", after=after)
        await term.settle(0.2)

    def _assert_exits(self, term: Pty) -> None:
        self.assertEqual(term.wait(), 0, term.text())
        self.assertIn("[closed]", term.text())
        self.assertEqual(termios.tcgetattr(term.fd), self.modes)
        os.close(term.fd)

    async def test_scheduled_turns_run_while_the_prompt_waits(self) -> None:
        for flags in ((), ("--no-readline",)):
            with self.subTest(flags):
                term = self._open(
                    [[("note", {"text": "tea"})], "Noted.", "Hello."],
                    "--schedule",
                    *flags,
                )
                await self._prompt(term)
                await term.expect("[note tea]", timeout=5)
                await term.expect("[reply Noted.]", timeout=5)
                term.send("hi there\r")
                await term.expect("Hello.")
                await self._prompt(term, after="Hello.")
                term.send("\x04")
                self._assert_exits(term)

    async def test_ctrl_c_at_the_prompt_exits(self) -> None:
        for typed in ("", "half a li"):
            for flags in (("--sync",), (), ("--no-readline",)):
                with self.subTest(typed=typed, flags=flags):
                    term = self._open([], *flags)
                    await self._prompt(term)
                    term.send(typed)
                    await term.settle(0.2)
                    term.send("\x03")
                    self._assert_exits(term)

    async def test_ctrl_c_interrupts_a_turn_and_keeps_the_chat(self) -> None:
        term = self._open([[("wait", {})], "Still here."], "--sync")
        await self._prompt(term)
        term.send("wait\r")
        await term.expect("[waiting]")
        term.send("\x03")
        await term.expect("interrupted")
        await self._prompt(term, after="interrupted")
        term.send("hello\r")
        await term.expect("Still here.")
        await self._prompt(term, after="Still here.")
        term.send("\x04")
        self._assert_exits(term)

    async def test_ctrl_c_at_an_approval_rejects_it(self) -> None:
        term = self._open([[("wipe", {"target": "cache"})], "Kept it."], "--sync")
        await self._prompt(term)
        term.send("clean up\r")
        await term.expect("[e]dit args: ")
        await term.settle(0.2)
        term.send("\x03")
        await term.expect("rejected")
        await term.expect("Kept it.")
        await self._prompt(term, after="Kept it.")
        term.send("/exit\r")
        self._assert_exits(term)

    async def test_lines_are_edited_and_recalled(self) -> None:
        term = self._open([])
        await self._prompt(term)
        term.send("/session one\r")
        await self._prompt(term, after="session one\r\nsession one")
        term.send("\x1b[A")
        await term.settle(0.2)
        term.send("\x7f\x7f\x7ftwo\r")
        await self._prompt(term, after="session two\r\n")
        term.send("\x1b[A\x01\x1b[C\x04\x04\x04\x04\x04\x04\x04history\x0b\r")
        await term.expect("no history yet")
        term.send("\x04")
        self._assert_exits(term)

    async def test_lines_typed_ahead_are_read_in_order(self) -> None:
        for flags in ((), ("--no-readline",)):
            with self.subTest(flags):
                term = self._open([], *flags)
                await self._prompt(term)
                term.send("/session one\r/session two\r/exit\r")
                self._assert_exits(term)
                text = term.text()
                self.assertLess(
                    text.rindex("session one\r\n"), text.rindex("session two\r\n")
                )

    def test_piped_lines_are_read_to_the_end(self) -> None:
        for flags in (("--sync",), ()):
            with self.subTest(flags):
                result = subprocess.run(
                    self._argv(["One.", "Two."], *flags),
                    env=self.env,
                    input="first\n/session other\nsecond",
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertRegex(
                    result.stdout,
                    r"(?s)One\..*session other.*Two\..*\[closed\]",
                )


if __name__ == "__main__":
    unittest.main()
