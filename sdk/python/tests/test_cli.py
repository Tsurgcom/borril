from __future__ import annotations

import json
import os
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from typing import Optional
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN
from test_native_cli import CLI_BIN, seed_key
from test_terminal_and_repl import _anthropic_text, _anthropic_tool_use, _ThreadedMock

from borril import Agent
from borril._clihost import _Loaded, _prepare, _UsageError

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


_NO_KEYS = tempfile.TemporaryDirectory()
_KEYS = tempfile.TemporaryDirectory()
seed_key(Path(_KEYS.name) / "borril", "anthropic", FAKE_KEY)


def _env(**extra: str) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.endswith("_API_KEY")
        and k not in ("BORRIL_DB", "BORRILD_BIN", "BORRIL_MODEL", "BORRIL_CONFIG")
    }
    env["XDG_CONFIG_HOME"] = str(Path(tempfile.gettempdir()) / "borril-test-no-config")
    env["XDG_DATA_HOME"] = _NO_KEYS.name
    env["BORRIL_CREDENTIAL_STORE"] = "file"
    env.pop("BORRIL_HOME", None)
    env["BORRILD_BIN"] = str(BORRILD_BIN)
    env["BORRIL_PYTHON"] = sys.executable
    env["NO_COLOR"] = "1"
    env.update(extra)
    return env


def _borril(
    *args: str, env: dict[str, str], stdin: Optional[str] = None
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(CLI_BIN), *args],
        input=stdin,
        stdin=None if stdin is not None else subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=60,
        cwd=SDK_ROOT,
        env=env,
    )


_NEEDS_CLI = unittest.skipIf(
    CLI_BIN is None, "build the native CLI: cargo build --bin borril"
)


