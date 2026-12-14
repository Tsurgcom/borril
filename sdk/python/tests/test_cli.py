from __future__ import annotations

import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from typing import Optional

from test_borril_uds_e2e import BORRILD_BIN
from test_terminal_and_repl import _anthropic_text, _anthropic_tool_use, _ThreadedMock

SDK_ROOT = Path(__file__).resolve().parents[1]
FAKE_KEY = "sk-ant-doctor-test-6f1c2e9a7b"

AGENT_FILE = textwrap.dedent(
    """
    import os
    from borril import Agent, ProviderSpec, tool

    @tool(approval=True)
    def delete_note(title: str) -> dict:
        \"\"\"Delete a note by title.\"\"\"
        return {"deleted": title}

    agent = Agent(
        model="anthropic_mock/claude-sonnet-4-5",
        instructions="Be concise.",
        tools=[delete_note],
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=os.environ["MOCK_URL"],
            api_key="sk-mock",
        ),
    )
    """
)


def _env(**extra: str) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.endswith("_API_KEY") and k not in ("BORRIL_DB", "BORRILD_BIN")
    }
    env["BORRILD_BIN"] = str(BORRILD_BIN)
    env["NO_COLOR"] = "1"
    env.update(extra)
    return env


def _borril(
    *args: str, env: dict[str, str], stdin: Optional[str] = None
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "borril", *args],
        input=stdin,
        stdin=None if stdin is not None else subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=60,
        cwd=SDK_ROOT,
        env=env,
    )


