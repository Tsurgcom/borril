"""A coding agent with a private Linux workspace for each project.

The built-in `sandbox` plugin gives the agent `bash`, `read_file`,
`write_file`, `edit_file` and `list_files`, all confined to a bubblewrap
sandbox with no network and limits on CPU, memory and disk. Each session has
its own workspace under `coder.db.sandbox/`, kept between runs, so the
project name you pass picks up an earlier piece of work. A turn budget stops
the agent from grinding: every tool result shows the time left, and when it
runs out the agent answers with what it has.

Needs bubblewrap (`bwrap`); `borril doctor` checks for it.

    ANTHROPIC_API_KEY=... uv run --project sdk/python \\
        sdk/python/examples/03_coding_agent.py todo-cli

Then ask for something, such as "Write a command-line to-do app in Python
that stores tasks in a JSON file, with tests".
"""

from __future__ import annotations

import os
import sys
from datetime import timedelta

from borril import Agent, Sandbox, TimeSettings

agent = Agent(
    name="coder",
    model=os.environ.get("BORRIL_MODEL", "anthropic/claude-sonnet-5-5"),
    instructions=(
        "You are a careful software engineer working in your own Linux workspace. "
        "Read what is already there before you change it. Run your code and its "
        "tests before you call a task done, then say in a few lines what you "
        "built and how to run it."
    ),
    plugins=["sandbox"],
    sandbox=Sandbox(cpu_secs=60, memory_mib=1024, quota_mib=500),
    time=TimeSettings(turn_budget=timedelta(minutes=10)),
    max_steps_per_turn=60,
    db="coder.db",
)


if __name__ == "__main__":
    agent.repl(session=sys.argv[1] if len(sys.argv) > 1 else "scratch")