@_NEEDS_CLI
class TestCommandLine(unittest.TestCase):
    def test_stray_words_are_usage_errors_and_reach_no_agent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env = _env(BORRIL_HOME=tmp)
            for args in (["chat", "list"], ["chat", "hello"], ["run", "a.py", "hi"]):
                with self.subTest(args=args):
                    result = _borril(*args, env=env)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn("unexpected argument", result.stderr)
            self.assertFalse((Path(tmp) / "chat.db").exists())

    def test_flags_belong_to_their_command(self) -> None:
        result = _borril("doctor", "--approve", env=_env())
        self.assertEqual(result.returncode, 2)
        self.assertIn("--approve", result.stderr)

    def test_help_and_completions(self) -> None:
        top = _borril("--help", env=_env())
        self.assertEqual(top.returncode, 0)
        for command in ("chat", "run", "repl", "doctor", "completions"):
            self.assertIn(command, top.stdout)
        self.assertNotIn("attach", top.stdout)
        self.assertIn("3    the turn waits for a person", top.stdout)
        run_help = _borril("run", "--help", env=_env())
        self.assertIn("--message", run_help.stdout)
        bash = _borril("completions", "bash", env=_env())
        self.assertEqual(bash.returncode, 0)
        self.assertIn("_borril", bash.stdout)

    def test_the_sdk_installs_no_borril_command(self) -> None:
        self.assertFalse((Path(sys.executable).parent / "borril").exists())
        module = subprocess.run(
            [sys.executable, "-m", "borril"], capture_output=True, text=True
        )
        self.assertNotEqual(module.returncode, 0)

    def test_python_agents_without_the_sdk_name_the_missing_sdk(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "python"
            fake.write_text(
                f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -I -S "$@"\n'
            )
            fake.chmod(0o755)
            agent = Path(tmp) / "agent.py"
            agent.write_text("from borril import Agent\nagent = Agent(model='m/a')\n")
            env = _env(BORRIL_PYTHON=str(fake))
            for args, code, stdin in [
                (["run", str(agent), "-m", "hi"], 2, None),
                (["repl", str(agent)], 2, "/quit\n"),
                (["agents", "list", str(agent)], 1, None),
            ]:
                with self.subTest(command=args[0]):
                    result = _borril(*args, env=env, stdin=stdin)
                    self.assertEqual(result.returncode, code, result.stderr)
                    self.assertIn("cannot import the borril Python SDK", result.stderr)
                    self.assertIn("--python", result.stderr)
                    self.assertNotIn("Traceback", result.stderr)


@_NEEDS_CLI
class TestDoctor(unittest.TestCase):
    def test_text_output_shows_configuration_without_secrets(self) -> None:
        result = _borril(
            "doctor", env=_env(XDG_DATA_HOME=_KEYS.name, ANTHROPIC_API_KEY=FAKE_KEY)
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(FAKE_KEY, result.stdout + result.stderr)
        self.assertIn("key in file ANTHROPIC_API_KEY=ignored", result.stdout)
        self.assertIn("keystore  file", result.stdout)
        self.assertIn("warn  environment: ANTHROPIC_API_KEY", result.stdout)
        self.assertIn("borril SDK protocol 0.18", result.stdout)

    def test_json_shape(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")
            result = _borril(
                "doctor",
                "--json",
                "--db",
                db,
                env=_env(XDG_DATA_HOME=_KEYS.name, ANTHROPIC_API_KEY=FAKE_KEY),
            )
            self.assertFalse(Path(db).exists())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(FAKE_KEY, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(
            set(report),
            {
                "version",
                "protocol_version",
                "python",
                "node",
                "providers",
                "db",
                "sandbox",
                "agent_bash",
                "agent",
                "profile",
                "keystore",
                "checks",
                "ok",
            },
        )
        self.assertEqual(set(report["agent"]), {"config", "extensions"})
        self.assertIsNone(report["agent"]["config"])
        self.assertTrue(report["ok"])
        self.assertEqual(report["profile"]["name"], "development")
        limits = {limit["key"]: limit for limit in report["profile"]["limits"]}
        self.assertEqual(limits["max_turn_spend_usd"]["value"], "$15")
        self.assertEqual(limits["max_turn_spend_usd"]["source"], "built-in")
        self.assertEqual(report["protocol_version"], "0.18")
        self.assertEqual(report["python"]["sdk_protocol_version"], "0.18")
        self.assertEqual(
            report["db"],
            {"path": db, "source": "--db", "schema": {"exists": False, "build": 22}},
        )
        providers = {p["id"]: p for p in report["providers"]}
        self.assertTrue(providers["anthropic"]["registered"])
        self.assertEqual(
            providers["anthropic"]["api_key_env"], {"ANTHROPIC_API_KEY": True}
        )
        self.assertEqual(providers["anthropic"]["stored"], "file")
        self.assertIsNone(providers["openai"]["stored"])
        self.assertEqual(report["keystore"]["store"], "file")
        self.assertEqual(report["keystore"]["providers"], ["anthropic"])
        self.assertEqual(report["keystore"]["env_ignored"], ["ANTHROPIC_API_KEY"])
        self.assertFalse(providers["openai"]["registered"])
        self.assertEqual(providers["openai"]["api_key_env"], {"OPENAI_API_KEY": False})
        for check in report["checks"]:
            self.assertEqual(set(check), {"name", "status", "detail"})
            self.assertNotEqual(check["status"], "fail")

    def test_redaction_spares_lookalike_variables_and_hides_leaked_secrets(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / f"{FAKE_KEY}.db")
            env = _env(
                XDG_DATA_HOME=_KEYS.name,
                ANTHROPIC_API_KEY=FAKE_KEY,
                ANSIBLE_HOST_KEY_CHECKING="false",
                GIT_AUTHOR_NAME="borrild",
            )
            result = _borril("doctor", "--json", "--db", db, env=env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(FAKE_KEY, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertIs(report["ok"], True)
        self.assertEqual(report["db"]["path"], str(Path(tmp) / "***.db"))

    def test_reads_the_user_config_that_the_agent_applies(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / "borril" / "borril.toml"
            config.parent.mkdir()
            config.write_text(
                "[development.limits]\n"
                "max_turn_spend_usd = 3\n"
                "[development.permissions]\n"
                'rules = ["bash(git *)"]\n'
            )
            db = str(Path(tmp) / "agent.db")
            env = _env(
                XDG_DATA_HOME=_KEYS.name,
                ANTHROPIC_API_KEY=FAKE_KEY,
                XDG_CONFIG_HOME=tmp,
            )
            result = _borril("doctor", "--json", "--db", db, env=env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        profile = json.loads(result.stdout)["profile"]
        self.assertEqual(profile["config_file"], str(config))
        limits = {limit["key"]: limit for limit in profile["limits"]}
        self.assertEqual(limits["max_turn_spend_usd"]["value"], "$3")
        self.assertEqual(limits["max_turn_spend_usd"]["source"], "config file")
        self.assertEqual(profile["permissions"], ["bash(git *)=allow"])

    def test_invalid_ui_config_fails_the_config_check(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for raw, needle in [
                ('[ui]\ntheme = "nope"\n', "ui.theme"),
                ("[ui]\ntheme = 1\n", "ui.theme must be a string"),
                ('[ui]\nthem = "nord"\n', "ui.them"),
            ]:
                with self.subTest(raw=raw):
                    config = Path(tmp) / "borril.toml"
                    config.write_text(raw)
                    db = str(Path(tmp) / "agent.db")
                    result = _borril(
                        "doctor",
                        "--json",
                        "--db",
                        db,
                        env=_env(
                            BORRIL_CONFIG=str(config),
                            XDG_DATA_HOME=_KEYS.name,
                        ),
                    )
                    self.assertEqual(
                        result.returncode, 1, result.stdout + result.stderr
                    )
                    report = json.loads(result.stdout)
                    self.assertIs(report["ok"], False)
                    checks = [
                        c
                        for c in report["checks"]
                        if c["name"] == "config" and c["status"] == "fail"
                    ]
                    self.assertTrue(
                        any(needle in c["detail"] for c in checks),
                        report["checks"],
                    )

    def test_unwritable_db_directory_fails(self) -> None:
        result = _borril("doctor", "--db", "/nonexistent/dir/agent.db", env=_env())
        self.assertEqual(result.returncode, 1)
        self.assertIn("fail  db: the directory for database", result.stdout)


@_NEEDS_CLI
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
        self,
        mock: Optional[_ThreadedMock],
        *args: str,
        stdin: Optional[str] = None,
        **extra: str,
    ) -> subprocess.CompletedProcess[str]:
        url = mock.server.base_url if mock else "http://127.0.0.1:9"
        return _borril(
            "run",
            str(self.agent_file),
            *args,
            env=_env(MOCK_URL=url, **extra),
            stdin=stdin,
        )

    def test_another_users_agent_needs_write(self) -> None:
        mock = self._mock([_anthropic_text("Hi Bob.")])
        refused = self._run(mock, "-m", "hi", "--user", "bob", USER="ada")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn("pass --write", refused.stderr)
        self.assertEqual(mock.server.seen_bodies, [])
        own = self._run(mock, "-m", "hi", "--user", "bob", "--write", USER="ada")
        self.assertEqual(own.returncode, 0, own.stderr)
        self.assertEqual(own.stdout, "Hi Bob.\n")

    def test_run_loads_agent_from_directory_with_colon(self) -> None:
        mock = self._mock(
            [_anthropic_text("From colon dir."), _anthropic_text("Named.")]
        )
        colon_dir = self.dir / "runs" / "2026-12-20T10:00"
        colon_dir.mkdir(parents=True)
        agent_file = colon_dir / "notes_agent.py"
        agent_file.write_text(AGENT_FILE)
        env = _env(MOCK_URL=mock.server.base_url)
        first = _borril("run", str(agent_file), "-m", "hi", "--temp", env=env)
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(first.stdout, "From colon dir.\n")
        second = _borril("run", f"{agent_file}:agent", "-m", "hi", "--temp", env=env)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(second.stdout, "Named.\n")

    def test_the_database_sits_beside_the_file_or_under_borril_home(self) -> None:
        mock = self._mock([_anthropic_text(t) for t in ("A.", "B.", "C.", "D.")])
        beside = self.dir / "notes_agent.borril.db"
        first = self._run(mock, "-m", "hi")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue(beside.is_file())
        self.assertIn(f"created {beside}", first.stderr)
        self.assertIn("*.borril.db*", first.stderr)
        again = self._run(mock, "-m", "hi again")
        self.assertNotIn("created", again.stderr)
        self.assertIn("hi", json.dumps(mock.server.seen_bodies[1]))

        home = self.dir / "home"
        moved = self._run(mock, "-m", "hi", BORRIL_HOME=str(home))
        self.assertEqual(moved.returncode, 0, moved.stderr)
        self.assertTrue((home / "notes_agent.borril.db").is_file())

        beside.unlink()
        for leftover in self.dir.glob("notes_agent.borril.db*"):
            if leftover.is_file():
                leftover.unlink()
        temp = self._run(mock, "-m", "hi", "--temp", "--user", "x")
        self.assertEqual(temp.returncode, 0, temp.stderr)
        self.assertEqual(list(self.dir.glob("*.borril.db*")), [])

    def test_agents_reads_what_run_stored(self) -> None:
        mock = self._mock([_anthropic_text("Noted: Miso.")])
        stored = self._run(mock, "-m", "My cat is Miso.", USER="ada")
        self.assertEqual(stored.returncode, 0, stored.stderr)
        env = _env(MOCK_URL=mock.server.base_url, USER="ada")
        listed = _borril("agents", "list", str(self.agent_file), "--json", env=env)
        self.assertEqual(listed.returncode, 0, listed.stderr)
        rows = json.loads(listed.stdout)
        self.assertEqual(
            [(r["agent"], r["user"]) for r in rows], [("notes_agent_agent", "ada")]
        )
        table = _borril("agents", "list", str(self.agent_file), env=env)
        self.assertIn("notes_agent_agent", table.stdout)
        history = _borril("agents", "history", str(self.agent_file), env=env)
        self.assertEqual(history.returncode, 0, history.stderr)
        self.assertIn("you: My cat is Miso.", history.stdout)
        self.assertIn("agent: Noted: Miso.", history.stdout)
        show = _borril(
            "agents",
            "show",
            "notes_agent_agent",
            "--db",
            str(self.dir / "notes_agent.borril.db"),
            env=env,
        )
        self.assertEqual(show.returncode, 0, show.stderr)
        self.assertIn("user      ada", show.stdout)
        missing = _borril(
            "agents", "show", str(self.agent_file), "--user", "zed", env=env
        )
        self.assertEqual(missing.returncode, 1)
        self.assertIn("no agent", missing.stderr)

    def test_one_turn_checks_only_an_explicit_theme_flag(self) -> None:
        mock = self._mock([_anthropic_text("Paris."), _anthropic_text("Paris.")])
        config = self.dir / "bad-ui.toml"
        config.write_text('[ui]\ntheme = "nope"\n')
        ok = self._run(
            mock,
            "-m",
            "hi",
            "--json",
            BORRIL_THEME="nope",
            BORRIL_CONFIG=str(config),
        )
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertEqual(json.loads(ok.stdout)["text"], "Paris.")
        bad = self._run(mock, "-m", "hi", "--theme", "nope")
        self.assertEqual(bad.returncode, 2, bad.stdout + bad.stderr)
        self.assertIn("--theme", bad.stderr)

    def test_completed_turn_streams_and_exits_zero(self) -> None:
        mock = self._mock([_anthropic_text("Paris.")])
        result = self._run(mock, "-m", "Best picnic city?")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "Paris.\n")

    def test_usage_prints_tokens_and_cost_to_stderr(self) -> None:
        mock = self._mock([_anthropic_text("Paris.")])
        result = self._run(mock, "-m", "Best picnic city?", "--usage")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "Paris.\n")
        self.assertRegex(result.stderr, r"in 70 out \d+ .* \$\d")

    def test_json_prints_the_final_reply(self) -> None:
        mock = self._mock([_anthropic_text("Paris.")])
        result = self._run(
            mock,
            "--json",
            "--write",
            "--user",
            "s1",
            "--db",
            self.db,
            stdin="Best city?",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        reply = json.loads(result.stdout)
        self.assertEqual(reply["status"], "completed")
        self.assertEqual(reply["text"], "Paris.")
        self.assertEqual(reply["user"], "s1")
        self.assertEqual(reply["template_id"], "notes_agent_agent")
        self.assertEqual(reply["instance_id"], "notes_agent_agent:s1")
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
        result = self._run(mock, "-m", "hi", "--json")
        self.assertEqual(result.returncode, 1, result.stderr)
        reply = json.loads(result.stdout)
        self.assertEqual(reply["status"], "failed")
        self.assertTrue(reply["code"])
        self.assertIn("turn failed", result.stderr)

    def _lines(self, result: subprocess.CompletedProcess[str]) -> list:
        self.assertTrue(result.stdout.endswith("\n"), result.stdout)
        return [json.loads(line) for line in result.stdout.splitlines()]

    def test_jsonl_streams_events_and_ends_on_the_json_report(self) -> None:
        def run(db: str, *flags: str) -> subprocess.CompletedProcess[str]:
            mock = self._mock([_anthropic_text("Paris.")])
            return self._run(
                mock, "-m", "Best city?", "--user", "s1", "--write", "--db", db, *flags
            )

        streamed = run(self.db, "--jsonl")
        self.assertEqual(streamed.returncode, 0, streamed.stderr)
        lines = self._lines(streamed)
        start, events, result = lines[0], lines[1:-1], lines[-1]
        self.assertEqual(start["type"], "start")
        self.assertEqual(start["agent"], "notes_agent_agent")
        self.assertEqual(start["user"], "s1")
        self.assertTrue(start["model"])
        self.assertTrue(start["protocol_version"])
        self.assertTrue(start["borril_version"])
        self.assertTrue(events)
        self.assertTrue(all(e["type"] == "event" for e in events))
        kinds = [e["event"]["type"] for e in events]
        self.assertIn("message_delta", kinds)
        self.assertLess(kinds.index("message_delta"), kinds.index("turn_finished"))
        self.assertEqual(result["type"], "result")

        reported = run(str(self.dir / "other.db"), "--json")
        self.assertEqual(reported.returncode, 0, reported.stderr)
        report = json.loads(reported.stdout)
        del result["type"]
        self.assertEqual(set(result), set(report))
        for varying in ("turn_id",):
            self.assertTrue(result.pop(varying))
            report.pop(varying)
        self.assertEqual(result, report)

        both = self._run(None, "-m", "hi", "--json", "--jsonl")
        self.assertEqual(both.returncode, 2)
        self.assertIn("cannot be used with", both.stderr)

    def test_jsonl_ends_a_paused_turn_on_a_suspended_result(self) -> None:
        mock = self._mock(
            [_anthropic_tool_use("toolu_c1", "delete_note", {"title": "taxes"})]
        )
        result = self._run(
            mock,
            "-m",
            "delete taxes",
            "--user",
            "s",
            "--write",
            "--db",
            self.db,
            "--jsonl",
        )
        self.assertEqual(result.returncode, 3, result.stderr)
        lines = self._lines(result)
        self.assertEqual(lines[0]["type"], "start")
        last = lines[-1]
        self.assertEqual(last["type"], "result")
        self.assertEqual(last["status"], "suspended")
        self.assertEqual(last["kind"], "tool_approval")
        self.assertEqual(last["payload"]["tool_name"], "delete_note")
        self.assertIn("suspended", [e["event"]["type"] for e in lines[1:-1]])

    def test_jsonl_reports_an_error_before_the_turn_as_a_line(self) -> None:
        refused = self._run(None, "-m", "hi", "--user", "bob", "--jsonl", USER="ada")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        (line,) = self._lines(refused)
        self.assertEqual(line["type"], "error")
        self.assertIn("pass --write", line["message"])

    def test_json_reports_an_error_before_the_turn_as_one_object(self) -> None:
        refused = self._run(None, "-m", "hi", "--user", "bob", "--json", USER="ada")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn("pass --write", refused.stderr)
        error = json.loads(refused.stdout)
        self.assertEqual(error["type"], "error")
        self.assertIn("pass --write", error["message"])
        jsonl = self._run(None, "-m", "hi", "--user", "bob", "--jsonl", USER="ada")
        (line,) = self._lines(jsonl)
        self.assertEqual(error, line)

    def test_suspended_turn_exits_three_until_resolved(self) -> None:
        mock = self._mock(
            [
                _anthropic_tool_use("toolu_c1", "delete_note", {"title": "taxes"}),
                _anthropic_text("Deleted taxes."),
            ]
        )
        session = ["--write", "--user", "s", "--db", self.db]
        result = self._run(mock, "-m", "delete taxes", *session)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("⏸ ", result.stderr)
        self.assertIn("delete_note", result.stderr)
        self.assertIn("resume it with --approve or --reject", result.stderr)

        again = self._run(mock, "-m", "hello?", *session, "--json")
        self.assertEqual(again.returncode, 3, again.stderr)
        pending = json.loads(again.stdout)
        self.assertEqual(pending["status"], "suspended")
        self.assertEqual(pending["kind"], "tool_approval")
        self.assertEqual(pending["payload"]["tool_name"], "delete_note")
        self.assertEqual(len(mock.server.seen_bodies), 1)

        both = self._run(mock, "-m", "hello?", *session, "--approve")
        self.assertEqual(both.returncode, 2)
        self.assertIn("cannot be used with", both.stderr)

        approved = self._run(mock, *session, "--approve")
        self.assertEqual(approved.returncode, 0, approved.stderr)
        self.assertIn("Deleted taxes.", approved.stdout)
        self.assertNotIn("hello?", json.dumps(mock.server.seen_bodies))

        nothing = self._run(mock, *session, "--reject", "no")
        self.assertEqual(nothing.returncode, 2)
        self.assertIn("has no suspended turn", nothing.stderr)

    def test_interrupt_cancels_the_turn_and_exits_130(self) -> None:
        for whole_group in (False, True):
            with self.subTest(whole_group=whole_group):
                self._interrupt(whole_group)

    def _interrupt(self, whole_group: bool) -> None:
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(30)
        self.addCleanup(listener.close)
        port = listener.getsockname()[1]
        proc = subprocess.Popen(
            [str(CLI_BIN), "run", str(self.agent_file), "-m", "hi"]
            + ["--json", "--db", self.db],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            cwd=SDK_ROOT,
            env=_env(MOCK_URL=f"http://127.0.0.1:{port}"),
            start_new_session=True,
        )
        conn, _ = listener.accept()
        self.addCleanup(conn.close)
        if whole_group:
            os.killpg(proc.pid, signal.SIGINT)
        else:
            proc.send_signal(signal.SIGINT)
        out, err = proc.communicate(timeout=30)
        self.assertEqual(proc.returncode, 130, err)
        self.assertEqual(json.loads(out)["status"], "interrupted")

    def test_model_override_keeps_the_conversation(self) -> None:
        mock = self._mock(
            [_anthropic_text("Noted: Miso."), _anthropic_text("Miso, says Opus.")]
        )
        first = self._run(
            mock, "-m", "My cat is Miso.", "--write", "--user", "m", "--db", self.db
        )
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self._run(
            mock,
            "-m",
            "What is my cat called?",
            "--write",
            "--user",
            "m",
            "--db",
            self.db,
            "--model",
            "anthropic_mock/claude-opus-4-5",
            "--json",
        )
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(mock.server.seen_bodies[0]["model"], "claude-sonnet-4-5")
        self.assertEqual(mock.server.seen_bodies[1]["model"], "claude-opus-4-5")
        self.assertIn("Noted: Miso.", json.dumps(mock.server.seen_bodies[1]))

    def test_usage_errors_exit_two(self) -> None:
        cases = [
            (["-m", "hi", "--model", "no_such_provider/x"], "is not registered"),
            (
                ["-m", "hi", "--model", "openai/gpt-5"],
                "provider 'openai' is not set up: run `borril connect openai`",
            ),
            (["-m", "hi", "--model", "plain"], "provider/model"),
            (
                ["-m", "hi", "--db", str(self.dir / "missing" / "a.db")],
                "does not exist",
            ),
            ([], "message is empty"),
            (["-m", "hi", "--agent", "nope"], "is not an Agent"),
        ]
        for args, expected in cases:
            with self.subTest(args=args):
                result = self._run(None, *args)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(expected, result.stderr)

        missing = _borril("run", str(self.dir / "nope.py"), "-m", "hi", env=_env())
        self.assertEqual(missing.returncode, 2)
        self.assertIn("no such file", missing.stderr)

        two = self.dir / "two.py"
        two.write_text(
            'from borril import Agent\na = Agent(model="m/a")\nb = Agent(model="m/b")\n'
        )
        several = _borril("run", str(two), "-m", "hi", env=_env())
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
            mock,
            "-m",
            "My cat is Miso.",
            "--write",
            "--user",
            "u1",
            "--db",
            self.db,
            "--json",
        )
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self._run(
            mock,
            "-m",
            "What is my cat called?",
            "--write",
            "--user",
            "u1",
            "--db",
            self.db,
        )
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(second.stdout, "Your cat is Miso.\n")
        other = self._run(
            mock,
            "-m",
            "What is my cat called?",
            "--write",
            "--user",
            "u2",
            "--db",
            self.db,
        )
        self.assertEqual(other.returncode, 0, other.stderr)

        bodies = [json.dumps(b) for b in mock.server.seen_bodies]
        self.assertIn("My cat is Miso.", bodies[1])
        self.assertIn("Noted: your cat is Miso.", bodies[1])
        self.assertNotIn("Miso", bodies[2])

    def test_repl_and_run_share_a_session(self) -> None:
        mock = self._mock(
            [_anthropic_text("Noted: Miso."), _anthropic_text("Your cat is Miso.")]
        )
        session = ["--write", "--user", "r", "--db", self.db]
        repl = _borril(
            "repl",
            str(self.agent_file),
            *session,
            env=_env(MOCK_URL=mock.server.base_url),
            stdin="My cat is Miso.\n",
        )
        self.assertEqual(repl.returncode, 0, repl.stderr)
        self.assertIn("Noted: Miso.", repl.stdout)
        then = self._run(mock, "-m", "What is my cat called?", *session)
        self.assertEqual(then.returncode, 0, then.stderr)
        self.assertEqual(then.stdout, "Your cat is Miso.\n")
        self.assertIn("Noted: Miso.", json.dumps(mock.server.seen_bodies[1]))


class TestDatabaseOption(unittest.TestCase):
    def test_borril_db_applies_only_to_agents_that_start_their_daemon(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db = str(Path(tmp) / "agent.db")
            path = Path(tmp) / "remote.py"
            remote = Agent(
                name="a406", model="m/x", socket=str(Path(tmp) / "none.sock")
            )
            local = Agent(model="m/x", borrild_bin=BORRILD_BIN)
            with mock.patch.dict(os.environ, {"BORRIL_DB": db}):
                self.assertIsNone(
                    _prepare(_Loaded(remote, "agent", path), db=None, model=None)
                )
                self.assertEqual(
                    _prepare(_Loaded(local, "agent", path), db=None, model=None), db
                )
                with self.assertRaisesRegex(_UsageError, "--db needs an Agent"):
                    _prepare(_Loaded(remote, "agent", path), db=db, model=None)
            self.assertEqual(remote.template_id, "a406")
            self.assertEqual(local.template_id, "remote_agent")

    def test_a_read_only_host_needs_no_writable_or_existing_db_directory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "agent.py"
            locked = Path(tmp) / "locked"
            locked.mkdir()
            locked.chmod(0o500)
            try:
                for db in (str(locked / "agent.db"), str(Path(tmp) / "gone" / "a.db")):
                    agent = Agent(model="m/x", borrild_bin=BORRILD_BIN)
                    self.assertEqual(
                        _prepare(
                            _Loaded(agent, "agent", path),
                            db=db,
                            model=None,
                            read_only=True,
                        ),
                        db,
                    )
                    if os.geteuid() != 0 or not db.startswith(str(locked)):
                        with self.assertRaises(_UsageError):
                            _prepare(
                                _Loaded(
                                    Agent(model="m/x", borrild_bin=BORRILD_BIN),
                                    "agent",
                                    path,
                                ),
                                db=db,
                                model=None,
                            )
                self.assertFalse((Path(tmp) / "gone").exists())
                self.assertEqual(list(locked.iterdir()), [])
            finally:
                locked.chmod(0o700)


if __name__ == "__main__":
    unittest.main()