class TestDoctor(unittest.TestCase):
    def test_text_output_shows_configuration_without_secrets(self) -> None:
        result = _borril("doctor", env=_env(ANTHROPIC_API_KEY=FAKE_KEY))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(FAKE_KEY, result.stdout + result.stderr)
        self.assertIn("ANTHROPIC_API_KEY=set", result.stdout)
        self.assertIn("OPENAI_API_KEY=unset", result.stdout)
        self.assertIn(f"borrild   {BORRILD_BIN} (via BORRILD_BIN)", result.stdout)
        self.assertRegex(result.stdout, r"daemon    \S+ \(protocol 0\.3\)")

    def test_json_shape(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")
            result = _borril(
                "doctor", "--json", env=_env(ANTHROPIC_API_KEY=FAKE_KEY, BORRIL_DB=db)
            )
            self.assertFalse(Path(db).exists())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(FAKE_KEY, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(
            set(report),
            {
                "sdk",
                "python",
                "borrild",
                "daemon",
                "providers",
                "db",
                "sandbox",
                "checks",
                "ok",
            },
        )
        self.assertTrue(report["ok"])
        self.assertEqual(report["sdk"]["protocol_version"], "0.3")
        self.assertEqual(report["borrild"]["source"], "BORRILD_BIN")
        self.assertEqual(report["borrild"]["path"], str(BORRILD_BIN))
        self.assertEqual(report["borrild"]["protocol_version"], "0.3")
        self.assertEqual(report["db"], {"path": db, "source": "BORRIL_DB"})
        self.assertEqual(set(report["sandbox"]), {"path", "version", "usable"})
        providers = {p["id"]: p for p in report["providers"]}
        self.assertTrue(providers["anthropic"]["registered"])
        self.assertEqual(
            providers["anthropic"]["api_key_env"], {"ANTHROPIC_API_KEY": True}
        )
        self.assertFalse(providers["openai"]["registered"])
        self.assertEqual(providers["openai"]["api_key_env"], {"OPENAI_API_KEY": False})
        for check in report["checks"]:
            self.assertEqual(set(check), {"name", "status", "detail"})
            self.assertNotEqual(check["status"], "fail")

    def test_missing_daemon_fails_with_a_fix(self) -> None:
        env = _env(BORRILD_BIN="/nonexistent/borrild")
        result = _borril("doctor", "--json", env=env)
        self.assertEqual(result.returncode, 1, result.stderr)
        report = json.loads(result.stdout)
        self.assertFalse(report["ok"])
        failed = [c for c in report["checks"] if c["status"] == "fail"]
        self.assertEqual([c["name"] for c in failed], ["borrild"])
        self.assertIn("BORRILD_BIN points to /nonexistent/borrild", failed[0]["detail"])

        text = _borril("doctor", env=env)
        self.assertEqual(text.returncode, 1)
        self.assertIn("fail  borrild: BORRILD_BIN points to", text.stdout)

    def test_unwritable_db_directory_fails(self) -> None:
        result = _borril("doctor", "--db", "/nonexistent/dir/agent.db", env=_env())
        self.assertEqual(result.returncode, 1)
        self.assertIn("fail  db: the directory for database", result.stdout)


class TestRun(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.agent_file = self.dir / "notes_agent.py"
        self.agent_file.write_text(AGENT_FILE)
        self.db = str(self.dir / "agent.db")

    def _mock(self, responses: list) -> _ThreadedMock:
        mock = _ThreadedMock(responses)
        self.addCleanup(mock.stop)
        return mock

    def _run(
        self, mock: Optional[_ThreadedMock], *args: str, stdin: Optional[str] = None
    ) -> subprocess.CompletedProcess[str]:
        url = mock.server.base_url if mock else "http://127.0.0.1:9"
        return _borril(
            "run", str(self.agent_file), *args, env=_env(MOCK_URL=url), stdin=stdin
        )

    def test_completed_turn_streams_and_exits_zero(self) -> None:
        mock = self._mock([_anthropic_text("Paris.")])
        result = self._run(mock, "Best picnic city?")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "Paris.\n")

    def test_json_prints_the_final_reply(self) -> None:
        mock = self._mock([_anthropic_text("Paris.")])
        result = self._run(
            mock, "--json", "--session", "s1", "--db", self.db, stdin="Best city?"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        reply = json.loads(result.stdout)
        self.assertEqual(reply["status"], "completed")
        self.assertEqual(reply["text"], "Paris.")
        self.assertEqual(reply["session"], "s1")
        self.assertEqual(reply["template_id"], "notes_agent_agent")
        self.assertEqual(reply["instance_id"], "notes_agent_agent:s1")
        self.assertEqual(reply["model"], "anthropic_mock/claude-sonnet-4-5")
        self.assertEqual(reply["db"], self.db)
        self.assertEqual(reply["usage"]["input_tokens"], 70)
        self.assertTrue(reply["turn_id"])
        self.assertIn("Best city?", json.dumps(mock.server.seen_bodies[0]))

    def test_failed_turn_exits_one(self) -> None:
        mock = self._mock(
            [
                (
                    400,
                    "Bad Request",
                    '{"error":{"type":"invalid_request_error","message":"bad"}}',
                )
            ]
        )
        result = self._run(mock, "hi", "--json")
        self.assertEqual(result.returncode, 1, result.stderr)
        reply = json.loads(result.stdout)
        self.assertEqual(reply["status"], "failed")
        self.assertTrue(reply["code"])
        self.assertIn("turn failed", result.stderr)

    def test_suspended_turn_exits_three(self) -> None:
        mock = self._mock(
            [_anthropic_tool_use("toolu_c1", "delete_note", {"title": "taxes"})]
        )
        result = self._run(mock, "delete taxes", "--db", self.db)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("⏸", result.stdout)
        self.assertIn("suspended awaiting", result.stderr)

    def test_interrupt_cancels_the_turn_and_exits_130(self) -> None:
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(30)
        self.addCleanup(listener.close)
        port = listener.getsockname()[1]
        proc = subprocess.Popen(
            [sys.executable, "-m", "borril", "run", str(self.agent_file), "hi"]
            + ["--json", "--db", self.db],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            cwd=SDK_ROOT,
            env=_env(MOCK_URL=f"http://127.0.0.1:{port}"),
        )
        conn, _ = listener.accept()
        self.addCleanup(conn.close)
        proc.send_signal(signal.SIGINT)
        out, err = proc.communicate(timeout=30)
        self.assertEqual(proc.returncode, 130, err)
        self.assertEqual(json.loads(out)["status"], "interrupted")

    def test_usage_errors_exit_two(self) -> None:
        cases = [
            (["hi", "--model", "no_such_provider/x"], "rejected the agent"),
            (["hi", "--model", "plain"], "provider/model"),
            (["hi", "--db", str(self.dir / "missing" / "a.db")], "does not exist"),
            ([], "message is empty"),
            (["hi", "--agent", "nope"], "is not an Agent"),
        ]
        for args, expected in cases:
            with self.subTest(args=args):
                result = self._run(None, *args)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(expected, result.stderr)

        missing = _borril("run", str(self.dir / "nope.py"), "hi", env=_env())
        self.assertEqual(missing.returncode, 2)
        self.assertIn("no such file", missing.stderr)

        two = self.dir / "two.py"
        two.write_text(
            'from borril import Agent\na = Agent(model="m/a")\nb = Agent(model="m/b")\n'
        )
        several = _borril("run", str(two), "hi", env=_env())
        self.assertEqual(several.returncode, 2)
        self.assertIn("several agents (a, b)", several.stderr)

        no_args = _borril("run", env=_env())
        self.assertEqual(no_args.returncode, 2)

    def test_same_session_and_db_continue_the_conversation(self) -> None:
        mock = self._mock(
            [
                _anthropic_text("Noted: your cat is Miso."),
                _anthropic_text("Your cat is Miso."),
                _anthropic_text("I don't know."),
            ]
        )
        first = self._run(
            mock, "My cat is Miso.", "--session", "u1", "--db", self.db, "--json"
        )
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self._run(
            mock, "What is my cat called?", "--session", "u1", "--db", self.db
        )
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(second.stdout, "Your cat is Miso.\n")
        other = self._run(
            mock, "What is my cat called?", "--session", "u2", "--db", self.db
        )
        self.assertEqual(other.returncode, 0, other.stderr)

        bodies = [json.dumps(b) for b in mock.server.seen_bodies]
        self.assertIn("My cat is Miso.", bodies[1])
        self.assertIn("Noted: your cat is Miso.", bodies[1])
        self.assertNotIn("Miso", bodies[2])


class TestEntryPoints(unittest.TestCase):
    def test_console_script_and_module_share_the_cli(self) -> None:
        module = _borril("--help", env=_env())
        self.assertEqual(module.returncode, 0)
        for command in ("doctor", "run", "repl"):
            self.assertIn(command, module.stdout)
        run_help = _borril("run", "--help", env=_env())
        self.assertIn("3    the turn is suspended", run_help.stdout)

        script = Path(sys.executable).parent / "borril"
        if not script.exists():
            self.skipTest("the borril console script is not installed")
        result = subprocess.run(
            [str(script), "--help"], capture_output=True, text=True, timeout=30
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, module.stdout)


if __name__ == "__main__":
    unittest.main()
