from __future__ import annotations

import asyncio
import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, Optional
from unittest.mock import patch

from test_borril_uds_e2e import BORRILD_BIN, REPO_ROOT, MockSseServer
from test_plugins import bwrap_works, tool_results
from test_tools_and_skills import text_reply, tool_use

from borril import Agent

EXAMPLES = REPO_ROOT / "sdk" / "python" / "examples"


def result_text(body: dict, call_id: str) -> str:
    content: Any = tool_results(body)[call_id]
    if isinstance(content, list):
        content = "".join(block.get("text", "") for block in content)
    return str(content)


def user_texts(body: dict) -> list[str]:
    texts = []
    for message in body.get("messages", []):
        content = message.get("content")
        if message.get("role") != "user":
            continue
        if isinstance(content, str):
            texts.append(content)
        else:
            texts.extend(b.get("text", "") for b in content if b.get("type") == "text")
    return texts


def git(repo: Path, *args: str) -> None:
    if not (repo / ".git").exists():
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    identity = ["-c", "user.name=Example", "-c", "user.email=example@example.com"]
    subprocess.run(["git", *identity, *args], cwd=repo, check=True, capture_output=True)


class TestExamplesLoad(unittest.TestCase):
    def test_every_example_defines_an_agent(self) -> None:
        scripts = sorted(EXAMPLES.glob("*.py"))
        self.assertGreaterEqual(len(scripts), 6)
        with patch.dict(os.environ, {"BORRILD_BIN": str(BORRILD_BIN)}):
            for script in scripts:
                with self.subTest(script.name):
                    namespace = runpy.run_path(str(script), run_name="example")
                    self.assertIsInstance(namespace["agent"], Agent)


