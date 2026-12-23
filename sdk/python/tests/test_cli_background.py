"""Agents of the native CLI that outlive their terminal, driven through a real one."""

import contextlib
import http.server
import json
import os
import pty
import select
import signal
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any, Optional

ROOT = Path(__file__).resolve().parents[3]
BORRIL = ROOT / "target" / "debug" / "borril"
PATIENCE = 30.0


def require_native_cli() -> None:
    if not BORRIL.exists():
        if os.environ.get("BORRIL_REQUIRE_NATIVE_CLI") == "1":
            raise AssertionError(f"{BORRIL} is missing; build it first")
        raise unittest.SkipTest(f"{BORRIL} is not built")


class Model:
    """An OpenAI-compatible server whose replies wait until the test releases them."""

    def __init__(self) -> None:
        self.release = threading.Event()
        self.asked = threading.Event()
        self.models: list[str] = []
        self.messages: list[str] = []
        self.opening = ""
        model = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                model.models.append(body["model"])
                model.messages.append(json.dumps(body["messages"][-1]))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                with contextlib.suppress(OSError):
                    if model.opening:
                        self.say(content=model.opening)
                    model.asked.set()
                    model.release.wait(PATIENCE)
                    self.say(content="all done")
                    self.send(
                        {
                            "choices": [
                                {"index": 0, "delta": {}, "finish_reason": "stop"}
                            ],
                            "usage": {"prompt_tokens": 1000, "completion_tokens": 10},
                        }
                    )
                    self.wfile.write(b"data: [DONE]\n\n")

            def say(self, content: str) -> None:
                self.send({"choices": [{"index": 0, "delta": {"content": content}}]})

            def send(self, chunk: dict[str, Any]) -> None:
                self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                self.wfile.flush()

            def log_message(self, format: str, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_address[1]}/v1"

    def close(self) -> None:
        self.release.set()
        self.server.shutdown()
        self.server.server_close()


class Screen:
    """A `borril` in a terminal of its own."""

    def __init__(self, args: list[str], cwd: Path, env: dict[str, str]) -> None:
        self.output = ""
        pid, self.fd = pty.fork()
        if pid == 0:
            try:
                os.chdir(cwd)
                os.execve(str(BORRIL), ["borril", *args], env)
            finally:
                os._exit(127)
        self.pid = pid
        self.code: Optional[int] = None

    def _read(self, seconds: float) -> None:
        if select.select([self.fd], [], [], seconds)[0]:
            with contextlib.suppress(OSError):
                self.output += os.read(self.fd, 65536).decode(errors="replace")

    def expect(self, text: str) -> None:
        deadline = time.monotonic() + PATIENCE
        while text not in self.output:
            if time.monotonic() > deadline:
                raise AssertionError(f"no {text!r} in {self.output[-3000:]!r}")
            self._read(0.1)

    def type(self, text: str) -> None:
        self.output = ""
        os.write(self.fd, text.encode())
        time.sleep(0.2)
        os.write(self.fd, b"\r")

    def wait(self) -> int:
        deadline = time.monotonic() + PATIENCE
        while self.code is None:
            if time.monotonic() > deadline:
                raise AssertionError(f"still open: {self.output[-3000:]!r}")
            self._read(0.05)
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.code = os.waitstatus_to_exitcode(status)
        self._read(0.05)
        return self.code

    def close(self) -> None:
        if self.code is None:
            os.kill(self.pid, signal.SIGKILL)
        os.close(self.fd)
        if self.code is None:
            os.waitpid(self.pid, 0)


