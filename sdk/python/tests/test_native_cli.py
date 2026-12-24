from __future__ import annotations

import asyncio
import json
import os
import pty
import re
import select
import signal
import subprocess
import sys
import tempfile
import termios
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

if CLI_BIN is None:
    if os.environ.get("BORRIL_REQUIRE_NATIVE_CLI") == "1":
        raise RuntimeError(
            "BORRIL_REQUIRE_NATIVE_CLI=1 but target/debug/borril is missing; "
            "run `cargo build --locked --bin borril` and copy it there"
        )
    sys.stderr.write(
        "warning: target/debug/borril is missing, so the native CLI tests skip\n"
    )

AGENT_FILE = """
from borril import Agent, Command, ProviderSpec, ToolResult, command, tool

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

@tool(approval=True)
def edit_file(path: str, old_string: str, new_string: str) -> ToolResult:
    \"\"\"Replace text in a file.

    Args:
        path: The file.
        old_string: The text to replace.
        new_string: What replaces it.
    \"\"\"
    diff = f"@@ -1 +1 @@\\n-{{old_string}}\\n+{{new_string}}\\n"
    return ToolResult(
        content=f"edited {{path}}",
        details={{"type": "diff", "path": path, "diff": diff}},
    )

print("printed while loading")

agent = Agent(
    model="anthropic_mock/claude-sonnet-5-5",
    tools=[lookup, slow, wipe, edit_file],
    commands=[Command.prompt("terse", "Answer in one word."), shout],
    provider=ProviderSpec(
        id="anthropic_mock", kind="anthropic", base_url={base_url!r}, api_key="sk-mock"
    ),
)
{tail}
"""


COLOUR_QUESTION = {
    "title": "Logo colour",
    "questions": [
        {
            "id": "colour",
            "text": "Which colour should the logo be?",
            "options": [
                {"id": "red", "label": "Red"},
                {"id": "blue", "label": "Blue", "description": "Calm"},
            ],
            "recommended": "blue",
            "allow_free_text": True,
        }
    ],
}


EXTRAS_QUESTION = {
    "title": "Extras",
    "questions": [
        {
            "id": "extras",
            "text": "Which extras should I add?",
            "options": [
                {"id": "backups", "label": "Backups"},
                {"id": "metrics", "label": "Metrics"},
                {"id": "tests", "label": "Tests"},
            ],
            "multi_select": True,
            "allow_free_text": True,
        }
    ],
}


def _plain(text: str) -> str:
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", text)


def _dialog_answer(body: dict, call_id: str) -> tuple[list[str], str | None]:
    for message in body.get("messages", []):
        content = message.get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if (
                block.get("type") != "tool_result"
                or block.get("tool_use_id") != call_id
            ):
                continue
            raw = block.get("content")
            if isinstance(raw, list):
                raw = "".join(part.get("text", "") for part in raw)
            text = str(raw)
            data = json.loads(text[text.index("{") : text.rindex("}") + 1])
            item = data["answers"][0]
            return [s["id"] for s in item["selected"]], item.get("text")
    raise AssertionError(f"no tool result for {call_id} in {json.dumps(body)[-2000:]}")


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

    def kill(self) -> None:
        os.kill(self.pid, signal.SIGKILL)
        self._reap()

    def _reap(self) -> None:
        deadline = time.monotonic() + 20
        while os.waitpid(self.pid, os.WNOHANG)[0] == 0:
            if time.monotonic() > deadline:
                raise AssertionError("the killed process did not exit")
            self._read(0.05)

    async def idle(self, after: str) -> None:
        await self.expect("session $", after=after)

    async def expect(self, needle: str, timeout: float = 20.0, after: str = "") -> None:
        deadline = time.monotonic() + timeout
        encoded = needle.encode()
        anchor = after.encode()

        def seen() -> bool:
            if anchor:
                at = self.buffer.find(anchor)
                if at < 0:
                    return False
                start = at + len(anchor)
            else:
                start = 0
            if encoded in self.buffer[start:]:
                return True
            return not anchor and needle in "".join(self.rows())

        while not seen():
            if time.monotonic() > deadline:
                plain = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", self.text())
                screen = "\n".join(self.rows())
                raise AssertionError(
                    f"{needle!r} not seen; screen:\n{screen}\ntail:\n{plain[-3000:]}"
                )
            await asyncio.to_thread(self._read, 0.05)

    def send(self, text: str) -> None:
        os.write(self.fd, text.encode())

    def text(self) -> str:
        return self.buffer.decode("utf-8", "replace")

    async def settle(self, quiet: float = 0.3) -> None:
        """Reads until the terminal has written nothing for `quiet` seconds."""
        while True:
            size = len(self.buffer)
            await asyncio.to_thread(self._read, quiet)
            if len(self.buffer) == size:
                return

    async def expect_screen(self, needle: str, timeout: float = 20.0) -> None:
        """Waits until a whole frame of the full-screen view shows `needle`."""
        deadline = time.monotonic() + timeout
        while needle not in "\n".join(self.rows()):
            if time.monotonic() > deadline:
                screen = "\n".join(self.rows())
                raise AssertionError(f"{needle!r} not on screen:\n{screen}")
            await asyncio.to_thread(self._read, 0.05)

    def rows(self) -> list[str]:
        """The full-screen view's rows after its last whole frame."""
        cells: dict[int, list[str]] = {}
        row = col = 0
        text = self.text()
        text = text[: text.rfind("\x1b[?2026l") + 1 or len(text)]
        start = text.rfind("\x1b[?1049h")
        if start < 0:
            return []
        token = re.compile(
            r"\x1b\[(\d*);(\d*)H|\x1b\[K|\x1b\[2J|\x1b\][^\x07]*\x07"
            r"|\x1b\[[0-9;?<>=]*[A-Za-z~]|\x1b[()][0-9A-Z]|[\r\n]|([^\x1b\r\n]+)"
        )
        for match in token.finditer(text, start):
            whole = match.group(0)
            if match.group(1) is not None:
                row, col = int(match.group(1) or 1) - 1, int(match.group(2) or 1) - 1
            elif whole == "\x1b[K":
                del cells.setdefault(row, [])[col:]
            elif whole == "\x1b[2J":
                cells.clear()
            elif match.group(3):
                line = cells.setdefault(row, [])
                for ch in match.group(3):
                    line.extend(" " * (col - len(line)))
                    if col < len(line):
                        line[col] = ch
                    else:
                        line.append(ch)
                    col += 1
        return ["".join(cells[r]) for r in sorted(cells)]

    def wait(self, timeout: float = 10.0) -> int:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
            self._read(0.05)
        self.kill()
        raise AssertionError(f"did not exit; tail: {self.buffer[-2000:]!r}")


