"""A personal assistant that keeps each user's to-do list and reminds them.

Each user has one durable agent, named by `--user`. Conversations, reminders
and proactive wakes are stored in `assistant.db` and the to-do lists in
`todos.db`, so you can stop the program, start it again with the same user,
and the assistant carries on where it left off. It uses Borril's time
features:

- Each message is stamped with the user's local time, so the model can work
  out when "tomorrow at nine" is.
- `scheduling=True` gives the model a `schedule_wakeup` tool. "Remind me at
  five to call Sam" becomes a durable schedule that fires even after a
  restart, and the answer of the turn it starts is printed as the reminder.
- A proactive wake looks at the to-do list every two hours during the day and
  speaks up only when something is due. Type /check to run one now.

    ANTHROPIC_API_KEY=... uv run --project sdk/python \\
        sdk/python/examples/02_personal_assistant.py --user alice --timezone Europe/Berlin

Type a message and press Enter. Ctrl-D quits.
"""

from __future__ import annotations

import argparse
import asyncio
import sqlite3
from contextlib import closing
from datetime import timedelta
from typing import Optional

from borril import (
    Agent,
    Proactive,
    ProactiveEvent,
    Session,
    TimeSettings,
    ToolContext,
    tool,
)


def todos(sql: str, *params: object) -> list[tuple]:
    with closing(sqlite3.connect("todos.db")) as db, db:
        db.execute(
            "CREATE TABLE IF NOT EXISTS todos (id INTEGER PRIMARY KEY,"
            " user TEXT, task TEXT, due TEXT, done INTEGER DEFAULT 0)"
        )
        return db.execute(sql, params).fetchall()


def user_of(ctx: ToolContext) -> str:
    return ctx.instance_id.split(":", 1)[1]


@tool
def add_todo(ctx: ToolContext, task: str, due: Optional[str] = None) -> str:
    """Add a task to the user's to-do list.

    Args:
        task: What needs doing, in the user's words.
        due: When it is due, in local time as "YYYY-MM-DD HH:MM", if the user said.
    """
    user = user_of(ctx)
    todos("INSERT INTO todos (user, task, due) VALUES (?, ?, ?)", user, task, due)
    return f"Added: {task}"


@tool
def list_todos(ctx: ToolContext) -> list[dict]:
    """List the user's open to-dos, soonest due first."""
    rows = todos(
        "SELECT id, task, due FROM todos WHERE user = ? AND NOT done"
        " ORDER BY due IS NULL, due",
        user_of(ctx),
    )
    return [{"id": todo_id, "task": task, "due": due} for todo_id, task, due in rows]


@tool
def complete_todo(ctx: ToolContext, todo_id: int) -> str:
    """Mark one of the user's to-dos as done.

    Args:
        todo_id: The id from list_todos.
    """
    todos("UPDATE todos SET done = 1 WHERE id = ? AND user = ?", todo_id, user_of(ctx))
    return "Done."


agent = Agent(
    name="assistant",
    model="anthropic/claude-sonnet-5-5",
    instructions=(
        "You are the user's personal assistant. Keep their to-do list with your "
        "tools. When they ask to be reminded of something, schedule a wakeup for "
        "that time, and when it fires, remind them in one sentence. Be brief."
    ),
    tools=[add_todo, list_todos, complete_todo],
    time=TimeSettings(
        scheduling=True,
        proactive=Proactive(
            every=timedelta(hours=2),
            instructions=(
                "Act if a to-do the user added is overdue or due within two hours "
                "and you haven't reminded them of it yet. When you act, check "
                "list_todos first, since they may have done it already."
            ),
            active_hours=("08:00", "21:00"),
        ),
    ),
    db="assistant.db",
    stream_idle_timeout=None,
)


def notify(kind: str, text: str) -> None:
    print(f"\n[{kind}] {text}\n> ", end="", flush=True)


@agent.on_proactive
def on_proactive(event: ProactiveEvent) -> None:
    if event.kind == "turn_finished" and event.text:
        notify("heads-up", event.text)


async def deliver_reminders(session: Session) -> None:
    state = await session.inspect()
    latest = state["instance"]["latest_event_seq"] if state["found"] else 0
    async for event in agent.client.subscribe_stream(
        session.instance_id, after_seq=latest, subscribe_deltas=False
    ):
        if event.type == "turn.completed" and event.turn_id.startswith("turn_sched_"):
            notify("reminder", event.data["output"])


async def chat(user: str, timezone: Optional[str]) -> None:
    async with agent:
        session = agent.session(user, timezone=timezone)
        reminders = asyncio.create_task(deliver_reminders(session))
        while True:
            try:
                line = (await asyncio.to_thread(input, "> ")).strip()
            except EOFError:
                break
            if line == "/check":
                result = await session.check_proactive()
                print(f"[check] {result['outcome']} {result.get('reason', '')}")
            elif line:
                reply = await session.run(line)
                print(reply.text)
        reminders.cancel()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="A personal assistant per user.")
    parser.add_argument("--user", default="me", help="whose assistant to talk to")
    parser.add_argument("--timezone", help="such as Europe/Berlin; remembered per user")
    args = parser.parse_args()
    asyncio.run(chat(args.user, args.timezone))
