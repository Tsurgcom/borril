"""Providers reached through a fake `provider-soup`, chosen in a real terminal."""

import contextlib
import http.server
import json
import os
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any, Optional

from test_cli_background import BORRIL, Screen, require_native_cli

ENTRY = "Connect more providers via provider-soup"
MODEL = "soup/router/vendor/large"
KEY = "sk-soup-test-0123456789"
READY = "/help for keys"
REAL = Path(__file__).parents[3] / "provider-soup/target/debug/provider-soup"

PROGRAM = """#!/bin/sh
state={state}
echo "$*" >> $state/calls
echo "$1 $OPENAI_API_KEY" >> $state/keys
flag() {{ [ -e $state/$1 ] && echo true || echo false; }}
case $1 in
status)
    printf '{{"running": %s, "at_login": false, "version": "0.1.0", ' "$(flag running)"
    if [ -e $state/old ]; then printf '"url": "http://127.0.0.1:9/v1", '
    else printf '"url": null, "outdated": false, "socket": "{socket}", '; fi
    printf '"providers": ['
    printf '{{"id": "local", "name": "Local", "connected": true}},'
    printf '{{"id": "router", "name": "Some Router", "connected": %s}}]}}\\n' \
        "$(flag connected)"
    ;;
connect)
    printf 'Key of %s: ' "$2" >&2
    read -r key
    if [ -z "$key" ]; then echo "error: Cancelled." >&2; exit 1; fi
    echo "$key" > $state/key
    touch $state/connected
    printf 'Some Router is connected, with 2 models.\\n\\nList them with:\\n'
    ;;
start)
    if [ -e $state/old ] || [ "$2" != --no-web ]; then
        echo "error: unexpected argument '$2'" >&2
        exit 2
    fi
    if [ -e $state/broken ]; then
        echo "error: Port 9 is already in use by another program." >&2
        exit 1
    fi
    touch $state/running
    ;;
esac
"""


