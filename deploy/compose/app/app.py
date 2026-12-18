"""Sample host: connects to the shared borrild socket and runs one agent turn."""

import os
import sys
import time
from pathlib import Path

from borril import Agent

SOCKET = Path(os.environ.get("BORRIL_SOCKET", "/run/borril/borril.sock"))
MODEL = os.environ.get("BORRIL_MODEL", "anthropic/claude-sonnet-5-5")
PROMPT = os.environ.get("APP_PROMPT", "Say hello.")


def main() -> int:
    for _ in range(60):
        if SOCKET.exists():
            break
        time.sleep(1)
    agent = Agent(
        name="compose-sample",
        model=MODEL,
        instructions="You are a terse assistant.",
        socket=SOCKET,
    )
    reply = agent.ask(PROMPT)
    print(f"app: reply: {reply}", flush=True)
    Path("/tmp/turn-ok").write_text("ok")
    if "--once" in sys.argv:
        return 0
    while True:
        time.sleep(3600)


if __name__ == "__main__":
    sys.exit(main())