class BackgroundAgents(unittest.TestCase):
    def setUp(self) -> None:
        require_native_cli()
        scratch = tempfile.TemporaryDirectory(prefix="borril-bg-", dir="/tmp")
        self.addCleanup(scratch.cleanup)
        self.home = Path(scratch.name).resolve()
        self.project = self.home / "shop"
        self.project.mkdir()
        (self.home / "run").mkdir(mode=0o700)
        self.model = Model()
        self.addCleanup(self.model.close)
        self.config = self.home / "borril.toml"
        self.write_config("one")
        self.env = {
            "HOME": str(self.home),
            "PATH": os.environ["PATH"],
            "USER": "ada",
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "BORRIL_HOME": str(self.home / "data"),
            "BORRIL_CONFIG": str(self.config),
            "XDG_RUNTIME_DIR": str(self.home / "run"),
        }
        self.addCleanup(self.cli, "agents", "stop", "--all")

    def write_config(self, model: str, extra: str = "") -> None:
        draft = self.config.with_suffix(".new")
        draft.write_text(
            f"""
[credentials]
store = "file"

[catalog.providers.fake]
name = "Fake"
api = "openai_chat"
base_url = "{self.model.url}"
api_key_env = []

[agent]
model = "fake/{model}"
sandbox = false
{extra}
"""
        )
        draft.replace(self.config)

    def cli(
        self, *args: str, cwd: Optional[Path] = None, stdin: str = ""
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(BORRIL), *args],
            env=self.env,
            cwd=cwd or self.home,
            input=stdin,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def running(self) -> list[dict[str, Any]]:
        rows: list[dict[str, Any]] = json.loads(
            self.cli("agents", "running", "--json").stdout
        )
        return rows

    def until(self, check: Callable[[], bool], what: str) -> None:
        deadline = time.monotonic() + PATIENCE
        while not check():
            if time.monotonic() > deadline:
                self.fail(f"{what}: {self.running()}")
            time.sleep(0.1)

    @contextlib.contextmanager
    def screen(self, *args: str, cwd: Optional[Path] = None) -> Iterator[Screen]:
        screen = Screen(list(args), cwd or self.project, self.env)
        try:
            yield screen
        finally:
            screen.close()

    def test_leaving_an_idle_agent_ends_it(self) -> None:
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            (row,) = self.running()
            self.assertEqual((row["where"], row["state"]), ("terminal", "idle"))
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        self.until(lambda: self.running() == [], "the agent ends")

    def test_leaving_during_a_turn_lets_it_finish_and_then_ends(self) -> None:
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("hello")
            self.assertTrue(self.model.asked.wait(PATIENCE))
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
            screen.expect("finishes its turn in the background")
        (row,) = self.running()
        self.assertEqual((row["where"], row["state"]), ("background", "working"))
        self.assertEqual(row["directory"], str(self.project))
        self.model.release.set()
        self.until(lambda: self.running() == [], "the agent ends after its turn")
        with self.screen("agent") as screen:
            screen.expect("all done")

    def test_a_detached_agent_stays_until_a_terminal_leaves_it(self) -> None:
        self.model.release.set()
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("/detach")
            self.assertEqual(screen.wait(), 0)
        time.sleep(2)
        (row,) = self.running()
        self.assertEqual((row["where"], row["state"]), ("background", "idle"))
        with self.screen("agents", "attach", "shop", cwd=self.home) as screen:
            screen.expect("attached")
            screen.type("hello")
            screen.expect("all done")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        self.until(lambda: self.running() == [], "the agent ends when it is left")

    def test_stop_ends_a_working_agent(self) -> None:
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("hello")
            self.assertTrue(self.model.asked.wait(PATIENCE))
            screen.type("/detach")
            self.assertEqual(screen.wait(), 0)
        (row,) = self.running()
        stopped = self.cli("agents", "stop", row["id"])
        self.assertEqual(stopped.stdout, f"stopped {row['id']}\n", stopped.stderr)
        self.assertEqual(self.running(), [])
        missing = self.cli("agents", "stop", row["id"])
        self.assertEqual(missing.returncode, 1)
        self.assertIn("no running agent", missing.stderr)

    def test_closing_the_terminal_ends_the_agent(self) -> None:
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            self.assertEqual(len(self.running()), 1)
        self.until(lambda: self.running() == [], "the agent ends with its terminal")

    def test_changed_settings_reach_a_running_agent(self) -> None:
        self.model.release.set()
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("hello")
            screen.expect("all done")
            time.sleep(1)
            self.write_config("two", 'mode = "accept-edits"')
            screen.expect("settings changed: model fake/two, mode")
            time.sleep(1)
            screen.type("again")
            self.until(lambda: len(self.model.models) == 2, "the second turn")
            self.assertEqual(self.model.models, ["one", "two"])
            time.sleep(1)
            screen.output = ""
            self.write_config("three", "sandbox = 7")
            screen.expect("the changed settings are not used")
            screen.type("and again")
            self.until(lambda: len(self.model.models) == 3, "the third turn")
            self.assertEqual(self.model.models, ["one", "two", "two"])

    def test_changed_settings_reach_a_detached_agent(self) -> None:
        self.model.release.set()
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("/detach")
            self.assertEqual(screen.wait(), 0)
        self.write_config("two")
        time.sleep(3)
        with self.screen("agent") as screen:
            screen.expect("attached")
            screen.type("hello")
            screen.expect("all done")
        self.assertEqual(self.model.models, ["two"])

    def write_agent_files(self) -> None:
        self.env["BORRIL_PYTHON"] = sys.executable
        self.env["PYTHONPATH"] = str(ROOT / "sdk" / "python")
        (self.project / "support.py").write_text(
            "from borril import Agent\n\n"
            'agent = Agent(name="support", model="fake/one")\n'
        )
        (self.project / "notes.json").write_text(
            json.dumps({"name": "notes", "model": "fake/one"})
        )

    def test_terminals_opened_together_share_one_agent_and_take_it_over(self) -> None:
        self.model.release.set()
        self.write_agent_files()
        for command in (
            ["agent"],
            ["chat", "--model", "fake/one"],
            ["repl", "notes.json"],
            ["repl", "support.py"],
        ):
            with (
                self.subTest(command=command),
                self.screen(*command) as one,
                self.screen(*command) as other,
            ):
                for screen in (one, other):
                    screen.expect("New conversation")
                (row,) = self.running()
                attached = "another process holds this agent"
                self.assertNotEqual(attached in one.output, attached in other.output)
                owner, guest = (other, one) if attached in one.output else (one, other)
                draft = f"half a thought for {command[-1]}"
                os.write(guest.fd, draft.encode())
                guest.expect(command[-1])
                guest.output = ""
                owner.type("/exit")
                self.assertEqual(owner.wait(), 0)
                guest.expect("went away")
                guest.expect("New conversation")
                self.until(lambda: len(self.running()) == 1, "the other takes over")
                self.assertNotEqual(self.running()[0]["pid"], row["pid"])
                os.write(guest.fd, b"\r")
                guest.expect("all done")
                self.assertIn(draft, self.model.messages[-1])
                guest.type("/exit")
                self.assertEqual(guest.wait(), 0)

    def test_stopping_an_agent_leaves_the_attached_terminals_with_it(self) -> None:
        with (
            self.screen("agent") as owner,
            contextlib.ExitStack() as opened,
        ):
            owner.expect("New conversation")
            guests = [opened.enter_context(self.screen("agent")) for _ in range(3)]
            for guest in guests:
                guest.expect("another process holds this agent")
                guest.expect("New conversation")
                guest.output = ""
            (row,) = self.running()
            stopped = self.cli("agents", "stop", row["id"])
            self.assertEqual(stopped.returncode, 0, stopped.stderr)
            self.assertEqual(owner.wait(), 143)
            shared = []
            for guest in guests:
                guest.expect("went away")
                guest.expect("\x1b[?1049l")
                guest.output = guest.output.rpartition("\x1b[?1049l")[2]
                guest.expect("\x1b[?1049h")
                guest.output = guest.output.rpartition("\x1b[?1049h")[2]
                guest.expect("New conversation")
                shared.append("another process holds this agent" in guest.output)
            self.assertEqual(sorted(shared), [False, True, True])
            self.assertEqual(len(self.running()), 1)

    def test_a_stuck_interface_still_stops_and_keeps_its_turn(self) -> None:
        self.env["NO_COLOR"] = "1"
        self.model.opening = "\n\n".join(f"{n} of {n * n}" for n in range(12_000))
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("hello")
            self.assertTrue(self.model.asked.wait(PATIENCE))
            time.sleep(2)
            (row,) = self.running()
            begun = time.monotonic()
            stopped = self.cli("agents", "stop", row["id"])
            self.assertEqual(stopped.stdout, f"stopped {row['id']}\n", stopped.stderr)
            self.assertGreater(time.monotonic() - begun, 2, "it was not stuck")
        self.model.opening = ""
        self.model.release.set()
        with self.screen("agent") as screen:
            screen.expect("all done")
        self.assertEqual(len(self.model.models), 2)

    def test_a_killed_interface_leaves_a_usable_terminal(self) -> None:
        with self.screen("agent") as screen:
            before = termios.tcgetattr(screen.fd)
            screen.expect("New conversation")
            self.assertFalse(termios.tcgetattr(screen.fd)[3] & termios.ICANON)
            (row,) = self.running()
            os.kill(row["pid"], signal.SIGKILL)
            self.assertEqual(screen.wait(), 128 + signal.SIGKILL)
            self.assertEqual(termios.tcgetattr(screen.fd)[:4], before[:4])
            self.assertIn("\x1b[?1049l", screen.output)

    def test_an_agent_nobody_could_reach_does_not_detach(self) -> None:
        long = self.home / ("r" * 120)
        long.mkdir(mode=0o700)
        self.env["XDG_RUNTIME_DIR"] = str(long)
        with self.screen("agent") as screen:
            screen.expect("New conversation")
            screen.type("/detach")
            screen.expect("needs an agent other terminals can attach to")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)

    def test_one_message_to_an_agent_in_use_says_how_to_reach_it(self) -> None:
        self.write_agent_files()
        for command, message in (
            (["agent"], ["agent"]),
            (["repl", "notes.json"], ["run", "notes.json"]),
            (["repl", "support.py"], ["run", "support.py"]),
        ):
            with self.subTest(command=command), self.screen(*command) as screen:
                screen.expect("New conversation")
                (row,) = self.running()
                begun = time.monotonic()
                refused = self.cli(*message, "-m", "hi", "--json", cwd=self.project)
                self.assertLess(time.monotonic() - begun, 10)
                self.assertEqual(refused.returncode, 2, refused.stderr)
                error = json.loads(refused.stdout)["message"]
                self.assertIn(f"borril agents attach {row['id']}", error)
                self.assertIn(f"borril agents stop {row['id']}", error)
                screen.type("/exit")
                self.assertEqual(screen.wait(), 0)
        self.assertEqual(self.model.models, [])

    def test_a_project_names_the_agent_started_in_one_of_its_folders(self) -> None:
        subprocess.run(["git", "init", "-q", str(self.project)], check=True)
        inside = self.project / "server"
        inside.mkdir()
        for name in ("server", "shop"):
            with self.screen("agent", cwd=inside) as screen:
                screen.expect("New conversation")
                stopped = self.cli("agents", "stop", name)
                self.assertEqual(stopped.returncode, 0, stopped.stderr)
                self.assertEqual(screen.wait(), 143)

    def test_a_stored_key_is_used_without_asking_for_it_again(self) -> None:
        stored = self.cli("connect", "openai", stdin="sk-mock-0123456789abcdef\n")
        self.assertEqual(stored.returncode, 0, stored.stderr)
        with self.screen("chat") as owner, contextlib.ExitStack() as opened:
            owner.expect("Choose a model provider")
            owner.type("openai")
            owner.expect("Using openai/")
            owner.expect("New conversation")
            self.assertNotIn("API key for", owner.output)
            guest = opened.enter_context(self.screen("chat"))
            guest.expect("another process holds this agent")
            self.assertNotIn("needs credentials", guest.output)

    def test_a_detached_agent_file_keeps_its_python_process(self) -> None:
        self.model.release.set()
        self.write_agent_files()
        with self.screen("repl", "support.py") as screen:
            screen.expect("New conversation")
            screen.type("/detach")
            self.assertEqual(screen.wait(), 0)
        time.sleep(1)
        (row,) = self.running()
        self.assertEqual((row["agent"], row["where"]), ("support", "background"))
        with self.screen("agents", "attach", row["id"], cwd=self.home) as screen:
            screen.expect("attached")
            screen.type("hello")
            screen.expect("all done")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        self.until(lambda: self.running() == [], "the agent and its host end")


if __name__ == "__main__":
    unittest.main()