class SocketServer(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True


class Soup:
    """The server the fake program stands for; it answers once the program started it."""

    def __init__(self, state: Path, socket: Optional[Path] = None) -> None:
        self.asked: list[str] = []
        self.sessions: list[Optional[str]] = []
        self.name = "provider-soup"
        self.command: Optional[str] = None
        self.results: list[str] = []
        self.unavailable: list[dict[str, str]] = []
        self.models: list[dict[str, Any]] = [
            {
                "id": "router/vendor/large",
                "display_name": "Vendor Large",
                "context_window": 64_000,
                "max_output_tokens": 8_000,
            },
            {"id": "local/tiny", "display_name": "Tiny"},
        ]
        soup = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def running(self) -> bool:
                if (state / "running").exists():
                    return True
                self.send_error(503)
                return False

            def do_GET(self) -> None:
                if not self.running():
                    return
                health = {"name": soup.name, "status": "ok"}
                models: dict[str, Any] = {"object": "list", "data": soup.models}
                if soup.unavailable:
                    models["unavailable"] = soup.unavailable
                body = json.dumps(health if self.path == "/health" else models).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if not self.running():
                    return
                soup.asked.append(body["model"])
                soup.sessions.append(self.headers["x-session-id"])
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                said: dict[str, Any] = {"content": f"from soup {len(soup.asked)}"}
                reason = "stop"
                if soup.command is not None:
                    call = {"command": soup.command}
                    function = {"name": "bash", "arguments": json.dumps(call)}
                    said = {
                        "tool_calls": [{"index": 0, "id": "c1", "function": function}]
                    }
                    reason = "tool_calls"
                    soup.command = None
                last = body["messages"][-1]
                if last["role"] == "tool":
                    soup.results.append(json.dumps(last["content"]))
                for chunk in (
                    {"choices": [{"index": 0, "delta": said}]},
                    {
                        "choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
                        "usage": {"prompt_tokens": 1000, "completion_tokens": 10},
                    },
                ):
                    self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")

            def log_message(self, format: str, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.servers: list[socketserver.BaseServer] = [self.server]
        if socket is not None:
            socket.parent.mkdir(parents=True, mode=0o700)
            self.servers.append(SocketServer(str(socket), Handler))
        for server in self.servers:
            threading.Thread(target=server.serve_forever, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_address[1]}/v1"

    def close(self) -> None:
        for server in self.servers:
            server.shutdown()
            server.server_close()


class ProviderSoup(unittest.TestCase):
    def setUp(self) -> None:
        require_native_cli()
        scratch = tempfile.TemporaryDirectory(prefix="borril-soup-", dir="/tmp")
        self.addCleanup(scratch.cleanup)
        self.home = Path(scratch.name).resolve()
        self.project = self.home / "shop"
        self.project.mkdir()
        (self.home / "run").mkdir(mode=0o700)
        self.state = self.home / "state"
        self.state.mkdir()
        self.socket = self.home / "soup/run/provider-soup.sock"
        self.soup = Soup(self.state, self.socket)
        self.addCleanup(self.soup.close)
        self.bin = self.home / "bin"
        self.bin.mkdir()
        self.program = self.bin / "provider-soup"
        self.program.write_text(PROGRAM.format(state=self.state, socket=self.socket))
        self.program.chmod(0o755)
        self.config = self.home / "borril.toml"
        self.config.write_text("[agent]\nsandbox = false\n")
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "USER": "ada",
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "BORRIL_HOME": str(self.home / "data"),
            "BORRIL_CONFIG": str(self.config),
            "BORRIL_CREDENTIAL_STORE": "file",
            "XDG_CONFIG_HOME": str(self.home / "config"),
            "XDG_RUNTIME_DIR": str(self.home / "run"),
            "PROVIDER_SOUP_HOME": str(self.home / "soup"),
            "PROVIDER_SOUP_KEY_STORE": "file",
        }
        self.addCleanup(self.cli, "agents", "stop", "--all")

    def cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(BORRIL), *args],
            env=self.env,
            cwd=self.project,
            input="",
            capture_output=True,
            text=True,
            timeout=60,
        )

    @contextlib.contextmanager
    def screen(self, *args: str) -> Iterator[Screen]:
        screen = Screen(list(args), self.project, self.env)
        try:
            yield screen
        finally:
            screen.close()

    def calls(self) -> list[str]:
        calls = self.state / "calls"
        return calls.read_text().splitlines() if calls.exists() else []

    def choose(self, screen: Screen, search: str) -> None:
        screen.type(search)

    def connect(self, screen: Screen) -> None:
        screen.expect(ENTRY)
        self.choose(screen, "provider-soup")
        screen.expect("Some Router")
        self.choose(screen, "Some Router")
        screen.expect("Key of router")
        screen.type(KEY)
        screen.expect("Vendor Large")
        self.assertIn("is connected, with 2 models.\r\n\r\n", screen.output)
        for unwanted in ("Tiny", "List them with", "prices per million"):
            self.assertNotIn(unwanted, screen.output)
        self.choose(screen, "Large")

    def stored(self) -> str:
        files = [f for f in (self.home / "data").rglob("*") if f.is_file()]
        texts = []
        for file in files:
            with contextlib.suppress(FileNotFoundError):
                texts.append(file.read_bytes().decode(errors="replace"))
        return "\n".join(texts)

    def test_connect_without_a_provider_leads_to_a_model_that_works_later(self) -> None:
        with self.screen("connect") as screen:
            self.connect(screen)
            self.assertEqual(screen.wait(), 0, screen.output)
            self.assertIn(f"borril agent --model {MODEL}", screen.output)
        self.assertEqual((self.state / "key").read_text().strip(), KEY)
        self.assertNotIn(KEY, self.stored())
        self.assertIn("connect router", self.calls())
        listed = self.cli("connect", "--list").stdout
        self.assertRegex(listed, r"soup +connected")
        stored = (self.home / "data/credentials.toml").read_text()
        self.assertEqual(stored.strip(), "[providers.soup]\nconnected = true")
        for shown in (screen.output, listed, self.stored()):
            for address in ("127.0.0.1", "localhost", str(self.socket)):
                self.assertNotIn(address, shown)

        (self.state / "running").unlink()
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertIn("from soup", ran.stdout)
        self.assertEqual(self.soup.asked, ["router/vendor/large"])
        self.assertTrue((self.state / "running").exists())

        begun = self.calls()
        ran = self.cli("chat", "--model", MODEL, "-m", "again")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(self.calls(), begun)

        removed = self.cli("connect", "--remove", "soup")
        self.assertIn("provider-soup disconnect", removed.stdout + removed.stderr)
        self.assertNotRegex(self.cli("connect", "--list").stdout, r"soup +connected")
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertIn("run `borril connect soup`", ran.stderr)

    def test_a_program_that_does_not_start_gives_one_message(self) -> None:
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("Vendor Large")
            self.choose(screen, "Large")
            self.assertEqual(screen.wait(), 0, screen.output)
        (self.state / "running").unlink()
        (self.state / "broken").touch()
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertEqual(ran.stderr.count("could not be started"), 1, ran.stderr)
        self.assertIn("Port 9 is already in use", ran.stderr)
        self.assertEqual(self.soup.asked, [])
        with self.screen("agent", "--model", MODEL) as screen:
            screen.expect("could not be started")

    def connected(self, search: str = "Large") -> None:
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("Choose a model")
            self.choose(screen, search)
            self.assertEqual(screen.wait(), 0, screen.output)

    def say(self, screen: Screen, message: str) -> None:
        reply = f"from soup {len(self.soup.asked) + 1}"
        screen.type(message)
        screen.expect(reply)

    def switched(self) -> None:
        """Stores a conversation of `borril chat` that was switched to the model."""
        with self.screen("chat", "--model", "soup/local/tiny") as screen:
            screen.expect("New conversation")
            screen.type(f"/model {MODEL}")
            screen.expect("from the next turn")
            self.say(screen, "hello")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)

    def until_stored(self, arrived: Callable[[str], bool]) -> None:
        deadline = time.monotonic() + 20
        models = self.home / "data" / "soup-models.json"
        while not arrived(models.read_text()):
            self.assertLess(time.monotonic(), deadline, models.read_text())
            time.sleep(0.1)

    def told_by_model(self, screen: Screen, told: str) -> None:
        """Opens the menu of `/model` until it says `told`, then closes it."""
        deadline = time.monotonic() + 20
        while True:
            screen.type("/model")
            screen.expect("current")
            time.sleep(0.3)
            screen._read(0.1)
            os.write(screen.fd, b"\x1b")
            time.sleep(0.2)
            os.write(screen.fd, b"\x15")
            if told in screen.output:
                return
            self.assertLess(time.monotonic(), deadline, screen.output[-2000:])

    def test_a_list_that_fails_for_a_moment_loses_no_model(self) -> None:
        self.connected()
        self.switched()
        self.soup.models = [{"id": "local/tiny"}, {"id": "router/built-in"}]
        failed = "Some Router did not answer in time."
        self.soup.unavailable = [{"provider": "router", "message": failed}]
        for _ in range(2):
            with self.screen("chat", "--model", "soup/local/tiny") as screen:
                screen.expect(READY)
                self.say(screen, "again")
                self.until_stored(lambda models: "router/built-in" in models)
                self.told_by_model(screen, "could not list the models of router")
                screen.type("/exit")
                self.assertEqual(screen.wait(), 0)
            self.assertEqual(self.soup.asked[-1], "router/vendor/large")
        ran = self.cli("chat", "--model", "soup/local/tiny", "-m", "again")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(self.soup.asked[-1], "router/vendor/large")

    def test_a_chosen_model_that_is_gone_is_said_and_never_replaced_unseen(
        self,
    ) -> None:
        self.connected()
        self.switched()
        self.soup.models = [{"id": "local/tiny"}]
        self.soup.unavailable = [{"provider": "other", "message": "It is down."}]
        with self.screen("chat", "--model", "soup/local/tiny") as screen:
            screen.expect(READY)
            self.say(screen, "again")
            self.until_stored(lambda models: "vendor/large" not in models)
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        asked = len(self.soup.asked)
        ran = self.cli("chat", "--model", "soup/local/tiny", "-m", "again")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertIn(
            f"{MODEL}, which provider-soup does not offer any more", ran.stderr
        )
        self.assertEqual(len(self.soup.asked), asked)
        with self.screen("chat", "--model", "soup/local/tiny") as screen:
            screen.expect("does not offer")

    def test_connecting_says_that_a_list_may_miss_models(self) -> None:
        self.soup.unavailable = [{"provider": "router", "message": "It is down."}]
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("some may be missing: It is down.")
            screen.expect("Vendor Large")

    @unittest.skipUnless(REAL.exists(), f"needs {REAL}")
    def test_the_real_program_tells_a_failed_list_from_a_withdrawn_model(self) -> None:
        self.use_real()
        (self.state / "running").touch()
        self.soup.models = [{"id": "keep"}, {"id": "gone"}]
        self.connect_ollama("gone")
        keep, gone = "soup/ollama/keep", "soup/ollama/gone"
        with self.screen("chat", "--model", keep) as screen:
            screen.expect("New conversation")
            screen.type(f"/model {gone}")
            screen.expect("from the next turn")
            self.say(screen, "hello")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        self.real("stop")
        (self.state / "running").unlink()
        with self.screen("chat", "--model", keep) as screen:
            screen.expect(READY)
            self.told_by_model(screen, "could not list the models of ollama")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
            self.assertIn(
                "ollama/gone", (self.home / "data/soup-models.json").read_text()
            )
        self.real("stop")
        (self.state / "running").touch()
        self.soup.models = [{"id": "keep"}]
        with self.screen("chat", "--model", keep) as screen:
            screen.expect("hello")
            self.until_stored(lambda models: "ollama/gone" not in models)
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        ran = self.cli("chat", "--model", keep, "-m", "again")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertIn(f"{gone}, which provider-soup does not offer", ran.stderr)
        self.assertEqual(self.soup.asked, ["gone"])

    def use_real(self) -> None:
        self.program.write_text(f'#!/bin/sh\nexec {REAL} "$@"\n')
        home = self.home / "real"
        home.mkdir()
        (home / "config.toml").write_text("price_updates = false\n")
        self.env["PROVIDER_SOUP_HOME"] = str(home)
        self.env["PROVIDER_SOUP_PRICES_URL"] = self.soup.url
        self.addCleanup(self.real, "stop")

    def real(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(self.program), *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def connect_ollama(self, model: str) -> None:
        with self.screen("connect", "soup") as screen:
            screen.expect("Choose a provider")
            self.choose(screen, "Ollama")
            screen.expect("Server address")
            screen.type(self.soup.url.removesuffix("/v1"))
            screen.expect("Choose a model")
            self.choose(screen, model)
            self.assertEqual(screen.wait(), 0, screen.output)

    def test_every_request_of_a_conversation_carries_the_same_private_id(self) -> None:
        self.connected()
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "one")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        ran = self.cli("chat", "--model", MODEL, "-m", "two")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        grace = ("--user", "grace", "--write")
        ran = self.cli("chat", "--model", MODEL, *grace, "-m", "one")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        first, again, other = self.soup.sessions
        self.assertRegex(str(first), "^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")
        self.assertEqual(again, first)
        self.assertNotEqual(other, first)

    def test_another_program_in_its_place_gets_no_prompt(self) -> None:
        self.connected()
        self.soup.name = "something-else"
        ran = self.cli("chat", "--model", MODEL, "-m", "private")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertIn("another program answers in place of provider-soup", ran.stderr)
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            screen.type("private")
            screen.expect("another program answers")
        self.assertEqual(self.soup.asked, [])

    def test_a_socket_folder_others_can_open_gets_no_prompt(self) -> None:
        self.connected()
        self.socket.parent.chmod(0o755)
        ran = self.cli("chat", "--model", MODEL, "-m", "private")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertIn("that nobody else can open", ran.stderr)
        self.assertEqual(self.soup.asked, [])

    def test_an_entry_with_an_address_still_works_and_loses_it(self) -> None:
        self.connected()
        entry = self.home / "data/credentials.toml"
        now = entry.read_text()
        entry.write_text(
            '[providers.soup]\nbase_url = "http://127.0.0.1:8790/v1"\n',
        )
        self.assertRegex(self.cli("connect", "--list").stdout, r"soup +connected")
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "hello")
            deadline = time.monotonic() + 20
            while entry.read_text() != now:
                self.assertLess(time.monotonic(), deadline, entry.read_text())
                time.sleep(0.1)
            self.say(screen, "again")
            self.assertNotIn("disconnected", screen.output)

    def test_an_older_program_must_be_updated(self) -> None:
        self.connected()
        (self.state / "running").unlink()
        (self.state / "old").touch()
        told = "is too old for Borril: update it"
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertEqual(ran.returncode, 2, ran.stdout)
        self.assertEqual(ran.stderr.count(told), 1, ran.stderr)
        self.assertIn(
            "provider-soup/releases/latest/download/install.sh | sh",
            ran.stderr,
        )
        with self.screen("connect", "soup") as screen:
            self.assertNotEqual(screen.wait(), 0, screen.output)
            self.assertIn(told, " ".join(screen.output.split()))

    @unittest.skipUnless(REAL.exists(), f"needs {REAL}")
    def test_two_sessions_share_one_real_program_without_a_web_address(self) -> None:
        self.use_real()
        (self.state / "running").touch()
        self.soup.models = [{"id": "keep"}]
        self.connect_ollama("keep")
        self.real("stop")
        self.assertEqual(self.serving(), 0)
        model = "soup/ollama/keep"
        with (
            self.screen("chat", "--model", model) as one,
            self.screen("agent", "--model", model) as two,
        ):
            for screen in (one, two):
                screen.expect(READY)
                screen.type("hello")
            for screen in (one, two):
                screen.expect("from soup")
            status = json.loads(self.real("status", "--json").stdout)
            self.assertEqual(self.serving(), 1)
        self.assertTrue(status["running"])
        self.assertIsNone(status["url"])
        self.assertEqual(Path(status["socket"]).parent, self.home / "real/run")

    def serving(self) -> int:
        """Counts the real servers of this test's own settings folder."""
        home = f"PROVIDER_SOUP_HOME={self.env['PROVIDER_SOUP_HOME']}"
        shown = subprocess.run(
            ["ps", "-axEww" if sys.platform == "darwin" else "axeww", "-o", "command="],
            capture_output=True,
            text=True,
            errors="replace",
            check=True,
            timeout=60,
        )
        return sum(
            line.startswith(f"{REAL} serve") and home in line.split()
            for line in shown.stdout.splitlines()
        )

    def test_it_is_started_again_in_the_middle_of_a_session(self) -> None:
        self.connected()
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "one")
            begun = self.calls()
            (self.state / "running").unlink()
            self.say(screen, "two")
            self.assertEqual(self.calls(), [*begun, "start --no-web"])
            (self.state / "running").unlink()
            (self.state / "broken").touch()
            screen.type("three")
            screen.expect("could not be started")
            self.assertIn("provider-soup", screen.output)
            screen.expect("Port 9 is already in use")
            (self.state / "broken").unlink()
            self.say(screen, "four")
        self.assertEqual(len(self.soup.asked), 3)

    def test_only_the_program_gets_the_keys_of_the_shell(self) -> None:
        shell_key = "sk-shell-0123456789abcdef"
        self.env["OPENAI_API_KEY"] = shell_key
        self.connected()
        (self.state / "running").unlink()
        look = "env; tr '\\0' '\\n' < /proc/$PPID/environ; echo looked"
        self.soup.command = look
        turn = ("agent", "--model", MODEL, "--mode", "allow-all", "-m", "look")
        ran = self.cli(*turn)
        self.assertEqual(ran.returncode, 0, ran.stderr)
        with self.screen("agent", "--model", MODEL, "--mode", "allow-all") as screen:
            screen.expect("Not now")
            screen.type("")
            screen.expect("from soup 2")
            self.soup.command = look
            screen.type("look")
            screen.expect("from soup 4")
        self.assertEqual(len(self.soup.results), 2)
        for result in self.soup.results:
            self.assertIn("looked", result)
            self.assertNotIn("OPENAI_API_KEY=", result)
            self.assertNotIn(shell_key, result)
        given = (self.state / "keys").read_text().splitlines()
        for command in ("status", "connect", "start"):
            self.assertIn(f"{command} {shell_key}", given)
        self.assertNotIn(shell_key, self.stored())

    def test_a_proxy_never_sees_what_goes_to_this_machine(self) -> None:
        proxy = Soup(self.state)
        self.addCleanup(proxy.close)
        for name in ("http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"):
            self.env[name] = proxy.url.removesuffix("/v1")
        proxy.models = []
        self.connected()
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(len(self.soup.asked), 1)
        self.assertEqual(proxy.asked, [])

    def test_production_says_at_once_that_a_provider_has_no_priced_model(self) -> None:
        self.config.write_text('profile = "production"\n[agent]\nsandbox = false\n')
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            self.assertEqual(screen.wait(), 1, screen.output)
            self.assertIn("the production profile", " ".join(screen.output.split()))
            self.assertNotIn("Vendor Large", screen.output)

    def priced(self, **pricing: Any) -> None:
        self.soup.models[0]["pricing"] = {"source": "provider", **pricing}

    def spent(self) -> str:
        shown = self.cli("agents", "show", "chat", "--json")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        return shown.stdout

    def test_a_price_is_shown_counted_and_enough_for_production(self) -> None:
        self.config.write_text('profile = "production"\n[agent]\nsandbox = false\n')
        self.priced(input=100, output=1000, long_context=True)
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("from $100 in, $1000 out")
            self.assertIn("(prices per million tokens)", screen.output)
            self.choose(screen, "Large")
            self.assertEqual(screen.wait(), 0, screen.output)
        stored = json.loads((self.home / "data/soup-models.json").read_text())
        model = stored["providers"]["soup"]["models"]["router/vendor/large"]
        self.assertEqual(model["pricing"]["cache_read"], 100)
        with self.screen("agent", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "hello")
            screen.expect("$0.1100")
            self.told_by_model(screen, "from $100 in, $1000 out")
            screen.type("/status")
            screen.expect("$0.1100")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)

    def test_a_changed_price_counts_from_then_on_and_not_for_earlier_turns(
        self,
    ) -> None:
        self.priced(input=100, output=1000)
        self.connected()
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "one")
            screen.expect("$0.1100")
            self.priced(input=200, output=2000)
            other = self.cli("agent", "--model", MODEL, "-m", "refresh")
            self.assertEqual(other.returncode, 0, other.stderr)
            with self.screen("agent", "--model", MODEL):
                self.until_stored(lambda models: "2000" in models)
            self.told_by_model(screen, "$200 in, $2000 out")
            self.say(screen, "two")
            screen.expect("$0.3300")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)

    def test_a_spend_limit_stops_a_turn_that_costs_too_much(self) -> None:
        self.config.write_text(
            "[agent]\nsandbox = false\n"
            "[development.limits]\nmax_turn_spend_usd = 0.05\nwrap_up_allowance_usd = 0\n"
        )
        self.priced(input=100, output=1000)
        self.connected()
        ran = self.cli("chat", "--model", MODEL, "-m", "hello")
        self.assertIn("spend", (ran.stdout + ran.stderr).lower())
        self.assertEqual(self.soup.asked, [])

    def test_a_price_in_the_config_file_wins(self) -> None:
        self.priced(input=100, output=1000)
        self.config.write_text(
            "[agent]\nsandbox = false\n"
            '[catalog.providers.soup.models."router/vendor/large".pricing]\n'
            "input = 7\noutput = 9\n"
        )
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("$7 in, $9 out")

    @unittest.skipUnless(REAL.exists(), f"needs {REAL}")
    def test_the_real_program_gives_the_prices(self) -> None:
        self.use_real()
        folder = self.home / "real/providers/pricey"
        folder.mkdir(parents=True)
        (folder / "provider.toml").write_text(
            f"""
name = "Pricey"
kind = "local"
website = "https://example.com"
docs = "https://example.com"
format = "openai_chat"
base_url = "{self.soup.url}"

[auth]
type = "api_key"

[models]
list_path = "/models"

[[models.known]]
id = "large"
price = {{ input = 100, output = 1000 }}
"""
        )
        (self.state / "running").touch()
        self.soup.models = [{"id": "large"}, {"id": "mystery"}]
        with self.screen("connect", "soup") as screen:
            screen.expect("Choose a provider")
            self.choose(screen, "Pricey")
            screen.expect("Pricey key (hidden")
            screen.type(KEY)
            screen.expect("Choose a model")
            screen.expect("$100 in, $1000 out")
            screen.expect("free")
            self.assertIn("mystery", screen.output)
            self.assertIn("Pricey is connected", screen.output)
            self.assertNotIn("provider-soup models", screen.output)
            self.choose(screen, "large")
            self.assertEqual(screen.wait(), 0, screen.output)
        with self.screen("chat", "--model", "soup/pricey/large") as screen:
            screen.expect("New conversation")
            self.say(screen, "hello")
            screen.expect("$0.1100")

    def test_names_with_spaces_work_and_a_hostile_one_is_printed_quoted(self) -> None:
        hostile = "router/Big Model;touch pwned"
        self.soup.models.append({"id": hostile})
        with self.screen("chat", "--model", "soup/local/tiny") as screen:
            screen.expect(ENTRY)
            screen.type("")
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("Choose a model")
            self.choose(screen, "Large")
            screen.expect("New conversation")
            screen.type(f"/model soup/{hostile}")
            screen.expect("from the next turn")
            self.say(screen, "hello")
        self.assertEqual(self.soup.asked, [hostile])
        (self.state / "connected").unlink()
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type(KEY)
            screen.expect("Choose a model")
            self.choose(screen, "Big Model")
            self.assertEqual(screen.wait(), 0, screen.output)
            self.assertIn(f"borril agent --model 'soup/{hostile}'", screen.output)

    def test_a_running_session_hears_that_it_was_disconnected(self) -> None:
        self.connected()
        with self.screen("chat", "--model", MODEL) as screen:
            screen.expect("New conversation")
            self.say(screen, "hello")
            time.sleep(1.5)
            screen.output = ""
            self.cli("connect", "--remove", "soup")
            screen.expect("provider-soup was disconnected")
            self.say(screen, "still here")

    def test_the_first_run_offers_it_and_uses_the_chosen_model(self) -> None:
        with self.screen("agent") as screen:
            self.connect(screen)
            screen.expect("New conversation")
            screen.type("hello")
            screen.expect("from soup")
            screen.type("/exit")
            self.assertEqual(screen.wait(), 0)
        self.assertEqual(self.soup.asked, ["router/vendor/large"])

    def test_connect_in_the_agent_and_in_chat_switches_to_the_model(self) -> None:
        self.config.write_text(
            f"""
[catalog.providers.fake]
api = "openai_chat"
base_url = "{self.soup.url}"
api_key_env = []

[agent]
model = "fake/one"
sandbox = false
"""
        )
        for command in (["agent"], ["chat", "--model", "fake/one"]):
            with self.subTest(command=command), self.screen(*command) as screen:
                screen.expect("New conversation")
                screen.type("/connect")
                self.connect(screen)
                screen.expect("switching to")
                screen.expect("from the next turn")
                screen.type("hello")
                screen.expect("from soup")
                self.assertEqual(self.soup.asked[-1], "router/vendor/large")
                screen.type("/exit")
                self.assertEqual(screen.wait(), 0)
                shutil.rmtree(self.home / "data")
                for flag in ("connected", "running"):
                    (self.state / flag).unlink()

    def test_a_missing_program_says_how_to_build_it(self) -> None:
        self.program.unlink()
        with self.screen("connect") as screen:
            screen.expect(ENTRY)
            self.choose(screen, "provider-soup")
            code: Optional[int] = screen.wait()
        self.assertNotEqual(code, 0)
        said = " ".join(screen.output.split())
        self.assertIn("gives Borril the models of many more providers", said)
        self.assertIn(
            "provider-soup/releases/latest/download/install.sh | sh",
            said,
        )
        self.assertFalse(os.path.exists(self.home / "data" / "credentials.toml"))

    def test_cancelling_the_key_stores_nothing(self) -> None:
        with self.screen("connect", "soup") as screen:
            screen.expect("Some Router")
            self.choose(screen, "Some Router")
            screen.expect("Key of router")
            screen.type("")
            self.assertEqual(screen.wait(), 1)
            self.assertIn("nothing was connected", screen.output)
        self.assertNotIn("start --no-web", self.calls())
        self.assertFalse((self.home / "data" / "credentials.toml").exists())

    def test_without_a_terminal_connect_asks_for_a_provider(self) -> None:
        bare = self.cli("connect")
        self.assertEqual(bare.returncode, 2)
        self.assertIn("borril connect openai", bare.stderr)
        soup = self.cli("connect", "soup")
        self.assertEqual(soup.returncode, 2)
        self.assertIn("needs a terminal", soup.stderr)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
