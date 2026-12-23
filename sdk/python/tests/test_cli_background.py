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
        model = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers["Content-Length"]))
                model.models.append(json.loads(body)["model"])
                model.asked.set()
                model.release.wait(PATIENCE)
                usage = {"prompt_tokens": 1000, "completion_tokens": 10}
                chunks: list[dict[str, Any]] = [
                    {"choices": [{"index": 0, "delta": {"content": "all done"}}]},
                    {
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": usage,
                    },
                ]
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                with contextlib.suppress(OSError):
                    for chunk in chunks:
                        self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                    self.wfile.write(b"data: [DONE]\n\n")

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
            os.waitpid(self.pid, 0)
        os.close(self.fd)


class BackgroundAgents(unittest.TestCase):
    def setUp(self) -> None:
        require_native_cli()
        scratch = tempfile.TemporaryDirectory(prefix="borril-bg-")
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

    def cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(BORRIL), *args],
            env=self.env,
            cwd=self.home,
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

    def test_a_detached_agent_file_keeps_its_python_process(self) -> None:
        self.model.release.set()
        self.env["BORRIL_PYTHON"] = sys.executable
        self.env["PYTHONPATH"] = str(ROOT / "sdk" / "python")
        (self.project / "support.py").write_text(
            "from borril import Agent\n\n"
            'agent = Agent(name="support", model="fake/one")\n'
        )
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