class TestExamplesRun(unittest.IsolatedAsyncioTestCase):
    async def run_example(
        self,
        name: str,
        responses: list[str],
        *args: str,
        stdin: str = "",
        cwd: Optional[Path] = None,
    ) -> tuple[str, MockSseServer]:
        mock = MockSseServer(responses)
        await mock.start()
        env = dict(
            os.environ,
            ANTHROPIC_BASE_URL=mock.base_url,
            ANTHROPIC_API_KEY="sk-mock",
            BORRILD_BIN=str(BORRILD_BIN),
            NO_COLOR="1",
        )
        try:
            proc = await asyncio.create_subprocess_exec(
                sys.executable,
                str(EXAMPLES / name),
                *args,
                cwd=cwd or REPO_ROOT,
                env=env,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.STDOUT,
            )
            out, _ = await asyncio.wait_for(proc.communicate(stdin.encode()), 60)
        finally:
            await mock.stop()
        output = out.decode()
        self.assertEqual(proc.returncode, 0, output)
        return output, mock

    async def test_minimal_agent(self) -> None:
        out, _ = await self.run_example(
            "00_minimal_agent.py",
            [
                tool_use("c1", "get_weather", {"city": "Paris"}),
                text_reply("Tokyo is sunnier."),
                text_reply("Bring sunglasses."),
            ],
        )
        self.assertIn("Tokyo is sunnier.", out)
        self.assertIn("Bring sunglasses.", out)

    async def test_minimal_agent_runs_offline_without_a_key(self) -> None:
        env = {k: v for k, v in os.environ.items() if not k.startswith("ANTHROPIC_")}
        env.update(BORRILD_BIN=str(BORRILD_BIN), NO_COLOR="1")
        proc = await asyncio.create_subprocess_exec(
            sys.executable,
            str(EXAMPLES / "00_minimal_agent.py"),
            cwd=REPO_ROOT,
            env=env,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )
        out, _ = await asyncio.wait_for(proc.communicate(), 60)
        output = out.decode()
        self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(output.count('get_weather(city="Paris")'), 1, output)
        self.assertIn('"condition": "sunny"', output)
        self.assertIn("Tokyo: sunny", output)
        self.assertIn("sunglasses", output)

    async def test_release_notes_reads_git_and_offers_the_skill(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            for subject in ["Start", "Add CSV export", "Fix crash on empty input"]:
                git(repo, "commit", "--allow-empty", "-m", subject)
                if subject == "Start":
                    git(repo, "tag", "v1.0.0")
            _, mock = await self.run_example(
                "01_release_notes.py",
                [
                    tool_use("c1", "list_commits", {"since": "v1.0.0"}),
                    text_reply("**New**\n- Added CSV export."),
                ],
                "v1.0.0",
                cwd=repo,
            )
        self.assertIn("release-notes", json.dumps(mock.seen_bodies[0]))
        commits = result_text(mock.seen_bodies[-1], "c1")
        self.assertIn("Add CSV export", commits)
        self.assertIn("Fix crash on empty input", commits)
        self.assertNotIn("Start", commits)

    def test_release_notes_git_tools_reject_option_like_arguments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git(repo, "commit", "--allow-empty", "-m", "Start")
            git(repo, "commit", "--allow-empty", "-m", "Add feature")
            head = subprocess.run(
                ["git", "rev-parse", "HEAD"],
                cwd=repo,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            target = repo / "precious.txt"
            target.write_text("keep me")
            fresh = repo / "should-not-exist.txt"

            with patch.dict(os.environ, {"BORRILD_BIN": str(BORRILD_BIN)}):
                namespace = runpy.run_path(
                    str(EXAMPLES / "01_release_notes.py"), run_name="example"
                )
            show_commit = namespace["show_commit"].fn
            list_commits = namespace["list_commits"].fn

            old_cwd = Path.cwd()
            os.chdir(repo)
            try:
                with self.assertRaises(ValueError):
                    show_commit(f"--output={target}")
                with self.assertRaises(ValueError):
                    show_commit(f"--output={fresh}")
                with self.assertRaises(ValueError):
                    list_commits(f"--output={target}")
                with self.assertRaises(ValueError):
                    list_commits("HEAD~1", f"--output={target}")
                self.assertIn("Add feature", show_commit(head))
                self.assertIn("Add feature", list_commits("HEAD~1", "HEAD"))
            finally:
                os.chdir(old_cwd)

            self.assertEqual(target.read_text(), "keep me")
            self.assertFalse(fresh.exists())

    async def test_personal_assistant_remembers_a_user_across_restarts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cwd = Path(tmp)
            first, _ = await self.run_example(
                "02_personal_assistant.py",
                [
                    tool_use("c1", "add_todo", {"task": "Buy milk"}),
                    text_reply("Added."),
                ],
                "--user",
                "alice",
                "--timezone",
                "Europe/Berlin",
                stdin="Put buy milk on my list\n",
                cwd=cwd,
            )
            self.assertEqual(first.count('add_todo(task="Buy milk")'), 1, first)
            self.assertEqual(first.count("Added."), 1, first)
            _, mock = await self.run_example(
                "02_personal_assistant.py",
                [tool_use("c2", "list_todos", {}), text_reply("Buy milk.")],
                "--user",
                "alice",
                stdin="What is on my list?\n",
                cwd=cwd,
            )
            last = mock.seen_bodies[-1]
            self.assertIn("Buy milk", result_text(last, "c2"))
            said = user_texts(last)
            self.assertIn("Put buy milk on my list", " ".join(said))
            self.assertIn("Europe/Berlin", said[0])
            self.assertNotIn("time zone", said[-1])
            self.assertIn("schedule_wakeup", json.dumps(last["tools"]))

    async def test_custom_plugin_tool_reaches_the_model(self) -> None:
        out, mock = await self.run_example(
            "04_custom_plugin.py", [text_reply("Read it.")], "https://example.com"
        )
        self.assertIn("Read it.", out)
        body = mock.seen_bodies[0]
        self.assertIn("read_page", json.dumps(body["tools"]))
        self.assertIn("Name the URL", json.dumps(body["system"]))

    @unittest.skipUnless(bwrap_works(), "bubblewrap is not available")
    async def test_coding_agent_runs_commands_in_its_workspace(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            _, mock = await self.run_example(
                "03_coding_agent.py",
                [
                    tool_use("c1", "bash", {"command": "echo hi > a.txt && cat a.txt"}),
                    text_reply("Done."),
                ],
                "demo",
                stdin="Write a file\n",
                cwd=Path(tmp),
            )
            self.assertTrue((Path(tmp) / "coder.db.sandbox").is_dir())
        result = result_text(mock.seen_bodies[-1], "c1")
        self.assertIn('"exit_code":0', result.replace(" ", ""))
        self.assertIn("left]", result)


if __name__ == "__main__":
    unittest.main()