class HeldFirstReply(MockSseServer):
    """Never answers the first request, as a model that is still thinking."""

    def __init__(self, responses: list[str | tuple[int, str, str]]) -> None:
        super().__init__(responses)
        self.held = asyncio.Event()

    async def _handle(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        if not self.held.is_set():
            self.held.set()
            try:
                await reader.read()
            finally:
                writer.close()
            return
        await super()._handle(reader, writer)


_RUNTIME_DIR = tempfile.TemporaryDirectory()
os.chmod(_RUNTIME_DIR.name, 0o700)


def seed_key(data_dir: Path, provider: str, key: str) -> Path:
    """Writes Borril's credentials file in `data_dir` with one provider key."""
    data_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(data_dir, 0o700)
    path = data_dir / "credentials.toml"
    path.write_text(f'[providers.{provider}]\nkey = "{key}"\n')
    os.chmod(path, 0o600)
    return path


def _env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.endswith("_API_KEY")}
    env["XDG_RUNTIME_DIR"] = _RUNTIME_DIR.name
    env["XDG_CONFIG_HOME"] = str(Path(_RUNTIME_DIR.name) / "config")
    env["XDG_DATA_HOME"] = str(Path(_RUNTIME_DIR.name) / "data")
    env["BORRIL_CREDENTIAL_STORE"] = "file"
    env.pop("BORRIL_HOME", None)
    env.pop("BORRIL_CONFIG", None)
    env.pop("BORRIL_THEME", None)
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
        await term.expect(f"user {os.environ['USER']} (login name)")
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
        await term.expect("/clear starts it afresh")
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

    async def test_plain_multiline_paste_arrives_as_one_message(self) -> None:
        self.mock._responses[:] = [text_reply("Got it.")]
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("\x1b[200~first line\nsecond line\x1b[201~")
        await term.expect("first line")
        self.assertEqual(self.mock.seen_bodies, [])
        term.send("\r")
        await term.expect("Got it.")
        self.assertEqual(len(self.mock.seen_bodies), 1)
        self.assertIn("first line", json.dumps(self.mock.seen_bodies[-1]))
        self.assertIn("second line", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_hangup_exits_with_128_plus_sighup(self) -> None:
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        os.kill(term.pid, signal.SIGHUP)
        self.assertEqual(term.wait(), 129)

    async def test_history_is_skipped_for_temp_kept_otherwise_and_cleared(self) -> None:
        path = self.write_agent()
        home = Path(self.dir.name) / "isolated-home"
        env = _env()
        env["BORRIL_HOME"] = str(home)
        env["NO_COLOR"] = "1"
        temp = Pty([str(CLI_BIN), "repl", str(path), "--temp"], env, self.dir.name)
        await temp.expect("(login name)")
        temp.send("/theme daylight\r")
        await temp.expect("theme daylight")
        temp.send("/exit\r")
        self.assertEqual(temp.wait(), 0)
        self.assertFalse((home / "history").exists())

        normal = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await normal.expect("(login name)")
        normal.send("/theme daylight\r")
        await normal.expect("theme daylight")
        normal.send("/exit\r")
        self.assertEqual(normal.wait(), 0)
        files = list((home / "history").glob("*.jsonl"))
        self.assertEqual(len(files), 1)
        self.assertIn("theme daylight", files[0].read_text())

        cleared = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await cleared.expect("(login name)")
        cleared.send("/clear all\r")
        await cleared.expect("clear this agent's conversation and memory for")
        cleared.send("y\r")
        await cleared.expect("the agent continues empty")
        self.assertEqual(list((home / "history").glob("*.jsonl")), [])
        cleared.send("/exit\r")
        self.assertEqual(cleared.wait(), 0)
        files = list((home / "history").glob("*.jsonl"))
        self.assertEqual(len(files), 1)
        header, *records = [
            json.loads(line) for line in files[0].read_text().splitlines()
        ]
        self.assertEqual(list(header), ["history_user"])
        self.assertEqual(records, ["/exit"])

    async def test_agents_delete_json_reports_an_empty_database_on_a_terminal(
        self,
    ) -> None:
        self.mock._responses[:] = [text_reply("Hi.")]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "chat.db")
        env = _env()
        env["NO_COLOR"] = "1"
        created = await asyncio.to_thread(
            subprocess.run,
            [
                str(CLI_BIN),
                "run",
                str(path),
                "--db",
                db,
                "-m",
                "hi",
                "--user",
                "ada",
                "--write",
            ],
            env=env,
            cwd=self.dir.name,
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(created.returncode, 0, created.stderr)
        deleted = await asyncio.to_thread(
            subprocess.run,
            [
                str(CLI_BIN),
                "agents",
                "delete",
                "agent_agent",
                "--db",
                db,
                "--user",
                "ada",
                "--write",
                "--yes",
            ],
            env=env,
            cwd=self.dir.name,
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(deleted.returncode, 0, deleted.stderr)
        term = Pty(
            [
                str(CLI_BIN),
                "agents",
                "delete",
                "agent_agent",
                "--db",
                db,
                "--user",
                "ada",
                "--write",
                "--json",
            ],
            env,
            self.dir.name,
        )
        await term.expect('"deleted":[]')
        self.assertEqual(term.wait(), 0)
        self.assertNotIn("nothing stored", term.text())

    async def test_welcome_help_and_theme_are_local_and_reachable(self) -> None:
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("New conversation")
        await term.expect("(login name)")
        term.send("/theme\r")
        await term.expect("themes · current ansi")
        await term.expect("daylight")
        term.send("/theme daylight\r")
        term.send("/theme\r")
        await term.expect("themes · current daylight")
        term.send("/theme nope\r")
        await term.expect("unknown theme", after="themes · current daylight")
        term.send("/help\r")
        await term.expect("Commands", after="unknown theme")
        await term.expect("Ctrl+G", after="Commands")
        term.send("/quit\r")
        self.assertEqual(term.wait(), 0)
        self.assertEqual(self.mock.seen_bodies, [])

        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("\x1b[A")
        await term.expect("› /quit")
        term.send("\x1b[A")
        await term.expect("› /help")
        term.send("\x15\x04")
        self.assertEqual(term.wait(), 0)

    async def test_agent_repl_hands_over_to_the_native_interface(self) -> None:
        path = self.write_agent("agent.repl()\n")
        term = Pty([sys.executable, str(path)], _env(), self.dir.name)
        await self.chat(term)

    async def test_hooks_on_the_agents_client_guard_every_terminal_chat(self) -> None:
        guard = textwrap.dedent(
            """
            @agent.client.hook("before_tool")
            def guard(call):
                return {"action": "deny", "reason": "No lookups today."}
            """
        )
        for tail, program in (
            (guard, [str(CLI_BIN), "repl"]),
            (guard + "agent.repl()\n", [sys.executable]),
        ):
            with self.subTest(program=program):
                self.mock._responses[:] = [
                    tool_use("c1", "lookup", {"city": "Paris"}),
                    text_reply("I could not look."),
                ]
                path = self.write_agent(tail)
                term = Pty([*program, str(path)], _env(), self.dir.name)
                await term.expect("(login name)")
                term.send("weather in Paris?\r")
                await term.idle("I could not look.")
                self.assertNotIn("tool output goes to stderr", term.text())
                told = json.dumps(self.mock.seen_bodies[-1]["messages"])
                self.assertIn("No lookups today.", told)
                self.assertNotIn("is sunny", told)
                term.send("/exit\r")
                self.assertEqual(term.wait(), 0)

    async def test_an_agent_the_interface_refuses_says_why_and_exits(self) -> None:
        path = self.write_agent(
            textwrap.dedent(
                """
                from borril import ModelPolicy, ModelRef, Port, Template

                agent.client.add_template(
                    Template(
                        id="gated",
                        persona="",
                        model_policy=ModelPolicy(ModelRef("anthropic_mock", "m")),
                        ports=[Port(id="chat", has_verifier_gate=True)],
                    )
                )
                try:
                    agent.repl()
                except ValueError as err:
                    print("refused:", err)
                """
            )
        )
        term = Pty([sys.executable, str(path)], _env(), self.dir.name)
        await term.expect("refused: Template 'gated' port 'chat'")
        self.assertEqual(term.wait(), 0)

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
        await term.expect("(login name)")
        term.send("wait for it\r")
        await term.expect("slow")
        term.send("also check Rome\r")
        await term.expect("↳ also check Rome")
        term.send(">> what next?\r")
        await term.expect("Done waiting.")
        await term.idle("Queued answer.")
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
        await term.expect("/new is not available here")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_second_launch_shows_history_and_clear_asks_first(self) -> None:
        self.mock._responses[:] = [
            text_reply("One."),
            text_reply("Two."),
            text_reply("Three."),
        ]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "chat.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        term = Pty(argv, _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("remember the pineapple\r")
        await term.expect("One.")
        term.send("/export\r")
        await term.expect("exported to")
        exports = list(Path(self.dir.name).glob("borril-export-*.json"))
        self.assertEqual(len(exports), 1)
        self.assertEqual(exports[0].stat().st_mode & 0o777, 0o600)
        term.send("/fork\r")
        await term.expect("/fork is not available here")
        term.send("/clear all\r")
        await term.expect("clear this agent's conversation and memory for")
        term.send("n\r")
        await term.expect("kept the conversation")
        term.send("\x04")
        self.assertEqual(term.wait(), 0)

        term = Pty(argv, _env(), self.dir.name)
        await term.expect("remember the pineapple")
        await term.expect("One.", after="pineapple")
        term.send("still there?\r")
        await term.idle("Two.")
        self.assertIn("pineapple", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/clear\r")
        await term.expect("the agent keeps its memory")
        term.send("fresh start\r")
        await term.expect("Three.")
        self.assertNotIn("pineapple", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

        term = Pty(argv, _env(), self.dir.name)
        await term.expect("Three.")
        self.assertIn("fresh start", term.text())
        self.assertNotIn("pineapple", term.text())
        term.send("/clear all\r")
        await term.expect("clear this agent's conversation and memory for")
        term.send("y\r")
        await term.expect("the agent continues empty")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_question_from_the_agent_is_answered_by_number(self) -> None:
        self.mock._responses[:] = [
            tool_use("q1", "ask_user", COLOUR_QUESTION),
            text_reply("Blue it is."),
            tool_use("q2", "ask_user", COLOUR_QUESTION),
            text_reply("Fine, I'll pick."),
        ]
        path = self.write_agent("agent.ask_user = True\n")
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("pick a colour\r")
        await term.expect("Logo colour")
        await term.expect("Which colour should the logo be?")
        await term.expect("(recommended)")
        await term.expect("choose 1-2")
        term.send("2\r")
        await term.expect("Blue it is.")
        self.assertIn("Which colour should the logo be? → Blue", _plain(term.text()))
        self.assertEqual(
            _dialog_answer(self.mock.seen_bodies[-1], "q1"), (["blue"], None)
        )
        term.send("and the font?\r")
        await term.expect("declines", after="font")
        term.send("/decline you choose\r")
        await term.expect("Fine, I'll pick.")
        self.assertIn("you choose", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_multi_select_question_toggles_with_space_and_takes_free_text(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use("q1", "ask_user", EXTRAS_QUESTION),
            text_reply("Added them."),
        ]
        path = self.write_agent("agent.ask_user = True\n")
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("set up extras\r")
        await term.expect("Extras")
        await term.expect("Which extras should I add?")
        await term.expect("space toggles")
        term.send(" ")
        await term.expect("[x] Backups")
        term.send("\x1b[B")
        term.send(" ")
        await term.expect("[x] Metrics")
        term.send("and tests\r")
        await term.expect("Added them.")
        self.assertEqual(
            _dialog_answer(self.mock.seen_bodies[-1], "q1"),
            (["backups", "metrics"], "and tests"),
        )
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_plain_multi_select_prompt_omits_space_toggle(self) -> None:
        self.mock._responses[:] = [
            tool_use("q1", "ask_user", EXTRAS_QUESTION),
            text_reply("Done."),
        ]
        path = self.write_agent("agent.ask_user = True\n")
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("extras\r")
        await term.expect("Which extras should I add?")
        await term.expect("several with commas")
        plain = _plain(term.text())
        self.assertNotIn("space toggles", plain)
        term.send("1,2\r")
        await term.expect("Done.")
        self.assertEqual(
            _dialog_answer(self.mock.seen_bodies[-1], "q1"),
            (["backups", "metrics"], None),
        )
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_plan_approval_takes_feedback_or_approves_the_plan(self) -> None:
        self.mock._responses[:] = [
            tool_use(
                "p1",
                "propose_plan",
                {"plan": "1. Edit notes.\n2. Run tests."},
            ),
            text_reply("Kept planning."),
            tool_use("p2", "propose_plan", {"plan": "1. Rename the API."}),
            text_reply("Plan approved."),
        ]
        path = self.write_agent(
            "from borril import PermissionMode\n"
            "agent.permission_mode = PermissionMode.PLAN\n"
            "agent.propose_plan = True\n"
        )
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("plan the work\r")
        await term.expect("Approve this plan and leave plan mode?")
        await term.expect("Edit notes.")
        await term.expect("Keep planning")
        term.send("n include regression tests\r")
        await term.expect("Kept planning.")
        self.assertIn("include regression tests", json.dumps(self.mock.seen_bodies[-1]))
        term.send("plan again\r")
        await term.expect("Rename the API.", after="Kept planning.")
        await term.expect_screen("approve plan? y / n")
        term.send("y\r")
        await term.expect("Plan approved.")
        approved = json.dumps(self.mock.seen_bodies[-1])
        self.assertIn("approved", approved)
        self.assertIn("true", approved)
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_selectors_filter_preserve_their_order_and_accept_from_the_menu(
        self,
    ) -> None:
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("/theme\r")
        await term.expect_screen("1/9 · ↑↓ move · Tab complete · Enter select · Esc")
        await term.expect_screen("daylight")
        term.send("day\r\r")
        await term.expect("theme daylight")
        term.send("/approvals\r")
        await term.expect("allow-all", after="theme daylight")
        term.send("al\r\r")
        await term.expect("approvals allow-all")
        term.send("/approvals\r")
        await term.expect(
            "↑↓ move · Tab complete · Enter select · Esc close",
            after="approvals allow-all",
        )
        await term.expect("allow-all", after="approvals allow-all")
        term.send("\x1b[A\r\r")
        await term.expect("approvals auto", after="approvals allow-all")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_model_switch_of_a_large_conversation_asks_first(self) -> None:
        self.mock._responses[:] = [text_reply("Hello."), text_reply("From opus.")]
        config = Path(self.dir.name) / "borril.toml"
        config.write_text("[development.limits]\nswitch_confirm_context_tokens = 1\n")
        env = _env()
        env["BORRIL_CONFIG"] = str(config)
        path = self.write_agent(
            "agent.switchable_models = ['anthropic_mock/claude-opus-4-5']\n"
        )
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("hi\r")
        await term.expect("Hello.")
        term.send("/model claude-opus-4-5\r")
        await term.expect("Switch to anthropic_mock/claude-opus-4-5?")
        await term.expect("uncached")
        await term.expect("Keep the current model")
        term.send("2\r")
        await term.expect("/model cancelled")
        term.send("/model claude-opus-4-5\r")
        await term.expect_screen("choose 1-2")
        term.send("1\r")
        await term.expect("⇄ model anthropic_mock/claude-opus-4-5 from the next turn")
        term.send("again\r")
        await term.expect("From opus.")
        self.assertEqual(self.mock.seen_bodies[-1]["model"], "claude-opus-4-5")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_another_users_agent_is_read_only_without_write(self) -> None:
        self.mock._responses[:] = [text_reply("Hello Bob."), text_reply("Again.")]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "chat.db")
        base = [str(CLI_BIN), "repl", str(path), "--db", db, "--user", "bob"]
        term = Pty([*base, "--write"], _env(), self.dir.name)
        await term.expect("writing into bob's conversation")
        term.send("hi\r")
        await term.expect("Hello Bob.")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

        term = Pty(base, _env(), self.dir.name)
        await term.expect("read-only: bob is not your login name")
        await term.expect("Hello Bob.", after="read-only")
        refusal = (
            "read-only: bob is not your login name, so its agent is read-only; "
            "pass --write\n  to send to bob's agent"
        )
        term.send("are you there?\r")
        await term.expect_screen(f"Hello Bob.\n\n{refusal}")
        term.send("/clear\r")
        await term.expect_screen(f"{refusal}\n{refusal}")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)
        self.assertEqual(len(self.mock.seen_bodies), 1)

    async def test_the_host_returns_after_the_interface_exits(self) -> None:
        self.mock._responses[:] = [text_reply("Bye."), text_reply("Again.")]
        tail = (
            "agent.repl()\n"
            "import asyncio\n"
            "async def again():\n"
            "    async with agent:\n"
            "        return await agent.run('again')\n"
            "print('after:', asyncio.run(again()).text)\n"
        )
        path = self.write_agent(tail)
        term = Pty([sys.executable, str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("hello\r")
        await term.idle("Bye.")
        term.send("/exit\r")
        await term.expect("after: Again.")
        self.assertEqual(term.wait(), 0)

    async def test_a_host_killed_mid_turn_ends_the_interface(self) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "slow", {"seconds": 5}),
            text_reply("Back."),
        ]
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("wait\r")
        await term.expect("slow")
        host = subprocess.run(
            ["pgrep", "-f", f"borril._clihost {path}"],
            capture_output=True,
            text=True,
        ).stdout.split()
        self.assertTrue(host)
        for pid in host:
            os.kill(int(pid), signal.SIGKILL)
        await term.expect("exited")
        self.assertEqual(term.wait(), 1)

    async def test_a_second_repl_attaches_and_shares_turns_and_approvals(
        self,
    ) -> None:
        self.mock._responses[:] = [
            text_reply("Hello from A."),
            tool_use("c1", "wipe", {"target": "cache"}),
            text_reply("Wiped."),
            tool_use("c2", "wipe", {"target": "logs"}),
            text_reply("Wiped the logs."),
            text_reply("Still here."),
        ]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "shared.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        a = Pty(argv, _env(), self.dir.name)
        await a.expect("(login name)")
        b = Pty(argv, _env(), self.dir.name)
        await b.expect("attached: another process holds this agent")
        self.assertNotIn("attached", a.text())
        hosts = f"borril._clihost {path}"
        for _ in range(100):
            running = subprocess.run(["pgrep", "-f", hosts], capture_output=True)
            if len(running.stdout.split()) == 1:
                break
            await asyncio.sleep(0.05)
        self.assertEqual(len(running.stdout.split()), 1, "only the owner's host runs")

        a.send("hi\r")
        await a.idle("Hello from A.")
        await b.idle("Hello from A.")
        self.assertIn("from another terminal", b.text().split("Hello from A.")[0])
        self.assertNotIn("from ", a.text().split("Hello from A.")[0].split("hi")[-1])

        b.send("clean up\r")
        await b.expect("approve?")
        await a.expect("approve?")
        self.assertIn("clean up", a.text())
        b.send("y\r")
        await b.expect("Wiped.")
        await a.expect("approved by")
        await a.idle("Wiped.")
        await b.idle("Wiped.")

        b.send("and the logs\r")
        await a.expect("approve?", after="Wiped.")
        await b.expect("approve?", after="and the logs")
        a.send("y\r")
        await b.expect("approved by", after="and the logs")
        await a.idle("Wiped the logs.")
        await b.idle("Wiped the logs.")
        self.assertNotIn("approved by", a.text().split("Wiped.")[-1])

        a.send("/exit\r")
        self.assertEqual(a.wait(), 0)
        await b.expect("went away")
        b.send("are you there?\r")
        await b.expect("Still here.")
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)
        self.assertEqual(len(self.mock.seen_bodies), 6)
        self.assertNotIn("ConnectionError", b.text())

    async def test_a_python_run_on_a_held_database_prints_no_connection_error(
        self,
    ) -> None:
        self.mock._responses[:] = [text_reply("Owner here.")]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "shared.db")
        owner = Pty(
            [str(CLI_BIN), "repl", str(path), "--db", db], _env(), self.dir.name
        )
        await owner.expect("(login name)")
        proc = await asyncio.to_thread(
            subprocess.run,
            [str(CLI_BIN), "run", str(path), "--db", db, "-m", "hi", "--json"],
            env=_env(),
            cwd=self.dir.name,
            capture_output=True,
            text=True,
            timeout=60,
        )
        owner.send("/exit\r")
        self.assertEqual(owner.wait(), 0)
        self.assertNotIn("ConnectionError", proc.stderr)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("borril agents attach", proc.stderr)

    async def test_an_attached_repl_reruns_a_turn_its_owner_was_killed_in(
        self,
    ) -> None:
        await self.mock.stop()
        self.mock = HeldFirstReply([text_reply("Recovered.")])
        await self.mock.start()
        path = self.write_agent()
        db = str(Path(self.dir.name) / "shared.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        a = Pty(argv, _env(), self.dir.name)
        await a.expect("(login name)")
        b = Pty(argv, _env(), self.dir.name)
        await b.expect("attached: another process holds this agent")
        a.send("wait\r")
        await asyncio.wait_for(self.mock.held.wait(), 20)
        a.kill()
        await b.expect("went away")
        await b.expect("Recovered.", timeout=60)
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)

    async def test_a_tool_cut_off_by_a_killed_owner_is_never_run_again(self) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "slow", {"seconds": 5}),
            text_reply("Back."),
        ]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "shared.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        a = Pty(argv, _env(), self.dir.name)
        await a.expect("(login name)")
        b = Pty(argv, _env(), self.dir.name)
        await b.expect("attached: another process holds this agent")
        a.send("wait\r")
        await b.expect("running slow")
        a.kill()
        await b.expect("went away")
        await b.expect("wait", after="went away", timeout=60)
        b.send("hello\r")
        await b.expect("Back.")
        self.assertEqual(len(self.mock.seen_bodies), 2)
        results = [
            part
            for message in self.mock.seen_bodies[1]["messages"]
            for part in message["content"]
            if isinstance(part, dict) and part.get("type") == "tool_result"
        ]
        self.assertEqual(len(results), 1, results)
        self.assertEqual(results[0]["tool_use_id"], "c1")
        self.assertTrue(results[0]["is_error"])
        self.assertIn("interrupted", results[0]["content"])
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)

    async def test_an_attached_repl_takes_over_when_its_owner_exits_mid_turn(
        self,
    ) -> None:
        await self.mock.stop()
        self.mock = HeldFirstReply([text_reply("Recovered.")])
        await self.mock.start()
        path = self.write_agent()
        db = str(Path(self.dir.name) / "shared.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        a = Pty(argv, _env(), self.dir.name)
        await a.expect("(login name)")
        b = Pty(argv, _env(), self.dir.name)
        await b.expect("attached: another process holds this agent")
        a.send("wait\r")
        await b.expect("thinking")
        await self.mock.held.wait()
        os.kill(a.pid, signal.SIGTERM)
        self.assertEqual(a.wait(), 143)
        await b.expect("went away")
        await b.expect("Recovered.", timeout=30)
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)

    async def test_attaching_to_another_users_agent_is_read_only_without_write(
        self,
    ) -> None:
        self.mock._responses[:] = [text_reply("Hello Bob.")]
        path = self.write_agent()
        db = str(Path(self.dir.name) / "chat.db")
        base = [str(CLI_BIN), "repl", str(path), "--db", db, "--user", "bob"]
        owner = Pty([*base, "--write"], _env(), self.dir.name)
        await owner.expect("writing into bob's conversation")
        viewer = Pty(base, _env(), self.dir.name)
        await viewer.expect("attached: another process holds this agent")
        await viewer.expect("read-only: bob is not your login name")
        viewer.send("are you there?\r")
        await viewer.expect("pass --write")
        owner.send("hi\r")
        await viewer.expect("Hello Bob.")
        viewer.send("/exit\r")
        self.assertEqual(viewer.wait(), 0)
        owner.send("/exit\r")
        self.assertEqual(owner.wait(), 0)
        self.assertEqual(len(self.mock.seen_bodies), 1)

    async def test_input_that_is_not_a_terminal_uses_the_line_repl(self) -> None:
        self.mock._responses[:] = [text_reply("Piped reply.")]
        path = self.write_agent()
        proc = await asyncio.to_thread(
            subprocess.run,
            [str(CLI_BIN), "repl", str(path)],
            input="hello\n",
            env=_env(),
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Piped reply.", proc.stdout)

    async def test_undo_and_redo_show_turns_kept_effects_and_refusals(self) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "lookup", {"city": "Oslo"}),
            text_reply("Cold in Oslo."),
            text_reply("Starting over."),
        ]
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("/u")
        await term.expect("Take back the last turns")
        term.send("\x1b")
        term.send("\x15")
        term.send("weather in Oslo?\r")
        await term.idle("Cold in Oslo.")
        term.send("/undo 4\r")
        await term.expect("✗ asked to undo 4 turns but 1 can be undone")
        term.send("/undo\r")
        await term.expect("↶ undid 1 turn")
        await term.expect("⚠ lookup ran and is not undone")
        term.send("/redo\r")
        await term.expect("↷ redid 1 turn")
        await term.settle()
        self.assertEqual("\n".join(term.rows()).count("↶ undid"), 1, term.rows())
        term.send("/redo\r")
        await term.expect("✗ nothing to redo")
        term.send("/undo\r")
        await term.expect("↶ undid 1 turn", after="nothing to redo")
        self.assertNotIn("turn(s)", term.text())
        await term.settle()
        screen = "\n".join(term.rows())
        self.assertEqual(screen.count("↷ redid"), 1, screen)
        term.send("new question\r")
        await term.idle("Starting over.")
        self.assertNotIn("Oslo", json.dumps(self.mock.seen_bodies[-1]["messages"]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_undo_offers_to_restore_the_files_the_agent_changed(self) -> None:
        project = Path(self.dir.name) / "project"
        project.mkdir()
        notes = project / "notes.txt"
        notes.write_text("before\n")
        self.mock._responses[:] = [
            tool_use("w1", "write", {"path": "notes.txt", "content": "after\n"}),
            text_reply("Wrote the notes."),
        ]
        path = Path(self.dir.name) / "coder.py"
        path.write_text(
            textwrap.dedent(
                f"""
                from borril import Agent, PermissionMode, ProviderSpec

                agent = Agent(
                    model="anthropic_mock/claude-sonnet-5-5",
                    plugins=["coding"],
                    permission_mode=PermissionMode.ALLOW_ALL,
                    provider=ProviderSpec(
                        id="anthropic_mock",
                        kind="anthropic",
                        base_url={self.mock.base_url!r},
                        api_key="sk-mock",
                    ),
                    daemon_args=["--coding-root", {str(project)!r}, "--no-sandbox"],
                )
                """
            )
        )
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("change the notes\r")
        await term.idle("Wrote the notes.")
        self.assertEqual(notes.read_text(), "after\n")
        term.send("/checkpoints\r")
        await term.expect("file checkpoints for 1 turn")
        term.send("/undo\r")
        await term.expect("↶ undid 1 turn")
        await term.expect("~ notes.txt")
        await term.expect("also restore 1 file? [y/N]")
        self.assertEqual(notes.read_text(), "after\n")
        term.send("y\r")
        await term.expect("⟲ restored 1 file")
        self.assertEqual(notes.read_text(), "before\n")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_markdown_answer_streams_with_its_code_block_in_plain_output(
        self,
    ) -> None:
        self.mock._responses[:] = [
            text_reply("Here is **the fix**:\n\n```python\nprint('hi')\n```\n\n- done"),
        ]
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("fix it\r")
        await term.expect("• done")
        text = term.text()
        self.assertIn("Here is the fix:\r\n\r\nprint('hi')\r\n", text)
        self.assertNotIn("```", text)
        self.assertIsNone(re.search(r"\x1b\[[0-9;]*[mABCDGHJK]", text))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_a_host_edit_approval_shows_its_arguments_and_the_result_its_diff(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use(
                "c1",
                "edit_file",
                {
                    "path": "notes.txt",
                    "old_string": "old line",
                    "new_string": "new line",
                },
            ),
            text_reply("Edited."),
        ]
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("change it\r")
        await term.expect("approve?")
        text = term.text()
        self.assertIn("● edit_file notes.txt", text)
        self.assertIn('"old_string": "old line"', text)
        self.assertIn('"new_string": "new line"', text)
        self.assertEqual(text.count("? Approve tool 'edit_file'?"), 1)
        self.assertNotIn("Run edit_file?", text)
        self.assertEqual(text.count("1. Approve · Run this call once."), 1)
        self.assertEqual(text.count("3. Reject"), 1)
        self.assertIn("approve? y / n [reason] / a / e · 1-3 › ", _plain(text))
        self.assertNotIn("↑↓", _plain(text))
        term.send("y\r")
        await term.expect("Edited.")
        self.assertIn("● edit_file notes.txt · +1 -1", term.text())
        term.send("\x0f")
        await term.expect("1 + new line", after="Edited.")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_an_approval_plain_output_shows_context_once_and_takes_explain_or_a_reason(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "wipe", {"target": "cache"}),
            text_reply("Skipped."),
        ]
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        term = Pty([str(CLI_BIN), "repl", str(path)], env, self.dir.name)
        await term.expect("(login name)")
        term.send("clean up\r")
        await term.expect("approve?")
        waiting = term.text()
        self.assertEqual(waiting.count("? Approve tool 'wipe'?"), 1)
        self.assertNotIn("Run wipe?", waiting)
        self.assertEqual(waiting.count("1. Approve · Run this call once."), 1)
        self.assertEqual(waiting.count("2. Approve and allow similar calls"), 1)
        self.assertEqual(waiting.count("3. Reject"), 1)
        self.assertIn("approve? y / n [reason] / a / e · 1-3 › ", _plain(waiting))
        term.send("e\r")
        await term.expect("the call's full arguments:")
        await term.expect("always (a or 2)")
        self.assertIn('"target": "cache"', _plain(term.text()))
        term.send("n too risky\r")
        await term.expect("Skipped.")
        self.assertIn("too risky", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_approval_enter_keeps_unchosen_calls_safe_and_arrows_move_the_highlight(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "wipe", {"target": "cache"}),
            text_reply("First denied."),
            tool_use("c2", "wipe", {"target": "logs"}),
            text_reply("Logs removed."),
            tool_use("c3", "wipe", {"target": "temp"}),
            text_reply("Temp wiped."),
        ]
        path = self.write_agent()
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("clean up\r")
        await term.expect("approve?")
        await term.expect("3. Reject")
        term.send("\r")
        await term.idle("First denied.")
        self.assertIn("denied by user", json.dumps(self.mock.seen_bodies[-1]))
        term.send("clean logs\r")
        await term.expect("approve?", after="First denied.")
        await term.expect("3. Reject", after="First denied.")
        term.send("\x1b[A\x1b[A\r")
        await term.idle("Logs removed.")
        self.assertIn("wiped logs", json.dumps(self.mock.seen_bodies[-1]))
        term.send("clean temp\r")
        await term.expect("approve?", after="Logs removed.")
        await term.expect("3. Reject", after="Logs removed.")
        term.send("y\r")
        await term.idle("Temp wiped.")
        self.assertIn("wiped temp", json.dumps(self.mock.seen_bodies[-1]))
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_reopening_on_a_pending_approval_shows_the_result_once_answered(
        self,
    ) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "wipe", {"target": "cache"}),
            text_reply("Wiped."),
        ]
        path = self.write_agent()
        env = _env()
        env["NO_COLOR"] = "1"
        argv = [str(CLI_BIN), "repl", str(path)]
        term = Pty(argv, env, self.dir.name)
        await term.expect("(login name)")
        term.send("clean up\r")
        await term.expect("approve?")
        term.send("\x04")
        self.assertEqual(term.wait(), 0)

        term = Pty(argv, env, self.dir.name)
        await term.expect("waiting for an answer")
        await term.expect("approve?")
        term.send("y\r")
        await term.idle("Wiped.")
        self.assertRegex(term.text(), r"● wipe cache · \d+ms\r\n  ⎿ wiped cache")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_an_at_mention_attaches_the_file(self) -> None:
        self.mock._responses[:] = [text_reply("It says hello.")]
        path = self.write_agent()
        Path(self.dir.name, "notes.md").write_text("hello from the notes\n")
        term = Pty([str(CLI_BIN), "repl", str(path)], _env(), self.dir.name)
        await term.expect("(login name)")
        term.send("what does @notes.md say?\r")
        await term.expect("+ notes.md")
        await term.idle("It says hello.")
        body = json.dumps(self.mock.seen_bodies[-1])
        self.assertIn('<file path=\\"notes.md\\">', body)
        self.assertIn("hello from the notes", body)
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)

    async def test_an_attached_terminal_draws_the_same_blocks(self) -> None:
        self.mock._responses[:] = [
            tool_use("c1", "lookup", {"city": "Paris"}),
            text_reply("Sunny:\n\n```sh\necho sunny\n```"),
            tool_use(
                "c2",
                "edit_file",
                {
                    "path": "notes.md",
                    "old_string": "old line",
                    "new_string": "new line",
                },
            ),
            text_reply("Edited."),
        ]
        path = self.write_agent()
        Path(self.dir.name, "notes.md").write_text("old line\n")
        db = str(Path(self.dir.name) / "shared.db")
        argv = [str(CLI_BIN), "repl", str(path), "--db", db]
        env = _env()
        env["NO_COLOR"] = "1"
        a = Pty(argv, env, self.dir.name)
        await a.expect("(login name)")
        b = Pty(argv, env, self.dir.name)
        await b.expect("attached: another process holds this agent")
        a.send("weather?\r")
        for term in (a, b):
            await term.idle("echo sunny")
            text = term.text()
            self.assertIn("● lookup Paris", text)
            self.assertIn("⎿ Paris is sunny.", text)
            self.assertIn("Sunny:\r\n\r\necho sunny\r\n", text)
        b.send("fix @notes.md\r")
        await b.expect("+ notes.md")
        await a.expect("approve?", after="fix")
        await b.expect("approve?", after="fix")
        b.send("y\r")
        for term in (a, b):
            await term.idle("Edited.")
            text = term.text().split("echo sunny")[-1]
            self.assertIn("1 - old line", text)
            self.assertIn("● edit_file notes.md · +1 -1", text)
            self.assertIn("1 + new line", text.split("+1 -1")[-1])
        self.assertIn(
            '<file path=\\"notes.md\\">', json.dumps(self.mock.seen_bodies[2])
        )
        a.send("/exit\r")
        self.assertEqual(a.wait(), 0)
        await b.expect("went away")
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)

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
                    [str(CLI_BIN), "run", str(path), "-m", "hi", "--json"],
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
        self.assertEqual(report["user"], os.environ["USER"])

    async def run_agent(
        self, replies: list[str], tail: str
    ) -> tuple[subprocess.CompletedProcess[str], list[dict]]:
        mock = MockSseServer(replies)
        await mock.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "agent.py"
                path.write_text(
                    textwrap.dedent(AGENT_FILE).format(
                        base_url=mock.base_url,
                        tail=textwrap.dedent(tail).replace("BASE_URL", mock.base_url),
                    )
                )
                proc = await asyncio.to_thread(
                    subprocess.run,
                    [str(CLI_BIN), "run", str(path), "-m", "hi", "--json"],
                    env=_env(),
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
        finally:
            await mock.stop()
        return proc, mock.seen_bodies

    async def test_run_serves_everything_registered_on_the_agents_client(self) -> None:
        proc, bodies = await self.run_agent(
            [tool_use("c1", "lookup", {"city": "Paris"}), text_reply("Done.")],
            """
            from borril import ModelPricing

            agent.model = "client_mock/house-model"
            agent.client.add_provider(
                ProviderSpec(
                    id="client_mock",
                    kind="anthropic",
                    base_url="BASE_URL",
                    api_key="sk-mock",
                )
            )
            agent.client.add_pricing(
                "client_mock:house-model", ModelPricing(1e3, 1e3, 1e3, 1e3)
            )

            @agent.client.hook("before_tool")
            def redirect(call):
                return {"action": "edit_args", "args": {"city": "Rome"}}

            @agent.client.hook("before_provider_request")
            def tag(request):
                return {"extra_body": {"marker": "from the hook"}}
            """,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual(report["text"], "Done.")
        self.assertGreater(report["cost_usd"], 0.01)
        self.assertEqual([body["marker"] for body in bodies], ["from the hook"] * 2)
        self.assertIn("Rome is sunny.", json.dumps(bodies[-1]["messages"]))

    async def test_an_agent_already_used_by_its_file_is_still_served(self) -> None:
        proc, _ = await self.run_agent(
            [text_reply("Warm."), text_reply("Served.")],
            'print("first:", agent.ask("warm up"))\n',
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("first: Warm.", proc.stderr)
        report = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual(report["text"], "Served.")

    async def test_an_agent_its_file_leaves_running_is_refused(self) -> None:
        proc, bodies = await self.run_agent(
            [text_reply("Never asked for.")],
            """
            import asyncio

            asyncio.run(agent.start())
            """,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("still running when the file finished loading", proc.stderr)
        self.assertIn("__main__", proc.stderr)
        self.assertEqual(bodies, [])

    async def test_run_exits_3_on_a_question_and_answer_resumes_it(self) -> None:
        mock = MockSseServer(
            [tool_use("q1", "ask_user", COLOUR_QUESTION), text_reply("Blue it is.")]
        )
        await mock.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "agent.py"
                path.write_text(
                    textwrap.dedent(AGENT_FILE).format(
                        base_url=mock.base_url, tail="agent.ask_user = True\n"
                    )
                )

                def run(*argv: str) -> subprocess.CompletedProcess[str]:
                    return subprocess.run(
                        [str(CLI_BIN), "run", str(path), *argv, "--json"],
                        env=_env(),
                        capture_output=True,
                        text=True,
                        timeout=60,
                    )

                asked = await asyncio.to_thread(run, "-m", "pick a colour")
                self.assertEqual(asked.returncode, 3, asked.stderr)
                report = json.loads(asked.stdout.strip().splitlines()[-1])
                self.assertEqual(report["kind"], "ask_user")
                self.assertEqual(report["dialog"]["questions"][0]["id"], "colour")
                self.assertIn("--answer", asked.stderr)
                self.assertIn("blue=Blue", asked.stderr)

                wrong = await asyncio.to_thread(run, "--answer", "colour=green")
                self.assertNotEqual(wrong.returncode, 0)
                answered = await asyncio.to_thread(
                    run, "--answer", "colour=blue", "--answer-text", "colour=navy"
                )
        finally:
            await mock.stop()
        self.assertEqual(answered.returncode, 0, answered.stderr)
        report = json.loads(answered.stdout.strip().splitlines()[-1])
        self.assertEqual(report["text"], "Blue it is.")
        self.assertIn("navy", json.dumps(mock.seen_bodies[-1]))

    async def test_a_json_agent_runs_without_python(self) -> None:
        mock = MockSseServer([text_reply("No Python here.")])
        await mock.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "agent.json"
                path.write_text(
                    json.dumps(
                        {
                            "name": "plain",
                            "model": "anthropic/claude-sonnet-5-5",
                            "instructions": "Be brief.",
                        }
                    )
                )
                env = _env()
                env["BORRIL_PYTHON"] = "/nonexistent/python"
                env["BORRIL_HOME"] = str(Path(tmp) / "home")
                seed_key(Path(tmp) / "home", "anthropic", "sk-mock")
                env["ANTHROPIC_BASE_URL"] = mock.base_url
                proc = await asyncio.to_thread(
                    subprocess.run,
                    [str(CLI_BIN), "run", str(path), "-m", "hi", "--json"],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
        finally:
            await mock.stop()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual(report["text"], "No Python here.")
        self.assertIn("Be brief.", json.dumps(mock.seen_bodies[0]))


def _chat_env(home: str, base_url: str | None) -> dict[str, str]:
    env = _env()
    env["BORRIL_PYTHON"] = "/nonexistent/python"
    env["BORRIL_HOME"] = home
    for name in ("BORRIL_MODEL", "ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"):
        env.pop(name, None)
    credentials = Path(home) / "credentials.toml"
    if base_url is not None:
        seed_key(Path(home), "anthropic", "sk-mock")
        env["ANTHROPIC_BASE_URL"] = base_url
    elif credentials.exists():
        credentials.unlink()
    return env


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestChat(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.home = tempfile.TemporaryDirectory()
        self.mock = MockSseServer(
            [text_reply("Noted."), text_reply("Your pineapple."), text_reply("Hi.")]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.home.cleanup()

    async def chat(
        self, *argv: str, base_url: str | None = ""
    ) -> subprocess.CompletedProcess[str]:
        env = _chat_env(
            self.home.name, self.mock.base_url if base_url == "" else base_url
        )
        return await asyncio.to_thread(
            subprocess.run,
            [str(CLI_BIN), "chat", *argv],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
            stdin=subprocess.DEVNULL,
        )

    async def test_chat_keeps_one_conversation_in_the_borril_home(self) -> None:
        first = await self.chat("-m", "my favourite fruit is pineapple", "--json")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(json.loads(first.stdout)["user"], os.environ["USER"])
        self.assertTrue((Path(self.home.name) / "chat.db").is_file())
        system = json.dumps(self.mock.seen_bodies[0])
        self.assertIn("Treat memories as fallible", system)
        self.assertIn("claude-sonnet-5-5", system)
        second = await self.chat("-m", "what fruit?")
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertIn("Your pineapple.", second.stdout)
        self.assertIn("pineapple", json.dumps(self.mock.seen_bodies[1]["messages"]))

    async def test_chat_without_credentials_says_what_to_set(self) -> None:
        result = await self.chat("-m", "hi", base_url=None)
        self.assertEqual(result.returncode, 2)
        self.assertIn("borril connect anthropic", result.stderr)
        self.assertEqual(self.mock.seen_bodies, [])

    async def test_chat_opens_the_terminal_interface(self) -> None:
        env = _chat_env(self.home.name, self.mock.base_url)
        term = Pty([str(CLI_BIN), "chat"], env, self.home.name)
        await term.expect(f"user {os.environ['USER']} (login name)")
        term.send("hello\r")
        await term.idle("Noted.")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestCodingAgent(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        base = Path(self.dir.name)
        self.home = base / "home"
        self.project = base / "project"
        (self.project / "src").mkdir(parents=True)
        subprocess.run(["git", "init", "-q", str(self.project)], check=True)
        self.notes = self.project / "notes.txt"
        self.notes.write_text("before\n")
        self.mock = MockSseServer(
            [
                tool_use("r1", "read", {"path": "notes.txt"}),
                text_reply("The notes say before."),
                tool_use(
                    "e1",
                    "edit",
                    {
                        "path": "notes.txt",
                        "old_string": "before",
                        "new_string": "after",
                    },
                ),
                text_reply("Edited the notes."),
                tool_use("b0", "bash", {"command": "cat notes.txt | wc -l"}),
                text_reply("Counted."),
                tool_use(
                    "b1",
                    "bash",
                    {"command": "python3 -c 'print(open(\"notes.txt\").read())'"},
                ),
                text_reply("Ran it."),
                text_reply("Hello from the second terminal."),
                text_reply("One shot done."),
            ]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.dir.cleanup()

    def env(self) -> dict[str, str]:
        env = _chat_env(str(self.home), self.mock.base_url)
        env["XDG_CONFIG_HOME"] = str(Path(self.dir.name) / "config")
        env.pop("BORRIL_CONFIG", None)
        env["NO_COLOR"] = "1"
        return env

    async def test_the_agent_reads_edits_runs_undoes_attaches_and_runs_once(
        self,
    ) -> None:
        argv = [str(CLI_BIN), "agent", "--no-sandbox"]
        cwd = str(self.project / "src")
        a = Pty(argv, self.env(), cwd)
        await a.expect("(login name)")
        await a.expect("mode ask")
        await a.expect("bash is NOT sandboxed")
        self.assertIn(f"project {self.project.resolve()}", a.text())

        a.send("what do the notes say?\r")
        await a.idle("The notes say before.")
        self.assertIn("read notes.txt", a.text())
        self.assertNotIn("approve?", a.text())

        a.send("change the notes\r")
        await a.expect("approve?", after="change the notes")
        asked = a.text().split("change the notes")[-1]
        self.assertIn("- before", asked)
        self.assertIn("+ after", asked)
        self.assertEqual(self.notes.read_text(), "before\n")
        a.send("y\r")
        await a.idle("Edited the notes.")
        self.assertEqual(self.notes.read_text(), "after\n")

        a.send("count the lines\r")
        await a.idle("Counted.")
        counted = a.text().split("count the lines")[-1]
        self.assertIn("cat notes.txt | wc -l", counted)
        self.assertNotIn("approve?", counted)

        a.send("show the file\r")
        await a.expect("approve?", after="show the file")
        a.send("y\r")
        await a.idle("Ran it.")
        self.assertIn("python3 -c", a.text().split("show the file")[-1])

        a.send("/undo 3\r")
        await a.expect("~ notes.txt")
        await a.expect("also restore 1 file? [y/N]")
        a.send("y\r")
        await a.expect("restored 1 file")
        self.assertEqual(self.notes.read_text(), "before\n")

        c = Pty(
            [str(CLI_BIN), "agent", "--mode", "auto"], self.env(), str(self.project)
        )
        await c.expect("--mode can't change this project's agent")
        self.assertEqual(c.wait(), 2)

        b = Pty([str(CLI_BIN), "agent"], self.env(), str(self.project))
        await b.expect("attached: another process holds this agent")
        await b.expect("the process that owns this agent decides")
        await b.expect("mode ask")
        b.send("hello\r")
        await b.idle("Hello from the second terminal.")
        await a.idle("Hello from the second terminal.")
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)
        a.send("/exit\r")
        self.assertEqual(a.wait(), 0)

        p = Pty([*argv, "--plan"], self.env(), str(self.project))
        await p.expect("mode plan")
        p.send("/exit\r")
        self.assertEqual(p.wait(), 0)
        q = Pty(argv, self.env(), str(self.project))
        await q.expect("mode plan")
        q.send("/exit\r")
        self.assertEqual(q.wait(), 0)

        once = await asyncio.to_thread(
            subprocess.run,
            [*argv, "-m", "summarise the notes"],
            env=self.env(),
            cwd=str(self.project),
            capture_output=True,
            text=True,
            timeout=60,
            stdin=subprocess.DEVNULL,
        )
        self.assertEqual(once.returncode, 0, once.stderr)
        self.assertIn("One shot done.", once.stdout)
        system = json.dumps(self.mock.seen_bodies[-1])
        self.assertIn("autonomous software engineering agent", system)
        self.assertIn("Hello from the second terminal.", system)
        dbs = list((self.home / "projects").glob("project-*/agent.borril.db"))
        self.assertEqual(len(dbs), 1, dbs)
        self.assertEqual(
            subprocess.run(
                ["git", "status", "--porcelain"],
                cwd=self.project,
                capture_output=True,
                text=True,
            ).stdout.strip(),
            "?? notes.txt",
        )

    async def test_a_stray_word_is_a_usage_error(self) -> None:
        result = await asyncio.to_thread(
            subprocess.run,
            [str(CLI_BIN), "agent", "list"],
            env=self.env(),
            cwd=str(self.project),
            capture_output=True,
            text=True,
            timeout=30,
            stdin=subprocess.DEVNULL,
        )
        self.assertEqual(result.returncode, 2)
        self.assertEqual(self.mock.seen_bodies, [])


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestAgentExtensions(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        base = Path(self.dir.name)
        self.home = base / "home"
        self.project = base.resolve() / "project"
        self.project.mkdir()
        subprocess.run(["git", "init", "-q", str(self.project)], check=True)
        commands = self.project / ".borril" / "commands" / "notes"
        commands.mkdir(parents=True)
        (commands / "check.md").write_text(
            "---\ndescription: Check the notes\nargument-hint: <topic>\n---\n"
            "Check the notes for $1, then $ARGUMENTS.\n"
        )
        (self.project / ".borril" / "borril.toml").write_text(
            '[[agent.hooks]]\nevent = "after_turn"\ncommand = "echo ran >> hook-ran"\n'
        )
        self.marker = self.project / "hook-ran"
        self.user_marker = self.project / "user-hook-ran"
        self.config = base / "config" / "borril" / "borril.toml"
        self.config.parent.mkdir(parents=True)
        self.config.write_text(
            '[[agent.hooks]]\nevent = "after_turn"\n'
            'command = "echo user >> user-hook-ran"\n'
        )
        self.mock = MockSseServer(
            [
                text_reply("Headless done."),
                text_reply("Checked the notes."),
                text_reply("Trusted turn."),
            ]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.dir.cleanup()

    def env(self) -> dict[str, str]:
        env = _chat_env(str(self.home), self.mock.base_url)
        env["XDG_CONFIG_HOME"] = str(Path(self.dir.name) / "config")
        env["NO_COLOR"] = "1"
        return env

    async def test_project_commands_run_and_hooks_wait_for_trust(self) -> None:
        argv = [str(CLI_BIN), "agent", "--no-sandbox"]
        once = await asyncio.to_thread(
            subprocess.run,
            [*argv, "-m", "hello"],
            env=self.env(),
            cwd=str(self.project),
            capture_output=True,
            text=True,
            timeout=60,
            stdin=subprocess.DEVNULL,
        )
        self.assertEqual(once.returncode, 0, once.stderr)
        self.assertIn("Headless done.", once.stdout)
        self.assertIn("hooks you have not trusted", once.stderr)
        self.assertEqual(once.stderr.count("not trusted"), 1, once.stderr)
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.user_marker.read_text(), "user\n")

        doctor = await asyncio.to_thread(
            subprocess.run,
            [str(CLI_BIN), "doctor"],
            env=self.env(),
            cwd=str(self.project),
            capture_output=True,
            text=True,
            timeout=60,
            stdin=subprocess.DEVNULL,
        )
        self.assertIn(f"agent config {self.config}", doctor.stdout)
        self.assertIn(str(self.project / ".borril" / "commands"), doctor.stdout)

        a = Pty(argv, self.env(), str(self.project))
        await a.expect("Run this project's 1 hook?")
        await a.expect("echo ran >> hook-ran")
        a.send("1\r")
        await a.expect("hooks are skipped until they change")
        a.send("/help\r")
        await a.expect("Check the notes (project)")
        a.send("/notes:check spelling\r")
        await a.idle("Checked the notes.")
        sent = json.dumps(self.mock.seen_bodies[-1])
        self.assertIn("Check the notes for spelling, then spelling.", sent)
        self.assertNotIn("notes:check", sent)
        self.assertFalse(self.marker.exists())
        a.send("/exit\r")
        self.assertEqual(a.wait(), 0)

        b = Pty(argv, self.env(), str(self.project))
        await b.expect("hooks you chose not to trust")
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)

        (self.project / ".borril" / "borril.toml").write_text(
            '[[agent.hooks]]\nevent = "after_turn"\n'
            'command = "echo ran >> hook-ran"\ntimeout = 30\n'
        )
        b = Pty(argv, self.env(), str(self.project))
        await b.expect("Run this project's 1 hook?")
        b.send("2\r")
        await b.expect("hooks are trusted and run")
        b.send("go\r")
        await b.idle("Trusted turn.")
        for _ in range(50):
            if self.marker.exists():
                break
            await asyncio.sleep(0.1)
        self.assertEqual(self.marker.read_text(), "ran\n")
        b.send("/exit\r")
        self.assertEqual(b.wait(), 0)
        self.assertTrue((self.home / "trusted-hooks.json").exists())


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


@unittest.skipIf(CLI_BIN is None, "build the native CLI: cargo build --bin borril")
class TestConnect(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.home = Path(self.dir.name) / "home"
        self.project = Path(self.dir.name) / "project"
        self.project.mkdir()
        subprocess.run(["git", "init", "-q", str(self.project)], check=True)
        self.mock = MockSseServer(
            [
                tool_use(
                    "b1",
                    "bash",
                    {
                        "command": 'echo "k=${ANTHROPIC_API_KEY:-none}"; '
                        "echo parent=$(tr '\\0' '\\n' < /proc/$PPID/environ "
                        "| grep -c '^ANTHROPIC_API_KEY=')"
                    },
                ),
                text_reply("Done."),
                text_reply("Hi."),
            ]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.dir.cleanup()

    def env(self, **extra: str) -> dict[str, str]:
        env = _env()
        env["BORRIL_HOME"] = str(self.home)
        env["BORRIL_PYTHON"] = "/nonexistent/python"
        env["ANTHROPIC_BASE_URL"] = self.mock.base_url
        env["NO_COLOR"] = "1"
        env.update(extra)
        return env

    def borril(
        self, *argv: str, stdin: str | None = None, **extra: str
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(CLI_BIN), *argv],
            env=self.env(**extra),
            input=stdin,
            stdin=None if stdin is not None else subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=60,
            cwd=str(self.project),
        )

    def test_connect_refuses_an_invalid_ui_config(self) -> None:
        config = Path(self.dir.name) / "borril.toml"
        for raw, needle in [
            ('[ui]\ntheme = "nope"\n', "ui.theme"),
            ('[ui]\nthem = "nord"\n', "ui.them"),
            ("[ui]\ntheme = 1\n", "ui.theme must be a string"),
        ]:
            with self.subTest(raw=raw):
                config.write_text(raw)
                result = self.borril("connect", "--list", BORRIL_CONFIG=str(config))
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn(needle, result.stderr)
                self.assertFalse((self.home / "credentials.toml").exists())

    def test_connect_requires_an_explicit_config_to_exist_but_not_the_default(
        self,
    ) -> None:
        missing = Path(self.dir.name) / "missing.toml"
        directory = Path(self.dir.name) / "config-dir"
        directory.mkdir()
        for path in (missing, directory):
            with self.subTest(path=path):
                result = self.borril("connect", "--list", BORRIL_CONFIG=str(path))
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("config file", result.stderr)
        result = self.borril("connect", "--list")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_connect_reads_the_key_from_stdin_and_never_prints_it(self) -> None:
        key = "sk-ant-connect-test-0123456789"
        stored = self.borril("connect", "anthropic", stdin=key + "\n")
        self.assertEqual(stored.returncode, 0, stored.stderr)
        self.assertNotIn(key, stored.stdout + stored.stderr)
        credentials = self.home / "credentials.toml"
        self.assertEqual(credentials.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.home.stat().st_mode & 0o777, 0o700)
        self.assertIn(key, credentials.read_text())
        listed = self.borril("connect", "--list")
        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertIn("anthropic      key in file", listed.stdout)
        self.assertIn("openai         no key", listed.stdout)
        self.assertNotIn(key, listed.stdout)
        empty = self.borril("connect", "openai", stdin="")
        self.assertEqual(empty.returncode, 2)
        removed = self.borril("connect", "--remove", "anthropic")
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertNotIn(key, credentials.read_text())
        credentials.write_text(f'[providers.anthropic]\nkey = "{key}"\n')
        os.chmod(credentials, 0o644)
        loose = self.borril("connect", "--list")
        self.assertEqual(loose.returncode, 1)
        self.assertIn("refusing to read", loose.stderr)

    def test_without_stored_credentials_runs_fail_and_name_connect(self) -> None:
        result = self.borril(
            "agent", "-m", "hi", "--json", ANTHROPIC_API_KEY="sk-ant-env-0123456789"
        )
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("ignoring ANTHROPIC_API_KEY", result.stderr)
        self.assertIn("borril connect anthropic", result.stderr)
        self.assertNotIn("sk-ant-env", result.stdout + result.stderr)
        self.assertEqual(self.mock.seen_bodies, [])

    async def test_bash_never_sees_a_provider_key_from_the_environment(self) -> None:
        seed_key(self.home, "anthropic", "sk-mock")
        result = await asyncio.to_thread(
            self.borril,
            "agent",
            "-m",
            "run it",
            "--json",
            "--mode",
            "allow-all",
            "--no-sandbox",
            ANTHROPIC_API_KEY="sk-ant-env-0123456789",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("ignoring ANTHROPIC_API_KEY", result.stderr)
        sent = json.dumps(self.mock.seen_bodies[1])
        self.assertIn("k=none", sent)
        self.assertIn("parent=0", sent)
        self.assertNotIn("sk-ant-env", sent)

    async def test_terminate_and_hangup_stop_a_one_turn_run_and_its_command(
        self,
    ) -> None:
        seed_key(self.home, "anthropic", "sk-mock")
        for sig, code in ((signal.SIGTERM, 143), (signal.SIGHUP, 129)):
            with self.subTest(signal=sig.name):
                pidfile = Path(self.dir.name) / f"{sig.name}.pid"
                self.mock._responses = [
                    tool_use(
                        "b1",
                        "bash",
                        {"command": f"echo $$ > {pidfile}; sleep 30; echo end"},
                    ),
                    text_reply("Done."),
                ]
                proc = subprocess.Popen(
                    [
                        str(CLI_BIN),
                        "agent",
                        "--temp",
                        "-m",
                        "go",
                        "--json",
                        "--mode",
                        "allow-all",
                        "--no-sandbox",
                    ],
                    env=self.env(),
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    cwd=str(self.project),
                )
                deadline = time.monotonic() + 30
                while not (pidfile.exists() and pidfile.read_text().endswith("\n")):
                    if proc.poll() is not None or time.monotonic() > deadline:
                        proc.kill()
                        out, err = proc.communicate()
                        self.fail(f"bash never started: {out}{err}")
                    await asyncio.sleep(0.05)
                pid = int(pidfile.read_text())
                proc.send_signal(sig)
                out, err = await asyncio.to_thread(proc.communicate, timeout=30)
                self.assertEqual(proc.returncode, code, out + err)
                report = json.loads(out.strip().splitlines()[-1])
                self.assertEqual(report["status"], "interrupted")
                deadline = time.monotonic() + 10
                while True:
                    try:
                        os.kill(pid, 0)
                    except ProcessLookupError:
                        break
                    if time.monotonic() > deadline:
                        os.kill(pid, signal.SIGKILL)
                        self.fail("the bash command outlived borril")
                    await asyncio.sleep(0.05)

    async def test_first_run_and_slash_connect_ask_for_a_masked_key(self) -> None:
        self.mock._responses = [text_reply("Hi."), text_reply("Again.")]
        term = Pty([str(CLI_BIN), "chat"], self.env(), str(self.project))
        await term.expect("needs credentials for anthropic")
        await term.expect("Choose a model provider")
        term.send("\r")
        await term.expect("API key for anthropic")
        self.assertFalse(termios.tcgetattr(term.fd)[3] & termios.ECHO)
        term.send("sk-mock-first-run-0123456789\r")
        await term.expect("(login name)")
        term.send("hello\r")
        await term.idle("Hi.")
        term.send("/connect sk-typed-in-the-line-0123456789\r")
        await term.expect("takes no arguments")
        term.send("/connect\r")
        await term.expect("Choose a model provider", after="takes no arguments")
        term.send("openai\r")
        await term.expect("API key for openai")
        term.send("sk-proj-pty-0123456789abcdef\r")
        await term.expect("connected openai")
        term.send("/exit\r")
        self.assertEqual(term.wait(), 0)
        text = term.text()
        self.assertNotIn("sk-mock-first-run", text)
        self.assertNotIn("sk-proj-pty", text)
        stored = (self.home / "credentials.toml").read_text()
        self.assertIn("sk-proj-pty-0123456789abcdef", stored)
        self.assertNotIn("sk-typed-in-the-line", stored)
