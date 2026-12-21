"""Release notes for a git repository: typed tools plus a skill.

Two read-only tools let the agent read the real history of the repository you
run it in. The house style lives in `skills/release-notes/SKILL.md`. The model
sees only the skill's name and description until it loads the skill, so an
agent can carry many skills without paying for them on every turn.

Run it from inside any git repository, with the ref to start after:

    ANTHROPIC_API_KEY=... uv run --project sdk/python \\
        sdk/python/examples/01_release_notes.py v0.1.0
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

from borril import Agent, tool


def git(*args: str) -> str:
    done = subprocess.run(["git", *args], capture_output=True, text=True)
    if done.returncode != 0:
        raise ValueError(done.stderr.strip())
    return done.stdout


def _ref(name: str, value: str) -> str:
    if not value.strip() or value.lstrip().startswith("-"):
        raise ValueError(f"{name} must be a git ref, not an option: {value!r}")
    return value


@tool
def list_commits(since: str, until: str = "HEAD") -> str:
    """List the commits after one git ref up to another, oldest first.

    Args:
        since: Tag, branch or commit to start after, such as "v1.2.0".
        until: Tag, branch or commit to stop at.
    """
    start = _ref("since", since)
    end = _ref("until", until)
    return (
        git(
            "log",
            "--reverse",
            "--format=%h %s",
            "--end-of-options",
            f"{start}..{end}",
        )
        or "None."
    )


@tool
def show_commit(commit: str) -> str:
    """Show a commit's full message and the files it changed.

    Args:
        commit: Commit hash, as listed by list_commits.
    """
    return git(
        "show", "--stat", "--format=%B", "--end-of-options", _ref("commit", commit)
    )


agent = Agent(
    model=os.environ.get("BORRIL_MODEL", "anthropic/claude-sonnet-5-5"),
    instructions="You write release notes for the git repository your tools read.",
    tools=[list_commits, show_commit],
    skills=[Path(__file__).parent / "skills"],
)


if __name__ == "__main__":
    since = sys.argv[1] if len(sys.argv) > 1 else "HEAD~20"
    agent.ask(f"Write the release notes for everything after {since}.", stream=True)
